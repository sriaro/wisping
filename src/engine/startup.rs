use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use winreg::{RegKey, RegValue};
use winreg::enums::*;

use super::data;
use super::fileinfo;
use super::fsx;
use super::lock::LockExt;
use super::regbackup::{self, Hive};
use super::registry;
use super::sys;

const CV: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion";
const APP_DATA: &str = "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\SystemAppData";
const WINLOGON: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon";
const LEGACY_WINDOWS: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Windows";
const IFEO: [&str; 2] = [
    "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Image File Execution Options",
    "SOFTWARE\\WOW6432Node\\Microsoft\\Windows NT\\CurrentVersion\\Image File Execution Options",
];
const APP_INIT: [&str; 2] = [LEGACY_WINDOWS, "SOFTWARE\\WOW6432Node\\Microsoft\\Windows NT\\CurrentVersion\\Windows"];
const SESSION_MANAGER: &str = "SYSTEM\\CurrentControlSet\\Control\\Session Manager";
const LSA: &str = "SYSTEM\\CurrentControlSet\\Control\\Lsa";
const PRINT_MONITORS: &str = "SYSTEM\\CurrentControlSet\\Control\\Print\\Monitors";
const SHELL_OBJECTS: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\ShellServiceObjectDelayLoad";
const EXECUTE_HOOKS: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\ShellExecuteHooks";
const SHELL_FOLDERS: [&str; 2] = [
    "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders",
    "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders",
];
const ACTIVE_SETUP: [&str; 2] = ["SOFTWARE\\Microsoft\\Active Setup\\Installed Components", "SOFTWARE\\WOW6432Node\\Microsoft\\Active Setup\\Installed Components"];
const DEFAULT_SHELL_OBJECTS: [(&str, &str); 1] = [("WebCheck", "{E6FB5E20-DE35-11CF-9C87-00AA005127ED}")];

