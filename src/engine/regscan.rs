use winreg::RegKey;

use super::fsx::{self, direct_child};
use super::regbackup::{self, Hive};
use super::registry::{self, RegIssue};
use super::sys;

const COM_PATHS: [(Hive, &str); 3] = [
    (Hive::User, "Software\\Classes\\CLSID"),
    (Hive::Machine, "SOFTWARE\\Classes\\CLSID"),
    (Hive::Machine, "SOFTWARE\\Classes\\WOW6432Node\\CLSID"),
];

const CLASSES: [(Hive, &str); 2] = [(Hive::User, "Software\\Classes"), (Hive::Machine, "SOFTWARE\\Classes")];

pub fn is_guid(name: &str) -> bool {
    let b = name.as_bytes();
    if b.len() != 38 || b[0] != b'{' || b[37] != b'}' {
        return false;
    }
    b.iter().enumerate().all(|(i, c)| match i {
        0 | 37 => true,
        9 | 14 | 19 | 24 => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

fn skip_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    fsx::is_protected(path) || lower.contains("\\windowsapps\\") || lower.contains("\\systemapps\\") || lower.contains('%')
}

fn broken_server(clsid: &RegKey, wow: bool) -> Option<String> {
    if regbackup::has_value(clsid, "PackageId") || registry::target::open_read(clsid, "TreatAs").is_ok() {
        return None;
    }
    let mut first = None;
    let mut found = 0;
    for server in ["InprocServer32", "LocalServer32"] {
        let Ok(sub) = registry::target::open_read(clsid, server) else { continue };
        let Some(raw) = regbackup::read_string(&sub, "") else { continue };
        if wow && raw.contains('%') {
            return None;
        }
        let Some(path) = registry::module_path(&raw, &[".exe", ".dll", ".ocx", ".ax", ".tlb"], false) else { continue };
        if skip_path(&path) || !registry::missing(&path) {
            return None;
        }
        found += 1;
        first.get_or_insert(path);
    }
    if found == 0 { None } else { first }
}

pub fn com(list: &mut Vec<RegIssue>) {
    for (hive, path) in COM_PATHS {
        let Ok(root) = hive.open(path) else { continue };
        let names: Vec<String> = root.enum_keys().flatten().filter(|n| is_guid(n)).collect();
        let wow = path.contains("WOW6432Node");
        list.extend(sys::par_map_with(&names, super::cpu::registry_threads(), || hive.open(path).ok(), |root, name| {
            let clsid = registry::target::open_read(root, name).ok()?;
            let broken = broken_server(&clsid, wow)?;
            if hive == Hive::Machine && !registry::target::tree_deletable_by_admin(&clsid) {
                return None;
            }
            Some(RegIssue::new(hive, "com", &format!("{}\\{}", path, name), None, &broken))
        }));
    }
}

fn progid_exists(name: &str) -> bool {
    CLASSES.iter().any(|(hive, path)| hive.open(&format!("{}\\{}", path, name)).is_ok())
}

pub fn extensions(list: &mut Vec<RegIssue>) {
    let path = "Software\\Classes";
    let Ok(root) = Hive::User.open(path) else { return };
    for name in root.enum_keys().flatten() {
        if !name.starts_with('.') || name.len() < 2 || name.contains(['\\', '/']) {
            continue;
        }
        let Ok(ext) = registry::target::open_read(&root, &name) else { continue };
        let Some(progid) = regbackup::read_string(&ext, "").filter(|p| !p.trim().is_empty()) else { continue };
        if progid_exists(progid.trim()) {
            continue;
        }
        if Hive::Machine.open(&format!("SOFTWARE\\Classes\\{}", name)).is_ok() {
            continue;
        }
        if regbackup::read_string(&ext, "PerceivedType").is_some()
            || regbackup::read_string(&ext, "Content Type").is_some()
        {
            continue;
        }
        if let Ok(choice) = Hive::User.open(&format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{}\\UserChoice", name))
            && regbackup::read_string(&choice, "ProgId").is_some_and(|p| progid_exists(p.trim()))
        {
            continue;
        }
        if ext.enum_keys().flatten().any(|k| !k.eq_ignore_ascii_case("OpenWithProgids") && !k.eq_ignore_ascii_case("OpenWithList")) {
            continue;
        }
        if ["OpenWithProgids", "OpenWithList"].iter().any(|sub| {
            registry::target::open_read(&ext, sub)
                .map_or_else(|e| e.kind() != std::io::ErrorKind::NotFound, |k| k.enum_values().next().is_some() || k.enum_keys().next().is_some())
        }) {
            continue;
        }
        list.push(RegIssue::new(Hive::User, "extension", &format!("{}\\{}", path, name), None, &format!("{} -> {}", name, progid.trim())));
    }
}

pub fn open_with(list: &mut Vec<RegIssue>) {
    for (hive, base) in CLASSES {
        let apps = format!("{}\\Applications", base);
        let Ok(root) = hive.open(&apps) else { continue };
        for name in root.enum_keys().flatten() {
            if !name.to_lowercase().ends_with(".exe") || name.contains(['\\', '/']) {
                continue;
            }
            let Ok(app) = registry::target::open_read(&root, &name) else { continue };
            let Ok(shell) = registry::target::open_read(&app, "shell") else { continue };
            let Ok(open) = registry::target::open_read(&shell, "open") else { continue };
            let Ok(cmd) = registry::target::open_read(&open, "command") else { continue };
            let Some(raw) = regbackup::read_string(&cmd, "") else { continue };
            let Some(path) = registry::first_path(&raw) else { continue };
            if skip_path(&path) || !registry::missing(&path) {
                continue;
            }
            if hive == Hive::Machine && !registry::target::tree_deletable_by_admin(&app) {
                continue;
            }
            list.push(RegIssue::new(hive, "openwith", &format!("{}\\{}", apps, name), None, &path));
        }
    }
}

pub fn allowed(kind: &str, hive: Hive, lower_key: &str) -> bool {
    let last = lower_key.rsplit('\\').next();
    match kind {
        "com" => COM_PATHS.iter().any(|(h, p)| *h == hive && direct_child(lower_key, &format!("{}\\", p.to_lowercase()))) && last.is_some_and(is_guid),
        "extension" => hive == Hive::User && direct_child(lower_key, "software\\classes\\") && last.is_some_and(|n| n.starts_with('.') && n.len() >= 2 && !n.contains('/')),
        "openwith" => CLASSES.iter().any(|(h, p)| *h == hive && direct_child(lower_key, &format!("{}\\applications\\", p.to_lowercase()))) && last.is_some_and(|n| n.ends_with(".exe") && !n.contains('/')),
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn com_scan_omits_keys_not_deletable_by_admin() {
    let mut list = Vec::new();
    com(&mut list);
    for issue in list.iter().filter(|issue| issue.hive == Hive::Machine) {
        let shown = issue.display();
        let path = shown.strip_prefix("HKLM\\").unwrap();
        let key = Hive::Machine.open(path).unwrap();
        assert!(registry::target::tree_deletable_by_admin(&key), "{path}");
    }
}
