use std::io;
use std::path::Path;

use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
    QueryServiceObjectSecurity, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_ERROR, SERVICE_NO_CHANGE, SERVICE_START_TYPE,
};
use windows::core::{HSTRING, PCWSTR};
use winreg::RegKey;

use super::data;
use super::fileinfo;
use super::fsx;
use super::regbackup::{self, Hive};
use super::registry;
use super::startup::{StartupEntry, StartupKind};
use super::sys::{self, os_error};

const SERVICES: &str = "SYSTEM\\CurrentControlSet\\Services";
const DEFAULT_ENABLED_START: u32 = 3;
const STATE_STORE: &str = "SOFTWARE\\Wisping\\ServiceStart";
const PROTECTED: [&str; 16] = [
    "WinDefend", "WdNisSvc", "WdFilter", "Sense", "MDCoreSvc", "SecurityHealthService", "wscsvc", "mpssvc", "BFE", "EventLog", "RpcSs", "wuauserv",
    "msiserver", "COMSysApp", "PrintNotify", "WMPNetworkSvc",
];

const READ_CONTROL: u32 = 0x0002_0000;
const DELETE: u32 = 0x0001_0000;

struct ServiceHandle(SC_HANDLE);

impl Drop for ServiceHandle {
    fn drop(&mut self) { let _ = unsafe { CloseServiceHandle(self.0) }; }
}

impl ServiceHandle {
    fn open(name: &str, access: u32) -> io::Result<Self> {
        let manager = Self(unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }.map_err(os_error)?);
        unsafe { OpenServiceW(manager.0, &HSTRING::from(name), access) }.map(Self).map_err(os_error)
    }

    fn set_start(&self, start: u32) -> io::Result<()> {
        unsafe {
            ChangeServiceConfigW(self.0, ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE), SERVICE_START_TYPE(start), SERVICE_ERROR(SERVICE_NO_CHANGE),
                PCWSTR::null(), PCWSTR::null(), None, PCWSTR::null(), PCWSTR::null(), PCWSTR::null(), PCWSTR::null())
        }.map_err(os_error)
    }

    fn delay_start(&self) -> io::Result<()> {
        let info = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: true.into() };
        unsafe { ChangeServiceConfig2W(self.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, Some((&raw const info).cast())) }.map_err(os_error)
    }

    fn admin_can(&self, rights: u32) -> Option<bool> {
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, IsValidSecurityDescriptor, PSECURITY_DESCRIPTOR};
        let mut size = 0u32;
        let _ = unsafe { QueryServiceObjectSecurity(self.0, DACL_SECURITY_INFORMATION.0, None, 0, &mut size) };
        if size == 0 || size > 65536 { return None; }
        let mut bytes = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        let descriptor = PSECURITY_DESCRIPTOR(bytes.as_mut_ptr().cast());
        unsafe { QueryServiceObjectSecurity(self.0, DACL_SECURITY_INFORMATION.0, Some(descriptor), size, &mut size) }.ok()?;
        unsafe { IsValidSecurityDescriptor(descriptor) }.as_bool().then(|| registry::target::dacl_grants_admin_key(descriptor, rights))
    }
}

