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
use super::optional;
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
}

impl StartupKind {
    pub fn group(self) -> usize {
        match self {
            StartupKind::Run | StartupKind::Folder | StartupKind::Packaged => 0,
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
    pub enabled: Option<bool>,
    pub missing: bool,
    pub policy: bool,
    pub hive: Hive,
    pub key_path: String,
    pub approved_sub: String,
    pub value_name: String,
    pub file_path: Option<PathBuf>,
    pub(super) revision: Option<(fsx::FileIdentity, fsx::FileRevision)>,
    pub(super) task_hash: Option<blake3::Hash>,
    pub(super) task_read_only: bool,
    pub(super) windows_tool: bool,
    pub(super) no_toggle: bool,
    pub(super) no_delete: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct StartupCounts {
    pub on: usize,
    pub known: usize,
    pub unknown: usize,
}

impl StartupCounts {
    pub fn record(&mut self, enabled: Option<bool>) {
        match enabled {
            Some(on) => {
                self.on += usize::from(on);
                self.known += 1;
            }
            None => self.unknown += 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StartupAction { Toggle, Delete }

pub enum ActionBlock {
    Restricted(&'static str),
    NeedsAdmin,
}

impl From<ActionBlock> for io::Error {
    fn from(reason: ActionBlock) -> Self {
        match reason {
            ActionBlock::Restricted(message) => Self::other(message),
            ActionBlock::NeedsAdmin => Self::new(io::ErrorKind::PermissionDenied, "needs administrator rights"),
        }
    }
}

impl StartupEntry {
    pub fn needs_admin(&self, action: StartupAction) -> bool {
        match self.kind {
            StartupKind::Service => true,
            StartupKind::Task => self.task_read_only || (action == StartupAction::Delete && super::settings::backups_on()),
            StartupKind::Context if action == StartupAction::Toggle && !self.value_name.is_empty() => true,
            _ => self.hive == Hive::Machine,
        }
    }

    pub fn removable(&self) -> bool {
        self.kind != StartupKind::Packaged && !self.no_delete
            && (self.missing || (self.kind != StartupKind::Service && super::classify::classify(self).1 != super::classify::Advice::Keep))
    }

    pub fn switchable(&self) -> bool {
        !self.no_toggle && (self.kind != StartupKind::Run || !self.approved_sub.is_empty())
    }

    fn listed(&self) -> bool {
        !self.system && (self.switchable() || self.removable())
    }

    fn restriction(&self, action: StartupAction) -> Option<&'static str> {
        if self.policy { return Some("policy"); }
        if self.system { return Some("system"); }
        if self.task_read_only { return Some("locked"); }
        match (action, self.kind) {
            (StartupAction::Toggle, _) if self.enabled.is_none() => Some("itemchanged"),
            (StartupAction::Toggle, _) if !self.switchable() => Some("nodisable"),
            (StartupAction::Delete, _) if !self.removable() => Some("nodelete"),
            (StartupAction::Delete, StartupKind::Run) if self.value_name.is_empty() || self.key_path.is_empty() => Some("bad entry"),
            _ => None,
        }
    }

    pub fn check_action(&self, action: StartupAction, admin: bool) -> Result<(), ActionBlock> {
        if let Some(reason) = self.restriction(action) { return Err(ActionBlock::Restricted(reason)); }
        if !admin && self.needs_admin(action) { return Err(ActionBlock::NeedsAdmin); }
        Ok(())
    }

    pub fn same_target(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.hive == other.hive
            && self.key_path == other.key_path
            && self.value_name == other.value_name
            && self.file_path == other.file_path
    }

    fn current(&self) -> Option<Self> {
        match self.kind {
            StartupKind::Service => super::services::current(self),
            StartupKind::Context => super::shellmenu::list().into_iter().find(|item| item.same_target(self)),
            StartupKind::Run | StartupKind::Folder | StartupKind::Packaged => list_windows().into_iter().find(|item| item.same_target(self)),
            StartupKind::Task => super::tasks::current(self),
        }
    }

    fn verify_current(&self) -> io::Result<()> {
        if self.kind != StartupKind::Task && self.current().as_ref() != Some(self) {
            return Err(io::Error::other("itemchanged"));
        }
        Ok(())
    }

    fn reconcile(&mut self, current: Option<Self>) {
        if let Some(fresh) = current.filter(|entry| self.same_target(entry)) {
            *self = fresh;
        } else {
            self.enabled = None;
            if self.kind == StartupKind::Service { self.detail = "Unknown".into(); }
        }
    }

    fn approved_value_name(&self) -> Option<&OsStr> {
        if self.kind == StartupKind::Folder {
            self.file_path.as_deref()?.file_name()
        } else {
            Some(OsStr::new(&self.value_name))
        }
    }
}

#[derive(Clone)]
pub struct StartupList {
    pub entries: Vec<StartupEntry>,
    pub tasks_partial: bool,
}

fn list() -> StartupList {
    let (mut out, tasks_partial) = super::pool::scope(|scope| {
        let windows = scope.spawn(list_windows);
        let tasks = scope.spawn(super::tasks::list);
        let menus = scope.spawn(super::shellmenu::list);
        let services = scope.spawn(super::services::list);
        let (mut all, partial) = tasks.join().unwrap_or_else(|_| (Vec::new(), true));
        for part in [windows.join(), menus.join(), services.join()] {
            all.extend(part.unwrap_or_default());
        }
        (all, partial)
    });
    fileinfo::persist();
    out.sort_by_cached_key(|e| (e.kind.group(), e.name.to_lowercase()));
    StartupList { entries: out, tasks_partial }
}

type Cached = OnceLock<(Instant, Arc<StartupList>)>;

static CACHE: Mutex<Option<Arc<Cached>>> = Mutex::new(None);
const CACHE_AGE: Duration = Duration::from_secs(5);

pub fn invalidate_cache() {
    *CACHE.locked() = None;
}

pub fn release_caches() {
    invalidate_cache();
    fileinfo::release();
}

pub(super) fn snapshot() -> Arc<StartupList> {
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

pub fn list_cached() -> StartupList {
    let list = snapshot();
    StartupList { entries: list.entries.iter().filter(|entry| entry.listed()).cloned().collect(), tasks_partial: list.tasks_partial }
}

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
    out
}

pub(super) fn folder_of(hive: Hive) -> Option<PathBuf> {
    match hive {
        Hive::User => startup_folder(hive, "Startup", super::winenv::var("APPDATA")),
        Hive::Machine => startup_folder(hive, "Common Startup", super::winenv::var("ProgramData")),
    }
}

fn startup_folder_allowed(hive: Hive, path: &Path) -> bool {
    let text = path.to_string_lossy();
    if !path.is_absolute() || text.starts_with("\\\\") || text.contains('%') || fsx::has_wildcard(&text) || fsx::is_protected(&text) || !fsx::local_drive_path(&text) {
        return false;
    }
    let Some(path_key) = fsx::norm_key(path) else { return false };
    let base = match hive {
        Hive::User => super::winenv::profile().map(Path::to_path_buf),
        Hive::Machine => super::winenv::var("ProgramData").map(PathBuf::from),
    };
    base.and_then(|dir| fsx::norm_key(&dir)).is_some_and(|base_key| fsx::key_within(&path_key, &base_key))
}

fn startup_folder(hive: Hive, value: &str, base: Option<String>) -> Option<PathBuf> {
    let configured = SHELL_FOLDERS.iter().find_map(|key| {
        let raw = regbackup::read_string(&hive.open(key).ok()?, value)?;
        let path = PathBuf::from(fsx::expand_env(raw.trim().trim_matches('"')));
        startup_folder_allowed(hive, &path).then_some(path)
    });
    configured.or_else(|| base.map(|b| Path::new(&b).join("Microsoft\\Windows\\Start Menu\\Programs\\Startup")).filter(|p| fsx::local_drive_path(&p.to_string_lossy())))
}

pub(super) struct Reference {
    pub name: String,
    pub publisher: String,
    pub command: String,
}

fn reference(name: String, command: String) -> Reference {
    let publisher = registry::first_path(&command).as_deref().map(fileinfo::publisher).unwrap_or_default();
    Reference { name, publisher, command }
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

pub(super) fn advanced_references() -> Vec<Reference> {
    let mut out = Vec::new();
    for hive in [Hive::Machine, Hive::User] {
        let Ok(key) = hive.open(WINLOGON) else { continue };
        for value in ["Shell", "Userinit"] {
            if let Some(raw) = read_nonempty(&key, value) { out.push(reference(format!("Winlogon {value}"), raw)); }
        }
    }
    for path in IFEO {
        machine_child_values(path, "Debugger", |exe, _, debugger| out.push(reference(format!("{exe} debugger"), debugger)));
    }
    for path in APP_INIT {
        if let Ok(key) = Hive::Machine.open(path) && let Some(dlls) = read_nonempty(&key, "AppInit_DLLs") {
            out.push(reference("AppInit_DLLs".to_string(), dlls));
        }
    }
    for path in ACTIVE_SETUP {
        machine_child_values(path, "StubPath", |id, sub, stub| {
            let name = regbackup::read_string(sub, "").map(|n| n.trim().to_string()).filter(|n| !n.is_empty() && !n.starts_with('@')).unwrap_or_else(|| id.to_owned());
            out.push(reference(name, stub));
        });
    }
    for (path, value, title) in [
        (SESSION_MANAGER, "BootExecute", "Boot execute"), (LSA, "Authentication Packages", "LSA authentication packages"),
        (LSA, "Notification Packages", "LSA notification packages"), (LSA, "Security Packages", "LSA security packages"),
    ] {
        if let Ok(key) = Hive::Machine.open(path) && let Some(entries) = multi_string(&key, value).filter(|e| !e.is_empty()) {
            out.push(reference(title.to_string(), entries.join("; ")));
        }
    }
    machine_child_values(PRINT_MONITORS, "Driver", |name, _, driver| out.push(reference(format!("Print monitor {name}"), driver)));
    for hive in [Hive::Machine, Hive::User] {
        if let Ok(key) = hive.open(SHELL_OBJECTS) {
            for (name, value) in key.enum_values().flatten().filter(|(_, v)| v.vtype == REG_SZ || v.vtype == REG_EXPAND_SZ) {
                out.push(reference(format!("Shell object {name}"), clsid_target(regbackup::raw_string(&value.bytes).trim())));
            }
        }
        if let Ok(key) = hive.open(EXECUTE_HOOKS) {
            for (name, _) in key.enum_values().flatten() {
                let shown = super::shellmenu::clsid_name(&name).unwrap_or_else(|| name.clone());
                out.push(reference(format!("Execute hook {shown}"), clsid_target(&name)));
            }
        }
    }
    out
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

fn clsid_target(clsid: &str) -> String {
    super::regscan::is_guid(clsid).then(|| super::shellmenu::clsid_server(clsid)).flatten()
        .map_or_else(|| clsid.to_string(), |(server, _)| server)
}

fn package_state(value: io::Result<RegValue>) -> Option<u32> {
    regbackup::dword(value.ok()?).ok().filter(|state| *state <= 4)
}

fn approval_state(value: io::Result<RegValue>) -> Option<bool> {
    let Some(value) = optional(value).ok()? else { return Some(true) };
    if value.vtype != REG_BINARY { return None; }
    value.bytes.first().map(|byte| byte & 1 == 0)
}

fn approved_enabled(hive: Hive, sub: &str, name: impl AsRef<OsStr>) -> Option<bool> {
    approval_state(hive.open(&approved(sub)).and_then(|key| key.get_raw_value(name)))
}

fn windows_run_entry(hive: Hive, name: &str, exe: Option<&str>) -> bool {
    hive == Hive::Machine && name.to_lowercase().starts_with("securityhealth") && exe.is_some_and(|p| p.contains('\\') && fsx::under_windir(p) && fsx::is_system_binary(p))
}

fn run_entry(hive: Hive, path: &str, sub: &str, name: String, cmd: String) -> StartupEntry {
    let p = registry::first_path(&cmd);
    StartupEntry {
        kind: StartupKind::Run,
        enabled: if sub.is_empty() { Some(true) } else { approved_enabled(hive, sub, &name) },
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
            let raw = t.get_raw_value("State");
            if raw.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::NotFound) { continue; }
            let state = package_state(raw);
            let short = pfn.split('_').next().unwrap_or(&pfn).to_string();
            out.push(StartupEntry {
                kind: StartupKind::Packaged,
                name: format!("{} / {}", short, task),
                command: pfn.clone(),
                enabled: state.map(|value| matches!(value, 2 | 4)),
                policy: state.is_some_and(|value| value >= 3),
                hive: Hive::User,
                key_path: format!("{}\\{}\\{}", APP_DATA, pfn, task),
                ..Default::default()
            });
        }
    }
}

pub fn set_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    let result = change_enabled(e, enable);
    if result.is_err() { e.reconcile(e.current()); }
    invalidate_cache();
    result
}

fn change_enabled(e: &mut StartupEntry, enable: bool) -> io::Result<()> {
    invalidate_cache();
    e.check_action(StartupAction::Toggle, sys::is_admin())?;
    e.verify_current()?;
    match e.kind {
        StartupKind::Task => return super::tasks::set_enabled(e, enable),
        StartupKind::Context => return super::shellmenu::set_enabled(e, enable),
        StartupKind::Service => return super::services::set_enabled(e, enable),
        _ => {}
    }
    if e.kind == StartupKind::Packaged {
        let key = e.hive.open_write(&e.key_path)?;
        let state = package_state(key.get_raw_value("State")).ok_or_else(|| io::Error::other("itemchanged"))?;
        if state >= 3 || Some(state == 2) != e.enabled { return Err(io::Error::other("itemchanged")); }
        let target = if enable { 2u32 } else { 1u32 };
        key.set_value("State", &target)?;
        if package_state(key.get_raw_value("State")) != Some(target) { return Err(io::Error::other("itemchanged")); }
    } else {
        let mut data = vec![0u8; 12];
        data[0] = if enable { 2 } else { 3 };
        if !enable {
            data[4..12].copy_from_slice(&sys::filetime_now().to_le_bytes());
        }
        let name = e.approved_value_name().ok_or_else(|| io::Error::other("bad entry"))?;
        if approved_enabled(e.hive, &e.approved_sub, name) != e.enabled {
            return Err(io::Error::other("itemchanged"));
        }
        let key = e.hive.create(&approved(&e.approved_sub))?;
        key.set_raw_value(name, &RegValue { bytes: data.into(), vtype: REG_BINARY })?;
        if approval_state(Ok(key.get_raw_value(name)?)) != Some(enable) { return Err(io::Error::other("itemchanged")); }
    }
    e.enabled = Some(enable);
    data::log(&format!("startup {} {}", if enable { "enabled" } else { "disabled" }, e.name));
    Ok(())
}

pub fn delete(e: &StartupEntry, backup_dir: &data::BackupDir) -> io::Result<bool> {
    invalidate_cache();
    e.check_action(StartupAction::Delete, sys::is_admin())?;
    e.verify_current()?;
    match e.kind {
        StartupKind::Task => return super::tasks::delete(e, backup_dir).map(|()| false),
        StartupKind::Context => return super::shellmenu::delete(e, backup_dir).map(|()| false),
        StartupKind::Service => return super::services::delete(e, backup_dir).map(|()| false),
        _ => {}
    }
    let state = (!e.approved_sub.is_empty()).then(|| e.approved_value_name()).flatten()
        .and_then(|name| match e.hive.open_write(&approved(&e.approved_sub)) {
            Ok(key) => Some(Ok((key, name))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => Some(Err(error)),
        });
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
            let mut bytes = Vec::new();
            copy.take(super::backups::MAX_FILE + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > super::backups::MAX_FILE {
                let sealed = elevated || !backup.keeps_acls();
                return if sealed && backup_dir.retained() { Err(io::Error::other("backup is too large")) } else { Ok(()) };
            }
            if elevated { regbackup::integrity::record(path, &bytes)?; }
            if let Err(error) = regbackup::integrity::record_user(path, &bytes) && !backup.keeps_acls() { return Err(error); }
            Ok(())
        })?;
    } else {
        let key = e.hive.open_write(&e.key_path)?;
        regbackup::remove_value(e.hive, &e.key_path, &key, &e.value_name, backup_dir, &|| {
            if regbackup::read_string(&key, &e.value_name).as_ref() == Some(&e.command) { Ok(()) } else { Err(io::Error::other("itemchanged")) }
        })?;
    }
    let removed = match &state {
        Some(Ok((key, name))) => remove_approved(key.get_raw_value(name).map(|_| ()), || {
            let name = name.to_str().ok_or_else(|| io::Error::other("bad entry"))?;
            regbackup::remove_value(e.hive, &approved(&e.approved_sub), key, name, backup_dir, &|| Ok(()))
        }),
        Some(Err(error)) => Err(io::Error::new(error.kind(), error.to_string())),
        _ => Ok(()),
    };
    if let Err(error) = &removed { data::log(&format!("startup state of {} left in place: {}", e.name, error)); }
    data::log(&format!("startup deleted {}", e.name));
    Ok(removed.is_err())
}

fn remove_approved(read: io::Result<()>, remove: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    if optional(read)?.is_some() { remove()?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{REG_BINARY, RegValue, approval_state, io, remove_approved};

    #[test]
    fn action_policy_applies_to_both_display_and_execution() {
        use super::{StartupAction::*, StartupEntry, StartupKind::*, Hive};
        for kind in [Run, Folder, Packaged, Task, Context, Service] {
            let mut entry = StartupEntry {
                kind, enabled: Some(true), hive: Hive::User, approved_sub: "Run".into(),
                value_name: "test".into(), key_path: "path".into(), missing: kind == Service, ..Default::default()
            };
            for action in [Toggle, Delete] {
                let supported = !(kind == Packaged && action == Delete);
                assert_eq!(entry.check_action(action, true).is_ok(), supported);
                entry.policy = true;
                assert!(entry.check_action(action, true).is_err());
                entry.policy = false;
                entry.system = true;
                assert!(entry.check_action(action, true).is_err());
                entry.system = false;
            }
            assert_eq!(entry.check_action(Toggle, false).is_ok(), !matches!(kind, Service | Context));
            entry.enabled = None;
            assert!(entry.check_action(Toggle, true).is_err());
            assert_eq!(entry.check_action(Delete, true).is_ok(), kind != Packaged);
        }
        let mut service = StartupEntry { kind: Service, enabled: Some(true), no_delete: true, ..Default::default() };
        assert!(service.listed() && !service.removable() && service.check_action(Delete, true).is_err());
        assert!(service.switchable() && service.check_action(Toggle, true).is_ok());
        service.no_toggle = true;
        assert!(!service.listed() && !service.switchable() && service.check_action(Toggle, true).is_err());
        service.no_delete = false;
        assert!(!service.removable() && service.check_action(Delete, true).is_err());
        service.missing = true;
        assert!(service.listed() && service.check_action(Delete, true).is_ok());
        let mut guard = StartupEntry { kind: Run, name: "Example Antivirus".into(), value_name: "a".into(), key_path: "b".into(), enabled: Some(true), hive: Hive::Machine, approved_sub: "Run".into(), ..Default::default() };
        assert!(!guard.removable() && guard.check_action(Delete, true).is_err() && guard.check_action(Toggle, true).is_ok());
        guard.missing = true;
        assert!(guard.removable() && guard.check_action(Delete, true).is_ok());
        let once = StartupEntry { kind: Run, enabled: Some(true), value_name: "a".into(), key_path: "b".into(), ..Default::default() };
        assert!(once.listed() && !once.switchable() && once.check_action(Delete, true).is_ok());
        let mut run = StartupEntry { kind: Run, enabled: Some(true), ..Default::default() };
        assert!(run.check_action(Toggle, true).is_err());
        assert!(run.check_action(Delete, true).is_err());
        run.hive = Hive::Machine;
        run.approved_sub = "Run".into();
        assert!(run.check_action(Toggle, false).is_err());
        assert!(run.check_action(Toggle, true).is_ok());
    }

    #[test]
    fn listed_entries_never_include_windows_items() {
        let (all, listed) = crate::engine::data::with_temp_root(|| (super::snapshot(), super::list_cached()));
        assert!(all.entries.iter().any(|entry| entry.system));
        assert!(listed.entries.iter().all(|entry| !entry.system && (entry.switchable() || entry.removable())));
    }

    #[test]
    fn failed_toggle_reconciles_only_the_original_target() {
        use super::{StartupEntry, StartupKind};
        for kind in [StartupKind::Task, StartupKind::Context, StartupKind::Run, StartupKind::Service, StartupKind::Packaged] {
            let mut item = StartupEntry { kind, key_path: "test".into(), enabled: Some(true), ..Default::default() };
            let mut actual = item.clone();
            actual.enabled = Some(false);
            item.reconcile(Some(actual.clone()));
            assert_eq!(item.enabled, Some(false));
            item.reconcile(None);
            assert_eq!(item.enabled, None);
            assert!(item.check_action(super::StartupAction::Toggle, true).is_err());
            actual.key_path = "different".into();
            item.reconcile(Some(actual));
            assert_eq!(item.enabled, None);
        }
    }

    #[test]
    fn startup_totals_keep_unknown_separate_from_off() {
        let mut counts = super::StartupCounts::default();
        counts.record(None);
        assert_eq!((counts.on, counts.known, counts.unknown), (0, 0, 1));
        for state in [Some(true), Some(false), None] { counts.record(state); }
        assert_eq!((counts.on, counts.known, counts.unknown), (1, 2, 2));
    }

    #[test]
    fn invalid_startup_dwords_are_never_defaults() {
        let raw = |bytes: Vec<u8>| Ok(RegValue { bytes: bytes.into(), vtype: super::REG_DWORD });
        for len in [0, 1, 3, 5, 8] { assert!(super::package_state(raw(vec![0; len])).is_none()); }
        for value in [0u32, 1, 2, 3, 4, 5, u32::MAX] {
            let state = super::package_state(raw(value.to_le_bytes().to_vec()));
            assert_eq!(state, (value <= 4).then_some(value));
        }
        assert!(super::package_state(Err(io::ErrorKind::PermissionDenied.into())).is_none());
    }

    #[test]
    fn unreadable_startup_approval_is_unknown() {
        let raw = |bytes: Vec<u8>| Ok(RegValue { bytes: bytes.into(), vtype: REG_BINARY });
        assert_eq!(approval_state(Err(io::ErrorKind::NotFound.into())), Some(true));
        assert_eq!(approval_state(Err(io::ErrorKind::PermissionDenied.into())), None);
        assert_eq!(approval_state(Err(io::ErrorKind::InvalidData.into())), None);
        assert_eq!(approval_state(raw(vec![])), None);
        assert_eq!(approval_state(raw(vec![2])), Some(true));
        assert_eq!(approval_state(raw(vec![3])), Some(false));
    }

    #[test]
    fn missing_startup_state_is_distinct_from_read_failure() {
        let missing = Err(io::Error::from(io::ErrorKind::NotFound));
        assert!(remove_approved(missing, || panic!()).is_ok());
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::InvalidData] {
            assert_eq!(remove_approved(Err(kind.into()), || panic!()).unwrap_err().kind(), kind);
        }
        assert!(remove_approved(Ok(()), || Err(io::Error::other("backup failed"))).is_err());
        assert!(remove_approved(Ok(()), || Ok(())).is_ok());
    }

    #[test]
    fn startup_folder_rejects_verbatim_and_cross_scope_redirects() {
        use std::path::Path;
        use super::{Hive, startup_folder_allowed};
        assert!(!startup_folder_allowed(Hive::User, Path::new("\\\\?\\C:\\Windows\\System32")));
        assert!(!startup_folder_allowed(Hive::User, Path::new("C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Startup")));
        assert!(!startup_folder_allowed(Hive::User, Path::new("C:\\Windows\\System32\\Tasks")));
        if let Some(profile) = super::super::winenv::profile() {
            assert!(!startup_folder_allowed(Hive::User, profile));
            assert!(startup_folder_allowed(Hive::User, &profile.join("AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Startup")));
        }
        assert!(!startup_folder_allowed(Hive::Machine, Path::new("\\\\?\\C:\\ProgramData\\Startup")));
    }
}
