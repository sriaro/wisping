use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use super::data;
use super::regbackup::{self, Hive};
use super::registry;
use super::sys;

const GAME_DVR: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\GameDVR";
const GAME_STORE: &str = "System\\GameConfigStore";
const GAMEBAR_FLAGS: [(&str, &str); 2] = [(GAME_DVR, "AppCaptureEnabled"), (GAME_STORE, "GameDVR_Enabled")];
const NOTIFY_SETTINGS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings";
const NOTIFY_ICONS: &str = "Control Panel\\NotifyIconSettings";
const TRAY: &str = "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\TrayNotify";
const TRAY_VALUES: [&str; 2] = ["IconStreams", "PastIconsStream"];
const POLICIES: [Policy; 3] = [
    Policy { id: "devmeta", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\Device Metadata",
        mirror: Some("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Device Metadata"), name: "PreventDeviceMetadataFromNetwork", value: 1 },
    Policy { id: "telemetry", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\DataCollection", mirror: None, name: "AllowTelemetry", value: 0 },
    Policy { id: "wer", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\Windows Error Reporting", mirror: None, name: "Disabled", value: 1 },
];

struct Policy {
    id: &'static str,
    key: &'static str,
    mirror: Option<&'static str>,
    name: &'static str,
    value: u32,
}

pub struct ToolInfo {
    pub id: &'static str,
    pub icon: &'static str,
    pub tint: i32,
    pub toggle: bool,
    pub admin: bool,
}

pub const TOOLS: [ToolInfo; 6] = [
    ToolInfo { id: "gamebar", icon: "zap", tint: 2, toggle: true, admin: false },
    ToolInfo { id: "devmeta", icon: "shield", tint: 5, toggle: true, admin: true },
    ToolInfo { id: "telemetry", icon: "shield-alert", tint: 4, toggle: true, admin: true },
    ToolInfo { id: "wer", icon: "alert", tint: 6, toggle: true, admin: true },
    ToolInfo { id: "notify", icon: "alert", tint: 3, toggle: false, admin: false },
    ToolInfo { id: "tray", icon: "refresh", tint: 1, toggle: false, admin: false },
];

fn set_policy(p: &Policy, on: bool) -> io::Result<()> {
    let hive = Hive::Machine;
    if !sys::is_admin() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
    }
    let keys: Vec<&str> = std::iter::once(p.key).chain(p.mirror).collect();
    let mut opened: Vec<Option<winreg::RegKey>> = keys.iter().map(|path| {
        if on {
            hive.create(path).map(Some)
        } else {
            match hive.open_delete(path) {
                Ok(key) => Ok(Some(key)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }).collect::<io::Result<_>>()?;
    let state: Vec<(bool, Option<u32>)> = opened.iter().map(|key| key.as_ref()
        .map(|key| (regbackup::has_value(key, p.name), regbackup::read_dword(key, p.name)))
        .unwrap_or((false, None))).collect();
    if state.iter().any(|s| s.0 && s.1.is_none()) {
        return Err(io::Error::other("unexpected value type"));
    }
    let ids: Vec<String> = keys.iter().map(|k| format!("{}|{}|{}", hive.short_name(), k.to_lowercase(), p.name.to_lowercase())).collect();
    let mut marks = read_marks();
    let mark_of = |marks: &[(String, Option<u32>)], i: usize| marks.iter().find(|m| m.0 == ids[i]).map(|m| m.1);
    let missing_key = || io::Error::other("key missing");
    if on {
        let present: Vec<usize> = (0..keys.len()).filter(|&i| state[i].0).collect();
        backup_values(hive, &keys, &opened, &present, p.name)?;
        for (i, id) in ids.iter().enumerate() {
            if mark_of(&marks, i).is_none() { marks.push((id.clone(), state[i].1)); }
        }
        write_marks(&marks)?;
        for key in &opened { key.as_ref().ok_or_else(missing_key)?.set_value(p.name, &p.value)?; }
        return Ok(());
    }
    let acts: Vec<(usize, Option<u32>)> = state.iter().enumerate().take(keys.len()).filter_map(|(i, e)| {
        match mark_of(&marks, i).or((i == 0).then_some(None)) {
            Some(None) if e.1 == Some(p.value) => Some((i, None)),
            Some(Some(prev)) if e.1 != Some(prev) => Some((i, Some(prev))),
            _ => None,
        }
    }).collect();
    let present: Vec<usize> = acts.iter().map(|a| a.0).filter(|&i| state[i].0).collect();
    backup_values(hive, &keys, &opened, &present, p.name)?;
    for &(i, restore) in &acts {
        match restore {
            Some(prev) => {
                if opened[i].is_none() { opened[i] = Some(hive.create(keys[i])?); }
                opened[i].as_ref().ok_or_else(missing_key)?.set_value(p.name, &prev)?;
            }
            None => opened[i].as_ref().ok_or_else(missing_key)?.delete_value(p.name)?,
        }
    }
    marks.retain(|m| !ids.contains(&m.0));
    write_marks(&marks)?;
    if acts.iter().any(|a| a.0 == 0 && a.1.is_none()) && let Some(key) = opened[0].as_ref()
        && key.enum_values().next().is_none() && key.enum_keys().next().is_none()
    {
        let _ = registry::target::delete_key(key);
    }
    Ok(())
}

const POLICY_STORE: &str = "SOFTWARE\\Wisping\\PolicyState";

fn read_marks() -> Vec<(String, Option<u32>)> {
    let Ok(Some(key)) = regbackup::integrity::open_protected(POLICY_STORE, false) else { return Vec::new() };
    key.enum_values().flatten().filter_map(|(n, _)| key.get_value::<String, _>(&n).ok().map(|v| (n, v.trim().parse().ok()))).collect()
}

fn write_marks(marks: &[(String, Option<u32>)]) -> io::Result<()> {
    let key = if marks.is_empty() {
        let Some(key) = regbackup::integrity::open_protected(POLICY_STORE, true)? else { return Ok(()) };
        key
    } else {
        regbackup::integrity::protected_store(POLICY_STORE)?
    };
    let stale: Vec<String> = key.enum_values().flatten().map(|(n, _)| n).filter(|n| !marks.iter().any(|m| m.0 == *n)).collect();
    for name in stale { key.delete_value(name)?; }
    for (id, v) in marks { key.set_value(id, &v.map_or_else(|| "none".to_string(), |v| v.to_string()))?; }
    Ok(())
}

fn backup_values(hive: Hive, keys: &[&str], opened: &[Option<winreg::RegKey>], idx: &[usize], name: &str) -> io::Result<()> {
    if idx.is_empty() { return Ok(()); }
    let dir = data::new_backup_dir()?;
    for &i in idx {
        regbackup::export_open_value(hive, keys[i], opened[i].as_ref().ok_or_else(|| io::Error::other("key missing"))?, name, &dir)?;
    }
    Ok(())
}

pub fn is_on(id: &str) -> bool {
    if let Some(p) = POLICIES.iter().find(|p| p.id == id) {
        return Hive::Machine.open(p.key).ok().and_then(|k| regbackup::read_dword(&k, p.name)).is_some_and(|v| v == p.value);
    }
    id == "gamebar" && !GAMEBAR_FLAGS.iter().all(|(k, n)| {
        Hive::User.open(k).ok().and_then(|key| regbackup::read_dword(&key, n)).is_none_or(|v| v != 0)
    })
}

pub fn set_on(id: &str, on: bool) -> io::Result<()> {
    if let Some(p) = POLICIES.iter().find(|p| p.id == id) {
        set_policy(p, on)?;
    } else if id == "gamebar" {
        for (k, n) in GAMEBAR_FLAGS { Hive::User.create(k)?.set_value(n, &u32::from(!on))?; }
    } else {
        return Err(io::Error::other("unknown tool"));
    }
    data::log(&format!("tool {} {}", id, if on { "enabled" } else { "disabled" }));
    Ok(())
}

pub fn detail(id: &str) -> String {
    match id {
        "telemetry" => {
            let edition = Hive::Machine.open("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion").ok()
                .and_then(|k| regbackup::read_string(&k, "EditionID")).unwrap_or_default().to_lowercase();
            if edition.contains("enterprise") || edition.contains("education") || edition.contains("server") {
                String::new()
            } else {
                "limited".to_string()
            }
        }
        "notify" | "tray" => {
            let path = if id == "notify" { NOTIFY_SETTINGS } else { NOTIFY_ICONS };
            Hive::User.open(path).map(|k| k.enum_keys().count()).unwrap_or(0).to_string()
        }
        _ => String::new(),
    }
}

fn missing_ok<T>(res: io::Result<T>) -> io::Result<Option<T>> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn delete_tree(path: &str, backup_dir: &Path) -> io::Result<bool> {
    let Some(tree) = missing_ok(Hive::User.tree(path))? else { return Ok(false) };
    regbackup::export_tree(Hive::User, path, &tree, backup_dir)?;
    tree.delete()?;
    Ok(true)
}

fn delete_value(path: &str, name: &str, backup_dir: &Path) -> io::Result<bool> {
    let Some(key) = missing_ok(Hive::User.open_write(path))? else { return Ok(false) };
    if key.get_raw_value(name).is_err() { return Ok(false); }
    regbackup::export_open_value(Hive::User, path, &key, name, backup_dir)?;
    key.delete_value(name)?;
    Ok(true)
}

fn kill_explorer() {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    let mut id = 0u32;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) }.is_ok() {
        let filter = format!("SESSION eq {id}");
        let _ = sys::hidden("taskkill.exe").args(["/FI", &filter, "/IM", "explorer.exe", "/F"]).output();
        thread::sleep(Duration::from_millis(900));
    }
}

pub fn remove_empty_backup(backup_dir: &Path) {
    if let (Some(parent), Some(name)) = (backup_dir.parent(), backup_dir.file_name()) {
        let _ = super::fsx::PinnedDir::open(parent).and_then(|parent| parent.deletable_child(name))
            .and_then(super::fsx::PinnedDir::remove);
    }
}

pub fn run(id: &str, backup_dir: &Path) -> io::Result<bool> {
    let result = run_tool(id, backup_dir);
    remove_empty_backup(backup_dir);
    result
}

fn run_tool(id: &str, backup_dir: &Path) -> io::Result<bool> {
    let changed = match id {
        "notify" => delete_tree(NOTIFY_SETTINGS, backup_dir)?,
        "tray" => {
            let token = if sys::is_admin() { Some(sys::shell_token().ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "the desktop shell is unavailable"))?) } else { None };
            kill_explorer();
            let first = delete_tree(NOTIFY_ICONS, backup_dir);
            let mut values_changed = false;
            let mut values_error = None;
            for name in TRAY_VALUES {
                match delete_value(TRAY, name, backup_dir) {
                    Ok(removed) => values_changed |= removed,
                    Err(error) => { values_error.get_or_insert(error); }
                }
            }
            let exe = sys::system_tool("explorer.exe");
            let restarted = match &token {
                Some(token) => sys::spawn_with(token, &exe, "".as_ref()),
                None => std::process::Command::new(exe).spawn().map(drop),
            };
            let icons_changed = first?;
            restarted?;
            if let Some(error) = values_error { return Err(error); }
            icons_changed || values_changed
        }
        _ => return Err(io::Error::other("unknown tool")),
    };
    data::log(&format!("tool {} run", id));
    Ok(changed)
}

pub fn restart_pc() -> io::Result<()> {
    let out = sys::hidden("shutdown.exe").args(["/r", "/t", "20"]).output()?;
    if out.status.success() {
        return Ok(());
    }
    Err(sys::command_failure(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }))
}
