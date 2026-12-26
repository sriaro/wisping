use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Kind, Tree, NONE};
use crate::engine::fsx;
use crate::engine::programs;

pub struct Owner {
    pub name: String,
    pub size: u64,
    pub dirs: Vec<(u32, u64)>,
}

#[derive(Default)]
pub struct Owners {
    pub list: Vec<Owner>,
    root_of: HashMap<u32, usize>,
}

fn app_roots() -> Vec<String> {
    let mut v = Vec::new();
    for name in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "ProgramData", "LOCALAPPDATA", "APPDATA"] {
        if let Some(p) = crate::engine::winenv::var(name) {
            v.push(p.trim_end_matches('\\').to_lowercase());
        }
    }
    if let Some(p) = crate::engine::winenv::var("LOCALAPPDATA") {
        v.push(format!("{}\\programs", p.trim_end_matches('\\').to_lowercase()));
    }
    v.sort();
    v.dedup();
    v
}

fn install_folders(found: HashMap<String, String>, roots: &[String]) -> HashMap<String, String> {
    let holds_root = |path: &str| roots.iter().any(|root| root == path || fsx::key_within(root, path));
    let own: HashMap<String, String> = found.into_iter()
        .filter(|(path, _)| !holds_root(path) && !fsx::under_windir(path)).collect();
    let shared: HashSet<String> = own.keys()
        .filter_map(|path| path.rsplit_once('\\')).filter(|(parent, _)| own.contains_key(*parent)
            && parent.rsplit_once('\\').is_some_and(|(above, _)| roots.iter().any(|root| root == above))).map(|(parent, _)| parent.to_owned()).collect();
    own.into_iter().filter(|(path, _)| !shared.contains(path)).collect()
}

pub fn build(tree: &Tree, cancel: &AtomicBool) -> Option<Owners> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let roots = app_roots();
    let exact = install_folders(programs::install_dirs(), &roots);
    assign(tree, &exact, &roots, cancel)
}

