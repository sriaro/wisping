use std::io;
use std::path::Path;

use winreg::RegKey;

use super::data;
use super::fileinfo;
use super::fsx;
use super::regbackup::{self, Hive};
use super::registry;
use super::startup::{StartupEntry, StartupKind};
use super::sys;

const SERVICES: &str = "SYSTEM\\CurrentControlSet\\Services";
const DEFAULT_ENABLED_START: u32 = 3;
const STATE_STORE: &str = "SOFTWARE\\Wisping\\ServiceStart";
const PROTECTED: [&str; 12] = ["WinDefend", "WdNisSvc", "WdFilter", "Sense", "MDCoreSvc", "SecurityHealthService", "wscsvc", "mpssvc", "BFE", "EventLog", "RpcSs", "wuauserv"];

fn normalize(image: &str) -> String {
    let t = image.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("\\systemroot\\") {
        return format!("%SystemRoot%\\{}", &t[12..]);
    }
    if lower.starts_with("system32\\") {
        return format!("%SystemRoot%\\{}", t);
    }
    if lower.starts_with("\\??\\") {
        return t[4..].to_string();
    }
    t.to_string()
}

fn program_of(key: &RegKey) -> String {
    let image = regbackup::read_string(key, "ImagePath").map(|i| normalize(&i)).unwrap_or_default();
    let exe = registry::first_path(&image).unwrap_or_default();
    if exe.to_lowercase().ends_with("svchost.exe")
        && let Ok(params) = registry::target::open_read(key, "Parameters")
            && let Some(dll) = regbackup::read_string(&params, "ServiceDll") {
                return fsx::expand_env(dll.trim().trim_matches('"'));
            }
    if exe.is_empty() { fsx::expand_env(&image) } else { exe }
}

fn start_type(raw: io::Result<winreg::RegValue>) -> Option<u32> {
    regbackup::dword(raw.ok()?).ok().filter(|value| *value <= 4)
}

#[cfg(test)]
#[test]
fn only_valid_service_start_types_have_a_switch_state() {
    let raw = |bytes: Vec<u8>| Ok(winreg::RegValue { bytes: bytes.into(), vtype: winreg::enums::REG_DWORD });
    for value in (0u32..=255).chain([u32::MAX]) {
        let start = start_type(raw(value.to_le_bytes().to_vec()));
        assert_eq!(start.map(|mode| mode != 4), match value {
            0..=3 => Some(true), 4 => Some(false), _ => None,
        });
    }
    for len in [0, 1, 3, 5, 8] { assert_eq!(start_type(raw(vec![0; len])), None); }
    assert_eq!(start_type(Err(io::ErrorKind::PermissionDenied.into())), None);
    assert_eq!(start_type(Err(io::ErrorKind::NotFound.into())), None);
}

fn start_label(key: &RegKey, start: u32) -> &'static str {
    match start {
        0 => "Boot",
        1 => "System",
        2 if regbackup::read_dword(key, "DelayedAutostart") == Some(1) => "Automatic (delayed)",
        2 => "Automatic",
        3 => "Manual",
        4 => "Disabled",
        _ => "Unknown",
    }
}

fn entry(root: &RegKey, name: &str) -> Option<StartupEntry> {
    let key = registry::target::open_read(root, name).ok()?;
    let kind = regbackup::read_dword(&key, "Type")?;
    if kind & 0x30 == 0 {
        return None;
    }
    let start = start_type(key.get_raw_value("Start"));
    let program = program_of(&key);
    if program.is_empty() {
        return None;
    }
    let display = regbackup::read_string(&key, "DisplayName").filter(|d| !d.trim().is_empty() && !d.starts_with('@')).unwrap_or_else(|| name.to_string());
    let system = fsx::is_protected(&program) || PROTECTED.iter().any(|n| n.eq_ignore_ascii_case(name));
    Some(StartupEntry {
        kind: StartupKind::Service,
        name: display,
        enabled: start.map(|value| value != 4),
        missing: registry::missing(&program),
        hive: Hive::Machine,
        key_path: name.to_string(),
        value_name: name.to_string(),
        publisher: fileinfo::publisher(&program),
        system,
        detail: start.map_or("Unknown", |value| start_label(&key, value)).to_string(),
        command: program,
        ..Default::default()
    })
}

pub(super) fn current(item: &StartupEntry) -> Option<StartupEntry> {
    if !valid_name(&item.value_name) { return None; }
    entry(&Hive::Machine.open(SERVICES).ok()?, &item.value_name)
}

pub fn list() -> Vec<StartupEntry> {
    let Ok(root) = Hive::Machine.open(SERVICES) else { return Vec::new() };
    let names: Vec<String> = root.enum_keys().flatten().collect();
    sys::par_map_with(&names, super::cpu::registry_threads(), || Hive::Machine.open(SERVICES).ok(), |root, name| entry(root, name))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.contains(['\\', '/', '"', '\n', '\r']) && !name.starts_with('.')
}

pub fn set_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    if !valid_name(&e.value_name) {
        return Err(io::Error::other("bad entry"));
    }
    let key = Hive::Machine.open_write(&format!("{}\\{}", SERVICES, e.value_name))?;
    let changed = || io::Error::other("itemchanged");
    let current = start_type(key.get_raw_value("Start")).ok_or_else(changed)?;
    if Some(current != 4) != e.enabled || start_label(&key, current) != e.detail { return Err(changed()); }
    if (current != 4) == enable { return Ok(()); }
    let name_key = e.value_name.to_lowercase();
    let target = if enable {
        let saved = regbackup::integrity::open_protected(STATE_STORE, false)?;
        match saved.map(|key| super::optional(key.get_raw_value(&name_key))).transpose()?.flatten() {
            Some(value) => start_type(Ok(value)).filter(|&mode| mode < 4).ok_or_else(changed)?,
            None => DEFAULT_ENABLED_START,
        }
    } else {
        regbackup::integrity::protected_store(STATE_STORE)?.set_value(&name_key, &current)
            .map_err(|_| io::Error::other("nostarttype"))?;
        4
    };
    key.set_value("Start", &target)?;
    if start_type(key.get_raw_value("Start")) != Some(target) { return Err(changed()); }
    if enable && let Ok(Some(saved)) = regbackup::integrity::open_protected(STATE_STORE, true) {
        let _ = saved.delete_value(&name_key);
    }
    e.enabled = Some(enable);
    e.detail = start_label(&key, target).to_string();
    data::log(&format!("service {} {} (start {} -> {})", if enable { "enabled" } else { "disabled" }, e.value_name, current, target));
    Ok(())
}

pub fn delete(e: &StartupEntry, backup_dir: &Path) -> io::Result<()> {
    if !valid_name(&e.value_name) {
        return Err(io::Error::other("bad entry"));
    }
    let path = format!("{}\\{}", SERVICES, e.value_name);
    Hive::Machine.open_write(&path)?;
    regbackup::export_key(Hive::Machine, &path, backup_dir)?;
    let out = sys::hidden("sc.exe").arg("delete").arg(&e.value_name).output()?;
    if !out.status.success() {
        return Err(match out.status.code() {
            Some(code) if code > 0 => io::Error::from_raw_os_error(code),
            _ => sys::command_failure(&out.stdout),
        });
    }
    data::log(&format!("service deleted {}", e.value_name));
    Ok(())
}
