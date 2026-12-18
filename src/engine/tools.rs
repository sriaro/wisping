use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use super::data;
use super::optional;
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

fn current_dword(key: &winreg::RegKey, name: &str) -> io::Result<Option<u32>> {
    optional(key.get_raw_value(name))?.map(regbackup::dword).transpose()
}

fn set_policy(p: &Policy, on: bool) -> io::Result<()> {
    let hive = Hive::Machine;
    if !sys::is_admin() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
    }
    let keys: Vec<&str> = std::iter::once(p.key).chain(p.mirror).collect();
    let ids: Vec<String> = keys.iter().map(|k| format!("{}|{}|{}", hive.short_name(), k.to_lowercase(), p.name.to_lowercase())).collect();
    let marks = read_marks(&ids)?;
    let mut opened: Vec<Option<winreg::RegKey>> = keys.iter().map(|path| {
        if on {
            hive.create(path).map(Some)
        } else {
            optional(hive.open_delete(path))
        }
    }).collect::<io::Result<_>>()?;
    let state: Vec<Option<u32>> = opened.iter().map(|key| match key {
        Some(key) => current_dword(key, p.name),
        None => Ok(None),
    }).collect::<io::Result<_>>()?;
    let missing_key = || io::Error::other("key missing");
    if on {
        let present: Vec<usize> = (0..keys.len()).filter(|&i| state[i].is_some()).collect();
        backup_values(hive, &keys, &opened, &present, p.name)?;
        let store = regbackup::integrity::protected_store(POLICY_STORE)?;
        for (i, id) in ids.iter().enumerate() {
            if matches!(marks[i], PolicyMark::Unknown) {
                store.set_value(id, &state[i].map_or_else(|| "none".to_string(), |v| v.to_string()))?;
            }
        }
        for key in &opened { key.as_ref().ok_or_else(missing_key)?.set_value(p.name, &p.value)?; }
        return Ok(());
    }
    let acts: Vec<(usize, Option<u32>)> = state.iter().enumerate().take(keys.len()).filter_map(|(i, e)| {
        match marks[i] {
            PolicyMark::Unknown if i == 0 && *e == Some(p.value) => Some((i, None)),
            PolicyMark::Saved(None) if *e == Some(p.value) => Some((i, None)),
            PolicyMark::Saved(Some(prev)) if *e != Some(prev) => Some((i, Some(prev))),
            _ => None,
        }
    }).collect();
    let present: Vec<usize> = acts.iter().map(|a| a.0).filter(|&i| state[i].is_some()).collect();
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
    if let Some(store) = regbackup::integrity::open_protected(POLICY_STORE, true)? {
        for (id, mark) in ids.iter().zip(&marks) {
            if matches!(mark, PolicyMark::Saved(_)) { optional(store.delete_value(id))?; }
        }
    }
    if acts.iter().any(|a| a.0 == 0 && a.1.is_none()) && let Some(key) = opened[0].as_ref()
        && key.enum_values().next().is_none() && key.enum_keys().next().is_none()
    {
        let _ = registry::target::delete_key(key);
    }
    Ok(())
}

const POLICY_STORE: &str = "SOFTWARE\\Wisping\\PolicyState";

fn parse_mark(bytes: &[u8]) -> io::Result<Option<u32>> {
    let invalid = || io::Error::other("invalid saved policy value");
    if bytes.len() > 22 || !bytes.len().is_multiple_of(2) { return Err(invalid()); }
    let text = regbackup::raw_string(bytes);
    if !text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).eq(bytes.iter().copied()) { return Err(invalid()); }
    if text == "none" { return Ok(None); }
    if !text.bytes().all(|b| b.is_ascii_digit()) { return Err(invalid()); }
    text.parse().map(Some).map_err(|_| invalid())
}

#[derive(Clone, Copy)]
enum PolicyMark {
    Unknown,
    Saved(Option<u32>),
}

fn read_marks(ids: &[String]) -> io::Result<Vec<PolicyMark>> {
    let Some(store) = regbackup::integrity::open_protected(POLICY_STORE, false)? else { return Ok(vec![PolicyMark::Unknown; ids.len()]) };
    ids.iter().map(|id| {
        let Some(value) = optional(store.get_raw_value(id))? else { return Ok(PolicyMark::Unknown) };
        if value.vtype != winreg::enums::REG_SZ { return Err(io::Error::other("unexpected saved policy type")); }
        parse_mark(&value.bytes).map(PolicyMark::Saved)
    }).collect()
}

fn check_export(keep: bool, status: data::BackupStatus) -> io::Result<()> {
    match (keep, status) {
        (true, data::BackupStatus::Saved) | (false, data::BackupStatus::NotKept) => Ok(()),
        _ => Err(io::Error::other("backup copy failed")),
    }
}