fn assign(tree: &Tree, exact: &HashMap<String, String>, roots: &[String], cancel: &AtomicBool) -> Option<Owners> {
    let root = tree.root.to_string_lossy().trim_end_matches('\\').to_lowercase();
    let mut relevant = HashSet::new();
    for path in exact.keys().chain(roots) {
        let mut prefix = path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('\\') {
            if !relevant.insert(parent) { break; }
            prefix = parent;
        }
    }
    relevant.extend(roots.iter().map(String::as_str));
    let mut owners = Owners::default();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut claim = |owners: &mut Owners, label: String, node: u32, outer: Option<(usize, usize)>| {
        let owner = *index.entry(label.to_lowercase()).or_insert_with(|| {
            owners.list.push(Owner { name: label, size: 0, dirs: Vec::new() });
            owners.list.len() - 1
        });
        let size = tree.nodes[node as usize].size;
        if let Some((outer, dir)) = outer {
            let outer = &mut owners.list[outer];
            outer.size = outer.size.saturating_sub(size);
            outer.dirs[dir].1 = outer.dirs[dir].1.saturating_sub(size);
        }
        owners.list[owner].size = owners.list[owner].size.saturating_add(size);
        owners.list[owner].dirs.push((node, size));
        (owner, owners.list[owner].dirs.len() - 1)
    };
    let outer = exact.get(&root).map(|name| claim(&mut owners, name.clone(), 0, None));
    let mut stack = Vec::new();
    if relevant.contains(root.as_str()) {
        stack.push((0, root, outer));
    }
    while let Some((idx, path, outer)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let under_root = roots.contains(&path);
        for c in tree.children(idx) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let n = &tree.nodes[c as usize];
            if n.kind != Kind::Dir {
                continue;
            }
            let child_name = tree.name(n);
            let child_path = format!("{}\\{}", path, child_name.to_lowercase());
            let label = if let Some(name) = exact.get(&child_path) {
                Some(name.clone())
            } else if under_root && !roots.contains(&child_path) && !fsx::under_windir(&child_path) {
                Some(child_name.to_string())
            } else {
                None
            };
            let inner = label.map(|label| claim(&mut owners, label, c, outer)).or(outer);
            if relevant.contains(child_path.as_str()) { stack.push((c, child_path, inner)); }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    owners.list.sort_by_key(|owner| std::cmp::Reverse(owner.size));
    for (index, owner) in owners.list.iter().enumerate() {
        for &(root, _) in &owner.dirs {
            owners.root_of.insert(root, index);
        }
    }
    (!cancel.load(Ordering::Relaxed)).then_some(owners)
}

impl Owners {
    pub fn of(&self, tree: &Tree, idx: u32) -> Option<usize> {
        let mut i = idx;
        while i != NONE {
            if let Some(o) = self.root_of.get(&i) {
                return Some(*o);
            }
            i = tree.nodes[i as usize].parent;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_and_windows_folders_are_not_given_to_one_program() {
        let roots = ["c:\\program files", "c:\\users\\me\\appdata\\local"].map(str::to_owned);
        let windows = crate::engine::winenv::windows_dir().join("System32").to_string_lossy().to_lowercase();
        let entry = |path: &str, name: &str| (path.to_owned(), name.to_owned());
        let found = HashMap::from([
            entry(&windows, "Driver"), entry("c:\\program files", "Everything"), entry("c:\\users\\me", "Profile"),
            entry("c:\\program files\\adobe", "Encoder"), entry("c:\\program files\\adobe\\photoshop", "Photoshop"),
            entry("c:\\program files\\steam", "Steam"), entry("c:\\program files\\steam\\steamapps\\common\\game", "Game"),
            entry("d:\\studio", "Studio"), entry("d:\\studio\\plugin", "Plugin"),
        ]);
        let mut names: Vec<_> = install_folders(found, &roots).into_values().collect();
        names.sort();
        assert_eq!(names, ["Game", "Photoshop", "Plugin", "Steam", "Studio"]);
    }

    #[test]
    fn nested_programs_are_counted_once_and_by_the_nearest_folder() -> std::io::Result<()> {
        let base = std::env::current_exe()?.parent().unwrap().with_file_name(format!("owner-test-{}", std::process::id()));
        for (path, bytes) in [("Steam\\steam.exe", 10), ("Steam\\steamapps\\common\\Game\\data", 300), ("Adobe\\Shared\\lib", 20),
            ("Adobe\\Photoshop\\ps.exe", 100), ("Other\\a", 5)] {
            let file = base.join(path);
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(file, vec![0; bytes])?;
        }
        let key = |path: &str| base.join(path).to_string_lossy().to_lowercase();
        let exact = HashMap::from([(key("Steam"), "Steam client".to_owned()), (key("Steam\\steamapps\\common\\Game"), "Game".to_owned()),
            (key("Adobe\\Photoshop"), "Photoshop".to_owned())]);
        let roots = [base.to_string_lossy().to_lowercase()];
        let cancel = AtomicBool::new(false);
        let sizes = |root: &std::path::Path, roots: &[String]| {
            let tree = super::super::scan_snapshot(root, &super::super::Progress::default(), 10).unwrap().unwrap().tree;
            let owners = assign(&tree, &exact, roots, &cancel).unwrap();
            for (index, owner) in owners.list.iter().enumerate() {
                assert!(owner.dirs.iter().all(|&(dir, _)| owners.of(&tree, dir) == Some(index)));
                assert_eq!(owner.dirs.iter().map(|&(_, size)| size).sum::<u64>(), owner.size, "{}", owner.name);
            }
            owners.list.into_iter().map(|owner| (owner.name, owner.size)).collect::<Vec<_>>()
        };
        let named = |list: &[(&str, u64)]| list.iter().map(|&(name, size)| (name.to_owned(), size)).collect::<Vec<_>>();
        assert_eq!(sizes(&base, &roots), named(&[("Game", 300), ("Photoshop", 100), ("Adobe", 20), ("Steam client", 10), ("Other", 5)]));
        assert_eq!(sizes(&base.join("Steam"), &roots), named(&[("Game", 300), ("Steam client", 10)]));
        assert_eq!(sizes(&base.join("Adobe\\Photoshop"), &[]), named(&[("Photoshop", 100)]));
        let scan = || super::super::scan_snapshot(&base, &super::super::Progress::default(), 10).unwrap().unwrap().tree;
        let trees = [scan(), scan()].map(|tree| std::sync::Arc::downgrade(&tree));
        super::super::release_cache();
        assert!(trees.iter().all(|tree| tree.upgrade().is_none()));
        std::fs::remove_dir_all(base)
    }
}
