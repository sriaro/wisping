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

const CORE_FOLDER_VERBS: [&str; 5] = ["open", "explore", "opennewprocess", "opennewtab", "opennewwindow"];

const BLOCKED: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Shell Extensions\\Blocked";

fn classes(hive: Hive) -> &'static str {
    match hive {
        Hive::Machine => "SOFTWARE\\Classes",
        Hive::User => "Software\\Classes",
    }
}

fn resolve_clsid(clsid: &str) -> Option<String> {
    let mut current = clsid.trim().to_owned();
    if !is_guid(&current) {
        return None;
    }
    for _ in 0..4 {
        let mut next = None;
        for hive in [Hive::User, Hive::Machine] {
            if let Ok(key) = hive.open(&format!("{}\\CLSID\\{}\\TreatAs", classes(hive), current))
                && let Some(target) = regbackup::read_string(&key, "")
                && is_guid(target.trim())
            {
                next = Some(target.trim().to_owned());
                break;
            }
        }
        match next {
            Some(target) => current = target,
            None => return Some(current),
        }
    }
    Some(current)
}

pub(super) fn clsid_server(clsid: &str) -> Option<(String, bool)> {
    let target = resolve_clsid(clsid)?;
    let probes = [
        (Hive::User, format!("Software\\Classes\\CLSID\\{}\\InprocServer32", target)),
        (Hive::User, format!("Software\\Classes\\WOW6432Node\\CLSID\\{}\\InprocServer32", target)),
        (Hive::User, format!("Software\\Classes\\CLSID\\{}\\LocalServer32", target)),
        (Hive::User, format!("Software\\Classes\\WOW6432Node\\CLSID\\{}\\LocalServer32", target)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\CLSID\\{}\\InprocServer32", target)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\WOW6432Node\\CLSID\\{}\\InprocServer32", target)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\CLSID\\{}\\LocalServer32", target)),
        (Hive::Machine, format!("SOFTWARE\\Classes\\WOW6432Node\\CLSID\\{}\\LocalServer32", target)),
    ];
    for (hive, path) in probes {
        if let Ok(key) = hive.open(&path)
            && let Some(v) = regbackup::read_string(&key, "")
            && let Some(p) = registry::first_path(&v).or_else(|| Some(fsx::expand_env(v.trim().trim_matches('"')))).filter(|p| !p.is_empty())
        {
            return Some((p, hive == Hive::User));
        }
    }
    None
}