fn approved(sub: &str) -> String {
    format!("{}\\Explorer\\StartupApproved\\{}", CV, sub)
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum StartupKind {
    #[default]
    Run,
    Folder,
    Packaged,
    Task,
    Context,
    Service,
    Advanced,
}

impl StartupKind {
    pub fn group(self) -> usize {
        match self {
            StartupKind::Run | StartupKind::Folder | StartupKind::Packaged | StartupKind::Advanced => 0,
            StartupKind::Task => 1,
            StartupKind::Context => 2,
            StartupKind::Service => 3,
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct StartupEntry {
    pub publisher: String,
    pub system: bool,
    pub detail: String,
    pub kind: StartupKind,
    pub name: String,
    pub command: String,
    pub enabled: bool,
    pub missing: bool,
    pub policy: bool,
    pub hive: Hive,
    pub key_path: String,
    pub approved_sub: String,
    pub value_name: String,
    pub file_path: Option<PathBuf>,
    pub(super) revision: Option<(fsx::FileIdentity, fsx::FileRevision)>,
    pub(super) task_hash: Option<blake3::Hash>,
}

impl StartupEntry {
    pub fn same_target(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.hive == other.hive
            && self.key_path == other.key_path
            && self.value_name == other.value_name
            && self.file_path == other.file_path
    }

    fn verify_current(&self) -> io::Result<()> {
        let current = match self.kind {
            StartupKind::Service => super::services::current(self).as_ref() == Some(self),
            StartupKind::Context => super::shellmenu::list().iter().any(|item| item == self),
            StartupKind::Run | StartupKind::Folder | StartupKind::Packaged => list_windows().iter().any(|item| item == self),
            StartupKind::Task => return Ok(()),
            StartupKind::Advanced => return Err(io::Error::other("locked")),
        };
        if !current { return Err(io::Error::other("itemchanged")); }
        Ok(())
    }

    fn approved_value_name(&self) -> Option<&OsStr> {
        if self.kind == StartupKind::Folder {
            self.file_path.as_deref()?.file_name()
        } else {
            Some(OsStr::new(&self.value_name))
        }
    }
}

fn list() -> Vec<StartupEntry> {
    let mut out = super::pool::scope(|scope| {
        let windows = scope.spawn(list_windows);
        let tasks = scope.spawn(super::tasks::list);
        let menus = scope.spawn(super::shellmenu::list);
        let services = scope.spawn(super::services::list);
        let mut all = Vec::new();
        for part in [windows.join(), tasks.join(), menus.join(), services.join()] {
            all.extend(part.unwrap_or_default());
        }
        all
    });
    fileinfo::persist();
    out.sort_by_cached_key(|e| (e.kind.group(), e.name.to_lowercase()));
    out
}

type Cached = OnceLock<(Instant, Arc<[StartupEntry]>)>;

static CACHE: Mutex<Option<Arc<Cached>>> = Mutex::new(None);
const CACHE_AGE: Duration = Duration::from_secs(5);

pub fn invalidate_cache() {
    *CACHE.locked() = None;
}

pub(super) fn snapshot() -> Arc<[StartupEntry]> {
    let cell = {
        let mut cache = CACHE.locked();
        if let Some((at, entries)) = cache.as_ref().and_then(|cell| cell.get()) {
            if at.elapsed() < CACHE_AGE { return Arc::clone(entries); }
            *cache = None;
        }
        Arc::clone(cache.get_or_insert_with(Default::default))
    };
    super::pool::run(move || {
        let (_, entries) = cell.get_or_init(|| {
            let entries = list().into();
            (Instant::now(), entries)
        });
        Arc::clone(entries)
    }).join().unwrap_or_else(|error| std::panic::resume_unwind(error))
}

pub fn list_cached() -> Vec<StartupEntry> { snapshot().to_vec() }

fn list_windows() -> Vec<StartupEntry> {
    let mut out = Vec::new();
    let wow = "SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion";
    for (hive, base, leaf, sub) in [
        (Hive::User, CV, "Run", "Run"), (Hive::Machine, CV, "Run", "Run"), (Hive::Machine, wow, "Run", "Run32"),
        (Hive::User, CV, "RunOnce", ""), (Hive::Machine, CV, "RunOnce", ""), (Hive::Machine, wow, "RunOnce", ""),
        (Hive::User, CV, "Policies\\Explorer\\Run", ""), (Hive::Machine, CV, "Policies\\Explorer\\Run", ""),
    ] {
        add_run(&mut out, hive, &format!("{base}\\{leaf}"), sub);
    }
    add_legacy_run(&mut out);
    for hive in [Hive::User, Hive::Machine] {
        if let Some(folder) = folder_of(hive) { add_folder(&mut out, &folder, hive); }
    }
    add_packaged(&mut out);
    add_advanced(&mut out);
    out
}

pub(super) fn folder_of(hive: Hive) -> Option<PathBuf> {
    match hive {
        Hive::User => startup_folder(hive, "Startup", super::winenv::var("APPDATA")),
        Hive::Machine => startup_folder(hive, "Common Startup", super::winenv::var("ProgramData")),
    }
}

fn startup_folder(hive: Hive, value: &str, base: Option<String>) -> Option<PathBuf> {
    let configured = SHELL_FOLDERS.iter().find_map(|key| {
        let raw = regbackup::read_string(&hive.open(key).ok()?, value)?;
        let path = PathBuf::from(fsx::expand_env(raw.trim().trim_matches('"')));
        let text = path.to_string_lossy();
        (path.is_absolute() && !text.contains('%') && fsx::local_drive_path(&text) && !fileinfo::admin_only(&path)).then_some(path)
    });
    configured.or_else(|| base.map(|b| Path::new(&b).join("Microsoft\\Windows\\Start Menu\\Programs\\Startup")).filter(|p| fsx::local_drive_path(&p.to_string_lossy())))
}

fn advanced(hive: Hive, key_path: &str, value_name: &str, name: String, command: String, enabled: bool, system: bool) -> StartupEntry {
    let exe = registry::first_path(&command);
    StartupEntry {
        kind: StartupKind::Advanced,
        name,
        enabled,
        missing: exe.as_deref().is_some_and(registry::missing),
        publisher: exe.as_deref().map(fileinfo::publisher).unwrap_or_default(),
        system,
        hive,
        key_path: key_path.to_string(),
        value_name: value_name.to_string(),
        command,
        ..Default::default()
    }
}

fn only_windows(raw: &str, leaf: &str) -> bool {
    let parts: Vec<String> = raw.split(',').map(|p| fsx::expand_env(p.trim().trim_matches('"'))).filter(|p| !p.is_empty()).collect();
    !parts.is_empty() && parts.iter().all(|p| {
        let lower = p.to_lowercase();
        (lower == leaf || lower.ends_with(&format!("\\{leaf}"))) && (!p.contains('\\') || fsx::under_windir(p))
    })
}

fn read_nonempty(key: &RegKey, value: &str) -> Option<String> {
    regbackup::read_string(key, value).filter(|raw| !raw.trim().is_empty())
}

fn machine_child_values(path: &str, value: &str, mut add: impl FnMut(&str, &RegKey, String)) {
    let Ok(root) = Hive::Machine.open(path) else { return };
    for name in root.enum_keys().flatten() {
        if let Ok(child) = registry::target::open_read(&root, &name)
            && let Some(raw) = read_nonempty(&child, value) {
            add(&name, &child, raw);
        }
    }
}

fn add_advanced(out: &mut Vec<StartupEntry>) {
    for hive in [Hive::Machine, Hive::User] {
        let Ok(key) = hive.open(WINLOGON) else { continue };
        for (value, leaf) in [("Shell", "explorer.exe"), ("Userinit", "userinit.exe")] {
            let Some(raw) = read_nonempty(&key, value) else { continue };
            let system = hive == Hive::Machine && only_windows(&raw, leaf);
            out.push(advanced(hive, WINLOGON, value, format!("Winlogon {}", value), raw, true, system));
        }
    }
    for path in IFEO {
        machine_child_values(path, "Debugger", |exe, _, debugger| {
            out.push(advanced(Hive::Machine, &format!("{path}\\{exe}"), "Debugger", format!("{exe} debugger"), debugger, true, false));
        });
    }
    for path in APP_INIT {
        let Ok(key) = Hive::Machine.open(path) else { continue };
        let Some(dlls) = read_nonempty(&key, "AppInit_DLLs") else { continue };
        let enabled = regbackup::read_dword(&key, "LoadAppInit_DLLs") == Some(1);
        out.push(advanced(Hive::Machine, path, "AppInit_DLLs", "AppInit_DLLs".to_string(), dlls, enabled, false));
    }
    for path in ACTIVE_SETUP {
        machine_child_values(path, "StubPath", |id, sub, stub| {
            let name = regbackup::read_string(sub, "").map(|n| n.trim().to_string()).filter(|n| !n.is_empty() && !n.starts_with('@')).unwrap_or_else(|| id.to_owned());
            let system = registry::first_path(&stub).is_none_or(|exe| fsx::is_protected(&exe));
            let enabled = regbackup::read_dword(sub, "IsInstalled") != Some(0);
            out.push(advanced(Hive::Machine, &format!("{path}\\{id}"), "StubPath", name, stub, enabled, system));
        });
    }
    for (path, key) in [(SESSION_MANAGER, "BootExecute"), (LSA, "Authentication Packages"), (LSA, "Notification Packages"), (LSA, "Security Packages")] {
        if let Ok(reg) = Hive::Machine.open(path) && let Some(entries) = multi_string(&reg, key).filter(|e| !e.is_empty()) {
            let (title, sys_ok) = if path == SESSION_MANAGER { ("Boot execute".to_string(), entries.iter().all(|e| e.to_lowercase().starts_with("autocheck autochk"))) }
                else { (format!("LSA {}", key.to_lowercase()), entries.iter().all(|e| system_module(e))) };
            out.push(advanced(Hive::Machine, path, key, title, entries.join("; "), true, sys_ok));
        }
    }
    machine_child_values(PRINT_MONITORS, "Driver", |name, _, driver| {
        let system = system_module(&driver);
        out.push(advanced(Hive::Machine, &format!("{PRINT_MONITORS}\\{name}"), "Driver", format!("Print monitor {name}"), driver, true, system));
    });
    for hive in [Hive::Machine, Hive::User] {
        if let Ok(key) = hive.open(SHELL_OBJECTS) {
            for (name, value) in key.enum_values().flatten().filter(|(_, v)| v.vtype == REG_SZ || v.vtype == REG_EXPAND_SZ) {
                let clsid = regbackup::raw_string(&value.bytes).trim().to_string();
                let (command, system, resolved) = clsid_target(&clsid);
                let mut entry = advanced(hive, SHELL_OBJECTS, &name, format!("Shell object {name}"), command, true,
                    system || (hive == Hive::Machine && DEFAULT_SHELL_OBJECTS.iter().any(|(n, c)| name.eq_ignore_ascii_case(n) && clsid.eq_ignore_ascii_case(c))));
                entry.missing = !resolved;
                out.push(entry);
            }
        }
        if let Ok(key) = hive.open(EXECUTE_HOOKS) {
            for (name, _) in key.enum_values().flatten() {
                let (command, system, resolved) = clsid_target(&name);
                let shown = super::shellmenu::clsid_name(&name).unwrap_or_else(|| name.clone());
                let mut entry = advanced(hive, EXECUTE_HOOKS, &name, format!("Execute hook {}", shown), command, true, system);
                entry.missing = !resolved;
                out.push(entry);
            }
        }
    }
}

fn multi_string(key: &RegKey, name: &str) -> Option<Vec<String>> {
    let v = key.get_raw_value(name).ok()?;
    let entries: Vec<String> = match v.vtype {
        REG_SZ | REG_EXPAND_SZ => vec![regbackup::raw_string(&v.bytes)],
        REG_MULTI_SZ => {
            let units: Vec<u16> = v.bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            units.split(|&u| u == 0).map(String::from_utf16_lossy).collect()
        }
        _ => return None,
    };
    Some(entries.into_iter().map(|e| e.trim().to_string()).filter(|e| !e.trim_matches(|c: char| c == '"' || c.is_whitespace()).is_empty()).collect())
}

fn system_module(name: &str) -> bool {
    let module = name.trim().trim_matches('"');
    if module.is_empty() || module.contains(['*', '?']) { return false; }
    let file = if Path::new(module).extension().is_some() { module.to_string() } else { format!("{module}.dll") };
    fsx::is_protected(&file)
}

fn clsid_target(clsid: &str) -> (String, bool, bool) {
    match super::shellmenu::clsid_server(clsid) {
        Some(server) => {
            let system = fsx::is_protected(&server);
            (server, system, true)
        }
        None => (clsid.to_string(), false, false),
    }
}

fn approved_enabled(hive: Hive, sub: &str, name: impl AsRef<OsStr>) -> bool {
    let Ok(key) = hive.open(&approved(sub)) else { return true };
    match key.get_raw_value(name) {
        Ok(v) if !v.bytes.is_empty() => v.bytes[0] & 1 == 0,
        _ => true,
    }
}

fn windows_run_entry(hive: Hive, name: &str, exe: Option<&str>) -> bool {
    hive == Hive::Machine && name.to_lowercase().starts_with("securityhealth") && exe.is_some_and(|p| p.contains('\\') && fsx::under_windir(p))
}

fn run_entry(hive: Hive, path: &str, sub: &str, name: String, cmd: String) -> StartupEntry {
    let p = registry::first_path(&cmd);
    StartupEntry {
        kind: StartupKind::Run,
        enabled: sub.is_empty() || approved_enabled(hive, sub, &name),
        missing: p.as_deref().is_some_and(registry::missing),
        publisher: p.as_deref().map(fileinfo::publisher).unwrap_or_default(),
        system: windows_run_entry(hive, &name, p.as_deref()),
        hive,
        key_path: path.to_string(),
        approved_sub: sub.to_string(),
        value_name: name.clone(),
        name,
        command: cmd,
        ..Default::default()
    }
}

fn add_run(out: &mut Vec<StartupEntry>, hive: Hive, path: &str, sub: &str) {
    let Ok(key) = hive.open(path) else { return };
    for (name, value) in key.enum_values().flatten() {
        if value.vtype != REG_SZ && value.vtype != REG_EXPAND_SZ {
            continue;
        }
        out.push(run_entry(hive, path, sub, name, regbackup::raw_string(&value.bytes)));
    }
}

fn add_legacy_run(out: &mut Vec<StartupEntry>) {
    for hive in [Hive::User, Hive::Machine] {
        let Ok(key) = hive.open(LEGACY_WINDOWS) else { continue };
        for name in ["Load", "Run"] {
            let Some(cmd) = read_nonempty(&key, name) else { continue };
            out.push(run_entry(hive, LEGACY_WINDOWS, "", name.to_string(), cmd));
        }
    }
}

fn add_folder(out: &mut Vec<StartupEntry>, folder: &Path, hive: Hive) {
    if !fsx::local_drive_path(&folder.to_string_lossy()) {
        return;
    }
    let Ok(directory) = fsx::PinnedDir::open(folder) else { return };
    let Ok(rd) = fs::read_dir(folder) else { return };
    for e in rd.flatten() {
        let path = e.path();
        let name = e.file_name();
        let Ok(revision) = directory.read_file(&name).and_then(|f| fsx::revision(&f)) else { continue };
        let leaf = name.to_string_lossy().into_owned();
        if leaf.eq_ignore_ascii_case("desktop.ini") {
            continue;
        }
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| leaf.clone());
        out.push(StartupEntry {
            kind: StartupKind::Folder,
            name: stem,
            command: path.to_string_lossy().into_owned(),
            enabled: approved_enabled(hive, "StartupFolder", &name),
            hive,
            approved_sub: "StartupFolder".to_string(),
            value_name: leaf,
            file_path: Some(path),
            revision: Some(revision),
            ..Default::default()
        });
    }
}

fn add_packaged(out: &mut Vec<StartupEntry>) {
    let Ok(root) = Hive::User.open(APP_DATA) else { return };
    for pfn in root.enum_keys().flatten() {
        let Ok(package) = registry::target::open_read(&root, &pfn) else { continue };
        for task in package.enum_keys().flatten() {
            let Ok(t) = registry::target::open_read(&package, &task) else { continue };
            let Some(state) = regbackup::read_dword(&t, "State") else { continue };
            let short = pfn.split('_').next().unwrap_or(&pfn).to_string();
            out.push(StartupEntry {
                kind: StartupKind::Packaged,
                name: format!("{} / {}", short, task),
                command: pfn.clone(),
                enabled: state == 2 || state == 4,
                policy: state >= 3,
                hive: Hive::User,
                key_path: format!("{}\\{}\\{}", APP_DATA, pfn, task),
                ..Default::default()
            });
        }
    }
}

pub fn set_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    invalidate_cache();
    if let Some(reason) = if e.policy { Some("policy") }
        else if e.system { Some("system") }
        else if e.kind == StartupKind::Advanced { Some("locked") }
        else if e.kind == StartupKind::Run && e.approved_sub.is_empty() { Some("nodisable") }
        else { None }
    {
        return Err(io::Error::other(reason));
    }
    e.verify_current()?;
    match e.kind {
        StartupKind::Task => return super::tasks::set_enabled(e, enable),
        StartupKind::Context => return super::shellmenu::set_enabled(e, enable),
        StartupKind::Service => return super::services::set_enabled(e, enable),
        _ => {}
    }
    if e.kind == StartupKind::Packaged {
        let key = e.hive.open_write(&e.key_path)?;
        key.set_value("State", &(if enable { 2u32 } else { 1u32 }))?;
    } else {
        let mut data = vec![0u8; 12];
        data[0] = if enable { 2 } else { 3 };
        if !enable {
            data[4..12].copy_from_slice(&sys::filetime_now().to_le_bytes());
        }
        let name = e.approved_value_name().ok_or_else(|| io::Error::other("bad entry"))?;
        let key = e.hive.create(&approved(&e.approved_sub))?;
        key.set_raw_value(name, &RegValue { bytes: data.into(), vtype: REG_BINARY })?;
    }
    e.enabled = enable;
    data::log(&format!("startup {} {}", if enable { "enabled" } else { "disabled" }, e.name));
    Ok(())
}

pub fn delete(e: &StartupEntry, backup_dir: &data::BackupDir) -> io::Result<()> {
    invalidate_cache();
    if e.system { return Err(io::Error::other("system")); }
    if e.policy { return Err(io::Error::other("policy")); }
    e.verify_current()?;
    match e.kind {
        StartupKind::Task => return super::tasks::delete(e, backup_dir),
        StartupKind::Context => return super::shellmenu::delete(e, backup_dir),
        StartupKind::Service => return super::services::delete(e, backup_dir),
        StartupKind::Packaged => return Err(io::Error::other("nodelete")),
        StartupKind::Advanced => return Err(io::Error::other("locked")),
        StartupKind::Run if e.value_name.is_empty() || e.key_path.is_empty() => return Err(io::Error::other("bad entry")),
        _ => {}
    }
    if e.kind == StartupKind::Folder {
        let file = e.file_path.as_ref().ok_or_else(|| io::Error::other("bad entry"))?;
        let parent = file.parent().ok_or_else(|| io::Error::other("bad entry"))?;
        let leaf = file.file_name().ok_or_else(|| io::Error::other("bad entry"))?;
        let source = fsx::PinnedDir::open(parent)?;
        let backup = fsx::PinnedDir::open(backup_dir)?;
        let mut kept = std::ffi::OsString::from(if e.hive == Hive::Machine { "startup-common-" } else { "startup-user-" });
        kept.push(leaf);
        let elevated = sys::elevation()?;
        if !elevated && e.hive == Hive::Machine {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
        }
        source.backup_and_remove_file(leaf, &backup, &kept, |path, copy, original| {
            if Some(fsx::revision(original)?) != e.revision { return Err(io::Error::other("itemchanged")); }
            if !elevated {
                return Ok(());
            }
            let mut bytes = Vec::new();
            copy.take(super::backups::MAX_FILE + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > super::backups::MAX_FILE {
                return if backup_dir.retained() { Err(io::Error::other("backup is too large")) } else { Ok(()) };
            }
            regbackup::integrity::record(path, &bytes)
        })?;
    } else {
        let key = e.hive.open_write(&e.key_path)?;
        regbackup::export_open_value(e.hive, &e.key_path, &key, &e.value_name, backup_dir)?;
        if regbackup::read_string(&key, &e.value_name).as_ref() != Some(&e.command) { return Err(io::Error::other("itemchanged")); }
        key.delete_value(&e.value_name)?;
    }
    if !e.approved_sub.is_empty()
        && let Some(name) = e.approved_value_name()
        && let Ok(key) = e.hive.open_write(&approved(&e.approved_sub)) {
            let _ = key.delete_value(name);
    }
    data::log(&format!("startup deleted {}", e.name));
    Ok(())
}
