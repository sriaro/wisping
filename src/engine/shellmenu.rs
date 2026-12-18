use std::collections::HashSet;
use std::io;
use std::path::Path;

use super::data;
use super::fileinfo;
use super::fsx;
use super::regbackup::{self, Hive};
use super::registry;
use super::regscan::is_guid;
use super::optional;
use super::startup::{StartupEntry, StartupKind};

const ROOTS: [(&str, &str); 6] = [
    ("*", "All files"),
    ("AllFilesystemObjects", "Files and folders"),
    ("Directory", "Folders"),
    ("Directory\\Background", "Folder background"),
    ("Drive", "Drives"),
    ("Folder", "Folders"),
];

const BLOCKED: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Shell Extensions\\Blocked";

fn classes(hive: Hive) -> &'static str {
    match hive {
        Hive::Machine => "SOFTWARE\\Classes",
        Hive::User => "Software\\Classes",
    }
}

pub(super) fn clsid_server(clsid: &str) -> Option<String> {
    let probes = [
        (Hive::Machine, format!("SOFTWARE\\Classes\\CLSID\\{}\\InprocServer32", clsid)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\WOW6432Node\\CLSID\\{}\\InprocServer32", clsid)),
        (Hive::User, format!("Software\\Classes\\CLSID\\{}\\InprocServer32", clsid)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\CLSID\\{}\\LocalServer32", clsid)),
    ];
    for (hive, path) in probes {
        if let Ok(key) = hive.open(&path)
            && let Some(v) = regbackup::read_string(&key, "")
                && let Some(p) = registry::first_path(&v).or_else(|| Some(fsx::expand_env(v.trim().trim_matches('"')))).filter(|p| !p.is_empty()) {
                    return Some(p);
                }
    }
    None
}

pub(super) fn clsid_name(clsid: &str) -> Option<String> {
    for hive in [Hive::Machine, Hive::User] {
        if let Ok(key) = hive.open(&format!("{}\\CLSID\\{}", classes(hive), clsid))
            && let Some(v) = regbackup::read_string(&key, "")
                && !v.trim().is_empty() && !v.starts_with('@') {
                    return Some(v.trim().to_string());
                }
    }
    None
}

fn clsid_registered(clsid: &str) -> bool {
    let bases = [
        (Hive::Machine, "SOFTWARE\\Classes\\CLSID"),
        (Hive::Machine, "SOFTWARE\\Classes\\WOW6432Node\\CLSID"),
        (Hive::User, "Software\\Classes\\CLSID"),
        (Hive::Machine, "SOFTWARE\\Classes\\PackagedCom\\ClassIndex"),
        (Hive::User, "Software\\Classes\\PackagedCom\\ClassIndex"),
    ];
    bases.iter().any(|(hive, base)| hive.open(&format!("{}\\{}", base, clsid)).is_ok())
}

fn blocked_names(hive: Hive) -> io::Result<HashSet<String>> {
    let Some(key) = optional(hive.open(BLOCKED))? else { return Ok(HashSet::new()) };
    key.enum_values().map(|item| item.map(|(name, _)| name.to_ascii_lowercase())).collect()
}

fn handler_enabled(blocked: &[io::Result<HashSet<String>>; 2], clsid: &str) -> Option<bool> {
    let name = clsid.to_ascii_lowercase();
    let [machine, user] = blocked;
    let (machine, user) = (machine.as_ref().ok()?, user.as_ref().ok()?);
    Some(!machine.contains(&name) && !user.contains(&name))
}

fn verb_enabled(value: io::Result<winreg::RegValue>) -> Option<bool> {
    Some(optional(value).ok()?.is_none())
}

pub fn list() -> Vec<StartupEntry> {
    let blocked = [Hive::Machine, Hive::User].map(blocked_names);
    let mut out = Vec::new();
    for hive in [Hive::Machine, Hive::User] {
        for (root, label) in ROOTS {
            let base = format!("{}\\{}", classes(hive), root);
            if let Ok(handlers) = hive.open(&format!("{}\\shellex\\ContextMenuHandlers", base)) {
                for name in handlers.enum_keys().flatten() {
                    let Ok(sub) = registry::target::open_read(&handlers, &name) else { continue };
                    let default = regbackup::read_string(&sub, "").unwrap_or_default();
                    let clsid = if is_guid(default.trim()) {
                        default.trim().to_string()
                    } else if is_guid(&name) {
                        name.clone()
                    } else {
                        continue;
                    };
                    let program = clsid_server(&clsid).unwrap_or_default();
                    let shown = if is_guid(&name) { clsid_name(&clsid).unwrap_or_else(|| name.clone()) } else { name.clone() };
                    let system = !program.is_empty() && fsx::is_protected(&program);
                    out.push(StartupEntry {
                        kind: StartupKind::Context,
                        name: shown,
                        command: program.clone(),
                        enabled: handler_enabled(&blocked, &clsid),
                        missing: if program.is_empty() { !clsid_registered(&clsid) } else { registry::missing(&program) },
                        hive,
                        key_path: format!("{}\\shellex\\ContextMenuHandlers\\{}", base, name),
                        value_name: clsid,
                        publisher: fileinfo::publisher(&program),
                        system,
                        detail: label.to_string(),
                        ..Default::default()
                    });
                }
            }
            if let Ok(verbs) = hive.open(&format!("{}\\shell", base)) {
                for name in verbs.enum_keys().flatten() {
                    let Ok(sub) = registry::target::open_read(&verbs, &name) else { continue };
                    let command = registry::target::open_read(&sub, "command").ok().and_then(|c| regbackup::read_string(&c, "")).unwrap_or_default();
                    let exe = registry::first_path(&command);
                    let shown = ["MUIVerb", ""]
                        .iter()
                        .filter_map(|v| regbackup::read_string(&sub, v))
                        .find(|v| !v.trim().is_empty() && !v.starts_with('@'))
                        .map(|v| v.replace('&', "").trim().to_string())
                        .unwrap_or_else(|| name.clone());
                    let system = hive == Hive::Machine && (command.trim().is_empty() || exe.as_deref().map(fsx::is_protected).unwrap_or(true));
                    out.push(StartupEntry {
                        kind: StartupKind::Context,
                        name: shown,
                        command,
                        enabled: verb_enabled(sub.get_raw_value("LegacyDisable")),
                        missing: exe.as_deref().map(registry::missing).unwrap_or(false),
                        hive,
                        key_path: format!("{}\\shell\\{}", base, name),
                        publisher: exe.as_deref().map(fileinfo::publisher).unwrap_or_default(),
                        system,
                        detail: label.to_string(),
                        ..Default::default()
                    });
                }
            }
        }
    }
    out
}

fn locate(hive: Hive, key: &str) -> Option<bool> {
    if key.is_empty() || key.contains("..") || key.ends_with('\\') {
        return None;
    }
    let lower = key.to_lowercase();
    let rest = lower.strip_prefix(&format!("{}\\", classes(hive).to_lowercase()))?;
    for (root, _) in ROOTS {
        let root = root.to_lowercase();
        if fsx::direct_child(rest, &format!("{root}\\shellex\\contextmenuhandlers\\")) {
            return Some(true);
        }
        if fsx::direct_child(rest, &format!("{root}\\shell\\")) {
            return Some(false);
        }
    }
    None
}

#[cfg(test)]
#[test]
fn missing_and_unreadable_context_flags_are_distinct() {
    let clear = || Ok(HashSet::new());
    let denied = || Err(io::ErrorKind::PermissionDenied.into());
    let blocked = || Ok(HashSet::from(["abc".into()]));
    assert_eq!(handler_enabled(&[clear(), clear()], "ABC"), Some(true));
    assert_eq!(handler_enabled(&[clear(), blocked()], "ABC"), Some(false));
    assert_eq!(handler_enabled(&[blocked(), denied()], "ABC"), None);
    assert_eq!(handler_enabled(&[denied(), clear()], "ABC"), None);
    assert_eq!(verb_enabled(Err(io::ErrorKind::NotFound.into())), Some(true));
    assert_eq!(verb_enabled(Err(io::ErrorKind::PermissionDenied.into())), None);
    assert_eq!(verb_enabled(Ok(winreg::RegValue { vtype: winreg::enums::REG_SZ, bytes: vec![].into() })), Some(false));
}

pub fn set_blocked(hive: Hive, clsid: &str, on: bool) -> io::Result<()> {
    if !is_guid(clsid) {
        return Err(io::Error::other("bad handler"));
    }
    if on {
        return hive.create(BLOCKED)?.set_value(clsid, &"");
    }
    let Some(read) = optional(hive.open(BLOCKED))? else { return Ok(()) };
    let mut names = Vec::new();
    for item in read.enum_values() {
        let (name, _) = item?;
        if name.eq_ignore_ascii_case(clsid) { names.push(name); }
    }
    if names.is_empty() {
        return Ok(());
    }
    drop(read);
    let Some(key) = optional(hive.open_write(BLOCKED))? else { return Ok(()) };
    for n in names {
        super::ignore_missing(key.delete_value(n))?;
    }
    Ok(())
}

pub fn set_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    let handler = locate(e.hive, &e.key_path).ok_or_else(|| io::Error::other("bad entry"))?;
    let changed = || io::Error::other("itemchanged");
    let saved = e.enabled.ok_or_else(changed)?;
    if handler {
        let state = || handler_enabled(&[Hive::Machine, Hive::User].map(blocked_names), &e.value_name);
        if state() != Some(saved) { return Err(changed()); }
        if enable {
            for hive in [Hive::Machine, Hive::User] {
                set_blocked(hive, &e.value_name, false)?;
            }
        } else {
            set_blocked(e.hive, &e.value_name, true)?;
        }
        if state() != Some(enable) { return Err(changed()); }
    } else {
        let key = e.hive.open_write(&e.key_path)?;
        let current = || verb_enabled(key.get_raw_value("LegacyDisable"));
        if current() != Some(saved) { return Err(changed()); }
        if enable {
            super::ignore_missing(key.delete_value("LegacyDisable"))?;
        } else {
            key.set_value("LegacyDisable", &"")?;
        }
        if current() != Some(enable) { return Err(changed()); }
    }
    e.enabled = Some(enable);
    data::log(&format!("context menu {} {}", if enable { "enabled" } else { "disabled" }, e.key_path));
    Ok(())
}

pub fn delete(e: &StartupEntry, backup_dir: &Path) -> io::Result<()> {
    locate(e.hive, &e.key_path).ok_or_else(|| io::Error::other("bad entry"))?;
    let tree = e.hive.tree(&e.key_path)?;
    regbackup::remove_tree(e.hive, &e.key_path, &tree, backup_dir)?;
    data::log(&format!("context menu deleted {}", e.key_path));
    Ok(())
}