fn normalize(image: &str) -> String {
    let t = image.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("\\systemroot\\") {
        return format!("%SystemRoot%\\{}", &t[12..]);
    }
    if lower.starts_with("system32\\") {
        return format!("%SystemRoot%\\{}", t);
    }
    if let Some(rest) = t.strip_prefix("\\??\\").or_else(|| t.strip_prefix("\\\\?\\")) {
        return rest.to_string();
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

#[cfg(test)]
#[test]
fn windows_services_with_shared_hosts_are_protected() {
    use super::startup::StartupAction::{Delete, Toggle};
    let root = Hive::Machine.open(SERVICES).unwrap();
    let read = |name| super::data::with_temp_root(|| entry(&root, name));
    assert!(read("msiserver").is_some());
    for name in ["msiserver", "MSISERVER", "COMSysApp", "PrintNotify"] {
        let Some(service) = read(name) else { continue };
        assert!(service.system, "{name}");
        for action in [Toggle, Delete] { assert!(service.check_action(action, true).is_err(), "{name}"); }
    }
}

#[cfg(test)]
#[test]
fn service_manager_accepts_requests_without_changing_anything() {
    let service = ServiceHandle::open("EventLog", READ_CONTROL).unwrap();
    assert_eq!(service.admin_can(0), Some(true));
    assert_eq!(service.set_start(SERVICE_NO_CHANGE).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(service.delay_start().unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(ServiceHandle::open("Wisping no such service", READ_CONTROL).err().and_then(|e| e.raw_os_error()), Some(1060));
    let installer = ServiceHandle::open("msiserver", READ_CONTROL).unwrap();
    assert_eq!(installer.admin_can(SERVICE_CHANGE_CONFIG), Some(false));
    assert_eq!(installer.admin_can(DELETE), Some(false));
    assert!(!can_change(Some(&Ok(installer)), DELETE) && can_change(None, DELETE));
    assert!(!can_change(Some(&ServiceHandle::open("Wisping no such service", READ_CONTROL)), DELETE));
    assert!(can_change(Some(&Err(io::ErrorKind::PermissionDenied.into())), DELETE));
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

fn can_change(service: Option<&io::Result<ServiceHandle>>, rights: u32) -> bool {
    match service {
        Some(Ok(service)) => service.admin_can(rights).unwrap_or(true),
        Some(Err(error)) => error.raw_os_error() != Some(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32),
        None => true,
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
    let publisher = fileinfo::publisher(&program);
    let system = fileinfo::is_windows_program(&program, &publisher) || PROTECTED.iter().any(|n| n.eq_ignore_ascii_case(name));
    let service = if system { None } else { Some(ServiceHandle::open(name, READ_CONTROL)) };
    let allowed = |rights| can_change(service.as_ref(), rights);
    let packaged = regbackup::read_string(&key, "PackageFullName").is_some_and(|package| !package.trim().is_empty());
    Some(StartupEntry {
        kind: StartupKind::Service,
        name: display,
        enabled: start.map(|value| value != 4),
        missing: registry::missing(&program),
        hive: Hive::Machine,
        key_path: name.to_string(),
        value_name: name.to_string(),
        publisher,
        system,
        no_toggle: !allowed(SERVICE_CHANGE_CONFIG),
        no_delete: packaged || fileinfo::in_driver_store(&program) || !allowed(DELETE),
        detail: start.map_or("Unknown", |value| start_label(&key, value)).to_string(),
        command: program,
        ..Default::default()
    })
}

pub(super) fn is_service_key(path: &str) -> bool {
    path.get(..SERVICES.len()).is_some_and(|start| start.eq_ignore_ascii_case(SERVICES)) && path[SERVICES.len()..].starts_with('\\')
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
    let key = Hive::Machine.open(&format!("{}\\{}", SERVICES, e.value_name))?;
    let changed = || io::Error::other("itemchanged");
    let current = start_type(key.get_raw_value("Start")).ok_or_else(changed)?;
    if Some(current != 4) != e.enabled || start_label(&key, current) != e.detail { return Err(changed()); }
    if (current != 4) == enable { return Ok(()); }
    let service = ServiceHandle::open(&e.value_name, SERVICE_CHANGE_CONFIG)?;
    let name_key = e.value_name.to_lowercase();
    let delay_key = format!("{name_key}/delayed");
    let was_delayed = regbackup::read_dword(&key, "DelayedAutostart") == Some(1);
    let mut delayed = false;
    let target = if enable {
        let saved = regbackup::integrity::open_protected(STATE_STORE, false)?;
        delayed = was_delayed || saved.as_ref().is_some_and(|key| regbackup::read_dword(key, &delay_key) == Some(1));
        match saved.map(|key| super::optional(key.get_raw_value(&name_key))).transpose()?.flatten() {
            Some(value) => start_type(Ok(value)).filter(|&mode| mode < 4).ok_or_else(changed)?,
            None => DEFAULT_ENABLED_START,
        }
    } else {
        let store = regbackup::integrity::protected_store(STATE_STORE)?;
        store.set_value(&name_key, &current).and_then(|()| store.set_value(&delay_key, &u32::from(current == 2 && was_delayed)))
            .map_err(|_| io::Error::other("nostarttype"))?;
        4
    };
    service.set_start(target)?;
    if start_type(key.get_raw_value("Start")) != Some(target) { return Err(changed()); }
    if target == 2 && delayed { service.delay_start()?; }
    if enable && let Ok(Some(saved)) = regbackup::integrity::open_protected(STATE_STORE, true) {
        let _ = saved.delete_value(&name_key);
        let _ = saved.delete_value(&delay_key);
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