pub(super) fn clsid_name(clsid: &str) -> Option<String> {
    let target = resolve_clsid(clsid)?;
    for hive in [Hive::User, Hive::Machine] {
        if let Ok(key) = hive.open(&format!("{}\\CLSID\\{}", classes(hive), target))
            && let Some(v) = regbackup::read_string(&key, "")
            && !v.trim().is_empty() && !v.starts_with('@')
        {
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

fn is_core_verb(hive: Hive, root: &str, verb: &str) -> bool {
    hive == Hive::Machine && root == "Folder" && CORE_FOLDER_VERBS.iter().any(|core| core.eq_ignore_ascii_case(verb))
}

fn is_bare_explorer(command: &str) -> bool {
    let text = fsx::expand_env(command.trim());
    let path = text.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(&text);
    super::winenv::windows_dir().join("explorer.exe").to_str().is_some_and(|explorer| path.eq_ignore_ascii_case(explorer))
}

fn delegates_to_windows(command_key: &winreg::RegKey) -> bool {
    regbackup::read_string(command_key, "DelegateExecute")
        .and_then(|clsid| clsid_server(&clsid))
        .is_some_and(|(program, from_user)| !from_user && fsx::is_system_binary(&program))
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
                    let (program, from_user) = clsid_server(&clsid).unwrap_or_default();
                    let shown = if is_guid(&name) { clsid_name(&clsid).unwrap_or_else(|| name.clone()) } else { name.clone() };
                    let publisher = fileinfo::publisher(&program);
                    let system = !from_user && (
                        (!program.is_empty() && fileinfo::is_windows_program(&program, &publisher))
                            || (hive == Hive::Machine && registry::target::is_trusted_installer_key(&sub))
                    );
                    out.push(StartupEntry {
                        kind: StartupKind::Context,
                        name: shown,
                        command: program.clone(),
                        enabled: handler_enabled(&blocked, &clsid),
                        missing: if program.is_empty() { !clsid_registered(&clsid) } else { registry::missing(&program) },
                        hive,
                        key_path: format!("{}\\shellex\\ContextMenuHandlers\\{}", base, name),
                        value_name: clsid,
                        publisher,
                        system,
                        detail: label.to_string(),
                        ..Default::default()
                    });
                }
            }
            if let Ok(verbs) = hive.open(&format!("{}\\shell", base)) {
                for name in verbs.enum_keys().flatten() {
                    let Ok(sub) = registry::target::open_read(&verbs, &name) else { continue };
                    let cmd_key = optional(registry::target::open_read(&sub, "command"));
                    let command = cmd_key.as_ref().ok().and_then(|c| c.as_ref()).and_then(|c| regbackup::read_string(c, "")).unwrap_or_default();
                    let trusted_verb = hive == Hive::Machine
                        && registry::target::is_trusted_installer_key(&sub)
                        && match &cmd_key {
                            Ok(Some(c)) => registry::target::is_trusted_installer_key(c),
                            Ok(None) => true,
                            Err(_) => false,
                        };
                    let exe = registry::first_path(&command);
                    let shown = ["MUIVerb", ""]
                        .iter()
                        .filter_map(|v| regbackup::read_string(&sub, v))
                        .find(|v| !v.trim().is_empty() && !v.starts_with('@'))
                        .map(|v| v.replace('&', "").trim().to_string())
                        .unwrap_or_else(|| name.clone());
                    let publisher = exe.as_deref().map(fileinfo::publisher).unwrap_or_default();
                    let system = trusted_verb || is_core_verb(hive, root, &name) || (hive == Hive::Machine && (
                        command.trim().is_empty()
                            || exe.as_deref().is_some_and(|program| fileinfo::is_windows_program(program, &publisher))
                            || (is_bare_explorer(&command) && matches!(&cmd_key, Ok(Some(key)) if delegates_to_windows(key)))
                    ));
                    out.push(StartupEntry {
                        kind: StartupKind::Context,
                        name: shown,
                        command,
                        enabled: verb_enabled(sub.get_raw_value("LegacyDisable")),
                        missing: exe.as_deref().map(registry::missing).unwrap_or(false),
                        hive,
                        key_path: format!("{}\\shell\\{}", base, name),
                        publisher,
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

#[cfg(test)]
#[test]
fn trusted_installer_context_menu_entries_are_protected() {
    use super::classify::{Advice, Role, classify};
    use super::startup::StartupAction;
    if let Ok(key) = Hive::User.open("Software") {
        assert!(!registry::target::is_trusted_installer_key(&key));
    }
    if let Ok(key) = Hive::Machine.open("SOFTWARE\\Classes\\Directory\\shell") {
        assert!(!registry::target::is_trusted_installer_key(&key));
    }
    if let Ok(cmd) = Hive::Machine.open("SOFTWARE\\Classes\\Directory\\shell\\cmd") {
        assert!(registry::target::is_trusted_installer_key(&cmd));
        if let Ok(sub) = registry::target::open_read(&cmd, "command") {
            assert!(registry::target::is_trusted_installer_key(&sub));
        }
        let protected = [
            "SOFTWARE\\Classes\\Directory\\shell\\cmd",
            "SOFTWARE\\Classes\\Directory\\shell\\Powershell",
            "SOFTWARE\\Classes\\Directory\\Background\\shell\\cmd",
            "SOFTWARE\\Classes\\Directory\\Background\\shell\\Powershell",
            "SOFTWARE\\Classes\\Drive\\shell\\cmd",
            "SOFTWARE\\Classes\\Drive\\shell\\Powershell",
        ];
        let entries = super::data::with_temp_root(list);
        let mut matched = 0usize;
        for entry in entries.iter().filter(|e| e.hive == Hive::Machine && protected.iter().any(|p| e.key_path.eq_ignore_ascii_case(p))) {
            matched += 1;
            assert!(entry.system, "{}", entry.key_path);
            assert!(entry.check_action(StartupAction::Toggle, true).is_err(), "{}", entry.key_path);
            assert!(entry.check_action(StartupAction::Delete, true).is_err(), "{}", entry.key_path);
            assert!(matches!(classify(entry), (Role::Windows, Advice::Keep)), "{}", entry.key_path);
        }
        assert!(matched > 0);
    }
}

#[cfg(test)]
#[test]
fn core_folder_verbs_are_protected_regardless_of_key_owner() {
    use super::classify::{Advice, Role, classify};
    use super::startup::StartupAction;
    for verb in CORE_FOLDER_VERBS {
        assert!(is_core_verb(Hive::Machine, "Folder", &verb.to_uppercase()));
        assert!(!is_core_verb(Hive::User, "Folder", verb));
        assert!(!is_core_verb(Hive::Machine, "Directory", verb));
    }
    assert!(!is_core_verb(Hive::Machine, "Folder", "openwithvendor"));
    let entries = super::data::with_temp_root(list);
    for verb in CORE_FOLDER_VERBS {
        let path = format!("SOFTWARE\\Classes\\Folder\\shell\\{verb}");
        if optional(Hive::Machine.open(&path)).unwrap().is_none() { continue; }
        let entry = entries.iter().find(|e| e.hive == Hive::Machine && e.key_path.eq_ignore_ascii_case(&path)).unwrap();
        assert!(entry.system, "{path}");
        assert!(entry.check_action(StartupAction::Toggle, true).is_err(), "{path}");
        assert!(entry.check_action(StartupAction::Delete, true).is_err(), "{path}");
        assert!(matches!(classify(entry), (Role::Windows, Advice::Keep)), "{path}");
    }
}

#[cfg(test)]
#[test]
fn delegated_explorer_verbs_need_a_bare_command_and_a_windows_server() {
    let windows = super::winenv::windows_dir().display().to_string();
    for command in ["%SystemRoot%\\Explorer.exe".to_owned(), format!(" {windows}\\explorer.exe "), format!("\"{windows}\\EXPLORER.EXE\"")] {
        assert!(is_bare_explorer(&command), "{command}");
    }
    for command in [
        String::new(), "explorer.exe".into(), "C:\\Vendor\\explorer.exe".into(),
        "%SystemRoot%\\Explorer.exe C:\\Vendor\\run.exe".into(), format!("\"{windows}\\explorer.exe\" \"C:\\Vendor\\run.exe\""),
        format!("{windows}\\explorer.exe \\..\\explorer.exe"), format!("{windows}\\Temp\\explorer.exe"), format!("{windows}\\System32\\cmd.exe"),
    ] {
        assert!(!is_bare_explorer(&command), "{command}");
    }
    if let Ok(key) = Hive::Machine.open("SOFTWARE\\Classes\\Folder\\shell\\explore\\command") {
        let overridden = regbackup::read_string(&key, "DelegateExecute").and_then(|clsid| clsid_server(&clsid)).is_none_or(|(_, user)| user);
        assert!(delegates_to_windows(&key) || overridden);
    }
    if let Ok(key) = Hive::Machine.open("SOFTWARE\\Classes\\Directory\\shell\\cmd\\command") {
        assert!(!delegates_to_windows(&key));
    }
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
