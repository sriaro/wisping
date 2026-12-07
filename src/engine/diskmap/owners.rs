use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Kind, Tree, NONE};
use crate::engine::fsx;
use crate::engine::programs;

pub struct Owner {
    pub name: String,
    pub size: u64,
    pub dirs: Vec<u32>,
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

pub fn build(tree: &Tree, cancel: &AtomicBool) -> Option<Owners> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let exact: HashMap<String, String> = programs::install_dirs().into_iter().collect();
    let roots = app_roots();
    let root = tree.root.to_string_lossy().trim_end_matches('\\').to_lowercase();
    let root_owner = exact.get(&root);
    let mut relevant = HashSet::new();
    for path in exact.keys().chain(&roots) {
        let mut prefix = path.as_str();
        while relevant.insert(prefix) {
            let Some((parent, _)) = prefix.rsplit_once('\\') else { break };
            prefix = parent;
        }
    }
    let mut owners = Owners::default();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut stack = Vec::new();
    if relevant.contains(root.as_str()) {
        stack.push((0, root));
    }
    while let Some((idx, path)) = stack.pop() {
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
            match label {
                Some(label) => {
                    let key = label.to_lowercase();
                    let oi = *index.entry(key).or_insert_with(|| {
                        owners.list.push(Owner { name: label, size: 0, dirs: Vec::new() });
                        owners.list.len() - 1
                    });
                    let owner = &mut owners.list[oi];
                    owner.size = owner.size.saturating_add(n.size);
                    owner.dirs.push(c);
                }
                None if relevant.contains(child_path.as_str()) => stack.push((c, child_path)),
                None => {}
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if owners.list.is_empty() && let Some(name) = root_owner {
        owners.list.push(Owner { name: name.clone(), size: tree.nodes[0].size, dirs: vec![0] });
    }
    owners.list.sort_by_key(|owner| std::cmp::Reverse(owner.size));
    for (index, owner) in owners.list.iter().enumerate() {
        for &root in &owner.dirs {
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