fn backup_before_change(export: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let (keep, status) = data::with_backup(|dir| {
        export(dir)?;
        Ok(dir.retained())
    })?;
    check_export(keep, status)
}

#[test]
fn tool_changes_require_the_expected_backup_result() {
    use data::BackupStatus::*;
    for keep in [false, true] {
        assert_eq!(check_export(keep, Saved).is_ok(), keep);
        assert_eq!(check_export(keep, NotKept).is_ok(), !keep);
        assert!(check_export(keep, Unconfirmed).is_err());
    }
}

fn backup_values(hive: Hive, keys: &[&str], opened: &[Option<winreg::RegKey>], idx: &[usize], name: &str) -> io::Result<()> {
    if idx.is_empty() { return Ok(()); }
    backup_before_change(|dir| {
        for &i in idx {
            let key = opened[i].as_ref().ok_or_else(|| io::Error::other("key missing"))?;
            regbackup::export_open_value(hive, keys[i], key, name, dir)?;
        }
        Ok(())
    })
}

pub fn is_on(id: &str) -> bool {
    if let Some(p) = POLICIES.iter().find(|p| p.id == id) {
        return Hive::Machine.open(p.key).ok().and_then(|k| regbackup::read_dword(&k, p.name)).is_some_and(|v| v == p.value);
    }
    id == "gamebar" && !GAMEBAR_FLAGS.iter().all(|(k, n)| {
        Hive::User.open(k).ok().and_then(|key| regbackup::read_dword(&key, n)).is_none_or(|v| v != 0)
    })
}

pub(super) fn gamebar_name(path: &str) -> Option<&'static str> {
    GAMEBAR_FLAGS.iter().find_map(|&(key, name)| key.eq_ignore_ascii_case(path).then_some(name))
}

fn apply_gamebar(
    previous: [Option<u32>; 2], value: u32,
    mut replace: impl FnMut(usize, Option<u32>, Option<u32>) -> io::Result<()>,
) -> Result<(), (io::Error, Option<io::Error>)> {
    let next = Some(value);
    let change_first = previous[0] != next;
    if change_first { replace(0, previous[0], next).map_err(|error| (error, None))?; }
    if previous[1] != next && let Err(error) = replace(1, previous[1], next) {
        let rollback = if change_first { replace(0, next, previous[0]).err() } else { None };
        return Err((error, rollback));
    }
    Ok(())
}

fn gamebar_error((error, rollback): (io::Error, Option<io::Error>)) -> io::Error {
    match rollback {
        Some(rollback) => io::Error::other(format!("{error}. Could not restore the first setting: {rollback}")),
        None => error,
    }
}

fn set_gamebar(on: bool) -> io::Result<()> {
    let value = u32::from(!on);
    let keys = [Hive::User.create(GAME_DVR)?, Hive::User.create(GAME_STORE)?];
    let previous = [current_dword(&keys[0], GAMEBAR_FLAGS[0].1)?, current_dword(&keys[1], GAMEBAR_FLAGS[1].1)?];
    if previous.iter().flatten().any(|&old| old != value) && super::settings::backups_on() {
        backup_before_change(|dir| {
            for (i, (path, name)) in GAMEBAR_FLAGS.iter().enumerate() {
                if previous[i].is_some_and(|old| old != value) {
                    regbackup::export_open_value(Hive::User, path, &keys[i], name, dir)?;
                }
            }
            Ok(())
        })?;
    }
    apply_gamebar(previous, value, |i, expected, next| {
        let key = &keys[i];
        let name = GAMEBAR_FLAGS[i].1;
        if current_dword(key, name)? != expected { return Err(io::Error::other("changed")); }
        match next {
            Some(value) => key.set_value(name, &value),
            None => key.delete_value(name),
        }
    }).map_err(gamebar_error)
}

pub fn set_on(id: &str, on: bool) -> io::Result<()> {
    if let Some(p) = POLICIES.iter().find(|p| p.id == id) {
        set_policy(p, on)?;
    } else if id == "gamebar" {
        set_gamebar(on)?;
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

fn delete_tree(path: &str, backup_dir: &Path) -> io::Result<bool> {
    let Some(tree) = optional(Hive::User.tree(path))? else { return Ok(false) };
    regbackup::remove_tree(Hive::User, path, &tree, backup_dir)?;
    Ok(true)
}

fn delete_value(path: &str, name: &str, backup_dir: &Path) -> io::Result<bool> {
    let Some(key) = optional(Hive::User.open_write(path))? else { return Ok(false) };
    if optional(key.get_raw_value(name))?.is_none() { return Ok(false); }
    regbackup::remove_value(Hive::User, path, &key, name, backup_dir, &|| Ok(()))?;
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

pub fn run(id: &str, backup_dir: &Path) -> io::Result<bool> {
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
