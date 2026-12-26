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
const POLICIES: [Policy; 4] = [
    Policy { id: "devmeta", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\Device Metadata",
        mirror: Some("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Device Metadata"), name: "PreventDeviceMetadataFromNetwork", value: 1 },
    Policy { id: "telemetry", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\DataCollection", mirror: None, name: "AllowTelemetry", value: 0 },
    Policy { id: "wer", key: "SOFTWARE\\Policies\\Microsoft\\Windows\\Windows Error Reporting", mirror: None, name: "Disabled", value: 1 },
    Policy { id: "secicon", key: "SOFTWARE\\Policies\\Microsoft\\Windows Defender Security Center\\Systray", mirror: None, name: "HideSystray", value: 1 },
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

pub const TOOLS: [ToolInfo; 7] = [
    ToolInfo { id: "gamebar", icon: "zap", tint: 2, toggle: true, admin: false },
    ToolInfo { id: "devmeta", icon: "shield", tint: 5, toggle: true, admin: true },
    ToolInfo { id: "telemetry", icon: "shield-alert", tint: 4, toggle: true, admin: true },
    ToolInfo { id: "wer", icon: "alert", tint: 6, toggle: true, admin: true },
    ToolInfo { id: "secicon", icon: "shield", tint: 0, toggle: true, admin: true },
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
    let opened: Vec<Option<winreg::RegKey>> = keys.iter().map(|path| {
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
    let next = policy_values(&state, &marks, p.value, on)?;
    let present: Vec<_> = (0..keys.len()).filter(|&i| state[i].is_some() && next[i] != state[i]).collect();
    backup_values(hive, &keys, &opened, &present, p.name)?;
    let store = if on { Some(regbackup::integrity::protected_store(POLICY_STORE)?) }
        else { regbackup::integrity::open_protected(POLICY_STORE, true)? };
    let mut added = Vec::new();
    let result = (|| {
        if on && let Some(store) = &store {
            for (i, id) in ids.iter().enumerate() {
                let previous = match marks[i] {
                    PolicyMark::Unknown => None,
                    PolicyMark::Saved(old) if outdated(old, state[i], p.value) => Some(mark_text(old)),
                    PolicyMark::Saved(_) => continue,
                };
                if regbackup::read_string(store, id) != previous { return Err(io::Error::other("itemchanged")); }
                let saved = mark_text(state[i]);
                store.set_value(id, &saved)?;
                added.push((id, saved, previous));
            }
        }
        Ok(())
    })().map_err(|e| (e, None)).and_then(|()| {
        apply_values(&state, &next, |i, expected, change| {
            let key = opened[i].as_ref().ok_or_else(|| io::Error::other("key missing"))?;
            replace_dword(key, p.name, expected, change)
        })
    });
    if let Err((error, rollback)) = result {
        if rollback.is_none() && let Some(store) = &store {
            for (id, saved, previous) in added.into_iter().rev() {
                if regbackup::read_string(store, id).as_ref() == Some(&saved)
                    && let Err(cleanup) = previous.map_or_else(|| store.delete_value(id), |text| store.set_value(id, &text))
                {
                    return Err(io::Error::other(format!("{error}. Could not remove the saved policy state: {cleanup}")));
                }
            }
        }
        return Err(change_error((error, rollback)));
    }
    if on { return Ok(()); }
    if let Some(store) = store {
        for (id, mark) in ids.iter().zip(&marks) {
            if matches!(mark, PolicyMark::Saved(_)) { optional(store.delete_value(id))?; }
        }
    }
    if state[0].is_some() && next[0].is_none() && let Some(key) = opened[0].as_ref()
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

fn mark_text(value: Option<u32>) -> String { value.map_or_else(|| "none".into(), |v| v.to_string()) }

fn outdated(saved: Option<u32>, current: Option<u32>, value: u32) -> bool { current != saved && current != Some(value) }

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwitchState {
    pub on: bool,
    pub mixed: bool,
}

fn read_switch(id: &str, mut read: impl FnMut(Hive, &str, &str) -> io::Result<Option<u32>>) -> io::Result<SwitchState> {
    if let Some(p) = POLICIES.iter().find(|p| p.id == id) {
        let on = read(Hive::Machine, p.key, p.name)? == Some(p.value);
        let mixed = match p.mirror {
            Some(key) => (read(Hive::Machine, key, p.name)? == Some(p.value)) != on,
            None => false,
        };
        return Ok(SwitchState { on, mixed });
    }
    if id == "gamebar" {
        let [(first, a), (second, b)] = GAMEBAR_FLAGS;
        let capture_off = read(Hive::User, first, a)? == Some(0);
        let dvr_off = read(Hive::User, second, b)? == Some(0);
        return Ok(SwitchState { on: capture_off && dvr_off, mixed: capture_off != dvr_off });
    }
    Ok(SwitchState::default())
}

pub fn switch_state(id: &str) -> io::Result<SwitchState> {
    read_switch(id, |hive, path, name| match optional(hive.open(path))? {
        Some(key) => current_dword(&key, name),
        None => Ok(None),
    })
}

#[test]
fn paired_switches_distinguish_partial_settings_and_failed_reads() {
    let values = [None, Some(0), Some(1), Some(7)];
    for first in values {
        for second in values {
            let state = |id| {
                let mut pair = [first, second].into_iter();
                read_switch(id, |_, _, _| Ok(pair.next().unwrap())).unwrap()
            };
            assert_eq!(state("devmeta"), SwitchState { on: first == Some(1), mixed: (first == Some(1)) != (second == Some(1)) });
            let disabled = [first, second].into_iter().filter(|&v| v == Some(0)).count();
            assert_eq!(state("gamebar"), SwitchState { on: disabled == 2, mixed: disabled == 1 });
        }
    }
    for id in ["gamebar", "devmeta"] {
        for fail in [0, 1] {
            let mut index = 0;
            assert!(read_switch(id, |_, _, _| {
                if index == fail { return Err(io::ErrorKind::PermissionDenied.into()); }
                index += 1;
                Ok(Some(1))
            }).is_err());
        }
    }
    let original = [Some(1), Some(0)];
    assert_eq!(policy_values(&original, &[PolicyMark::Unknown; 2], 1, false).unwrap(), [None, Some(0)]);
    assert_eq!(policy_values(&[Some(1); 2], &original.map(PolicyMark::Saved), 1, false).unwrap(), original);
}

#[cfg(test)]
pub(super) fn policy_keys() -> impl Iterator<Item = &'static str> {
    POLICIES.iter().flat_map(|p| std::iter::once(p.key).chain(p.mirror))
}

#[test]
fn security_icon_switch_follows_only_its_own_policy() {
    for value in [None, Some(0), Some(1), Some(7)] {
        let mut reads = 0;
        let state = read_switch("secicon", |hive, path, name| {
            reads += 1;
            assert!(hive == Hive::Machine);
            assert_eq!((path, name), ("SOFTWARE\\Policies\\Microsoft\\Windows Defender Security Center\\Systray", "HideSystray"));
            Ok(value)
        }).unwrap();
        assert_eq!((reads, state), (1, SwitchState { on: value == Some(1), mixed: false }));
    }
    assert!(read_switch("secicon", |_, _, _| Err(io::ErrorKind::PermissionDenied.into())).is_err());
    for original in [None, Some(0)] {
        let marks = [PolicyMark::Saved(original)];
        assert_eq!(policy_values(&[original], &marks, 1, true).unwrap(), [Some(1)]);
        assert_eq!(policy_values(&[Some(1)], &marks, 1, false).unwrap(), [original]);
    }
    assert_eq!(policy_values(&[Some(1)], &[PolicyMark::Unknown], 1, false).unwrap(), [None]);
}

pub(super) fn gamebar_name(path: &str) -> Option<&'static str> {
    GAMEBAR_FLAGS.iter().find_map(|&(key, name)| key.eq_ignore_ascii_case(path).then_some(name))
}

fn policy_values(state: &[Option<u32>], marks: &[PolicyMark], value: u32, on: bool) -> io::Result<Vec<Option<u32>>> {
    state.iter().zip(marks).enumerate().map(|(i, (&current, &mark))| {
        let applied = Some(value);
        match mark {
            _ if on => Ok(applied),
            PolicyMark::Saved(old) if outdated(old, current, value) => if i == 0 { Err(io::Error::other("itemchanged")) } else { Ok(current) },
            PolicyMark::Saved(old) => Ok(old),
            PolicyMark::Unknown if i == 0 && current == applied => Ok(None),
            PolicyMark::Unknown => Ok(current),
        }
    }).collect()
}

fn replace_dword(key: &winreg::RegKey, name: &str, expected: Option<u32>, change: Option<u32>) -> io::Result<()> {
    if current_dword(key, name)? != expected { return Err(io::Error::other("itemchanged")); }
    match change {
        Some(value) => key.set_value(name, &value),
        None => key.delete_value(name),
    }
}

fn apply_values(
    previous: &[Option<u32>], next: &[Option<u32>],
    mut replace: impl FnMut(usize, Option<u32>, Option<u32>) -> io::Result<()>,
) -> Result<(), (io::Error, Option<io::Error>)> {
    for i in 0..next.len() {
        if previous[i] == next[i] { continue; }
        if let Err(error) = replace(i, previous[i], next[i]) {
            let mut rollback = None;
            for j in (0..i).rev() {
                if previous[j] != next[j] && let Err(e) = replace(j, next[j], previous[j]) {
                    rollback.get_or_insert(e);
                }
            }
            return Err((error, rollback));
        }
    }
    Ok(())
}

fn change_error((error, rollback): (io::Error, Option<io::Error>)) -> io::Error {
    match rollback {
        Some(rollback) => io::Error::other(format!("{error}. Could not restore an earlier setting: {rollback}")),
        None => error,
    }
}

#[test]
fn policy_changes_rollback_both_directions_and_preserve_external_changes() {
    let original = [Some(0), None];
    let enabled = [Some(1), Some(1)];
    let marks = original.map(PolicyMark::Saved);
    assert_eq!(policy_values(&original, &marks, 1, true).unwrap(), enabled);
    assert_eq!(policy_values(&enabled, &marks, 1, false).unwrap(), original);
    assert_eq!(policy_values(&[Some(1), Some(7)], &marks, 1, false).unwrap(), [Some(0), Some(7)]);
    assert!(policy_values(&[Some(7), Some(1)], &marks, 1, false).is_err());
    for current in [None, Some(0), Some(1), Some(7)] {
        assert_eq!(policy_values(&[current; 2], &marks, 1, true).unwrap(), enabled);
        assert_eq!(outdated(Some(0), current, 1), matches!(current, None | Some(7)));
    }
    for value in [None, Some(0), Some(7), Some(u32::MAX)] {
        let bytes: Vec<u8> = mark_text(value).encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        assert_eq!(parse_mark(&bytes).unwrap(), value);
    }
    for (from, to) in [(original, enabled), (enabled, original)] {
        for fault in [0, 1, 2] {
            let mut live = from;
            let result = apply_values(&from, &to, |i, expected, change| {
                assert_eq!(live[i], expected);
                if i == fault { return Err(io::Error::other("write failed")); }
                live[i] = change;
                Ok(())
            });
            assert_eq!(result.is_ok(), fault == 2);
            assert_eq!(live, if fault == 2 { to } else { from });
        }
    }
    let mut live = original;
    let result = apply_values(&original, &enabled, |i, expected, change| {
        if i == 1 { live[0] = Some(9); return Err(io::Error::other("write failed")); }
        if live[i] != expected { return Err(io::Error::other("changed")); }
        live[i] = change;
        Ok(())
    });
    assert!(matches!(result, Err((_, Some(_)))));
    assert_eq!(live[0], Some(9));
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
    apply_values(&previous, &[Some(value); 2], |i, expected, next| {
        replace_dword(&keys[i], GAMEBAR_FLAGS[i].1, expected, next)
    }).map_err(change_error)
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

#[expect(clippy::disallowed_methods)]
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
