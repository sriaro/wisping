use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, S_FALSE, WIN32_ERROR};
use windows::Win32::UI::Shell::{IShellItem, SHQUERYRBINFO, SHQueryRecycleBinW};
use windows::core::PCWSTR;

use winreg::RegKey;
use winreg::enums::*;

use super::data;
use super::delivery;
use super::fsx::{self, Fence, Mask, Removal, RemovalTarget};
use super::lock::LockExt;
use super::pool::Scope;
use super::registry;
use super::volume::{self, Issue};
use super::sys;

static KEEP_RECENT: AtomicBool = AtomicBool::new(true);
static WALKERS: AtomicUsize = AtomicUsize::new(0);
const SCAN_WORKERS: usize = 3;

pub fn set_keep_recent(value: bool) {
    KEEP_RECENT.store(value, Ordering::SeqCst);
}

pub fn keep_recent() -> bool {
    KEEP_RECENT.load(Ordering::SeqCst)
}

pub fn effective_age(s: &Source) -> u64 {
    if keep_recent() { s.min_age_hours } else { 0 }
}

#[derive(Clone)]
pub struct Source {
    pub dir: String,
    pub mask: String,
    pub recurse: bool,
    pub min_age_hours: u64,
    pub admin: bool,
}

fn expand_tag(s: &str) -> String {
    let rest = s.get(2..).unwrap_or("");
    match s.get(..2) {
        Some("@L") => format!("%LOCALAPPDATA%{rest}"),
        Some("@A") => format!("%APPDATA%{rest}"),
        Some("@W") => format!("%WINDIR%{rest}"),
        Some("@P") => format!("%PROGRAMDATA%{rest}"),
        Some("@U") => format!("%USERPROFILE%{rest}"),
        _ => s.to_string(),
    }
}

impl Source {
    fn new(dir: impl AsRef<str>, mask: &str, recurse: bool, min_age_hours: u64) -> Source {
        Source { dir: expand_tag(dir.as_ref()), mask: mask.into(), recurse, min_age_hours, admin: false }
    }
}

#[derive(Clone, Default)]
pub struct CleanTarget {
    pub id: String,
    needs_admin: bool,
    pub selected: bool,
    pub recycle: bool,
    delivery: Option<delivery::Cache>,
    pub delivery_pending: bool,
    volume: bool,
    pub shortcuts: bool,
    pub sources: Vec<Source>,
    pub reg: Vec<String>,
    pub removed: u64,
    pub bytes: u64,
    pub count: u64,
    pub registry_count: u64,
    pub freed: u64,
    pub failed: u64,
    file_issues: FileIssues,
    windows_issue: Option<Issue>,
    pub fail_samples: Vec<String>,
    pub scanned: bool,
    pub scan_skipped: u64,
    scan_time: std::time::Duration,
    scanned_files: Arc<fsx::ScanSet>,
    scanned_registry: Arc<HashMap<String, RegistryPlan>>,
    history_backup_failed: bool,
    pub scan_generation: u64,
}

impl CleanTarget {
    pub fn available(&self, admin: bool) -> bool { admin || !self.needs_admin }

    pub fn selected_for(&self, admin: bool) -> bool { self.selected && self.available(admin) }

    pub fn scan_complete(&self) -> bool { self.scanned && self.scan_skipped == 0 }

    pub fn windows_estimate(&self) -> bool {
        self.volume
    }

    pub fn refresh_before_confirm(&self) -> bool {
        (!self.scanned && (!self.sources.is_empty() || !self.reg.is_empty()))
            || (self.recycle && !self.scan_complete())
    }

    fn set_recycle_result(&mut self, result: Option<(u64, fsx::ScanSet)>) {
        self.scanned = result.is_some();
        self.scan_skipped = u64::from(!self.scanned);
        let (bytes, ids) = result.unwrap_or_default();
        self.bytes = bytes;
        self.count = ids.len() as u64;
        self.scanned_files = Arc::new(ids);
    }

    fn recycle_unchanged(&self, bytes: u64, ids: &fsx::ScanSet) -> bool {
        self.recycle && self.scan_complete() && self.bytes == bytes && self.count == ids.len() as u64 && *self.scanned_files == *ids
    }

    fn settle_recycle(&mut self, before: (&fsx::ScanSet, u64), left: (&fsx::ScanSet, u64)) {
        let remaining = before.0.intersection(left.0).count() as u64;
        self.removed = before.0.len() as u64 - remaining;
        self.freed = match (self.removed, remaining) {
            (0, _) => 0,
            (_, 0) => before.1,
            _ => before.1.saturating_sub(left.1),
        };
        self.failed = self.failed.max(remaining);
    }

    pub fn windows_notice(&self) -> Option<String> {
        self.windows_issue.map(Issue::message)
    }

    pub fn in_use(&self) -> u64 { self.file_issues.in_use }

    pub fn file_notice(&self) -> Option<String> {
        if self.id == "usertemp" && !self.scanned && self.scan_skipped > 0 {
            return Some("The temporary folder is unavailable or was skipped for safety.".into());
        }
        if self.history_backup_failed {
            return Some("Registry history was left in place because its backup could not be verified.".into());
        }
        if self.recycle && self.file_issues.protected > 0 {
            return Some("Contents changed. Review and try again.".into());
        }
        let folder = (self.id == "usertemp").then(super::winenv::skipped_temp).flatten().filter(|folder| temp_named("%TEMP%", folder));
        with_skipped_temp(self.file_issues.describe(self.failed), folder.as_deref())
    }

    pub fn can_inspect(&self, admin: bool) -> bool {
        self.scanned && self.available(admin)
    }

    pub fn is_delivery(&self) -> bool {
        self.delivery.is_some()
    }

    fn reset_measurement(&mut self, scanned: bool) {
        self.bytes = 0;
        self.count = 0;
        self.registry_count = 0;
        self.scanned = scanned;
        self.scanned_files = Arc::default();
        self.scanned_registry = Arc::default();
        self.scan_generation = 0;
        self.failed = 0;
        self.history_backup_failed = false;
        self.file_issues = FileIssues::default();
        self.scan_skipped = 0;
        self.windows_issue = None;
    }

    fn add(&mut self, d: impl AsRef<str>, m: &str, r: bool, h: u64) {
        self.sources.push(Source::new(d, m, r, h));
    }

    fn add_admin(&mut self, d: impl AsRef<str>, m: &str, r: bool, h: u64) {
        self.sources.push(Source { admin: true, ..Source::new(d, m, r, h) });
    }

    fn add_trees(&mut self, dirs: impl IntoIterator<Item = impl AsRef<str>>, hours: u64) {
        self.sources.extend(dirs.into_iter().map(|d| Source::new(d, "*", true, hours)));
    }

    fn subtrees(&mut self, base: &str, subs: &[&str], hours: u64) {
        for s in subs { self.add(format!("{base}\\{s}"), "*", true, hours); }
    }

    fn files(&mut self, dir: &str, masks: &[&str]) {
        for m in masks { self.add(dir, m, false, 0); }
    }
}

fn make<'a>(list: &'a mut Vec<CleanTarget>, id: &str, admin: bool, default_on: bool) -> &'a mut CleanTarget {
    let position = list.len();
    list.push(CleanTarget { id: id.to_string(), needs_admin: admin, selected: default_on, ..Default::default() });
    &mut list[position]
}

macro_rules! src {
    ($t:expr, delivery()) => { $t.delivery = Some(delivery::Cache::default()); };
    ($t:expr, volume()) => { $t.volume = true; };
    ($t:expr, add($d:expr, $m:expr, $r:expr, $h:expr)) => { $t.add($d, $m, $r, $h); };
    ($t:expr, admin($d:expr, $m:expr, $r:expr, $h:expr)) => { $t.add_admin($d, $m, $r, $h); };
    ($t:expr, sub($b:expr, [$($s:expr),*], $h:expr)) => { $t.subtrees($b, &[$($s),*], $h); };
    ($t:expr, trees($dirs:expr, $h:expr)) => { $t.add_trees($dirs, $h); };
    ($t:expr, reg($keys:expr)) => { $t.reg.extend($keys.iter().copied().map(str::to_owned)); };
    ($t:expr, reg($keys:expr, $extra:expr)) => { $t.reg.extend($keys.iter().copied().map(str::to_owned)); $t.reg.push($extra); };
}

macro_rules! define_targets {
    ($list:expr; $(($id:expr, $adm:expr, $on:expr) => [$($kind:ident $args:tt),* $(,)?]);* $(;)?) => {
        $({ let t = make($list, $id, $adm, $on); $(src!(t, $kind $args);)* })*
    };
}

const EXPLORER_KEYS: [&str; 7] = [
    "software\\microsoft\\windows\\currentversion\\explorer\\runmru",
    "software\\microsoft\\windows\\currentversion\\explorer\\typedpaths",
    "software\\microsoft\\windows\\currentversion\\explorer\\recentdocs",
    "software\\microsoft\\windows\\currentversion\\explorer\\wordwheelquery",
    "software\\microsoft\\windows\\currentversion\\explorer\\comdlg32\\opensavepidlmru",
    "software\\microsoft\\windows\\currentversion\\explorer\\comdlg32\\lastvisitedpidlmru",
    "software\\microsoft\\windows\\currentversion\\explorer\\userassist",
];

const OFFICE_APPS: [&str; 7] = ["word", "excel", "powerpoint", "access", "publisher", "visio", "project"];
const OFFICE_LISTS: [&str; 3] = ["file mru", "place mru", "user mru"];

fn office_keys() -> &'static [String] {
    static KEYS: OnceLock<Vec<String>> = OnceLock::new();
    KEYS.get_or_init(|| OFFICE_APPS.iter().flat_map(|app| OFFICE_LISTS.iter().map(move |list| format!("software\\microsoft\\office\\16.0\\{}\\{}", app, list))).collect())
}

const TOOL_KEYS: [&str; 4] = [
    "software\\microsoft\\microsoft management console\\recent file list",
    "software\\microsoft\\windows\\currentversion\\applets\\paint\\recent file list",
    "software\\microsoft\\windows\\currentversion\\applets\\wordpad\\recent file list",
    "software\\microsoft\\windows\\currentversion\\explorer\\map network drive mru",
];

const TOOL_VALUES: [(&str, &str); 1] = [("software\\microsoft\\windows\\currentversion\\applets\\regedit", "lastkey")];

const RDP_KEYS: [&str; 1] = ["software\\microsoft\\terminal server client\\default"];

const IE_KEYS: [&str; 2] = ["software\\microsoft\\internet explorer\\typedurls", "software\\microsoft\\internet explorer\\typedurlstime"];

const WINRAR_KEYS: [&str; 3] = ["software\\winrar\\archistory", "software\\winrar\\dialogedithistory\\extrpath", "software\\winrar\\dialogedithistory\\arcname"];

fn reg_split(entry: &str) -> (&str, Option<&str>) {
    match entry.split_once('|') {
        Some((k, v)) => (k, Some(v)),
        None => (entry, None),
    }
}

fn reg_path_ok(entry: &str) -> bool {
    let (path, value) = reg_split(entry);
    let lower = path.to_lowercase();
    if lower.contains("..") || lower.starts_with('\\') || lower.ends_with('\\') {
        return false;
    }
    let under = |base: &str| lower == base || fsx::key_within(&lower, base);
    if let Some(v) = value {
        let v = v.to_lowercase();
        return TOOL_VALUES.iter().any(|(k, n)| lower == *k && v == *n);
    }
    [&EXPLORER_KEYS[..], &TOOL_KEYS, &RDP_KEYS, &IE_KEYS, &WINRAR_KEYS].iter().flat_map(|l| l.iter()).any(|k| under(k)) || office_keys().iter().any(|k| under(k))
}

pub(super) fn history_key(path: &str) -> bool {
    if path.contains(['|', '[', ']']) || !super::regbackup::plain_name(path) || !registry::target::valid_path(path) {
        return false;
    }
    reg_path_ok(path) || TOOL_VALUES.iter().any(|(key, _)| path.eq_ignore_ascii_case(key))
}

pub(super) fn history_value(path: &str, name: &str) -> bool {
    TOOL_VALUES.iter().find(|(key, _)| path.eq_ignore_ascii_case(key))
        .is_none_or(|(_, value)| name.eq_ignore_ascii_case(value))
}

fn reg_open(path: &str, write: bool) -> io::Result<RegKey> {
    let flags = if write { KEY_READ | KEY_WRITE } else { KEY_READ };
    registry::target::open(false, path, flags, false)
}

const MAX_CLEAN_VALUE: u64 = 16 * 1024 * 1024;

#[derive(Default)]
struct RegistryPlan {
    keys: Vec<RegistryValues>,
    skipped: u64,
}

struct RegistryValues {
    path: String,
    values: Vec<(String, blake3::Hash)>,
}

fn value_revision((kind, bytes): &registry::target::Value) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(&kind.to_le_bytes());
    hash.update(bytes);
    hash.finalize()
}

impl RegistryValues {
    fn prepare_backup(&self, text: &mut String, read: impl Fn(&str) -> io::Result<Option<registry::target::Value>>) -> io::Result<(Self, u64)> {
        use std::fmt::Write;
        let mut matched = Self { path: self.path.clone(), values: Vec::new() };
        let mut changed = 0;
        for (name, expected) in &self.values {
            let Some(value) = read(name)? else { continue };
            if value_revision(&value) != *expected {
                changed += 1;
                continue;
            }
            if !history_key(&self.path) || !history_value(&self.path, name) || value.1.len() as u64 > super::backups::MAX_FILE / 6 {
                return Err(io::Error::other("backup copy failed"));
            }
            if matched.values.is_empty() {
                let _ = write!(text, "\r\n[HKEY_CURRENT_USER\\{}]\r\n", self.path);
            }
            let line = super::regbackup::value_line(name, value.0, &value.1)?;
            let _ = write!(text, "{line}\r\n");
            if text.len() as u64 > super::backups::MAX_FILE { return Err(io::Error::other("backup is too large")); }
            matched.values.push((name.clone(), *expected));
        }
        Ok((matched, changed))
    }

    fn matching_count(&self, read: impl Fn(&str) -> io::Result<Option<registry::target::Value>>, stop: &AtomicBool) -> (u64, bool) {
        let mut count = 0;
        let mut partial = false;
        for (name, expected) in &self.values {
            if stop.load(Ordering::Relaxed) { break; }
            match read(name) {
                Ok(Some(value)) if value_revision(&value) == *expected => count += 1,
                Err(error) if error.kind() != io::ErrorKind::NotFound => partial = true,
                _ => {}
            }
        }
        (count, partial)
    }

    fn apply(&self, read: impl Fn(&str) -> io::Result<Option<registry::target::Value>>, mut remove: impl FnMut(&str) -> io::Result<()>) -> (u64, u64) {
        let (mut removed, mut failed) = (0, 0);
        for (name, expected) in &self.values {
            match read(name) {
                Ok(None) => {}
                Ok(Some(value)) if value_revision(&value) == *expected && remove(name).is_ok() => removed += 1,
                _ => failed += 1,
            }
        }
        (removed, failed)
    }
}

fn backed_up_history<'a, T>(
    groups: impl Iterator<Item = &'a RegistryValues>,
    mut prepare: impl FnMut(&RegistryValues, &mut String) -> io::Result<(RegistryValues, u64)>,
    save: impl FnOnce(&str) -> io::Result<(T, data::BackupStatus)>,
) -> io::Result<(RegistryPlan, Option<T>)> {
    let mut text = "Windows Registry Editor Version 5.00\r\n".to_owned();
    let mut plan = RegistryPlan::default();
    for group in groups {
        let (matched, changed) = prepare(group, &mut text)?;
        plan.skipped += changed;
        if !matched.values.is_empty() { plan.keys.push(matched); }
    }
    if plan.keys.is_empty() { return Ok((plan, None)); }
    let (guard, status) = save(&text)?;
    if status != data::BackupStatus::Saved { return Err(io::Error::other("backup copy failed")); }
    Ok((plan, Some(guard)))
}

impl RegistryPlan {
    fn scan(entry: &str) -> Self {
        let (path, name) = reg_split(entry);
        let mut plan = Self::default();
        match reg_open(path, false) {
            Ok(key) => plan.visit(&key, path, name, 0),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => plan.skipped += 1,
        }
        plan
    }

    fn visit(&mut self, key: &RegKey, path: &str, name: Option<&str>, depth: u32) {
        let mut values = Vec::new();
        if let Some(name) = name {
            match registry::target::query_value(key, name, MAX_CLEAN_VALUE) {
                Ok(Some(value)) => values.push((name.to_owned(), value_revision(&value))),
                Ok(None) => {}
                Err(_) => self.skipped += 1,
            }
        } else {
            for index in 0..u32::MAX {
                match registry::target::enum_value(key, index, MAX_CLEAN_VALUE) {
                    Ok(Some((wide, value))) => match String::from_utf16(&wide) {
                        Ok(name) if !name.contains('\0') => values.push((name, value_revision(&value))),
                        _ => self.skipped += 1,
                    },
                    Ok(None) => break,
                    Err(_) => { self.skipped += 1; break; }
                }
            }
        }
        if !values.is_empty() { self.keys.push(RegistryValues { path: path.into(), values }); }
        if name.is_some() || depth >= 4 { return; }
        for sub in key.enum_keys() {
            let Ok(sub) = sub else { self.skipped += 1; continue };
            match registry::target::open_child(key, &sub, KEY_READ) {
                Ok(child) => self.visit(&child, &format!("{path}\\{sub}"), None, depth + 1),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => self.skipped += 1,
            }
        }
    }

    fn count(&self) -> u64 {
        self.keys.iter().map(|group| group.values.len() as u64).sum()
    }

    fn current_count(&self, stop: &AtomicBool) -> (u64, bool) {
        let mut count = 0;
        let mut partial = self.skipped > 0;
        for group in &self.keys {
            if stop.load(Ordering::Relaxed) { break; }
            match reg_open(&group.path, false) {
                Ok(key) => {
                    let (matched, unreadable) = group.matching_count(|name| registry::target::query_value(&key, name, MAX_CLEAN_VALUE), stop);
                    count += matched;
                    partial |= unreadable;
                }
                Err(error) => partial |= error.kind() != io::ErrorKind::NotFound,
            }
        }
        (count, partial)
    }

    fn clean(&self) -> (u64, u64) {
        let (mut removed, mut failed) = (0, 0);
        for group in &self.keys {
            match reg_open(&group.path, true) {
                Ok(key) => {
                    let (done, errors) = group.apply(
                        |name| registry::target::query_value(&key, name, MAX_CLEAN_VALUE),
                        |name| key.delete_value(name),
                    );
                    removed += done;
                    failed += errors;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => failed += group.values.len() as u64,
            }
        }
        (removed, failed)
    }
}

fn add_chromium(t: &mut CleanTarget, root: &str) {
    let p = ["Cache", "Code Cache", "GPUCache", "DawnCache", "Service Worker\\CacheStorage", "Service Worker\\ScriptCache"];
    let s = ["ShaderCache", "GrShaderCache", "GraphiteDawnCache"];
    t.subtrees(&format!("{root}\\*"), &p, 0);
    t.subtrees(root, &s, 0);
}

const CHROMIUM_ROOTS: [&str; 4] = [
    "@L\\Google\\Chrome\\User Data", "@L\\Microsoft\\Edge\\User Data",
    "@L\\BraveSoftware\\Brave-Browser\\User Data", "@L\\Vivaldi\\User Data",
];

const OPERA_ROOTS: [&str; 4] = [
    "@A\\Opera Software\\Opera Stable", "@A\\Opera Software\\Opera GX Stable",
    "@A\\Opera Software\\Opera Stable\\Default", "@A\\Opera Software\\Opera GX Stable\\Default",
];

const SESSION_FILES: [&str; 3] = ["Session_*", "Tabs_*", "Apps_*"];

pub fn steam_ok(path: &str) -> bool {
    let p = Path::new(path);
    path.len() >= 6
        && fsx::local_drive_path(path)
        && !path.starts_with("\\\\")
        && p.is_absolute()
        && fsx::norm_key(p).is_some_and(|k| k != fsx::windir())
        && !fsx::is_protected(path)
        && !has_reparse_ancestor(p)
        && fsx::plain_file(&p.join("steam.exe")) == Some(true)
}

const STEAM_SUBTREES: [&str; 3] = ["logs", "dumps", "appcache\\httpcache"];

fn steam_subtree(root: &Path) -> bool {
    let Some(sdir) = steam_dir() else { return false };
    let (Some(key), Some(canon)) = (fsx::norm_key(root), fsx::canonical_key(root)) else { return false };
    deep_enough(&key) && STEAM_SUBTREES.iter().any(|sub| {
        let expected = Path::new(&sdir).join(sub);
        fsx::norm_key(&expected).is_some_and(|k| k == key) && fsx::canonical_key(&expected).is_some_and(|k| k == canon)
    })
}

fn steam_dir() -> Option<String> {
    let key = reg_open("Software\\Valve\\Steam", false).ok()?;
    let path: String = key.get_value("SteamPath").ok()?;
    let path = path.trim().replace('/', "\\");
    steam_ok(&path).then_some(path)
}

pub fn group_of(id: &str) -> &'static str {
    ["windows", "browsers", "apps", "ai"][group_rank(id)]
}

fn group_rank(id: &str) -> usize {
    match id {
        "chrome" | "edge" | "brave" | "otherbrowsers" | "firefox" | "history" | "cookies" | "sessions" | "metrics" | "iedata" => 1,
        "steam" | "launchers" | "onedrive" | "nvidia" | "winrar" | "devcache" | "appcache" | "office" | "adobe" => 2,
        "aiapps" | "aicli" | "aigpu" | "aimodelcache" | "aihistory" | "aimodels" => 3,
        _ => 0,
    }
}

pub fn risk_of(id: &str) -> u8 {
    match id {
        "recycle" | "aihistory" | "aimodels" => 2,
        "recent" | "shortcuts" | "directx" | "drivershader" | "wu" | "logs" | "history" | "cookies" | "sessions" | "iedata" | "explorer" | "wintools" | "rdp" | "winrar" | "steam" | "prefetch" | "aicli" | "aimodelcache" | "devcache" | "office" | "adobe" => 1,
        _ => 0,
    }
}

const APP_ROOTS: [&str; 13] = [
    "@A\\Code", "@A\\discord", "@A\\Microsoft\\Teams",
    "@L\\Packages\\MSTeams_*\\LocalCache\\Microsoft\\MSTeams\\EBWebView\\*",
    "@A\\Slack", "@L\\Spotify\\Browser",
    "@L\\Packages\\SpotifyAB.SpotifyMusic_*\\LocalCache\\Spotify\\Browser",
    "@A\\Notion", "@A\\obsidian", "@A\\Figma", "@A\\Postman", "@A\\GitHub Desktop", "@A\\Signal",
];

const SHELL_FOLDERS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders";

fn shell_folder(machine: bool, value: &str, fallback: &str) -> String {
    registry::target::open(machine, SHELL_FOLDERS, KEY_READ, false)
        .and_then(|key| key.get_value::<String, _>(value))
        .map(|raw| raw.trim().trim_matches('"').to_string())
        .ok()
        .filter(|raw| {
            let full = fsx::expand_env(raw);
            let path = Path::new(&full);
            !full.contains('%')
                && !full.starts_with("\\\\")
                && !fsx::has_wildcard(&full)
                && fsx::local_drive_path(&full)
                && !fsx::is_protected(&full)
                && !super::winenv::program_dirs().iter().any(|d| super::winenv::inside(path, d))
                && (machine || !super::winenv::var("ProgramData").is_some_and(|pd| super::winenv::inside(path, Path::new(&pd))))
        })
        .unwrap_or_else(|| fallback.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScanScope {
    Overview,
    Cleaner,
    Recent,
}

pub fn analyze(targets: &mut [CleanTarget], scope: ScanScope) {
    let mut pending = Vec::with_capacity(targets.len());
    for target in targets {
        if scope == ScanScope::Recent && !target.sources.iter().any(|s| s.min_age_hours > 0) { continue; }
        if target.is_delivery() {
            target.reset_measurement(false);
            if let Some(cache) = &mut target.delivery {
                *cache = delivery::Cache::default();
                target.delivery_pending = true;
            }
        } else {
            pending.push(target);
        }
    }
    pending.sort_by_key(|t| Reverse((t.scan_time, t.sources.len())));
    run_workers(pending, worker_count().min(SCAN_WORKERS), scan);
}

pub fn receive_delivery(targets: &mut [CleanTarget], result: Option<CleanTarget>) {
    let Some(target) = targets.iter_mut().find(|t| t.is_delivery()) else { return; };
    if let Some(mut snapshot) = result.filter(|t| t.is_delivery()) {
        snapshot.selected = target.selected;
        *target = snapshot;
    } else {
        target.reset_measurement(false);
        target.scan_skipped = 1;
        target.delivery = Some(delivery::Cache::default());
        target.delivery_pending = false;
    }
}

pub fn run_parallel(targets: &mut [CleanTarget], only: Option<&[usize]>, work: fn(&mut CleanTarget)) {
    let pending = targets.iter_mut().enumerate().filter_map(|(i, t)| only.is_none_or(|ids| ids.contains(&i)).then_some(t)).collect();
    run_workers(pending, worker_count(), work);
}

fn run_workers(pending: Vec<&mut CleanTarget>, limit: usize, work: fn(&mut CleanTarget)) {
    let workers = pending.len().min(limit);
    if workers == 0 { return; }
    let pending = Mutex::new(pending.into_iter());
    super::pool::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                super::cpu::urgent();
                loop {
                    let Some(target) = pending.locked().next() else { break };
                    work(target);
                }
            });
        }
    });
}

const DEV_CACHES: [&str; 9] = [
    "@L\\npm-cache", "@L\\pnpm-cache", "@L\\pip\\Cache", "@L\\uv\\cache", "@L\\NuGet\\v3-cache",
    "@U\\.cargo\\registry\\cache", "@L\\go-build", "@L\\Yarn\\Cache", "@U\\.gradle\\caches",
];

const AI_APP_ROOTS: [&str; 8] = [
    "@L\\Packages\\Claude_*\\LocalCache\\Roaming\\Claude", "@A\\Claude", "@A\\Cursor",
    "@A\\Windsurf", "@A\\Trae", "@A\\Kiro", "@A\\LM Studio", "@A\\Jan",
];

const APP_CACHES: [&str; 16] = [
    "Cache", "Code Cache", "GPUCache", "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache",
    "GrShaderCache", "GraphiteDawnCache", "ShaderCache", "GPUPersistentCache", "CachedData", "CachedExtensionVSIXs",
    "Service Worker\\CacheStorage", "Service Worker\\ScriptCache", "logs", "Crashpad\\reports",
];

pub fn targets() -> Vec<CleanTarget> {
    let mut targets = Vec::new();
    define_targets!(&mut targets;
        ("usertemp", false, true) => [add("%TEMP%", "*", true, 24)];
        ("wintemp", true, true) => [add("@W\\Temp", "*", true, 24)];
        ("thumb", false, true) => [volume()];
        ("recent", false, false) => [add("@A\\Microsoft\\Windows\\Recent", "*.lnk", false, 0), add("@A\\Microsoft\\Windows\\Recent\\AutomaticDestinations", "*", false, 0), add("@A\\Microsoft\\Windows\\Recent\\CustomDestinations", "*", false, 0)];
        ("crash", false, true) => [add("@L\\CrashDumps", "*", true, 0), add("@L\\Microsoft\\Windows\\WER\\ReportArchive", "*", true, 0), add("@L\\Microsoft\\Windows\\WER\\ReportQueue", "*", true, 0), admin("@P\\Microsoft\\Windows\\WER\\ReportArchive", "*", true, 0), admin("@P\\Microsoft\\Windows\\WER\\ReportQueue", "*", true, 0), admin("@W\\Minidump", "*", true, 0), admin("@W", "MEMORY.DMP", false, 0)];
        ("wu", true, false) => [add("@W\\SoftwareDistribution\\Download", "*", true, 24)];
        ("do", true, true) => [delivery()];
        ("logs", true, false) => [add("@W\\Logs\\CBS", "*.log", false, 24), add("@W\\Logs\\DISM", "*.log", false, 24), add("@W\\Logs\\WindowsUpdate", "*.etl", false, 24), add("@P\\USOShared\\Logs", "*.etl", true, 24)];
        ("iecache", false, true) => [sub("@L\\Microsoft\\Windows\\INetCache", ["IE", "Low"], 24)];
        ("storeapps", false, false) => [add("@L\\Packages\\*\\AC\\INetCache", "*", true, 0), add("@L\\Packages\\*\\AC\\Temp", "*", true, 24), add("@L\\Packages\\*\\TempState", "*", true, 24)];
        ("onedrive", false, false) => [add("@L\\Microsoft\\OneDrive\\logs", "*", true, 0), add("@L\\Microsoft\\OneDrive\\setup\\logs", "*", true, 0)];
        ("nvidia", true, false) => [add("@P\\NVIDIA Corporation\\Downloader", "*", true, 0)];
        ("prefetch", true, false) => [add("@W\\Prefetch", "*.pf", false, 0)];
    );

    let t = make(&mut targets, "shortcuts", false, false);
    t.shortcuts = true;
    for (m, val, fb, r) in [
        (false, "Desktop", "@U\\Desktop", false), (false, "Programs", "@A\\Microsoft\\Windows\\Start Menu\\Programs", true),
        (true, "Common Desktop", "%PUBLIC%\\Desktop", false), (true, "Common Programs", "@P\\Microsoft\\Windows\\Start Menu\\Programs", true),
    ] {
        let path = shell_folder(m, val, fb);
        if m { t.add_admin(path, "*.lnk", r, 0); } else { t.add(path, "*.lnk", r, 0); }
    }

    define_targets!(&mut targets;
        ("directx", false, false) => [sub("@L", ["D3DSCache"], 0)];
        ("drivershader", false, false) => [sub("@L", ["NVIDIA\\DXCache", "NVIDIA\\GLCache", "AMD\\DxCache"], 0), sub("@U\\AppData\\LocalLow\\NVIDIA", ["DXCache", "GLCache"], 0)];
    );
    for (id, root) in ["chrome", "edge", "brave"].into_iter().zip(CHROMIUM_ROOTS) { add_chromium(make(&mut targets, id, false, true), root); }
    let ob = make(&mut targets, "otherbrowsers", false, true);
    add_chromium(ob, CHROMIUM_ROOTS[3]);
    for root in ["Opera Stable", "Opera GX Stable", "Opera Stable\\Default", "Opera GX Stable\\Default"] { ob.subtrees(&format!("@L\\Opera Software\\{root}"), &["Cache", "Code Cache", "GPUCache"], 0); }
    define_targets!(&mut targets; ("firefox", false, true) => [sub("@L\\Mozilla\\Firefox\\Profiles\\*", ["cache2", "startupCache"], 0)];);

    let cp = CHROMIUM_ROOTS.map(|r| format!("{r}\\*"));
    let hist = make(&mut targets, "history", false, false);
    for r in &cp { hist.files(r, &["History", "History-journal", "Visited Links", "Top Sites", "Top Sites-journal", "Favicons", "Favicons-journal", "Network Action Predictor"]); }
    for r in OPERA_ROOTS { hist.files(r, &["History", "History-journal", "Visited Links", "Top Sites", "Favicons"]); }
    let ck = make(&mut targets, "cookies", false, false);
    for r in cp.iter().map(String::as_str).chain(OPERA_ROOTS) {
        let net = format!("{r}\\Network");
        for f in ["Cookies", "Cookies-journal"] { ck.add(&net, f, false, 0); ck.add(r, f, false, 0); }
    }
    ck.add("@A\\Mozilla\\Firefox\\Profiles\\*", "cookies.sqlite*", false, 0);

    let ses = make(&mut targets, "sessions", false, false);
    for r in &cp { ses.files(&format!("{r}\\Sessions"), &SESSION_FILES); ses.files(r, &["Current Session", "Current Tabs", "Last Session", "Last Tabs"]); }
    for r in OPERA_ROOTS { ses.files(&format!("{r}\\Sessions"), &SESSION_FILES); }
    ses.add("@A\\Mozilla\\Firefox\\Profiles\\*", "sessionstore.jsonlz4", false, 0);
    ses.add("@A\\Mozilla\\Firefox\\Profiles\\*\\sessionstore-backups", "*", true, 0);

    let met = make(&mut targets, "metrics", false, true);
    for r in CHROMIUM_ROOTS {
        met.subtrees(r, &["BrowserMetrics"], 0);
        met.add(r, "BrowserMetrics*.pma", false, 0);
        met.subtrees(r, &["Crashpad\\reports"], 0);
    }
    met.add("@A\\Mozilla\\Firefox\\Crash Reports", "*", true, 0);

    define_targets!(&mut targets;
        ("iedata", false, false) => [reg(&IE_KEYS), sub("@L\\Microsoft\\Windows", ["History", "INetCookies"], 0)];
        ("explorer", false, false) => [reg(&EXPLORER_KEYS)];
        ("wintools", false, false) => [reg(&TOOL_KEYS, format!("{}|{}", TOOL_VALUES[0].0, TOOL_VALUES[0].1)), add("@A\\Microsoft\\Windows\\PowerShell\\PSReadLine", "*_history.txt", false, 0)];
        ("rdp", false, false) => [reg(&RDP_KEYS), add("@L\\Microsoft\\Terminal Server Client\\Cache", "*", false, 0)];
    );

    let steam = make(&mut targets, "steam", false, false);
    for r in ["@L\\Steam\\htmlcache", "@L\\Steam\\htmlcache\\Default"] { steam.subtrees(r, &APP_CACHES, 0); }
    if let Some(sdir) = steam_dir() { steam.subtrees(&sdir, &STEAM_SUBTREES, 0); }
    let lnch = make(&mut targets, "launchers", false, false);
    lnch.subtrees("@L\\EpicGamesLauncher\\Saved\\webcache*", &["Cache", "Code Cache", "GPUCache"], 0);
    lnch.add("@L\\EpicGamesLauncher\\Saved\\Logs", "*.log", false, 0);
    lnch.add_trees(["@L\\GOG.com\\Galaxy\\webcache", "@P\\GOG.com\\Galaxy\\logs", "@P\\Blizzard Entertainment\\Battle.net\\Cache", "@P\\Battle.net\\Agent\\Logs", "@L\\Riot Games\\Riot Client\\Logs", "@L\\Ubisoft Game Launcher\\logs"], 0);

    define_targets!(&mut targets; ("winrar", false, false) => [reg(&WINRAR_KEYS)];);

    let off = make(&mut targets, "office", false, false);
    off.reg.extend(office_keys().iter().cloned());
    off.add("@A\\Microsoft\\Office\\Recent", "*", false, 0);
    define_targets!(&mut targets;
        ("adobe", false, false) => [sub("@A\\Adobe\\Common", ["Media Cache Files", "Media Cache", "Peak Files"], 0)];
        ("devcache", false, false) => [trees(DEV_CACHES, 0)];
    );
    let ac = make(&mut targets, "appcache", false, false);
    for r in APP_ROOTS { ac.subtrees(r, &APP_CACHES, 0); }
    ac.subtrees("@A\\Telegram Desktop\\tdata\\user_data*", &["cache", "media_cache"], 0);
    ac.add("@A\\Zoom\\logs", "*", true, 0);
    let ai = make(&mut targets, "aiapps", false, true);
    for r in AI_APP_ROOTS { ai.subtrees(r, &APP_CACHES, 0); }

    define_targets!(&mut targets;
        ("aicli", false, false) => [sub("@U", [".claude\\cache", ".codex\\cache"], 0), sub("@U", [".claude\\shell-snapshots", ".codex\\.tmp"], 24)];
        ("aigpu", false, false) => [trees(["@A\\NVIDIA\\ComputeCache", "@U\\.nv\\ComputeCache", "@U\\.triton\\cache"], 0)];
        ("aimodelcache", false, false) => [sub("@U\\.cache", ["huggingface\\hub", "torch\\hub", "whisper", "codex-runtimes"], 0)];
        ("aihistory", false, false) => [add("@U\\.claude\\file-history", "*", true, 0)];
        ("aimodels", false, false) => [sub("@U", [".ollama\\models", ".lmstudio\\models", ".cache\\lm-studio\\models"], 0)];
    );
    make(&mut targets, "recycle", false, false).recycle = true;
    targets.sort_by_key(|target| group_rank(&target.id));
    targets
}
fn recycle_info() -> Option<(u64, u64)> {
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info) }.ok()?;
    let bytes = u64::try_from(info.i64Size).ok()?;
    let count = u64::try_from(info.i64NumItems).ok()?;
    (count > 0 || bytes == 0).then_some((bytes, count))
}

fn recycle_id(item: &IShellItem) -> Option<blake3::Hash> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{ILGetSize, SHGetIDListFromObject};
    unsafe {
        let pidl = SHGetIDListFromObject(item).ok()?;
        if pidl.is_null() { return None; }
        let len = ILGetSize(Some(pidl)) as usize;
        let id = (len > 2 && len <= 1024 * 1024).then(|| blake3::hash(std::slice::from_raw_parts(pidl.cast::<u8>(), len)));
        CoTaskMemFree(Some(pidl.cast()));
        id
    }
}

fn with_recycle_items<T: Send>(retain: bool, visit: impl FnOnce(u64, fsx::ScanSet, Vec<IShellItem>) -> T) -> Option<T> {
    sys::in_apartment(|| Ok(visit_recycle_items(retain, visit))).ok()?
}

fn visit_recycle_items<T>(retain: bool, visit: impl FnOnce(u64, fsx::ScanSet, Vec<IShellItem>) -> T) -> Option<T> {
    use windows::Win32::UI::Shell::{BHID_EnumItems, FOLDERID_RecycleBinFolder, IEnumShellItems, KF_FLAG_DEFAULT, SHGetKnownFolderItem};
    let totals = recycle_info()?;
    let mut ids = fsx::ScanSet::new();
    let mut items = Vec::new();
    if totals.1 > 0 {
        let bin: IShellItem = unsafe { SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None) }.ok()?;
        let entries: IEnumShellItems = unsafe { bin.BindToHandler(None, &BHID_EnumItems) }.ok()?;
        loop {
            let mut slot = [None];
            let mut count = 0;
            unsafe { entries.Next(&mut slot, Some(&mut count)) }.ok()?;
            if count == 0 { break; }
            let item = slot[0].take()?;
            if ids.len() as u64 >= totals.1 || !ids.insert(recycle_id(&item)?) { return None; }
            if retain { items.push(item); }
        }
    }
    if ids.len() as u64 != totals.1 || recycle_info()? != totals { return None; }
    Some(visit(totals.0, ids, items))
}

fn delete_recycle_items(items: &[IShellItem]) -> windows::core::Result<bool> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Shell::{FOF_NO_UI, FOF_NO_CONNECTED_ELEMENTS, FOF_NORECURSEREPARSE, FOFX_EARLYFAILURE, FileOperation, IFileOperation};
    if items.is_empty() { return Ok(true); }
    unsafe {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        operation.SetOperationFlags(FOF_NO_UI | FOF_NO_CONNECTED_ELEMENTS | FOF_NORECURSEREPARSE | FOFX_EARLYFAILURE)?;
        for item in items { operation.DeleteItem(item, None)?; }
        operation.PerformOperations()?;
        Ok(!operation.GetAnyOperationsAborted()?.as_bool())
    }
}

struct Rule {
    masks: Vec<Mask>,
    any: bool,
    recurse: bool,
    age: u64,
}

struct Plan {
    root: PathBuf,
    rules: Vec<Rule>,
    only_broken: bool,
    keep: Option<fn(&str) -> bool>,
    keep_dir: fn(&Path) -> bool,
    fence: Option<Fence>,
    _pin: Option<fsx::PinnedDir>,
}

fn prune_age(rules: &[Rule]) -> Option<u64> {
    rules.iter().filter(|rule| rule.recurse && rule.any).map(|rule| rule.age).min()
}

fn snipping_recovery_file(name: &str) -> bool {
    let Some((kind, rest)) = name.strip_prefix("snipping-").and_then(|s| s.split_once('-')) else { return false };
    let Some((pid, rest)) = rest.split_once('-') else { return false };
    let Some((stamp, ext)) = rest.split_once('.') else { return false };
    let base = ext.strip_suffix(".discard").unwrap_or(ext);
    (matches!((kind, base),
        ("kept", "gif" | "webp" | "mp4") | ("rec", "gif.part" | "webp.part" | "mp4.part"))
        || matches!((kind, ext), ("rec", "mp4.frames" | "mp4.prefix" | "mp4.mux" | "mp4.first"
            | "gif.recover-lock" | "webp.recover-lock" | "mp4.recover-lock")))
        && !pid.starts_with('+') && pid.parse::<u32>().is_ok()
        && !stamp.starts_with('+') && stamp.parse::<u128>().is_ok()
}

fn quick_access_file(name: &str) -> bool {
    name.eq_ignore_ascii_case("f01b4d95cf55d32a.automaticDestinations-ms")
}

fn user_content_dir(path: &Path) -> bool {
    let is = |path: &Path, name: &str| path.file_name().is_some_and(|leaf| leaf.eq_ignore_ascii_case(name));
    is(path, "Content.Outlook") || (is(path, "TempState") && path.parent().and_then(Path::file_name)
        .is_some_and(|name| name.to_string_lossy().to_lowercase().starts_with("microsoft.screensketch_")))
}

fn kept_files(id: &str) -> Option<fn(&str) -> bool> {
    match id {
        "usertemp" | "wintemp" => Some(snipping_recovery_file),
        "recent" => Some(quick_access_file),
        _ => None,
    }
}

impl Plan {
    fn file_age(&self, entry: &fs::DirEntry, metadata: &fs::Metadata, nested: bool) -> Option<u64> {
        let mut name = None;
        let age = self.rules.iter().filter(|rule| !nested || rule.recurse).filter_map(|rule| {
            (rule.any || rule.masks.iter().any(|mask| mask.matches(name.get_or_insert_with(|| entry.file_name())))).then_some(rule.age)
        }).min()?;
        ((age == 0 || !fsx::too_new(fsx::newest(metadata), age))
            && !self.keep.is_some_and(|keep| name.get_or_insert_with(|| entry.file_name()).to_str().is_some_and(keep))
            && (!self.only_broken || super::shortcuts::broken(&entry.path()))).then_some(age)
    }
}

fn broad(mask: &Mask) -> bool {
    matches!(mask, Mask::Any | Mask::General(_))
}

fn with_skipped_temp(issues: Option<String>, folder: Option<&Path>) -> Option<String> {
    let skipped = folder.map(|folder| format!("{} is cleaned only without administrator rights.", folder.display()));
    match (issues, skipped) {
        (Some(issues), Some(skipped)) => Some(format!("{issues}. {skipped}")),
        (issues, skipped) => issues.or(skipped),
    }
}

fn vanished(error: &io::Error, path: &Path) -> bool {
    error.kind() == io::ErrorKind::NotFound && !path.as_os_str().as_encoded_bytes().ends_with(b".") && !path.as_os_str().as_encoded_bytes().ends_with(b" ")
}

fn temp_named(dir: &str, root: &Path) -> bool {
    let var = dir.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("%TEMP%")) || dir.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("%TMP%"));
    let named = |p: &Path| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Temp") || n.eq_ignore_ascii_case("Tmp"));
    !var || named(root) || root.parent().is_some_and(named)
}

fn plans(t: &CleanTarget, fenced: bool, stop: &AtomicBool) -> (Vec<Plan>, Vec<PathBuf>, u64) {
    let admin = sys::is_admin();
    let own = if fenced { data::own_dirs().to_vec() } else { Vec::new() };
    let mut groups: Vec<(&str, bool, u64, Vec<Mask>)> = Vec::new();
    for s in t.sources.iter().filter(|s| admin || !s.admin) {
        let age = effective_age(s);
        let mask = Mask::new(&s.mask);
        match groups.iter_mut().find(|g| g.0 == s.dir && g.1 == s.recurse && g.2 == age) {
            Some(g) => {
                if !g.3.contains(&mask) {
                    g.3.push(mask);
                }
            }
            None => groups.push((&s.dir, s.recurse, age, vec![mask])),
        }
    }
    let mut out = Vec::new();
    let mut by_root = HashMap::new();
    let mut refused = Vec::new();
    let mut skipped = HashSet::new();
    let guarded = if fenced { Fence::guard_paths(&own) } else { Vec::new() };
    'groups: for (dir, recurse, age, masks) in groups {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let base = fenced.then(|| fsx::fixed_prefix(dir).and_then(|p| fsx::PinnedDir::open_shared(&p).ok())).flatten();
        let (roots, unreadable) = fsx::expand_dirs(dir);
        skipped.extend(unreadable);
        for root in roots {
            if stop.load(Ordering::Relaxed) {
                break 'groups;
            }
            if !fsx::local_drive_path(&root.to_string_lossy()) || !temp_named(dir, &root) {
                continue;
            }
            let pin = if fenced { base.as_ref().and_then(|b| b.under(&root).ok()).or_else(|| fsx::PinnedDir::open_shared(&root).ok()) } else { None };
            let plain = if fenced { !has_reparse_ancestor(&root) } else { fsx::plain_dir(&root) == Some(true) };
            if !plain || data::is_own(&root) || user_content_dir(&root) {
                continue;
            }
            let wide_ok = !masks.iter().any(broad) || is_safe(&root, "*") || steam_subtree(&root);
            let masks: Vec<Mask> = masks.iter().filter(|m| wide_ok || !broad(m)).cloned().collect();
            if masks.is_empty() {
                if fsx::canonical_key(&root).is_none() { skipped.insert(root); }
                continue;
            }
            let fence = match (fenced, &pin) {
                (false, _) => None,
                (true, Some(p)) => match Fence::guarded(p, &guarded) {
                    Some(f) => Some(f),
                    None => continue,
                },
                (true, None) => {
                    refused.push(root);
                    continue;
                }
            };
            let any = masks.iter().any(Mask::is_any);
            let index = *by_root.entry(root.clone()).or_insert_with(|| {
                let index = out.len();
                out.push(Plan { root, rules: Vec::new(), only_broken: t.shortcuts, keep: kept_files(&t.id), keep_dir: user_content_dir, fence, _pin: pin });
                index
            });
            out[index].rules.push(Rule { masks, any, recurse, age });
        }
    }
    (out, refused, skipped.len() as u64)
}

#[derive(Default)]
struct ScanBatch {
    files: Vec<blake3::Hash>,
    bytes: u64,
    skipped: u64,
}

#[derive(Default)]
struct Tally {
    bytes: u64,
    count: u64,
}

#[derive(Clone, Copy, Default)]
struct FileIssues {
    in_use: u64,
    denied: u64,
    protected: u64,
    unreadable: u64,
}

impl FileIssues {
    fn record(&mut self, error: &io::Error) {
        match error.raw_os_error().map(|n| WIN32_ERROR(n as u32)) {
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) => self.in_use += 1,
            _ if error.kind() == io::ErrorKind::PermissionDenied => self.denied += 1,
            _ => {}
        }
    }

    fn describe(self, total: u64) -> Option<String> {
        let mut other = total;
        let mut parts = Vec::new();
        for (count, label) in [(self.in_use, "in use"), (self.denied, "access denied"),
            (self.protected, "protected"), (self.unreadable, "unreadable")] {
            if count == 0 { continue; }
            other = other.saturating_sub(count);
            parts.push(format!("{count} {label}"));
        }
        if parts.is_empty() { return None; }
        if other > 0 { parts.push(format!("{other} other")); }
        Some(parts.join(", "))
    }
}

#[derive(Default)]
struct Sweep {
    freed: u64,
    removed: u64,
    failed: u64,
    issues: FileIssues,
    samples: Vec<String>,
}

pub fn scan(t: &mut CleanTarget) {
    let start = std::time::Instant::now();
    fsx::with_path_cache(|| measure(t));
    t.scan_time = start.elapsed();
}

pub fn rescan_after_clean(t: &mut CleanTarget) {
    if t.windows_estimate() { return; }
    let result = (t.failed, t.file_issues, t.history_backup_failed);
    let original = t.recycle.then(|| (Arc::clone(&t.scanned_files), t.bytes));
    scan(t);
    (t.failed, t.file_issues, t.history_backup_failed) = result;
    if let Some((original, bytes)) = original && t.removed > 0 {
        if t.scan_skipped != 0 {
            t.freed = 0;
            t.removed = 0;
        } else {
            let left = (Arc::clone(&t.scanned_files), t.bytes);
            t.settle_recycle((&original, bytes), (&left.0, left.1));
        }
    }
}

fn measure(t: &mut CleanTarget) {
    t.reset_measurement(true);
    static NEXT: AtomicU64 = AtomicU64::new(1);
    t.scan_generation = NEXT.fetch_add(1, Ordering::Relaxed);
    if t.volume {
        match volume::scan() {
            Ok(bytes) => t.bytes = bytes,
            Err(error) => {
                t.scanned = false;
                t.scan_skipped = 1;
                t.windows_issue = Some(Issue::Estimate(error.code()));
            }
        }
        return;
    }
    if let Some(cache) = &mut t.delivery {
        t.delivery_pending = false;
        match delivery::Cache::scan() {
            Ok(snapshot) => {
                (t.bytes, t.count) = snapshot.totals();
                *cache = snapshot;
            }
            Err(_) => {
                *cache = delivery::Cache::default();
                t.scanned = false;
                t.scan_skipped = 1;
            }
        }
        return;
    }
    if t.recycle {
        t.set_recycle_result(with_recycle_items(false, |bytes, ids, _| (bytes, ids)));
        return;
    }
    let mut registry = HashMap::new();
    for entry in t.reg.iter().filter(|entry| reg_path_ok(entry)) {
        let plan = RegistryPlan::scan(entry);
        t.count = t.count.saturating_add(plan.count());
        t.scan_skipped = t.scan_skipped.saturating_add(plan.skipped);
        registry.insert(entry.clone(), plan);
    }
    let stop = AtomicBool::new(false);
    t.scanned_registry = Arc::new(registry);
    t.registry_count = t.count;
    let (plans, _, skipped) = plans(t, false, &stop);
    if t.id == "usertemp" && plans.is_empty() {
        t.scanned = false;
        t.scan_skipped += skipped.max(1);
        return;
    }
    let walk = walk(&plans, true, &stop, |item, acc: &mut ScanBatch| {
        match fsx::observe_file(&item.entry.path(), item.age) {
            Ok(Some((key, bytes))) => {
                acc.files.push(key);
                acc.bytes = acc.bytes.saturating_add(bytes);
            }
            Ok(None) => {}
            Err(error) if vanished(&error, &item.entry.path()) => {}
            Err(_) => acc.skipped += 1,
        }
    });
    t.scan_skipped += skipped + walk.skipped;
    let capacity = walk.tallies.iter().map(|batch| batch.files.len()).sum::<usize>() + walk.dirs.len();
    let mut scanned = fsx::ScanSet::with_capacity(capacity);
    for batch in walk.tallies {
        t.bytes = t.bytes.saturating_add(batch.bytes);
        t.count += batch.files.len() as u64;
        t.scan_skipped += batch.skipped;
        scanned.extend(batch.files);
    }
    for dir in walk.dirs {
        if let Ok(key) = fsx::observe_dir(&dir.path, dir.created) {
            scanned.insert(key);
        }
    }
    t.scanned_files = Arc::new(scanned);
}

pub struct Detail {
    pub name: String,
    pub place: String,
    pub bytes: u64,
    pub count: u64,
    pub path: String,
}

#[derive(Default)]
struct Groups(HashMap<(usize, String), Tally>);

const DETAIL_ROWS: usize = 300;

fn ollama_names(root: &Path, stop: &AtomicBool) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let base = root.join("manifests");
    let mut stack = vec![(base.clone(), 0u8)];
    while let Some((dir, depth)) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(directory) = fsx::PinnedDir::open_shared(&dir) else { continue };
        let Ok(rd) = fs::read_dir(directory.path()) else { continue };
        for e in rd.flatten() {
            if stop.load(Ordering::Relaxed) {
                return out;
            }
            let path = e.path();
            let Ok(m) = e.metadata() else { continue };
            if fsx::attrs_reparse(m.file_attributes()) {
                continue;
            }
            if m.is_dir() {
                if depth < 6 {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            const MAX_MANIFEST: u64 = 1 << 20;
            if !m.is_file() || m.len() > MAX_MANIFEST {
                continue;
            }
            let Ok(file) = directory.read_file(&e.file_name()) else { continue };
            let mut text = String::new();
            if file.take(MAX_MANIFEST + 1).read_to_string(&mut text).is_err() || text.len() as u64 > MAX_MANIFEST {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&base) else { continue };
            let mut comps: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
            if comps.len() > 1 {
                comps.remove(0);
            }
            if comps.len() > 1 && comps[0] == "library" {
                comps.remove(0);
            }
            let tag = comps.pop().unwrap_or_default();
            let name = if comps.is_empty() { tag } else { format!("{}:{}", comps.join("/"), tag) };
            for part in text.split("sha256:").skip(1) {
                let hex: String = part.chars().take(64).collect();
                if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    out.entry(format!("sha256-{}", hex.to_lowercase())).or_insert_with(|| name.clone());
                }
            }
        }
    }
    out
}

fn ranked_details(groups: &[Groups], places: &[String], names: &HashMap<usize, HashMap<String, String>>, stop: &AtomicBool) -> Vec<Detail> {
    let mut rows: HashMap<(&str, &str), (u64, u64, &str)> = HashMap::new();
    for ((i, rel), tally) in groups.iter().flat_map(|groups| &groups.0) {
        if stop.load(Ordering::Relaxed) { return Vec::new(); }
        let (name, leaf) = match names.get(i) {
            Some(_) if rel == "manifests" || rel.starts_with("manifests\\") => ("Model list", "manifests"),
            Some(map) => (rel.strip_prefix("blobs\\").and_then(|b| map.get(b)).unwrap_or(rel).as_str(), rel.as_str()),
            None => (rel.as_str(), rel.as_str()),
        };
        let slot = rows.entry((name, &places[*i])).or_insert((0, 0, leaf));
        slot.0 = slot.0.saturating_add(tally.bytes);
        slot.1 = slot.1.saturating_add(tally.count);
        slot.2 = slot.2.min(leaf);
    }
    let mut ranked: Vec<_> = rows.into_iter().map(|((name, place), (bytes, count, leaf))| (Reverse(bytes), name, place, count, leaf)).collect();
    let more = (ranked.len() > DETAIL_ROWS).then(|| {
        ranked.select_nth_unstable(DETAIL_ROWS);
        let rest = ranked.drain(DETAIL_ROWS..);
        let name = format!("{} more items", rest.len());
        let (bytes, count) = rest.fold((0u64, 0u64), |(b, c), (Reverse(n), _, _, m, _)| (b.saturating_add(n), c.saturating_add(m)));
        Detail { name, place: String::new(), bytes, count, path: String::new() }
    });
    ranked.sort_unstable();
    ranked.into_iter().map(|(Reverse(bytes), name, place, count, leaf)| {
        let path = if leaf.is_empty() { place.to_owned() } else { format!("{place}\\{leaf}") };
        Detail { name: name.to_owned(), place: place.to_owned(), bytes, count, path }
    }).chain(more).collect()
}

pub struct DetailResult {
    pub rows: Vec<Detail>,
    pub registry_partial: bool,
}

pub fn details_until(t: &CleanTarget, stop: &AtomicBool) -> DetailResult {
    let mut registry_partial = false;
    let rows = fsx::with_path_cache(|| details(t, stop, &mut registry_partial));
    DetailResult { rows, registry_partial }
}

fn size_in_scan(path: &Path, min_age_hours: u64, scanned: &fsx::ScanSet) -> Option<u64> {
    fsx::observe_file(path, min_age_hours).ok()?.filter(|(key, _)| scanned.contains(key)).map(|(_, bytes)| bytes)
}

fn details(t: &CleanTarget, stop: &AtomicBool, registry_partial: &mut bool) -> Vec<Detail> {
    if stop.load(Ordering::Relaxed) {
        return Vec::new();
    }
    if t.volume {
        if !t.scanned || t.bytes == 0 { return Vec::new(); }
        return vec![Detail {
            name: "Thumbnail and icon caches".to_owned(), place: "Windows Disk Cleanup".to_owned(),
            bytes: t.bytes, count: 0, path: String::new(),
        }];
    }
    if t.is_delivery() {
        if !t.scanned || t.count == 0 { return Vec::new(); }
        return vec![Detail {
            name: "Cached update files".to_string(), place: "Windows Delivery Optimization".to_string(),
            bytes: t.bytes, count: t.count, path: String::new(),
        }];
    }
    if t.recycle {
        if !t.scan_complete() { return Vec::new(); }
        return vec![Detail { name: "Recycle Bin".to_string(), place: String::new(), bytes: t.bytes, count: t.count, path: "shell:RecycleBinFolder".to_string() }];
    }
    let (plans, _, _) = plans(t, false, stop);
    let depth = match t.id.as_str() {
        "aimodels" => 2,
        "shortcuts" => 16,
        _ => 1,
    };
    let walk = walk(&plans, false, stop, |item, acc: &mut Groups| {
        let Some(bytes) = size_in_scan(&item.entry.path(), item.age, &t.scanned_files) else { return };
        let mut rel = String::new();
        if let Ok(parent) = item.dir.strip_prefix(&plans[item.plan].root) {
            let mut remaining = depth;
            let mut append = |name: &std::ffi::OsStr| {
                if !rel.is_empty() { rel.push('\\'); }
                rel.push_str(&name.to_string_lossy());
            };
            for part in parent.iter().take(depth) {
                append(part);
                remaining -= 1;
            }
            if remaining > 0 { append(&item.entry.file_name()); }
        }
        let slot = acc.0.entry((item.plan, rel)).or_default();
        slot.bytes = slot.bytes.saturating_add(bytes);
        slot.count += 1;
    });
    if stop.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let places: Vec<_> = plans.iter().map(|p| p.root.display().to_string()).collect();
    let mut names = HashMap::new();
    if t.id == "aimodels" {
        for (i, p) in plans.iter().enumerate() {
            if fsx::plain_dir(&p.root.join("manifests")) == Some(true) {
                names.insert(i, ollama_names(&p.root, stop));
            }
        }
    }
    let mut out = ranked_details(&walk.tallies, &places, &names, stop);
    for p in t.reg.iter().filter(|p| reg_path_ok(p)) {
        if stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let (count, partial) = t.scanned_registry.get(p).map_or((0, true), |plan| plan.current_count(stop));
        *registry_partial |= partial;
        if count > 0 {
            out.push(Detail { name: format!("HKCU\\{}", p.replace('|', " : ")), place: "Registry".to_string(), bytes: 0, count, path: String::new() });
        }
    }
    out
}

pub fn clean(t: &mut CleanTarget) {
    let _location = data::use_location();
    t.freed = 0;
    t.failed = 0;
    t.file_issues = FileIssues::default();
    t.removed = 0;
    t.fail_samples.clear();
    t.history_backup_failed = false;
    clean_target(t);
    let reason = t.windows_notice().or_else(|| t.file_notice()).unwrap_or_default();
    data::log(&format!("cleaned {} freed {} failed {} {reason}", t.id, t.freed, t.failed));
}

#[expect(clippy::disallowed_methods)]
fn clean_target(t: &mut CleanTarget) {
    if t.id == "usertemp" && !t.scanned { return; }
    if t.volume {
        if t.scan_complete() {
            let receipt = volume::clean(t.bytes).map_err(|e| Issue::Cleanup(e.code())).and_then(|r| r.ok_or(Issue::Changed));
            scan(t);
            if receipt.is_ok() && matches!(t.windows_issue, Some(Issue::Estimate(S_FALSE))) {
                std::thread::sleep(std::time::Duration::from_millis(100));
                scan(t);
            }
            let result = receipt.and_then(|receipt| match t.windows_issue {
                Some(Issue::Estimate(code)) => Err(Issue::Verify(code)),
                _ => receipt.verified(t.bytes),
            });
            match result {
                Ok(bytes) => t.freed = bytes,
                Err(issue) => t.windows_issue = Some(issue),
            }
        }
        t.failed = u64::from(!t.scanned || t.scan_skipped != 0 || t.windows_issue.is_some_and(Issue::failed));
        return;
    }
    if let Some(cache) = &t.delivery {
        if !t.scanned || t.scan_skipped != 0 {
            t.failed = 1;
        } else {
            match cache.clean() {
                Ok(result) => {
                    t.freed = result.freed;
                    t.removed = result.removed;
                    t.failed = result.failed;
                }
                Err(_) => t.failed = 1,
            }
        }
        return;
    }
    if t.recycle {
        let result = with_recycle_items(true, |bytes, ids, items| {
            if !t.recycle_unchanged(bytes, &ids) { return None; }
            Some(delete_recycle_items(&items).unwrap_or(false))
        });
        match result {
            Some(Some(true)) => { t.freed = t.bytes; t.removed = t.count; }
            Some(Some(false)) => {
                t.failed = 1;
                if let Some((bytes, ids)) = with_recycle_items(false, |bytes, ids, _| (bytes, ids)) {
                    let before = (Arc::clone(&t.scanned_files), t.bytes);
                    t.settle_recycle((&before.0, before.1), (&ids, bytes));
                }
            }
            Some(None) if t.scan_complete() => { t.failed = 1; t.file_issues.protected = 1; }
            _ => { t.failed = 1; t.file_issues.unreadable = 1; }
        }
        return;
    }
    let mut plans_to_clean = Vec::new();
    for p in t.reg.iter().filter(|p| reg_path_ok(p)) {
        let Some(plan) = t.scanned_registry.get(p) else { t.failed += 1; continue };
        plans_to_clean.push(plan);
    }
    if !plans_to_clean.is_empty() && super::settings::backups_on() {
        let saved = backed_up_history(plans_to_clean.iter().flat_map(|plan| &plan.keys), |group, text| {
            let key = super::optional(reg_open(&group.path, false))?;
            group.prepare_backup(text, |name| match &key {
                Some(key) => registry::target::query_value(key, name, MAX_CLEAN_VALUE),
                None => Ok(None),
            })
        }, |text| {
            data::with_backup(|dir| {
                if !dir.retained() { return Err(io::Error::other("backup copy failed")); }
                super::regbackup::export_history(text, dir)
            })
        });
        match saved {
            Ok((plan, backup)) => {
                let (done, failed) = plan.clean();
                drop(backup);
                t.removed += done;
                t.failed += failed + plan.skipped;
            }
            Err(_) => {
                t.failed += plans_to_clean.iter().map(|plan| plan.count()).sum::<u64>().max(1);
                t.history_backup_failed = true;
            }
        }
    } else {
        for plan in plans_to_clean {
            let (done, failed) = plan.clean();
            t.removed += done;
            t.failed += failed;
        }
    }
    let stop = AtomicBool::new(false);
    let (plans, refused, skipped) = plans(t, true, &stop);
    t.failed += refused.len() as u64 + skipped;
    if t.id == "usertemp" && plans.is_empty() && t.failed == 0 {
        t.failed = 1;
        t.file_issues.protected = 1;
    }
    t.fail_samples.extend(refused.iter().take(8).map(|r| r.display().to_string()));
    let shortcut = t.shortcuts;
    let walk = walk(&plans, true, &stop, |item, acc: &mut Sweep| {
        let Some(fence) = &plans[item.plan].fence else { return };
        let path = item.entry.path();
        let target = RemovalTarget::File { observed: fsx::FileRevision::of(item.metadata), shortcut };
        match fsx::remove_inside(&path, fence, item.age, target, &t.scanned_files) {
            Removal::Removed(n) => {
                acc.freed = acc.freed.saturating_add(n);
                acc.removed += 1;
                return;
            }
            Removal::Failed(error) => acc.issues.record(&error),
            Removal::Protected => acc.issues.protected += 1,
            Removal::Kept | Removal::Gone => return,
        }
        acc.failed += 1;
        if acc.samples.len() < 8 {
            acc.samples.push(path.display().to_string());
        }
    });
    t.failed += walk.skipped;
    t.file_issues.unreadable = refused.len() as u64 + skipped + walk.skipped;
    for s in walk.tallies {
        t.freed = t.freed.saturating_add(s.freed);
        t.removed += s.removed;
        t.failed += s.failed;
        t.file_issues.in_use += s.issues.in_use;
        t.file_issues.denied += s.issues.denied;
        t.file_issues.protected += s.issues.protected;
        t.fail_samples.extend(s.samples);
    }
    t.fail_samples.truncate(8);
    prune(&plans, walk.dirs, &t.scanned_files);
}

struct EmptyCandidate {
    plan: usize,
    path: PathBuf,
    created: u64,
    age: u64,
}

fn prune(plans: &[Plan], mut dirs: Vec<EmptyCandidate>, scanned: &fsx::ScanSet) {
    dirs.sort_unstable_by_key(|d| Reverse(d.path.as_os_str().len()));
    for d in dirs {
        if let Some(fence) = &plans[d.plan].fence {
            let _ = fsx::remove_inside(&d.path, fence, d.age, RemovalTarget::Directory { created: d.created }, scanned);
        }
    }
}

fn has_reparse_ancestor(dir: &Path) -> bool {
    let Some(full) = fsx::absolute(dir) else { return true };
    let chain: Vec<_> = full.ancestors().take_while(|p| p.parent().is_some()).collect();
    chain.into_iter().rev().any(fsx::is_reparse)
}

fn env_vars(name: &str) -> impl Iterator<Item = String> {
    [std::env::var(name).ok(), super::winenv::var(name)].into_iter().flatten()
}

fn push_keys(out: &mut Vec<String>, p: &Path, min_parts: usize) {
    if fsx::plain_exists(p) != Some(true) {
        return;
    }
    for k in [fsx::norm_key(p), fsx::canonical_key(p)].into_iter().flatten() {
        if k.split('\\').filter(|s| !s.is_empty()).count() >= min_parts { out.push(k); }
    }
}

fn guarded_roots() -> &'static [String] {
    static ROOTS: OnceLock<Vec<String>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut out = Vec::new();
        for name in ["WINDIR", "SystemRoot", "USERPROFILE", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "ProgramData", "LOCALAPPDATA", "APPDATA", "PUBLIC"] {
            for value in env_vars(name) { push_keys(&mut out, Path::new(&value), 0); }
        }
        out.sort();
        out.dedup();
        out
    })
}

fn protected_trees() -> &'static [String] {
    static DIRS: OnceLock<Vec<String>> = OnceLock::new();
    DIRS.get_or_init(|| {
        let mut paths: Vec<PathBuf> = Vec::new();
        for profile in env_vars("USERPROFILE") {
            for n in ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos", "OneDrive", "Favorites", "Contacts", "Links", "Saved Games", "Searches", "3D Objects"] {
                paths.push(Path::new(&profile).join(n));
            }
        }
        for name in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
            if let Ok(v) = std::env::var(name) { paths.push(PathBuf::from(v)); }
        }
        if let Ok(key) = reg_open(SHELL_FOLDERS, false) {
            for n in ["Desktop", "Personal", "My Pictures", "My Music", "My Video", "Favorites", "{374DE290-123F-4565-9164-39C4925E467B}"] {
                if let Ok(v) = key.get_value::<String, _>(n) { paths.push(PathBuf::from(fsx::expand_env(&v))); }
            }
        }
        let mut out = Vec::new();
        for p in &paths { push_keys(&mut out, p, 2); }
        out.extend(super::winenv::program_dirs().iter().filter_map(|p| fsx::norm_key(p)));
        out.sort();
        out.dedup();
        out
    })
}

fn deep_enough(key: &str) -> bool {
    let mut parts = key.split('\\').filter(|s| !s.is_empty());
    parts.nth(1).is_some_and(|name| parts.next().is_some() || name.eq_ignore_ascii_case("temp") || name.eq_ignore_ascii_case("tmp"))
}

pub fn is_safe(dir: &Path, mask: &str) -> bool {
    if !broad(&Mask::new(mask)) {
        return true;
    }
    if !dir.is_absolute() || !fsx::local_drive_path(&dir.to_string_lossy()) {
        return false;
    }
    let (Some(key), Some(canon)) = (fsx::norm_key(dir), fsx::canonical_key(dir)) else { return false };
    [key, canon].iter().all(|k| {
        !k.starts_with("\\\\")
            && deep_enough(k)
            && !guarded_roots().contains(k)
            && !protected_trees().iter().any(|p| p == k || fsx::key_within(k, p))
    })
}

pub fn worker_count() -> usize {
    super::cpu::io_threads()
}

struct Queue {
    jobs: Vec<(usize, PathBuf)>,
    busy: usize,
    idle: usize,
}

struct Match<'a> {
    plan: usize,
    dir: &'a Path,
    entry: &'a fs::DirEntry,
    metadata: &'a fs::Metadata,
    age: u64,
}

struct Walk<'a, A, F> {
    plans: &'a [Plan],
    visit: &'a F,
    stop: &'a AtomicBool,
    queue: Mutex<Queue>,
    ready: Condvar,
    results: Mutex<Vec<A>>,
    dirs: Option<Mutex<Vec<EmptyCandidate>>>,
    skipped: AtomicU64,
}

struct Slot;

impl Drop for Slot {
    fn drop(&mut self) {
        WALKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn reserve_walker(cleaning: bool) -> Option<Slot> {
    let cap = if cleaning { super::cpu::io_threads() * 2 } else { super::cpu::io_threads().min(SCAN_WORKERS) };
    WALKERS.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < cap).then_some(n + 1)).ok().map(|_| Slot)
}

struct WalkResult<A> {
    tallies: Vec<A>,
    dirs: Vec<EmptyCandidate>,
    skipped: u64,
}

fn walk<A, F>(plans: &[Plan], keep_dirs: bool, stop: &AtomicBool, visit: F) -> WalkResult<A>
where
    A: Default + Send,
    F: Fn(Match<'_>, &mut A) + Sync,
{
    if plans.is_empty() || stop.load(Ordering::Relaxed) {
        return WalkResult { tallies: Vec::new(), dirs: Vec::new(), skipped: 0 };
    }
    let jobs = plans.iter().enumerate().rev().map(|(i, p)| (i, p.root.clone())).collect();
    let w = Walk {
        plans,
        visit: &visit,
        stop,
        queue: Mutex::new(Queue { jobs, busy: 0, idle: 0 }),
        ready: Condvar::new(),
        results: Mutex::new(Vec::new()),
        dirs: keep_dirs.then(|| Mutex::new(Vec::new())),
        skipped: AtomicU64::new(0),
    };
    super::pool::scope(|s| work(&w, s));
    WalkResult {
        tallies: w.results.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner),
        dirs: w.dirs.map(|dirs| dirs.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)).unwrap_or_default(),
        skipped: w.skipped.into_inner(),
    }
}

fn work<'scope, 'env, A, F>(w: &'env Walk<'env, A, F>, s: &'scope Scope<'scope, 'env>)
where
    A: Default + Send,
    F: Fn(Match<'_>, &mut A) + Sync,
{
    let mut acc = A::default();
    let mut sub = Vec::new();
    loop {
        let (plan, dir) = {
            let mut q = w.queue.locked();
            loop {
                let canceled = w.stop.load(Ordering::Relaxed);
                if !canceled && let Some(job) = q.jobs.pop() {
                    q.busy += 1;
                    break job;
                }
                if canceled || q.busy == 0 {
                    q.jobs.clear();
                    drop(q);
                    w.ready.notify_all();
                    w.results.locked().push(acc);
                    return;
                }
                q.idle += 1;
                q = w.ready.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
                q.idle -= 1;
            }
        };
        let outcome = if w.stop.load(Ordering::Relaxed) { Ok(0) } else { std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| list(&w.plans[plan], plan, &dir, &mut sub, &mut acc, w.stop, w.visit))) };
        let grow = {
            let mut q = w.queue.locked();
            q.busy -= 1;
            if outcome.is_err() {
                w.stop.store(true, Ordering::Relaxed);
            }
            if w.stop.load(Ordering::Relaxed) {
                q.jobs.clear();
                sub.clear();
                w.ready.notify_all();
                None
            } else {
                let added = !sub.is_empty();
                let current = &w.plans[plan];
                if added && let Some(dirs) = &w.dirs && !current.only_broken && let Some(age) = prune_age(&current.rules) {
                    dirs.locked().extend(sub.iter().map(|(path, created)| EmptyCandidate {
                        plan, path: path.clone(), created: *created, age,
                    }));
                }
                q.jobs.extend(sub.drain(..).map(|(path, _)| (plan, path)));
                if added || (q.busy == 0 && q.jobs.is_empty()) {
                    w.ready.notify_all();
                }
                if q.jobs.len() > q.idle + 1 { reserve_walker(current.fence.is_some()) } else { None }
            }
        };
        match outcome {
            Ok(skipped) if skipped > 0 => { w.skipped.fetch_add(skipped, Ordering::Relaxed); }
            Err(payload) => std::panic::resume_unwind(payload),
            _ => {}
        }
        if let Some(slot) = grow {
            s.spawn(move || {
                let _slot = slot;
                crate::engine::cpu::urgent();
                work(w, s);
            });
        }
    }
}

fn list<A, F>(p: &Plan, plan: usize, dir: &Path, sub: &mut Vec<(PathBuf, u64)>, acc: &mut A, stop: &AtomicBool, visit: &F) -> u64
where
    F: Fn(Match<'_>, &mut A),
{
    let nested = dir != p.root;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if nested && vanished(&error, dir) => return 0,
        Err(_) => return 1,
    };
    let recurse = p.rules.iter().any(|rule| rule.recurse);
    let mut skipped = 0;
    for entry in entries {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok((entry, meta)) = entry.and_then(|entry| entry.metadata().map(|metadata| (entry, metadata))) else {
            skipped += 1;
            continue;
        };
        if fsx::attrs_reparse(meta.file_attributes()) || fsx::attrs_cloud(meta.file_attributes()) {
            continue;
        }
        if meta.is_dir() {
            if recurse {
                let path = entry.path();
                if !data::is_own(&path) && !(p.keep_dir)(&path) {
                    sub.push((path, meta.creation_time()));
                }
            }
        } else if meta.is_file() && let Some(age) = p.file_age(&entry, &meta, nested) {
            visit(Match { plan, dir, entry: &entry, metadata: &meta, age }, acc);
        }
    }
    skipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_recycle_scan_is_distinct_from_an_empty_bin() {
        let mut target = CleanTarget { recycle: true, selected: true, ..Default::default() };
        let stop = AtomicBool::new(false);
        target.set_recycle_result(Some((10, fsx::ScanSet::from([blake3::hash(b"file")]))));
        target.set_recycle_result(None);
        assert!(!target.scanned && target.scan_skipped > 0 && target.refresh_before_confirm());
        assert!(!target.can_inspect(true) && !target.recycle_unchanged(0, &fsx::ScanSet::new()));
        assert!(details_until(&target, &stop).rows.is_empty());
        target.set_recycle_result(Some((0, fsx::ScanSet::new())));
        assert!(target.scan_complete() && target.can_inspect(false) && !target.refresh_before_confirm());
        assert!(target.recycle_unchanged(0, &fsx::ScanSet::new()));
        assert_eq!(details_until(&target, &stop).rows.len(), 1);
    }

    #[test]
    fn backup_warning_survives_cleanup_summary_but_not_new_analysis() {
        let mut target = CleanTarget { history_backup_failed: true, failed: 1, ..Default::default() };
        rescan_after_clean(&mut target);
        assert!(target.file_notice().is_some_and(|s| s.contains("backup")) && target.failed == 1);
        scan(&mut target);
        assert!(target.file_notice().is_none() && target.failed == 0);
    }

    #[test]
    fn summary_selection_and_inspection_share_access_and_scan_state() {
        use crate::clean_run::{SelectionTotals, selected};
        for state in 0..32 {
            let admin = state & 1 != 0;
            let target = CleanTarget {
                selected: state & 2 != 0, needs_admin: state & 4 != 0,
                scanned: state & 8 != 0, scan_skipped: (state >> 4) & 1,
                count: 2, bytes: 17, recycle: true,
                scanned_files: Arc::new(fsx::ScanSet::from([blake3::hash(b"A"), blake3::hash(b"B")])),
                ..Default::default()
            };
            let allowed = admin || !target.needs_admin;
            let included = allowed && target.selected;
            let complete = target.scanned && target.scan_skipped == 0;
            assert_eq!(target.can_inspect(admin), allowed && target.scanned);
            let same = fsx::ScanSet::from([blake3::hash(b"B"), blake3::hash(b"A")]);
            let replaced = fsx::ScanSet::from([blake3::hash(b"A"), blake3::hash(b"C")]);
            assert_eq!(target.recycle_unchanged(17, &same), complete);
            assert!(!target.recycle_unchanged(17, &replaced));
            assert!(!target.recycle_unchanged(18, &same));
            assert_eq!(target.refresh_before_confirm(), !complete);
            let targets = [target];
            let totals = SelectionTotals::collect(&targets, admin);
            assert_eq!(selected(&targets, admin).len(), usize::from(included));
            assert_eq!(totals.categories, usize::from(included));
            assert_eq!(totals.complete, !included || complete);
            assert_eq!(totals.bytes, if included && targets[0].scanned { 17 } else { 0 });
        }
    }

    #[test]
    fn registry_history_requires_a_verified_backup_of_each_deleted_value() {
        let value = (3, vec![3, 4, 5]);
        let group = RegistryValues {
            path: EXPLORER_KEYS[0].to_owned(),
            values: ["unchanged", "gone", "edited"].map(|name| (name.into(), value_revision(&value))).into(),
        };
        let prepare = |group: &RegistryValues, text: &mut String| group.prepare_backup(text, |name| Ok(match name {
            "gone" => None,
            "edited" => Some((3, vec![0])),
            _ => Some(value.clone()),
        }));
        for status in [data::BackupStatus::Unconfirmed, data::BackupStatus::NotKept] {
            assert!(backed_up_history([&group].into_iter(), prepare, |_| Ok(((), status))).is_err());
        }
        assert!(backed_up_history([&group].into_iter(), prepare, |_| Err::<((), _), _>(io::Error::other("full"))).is_err());
        let (plan, held) = backed_up_history([&group].into_iter(), prepare, |text| {
            assert!(text.contains("unchanged") && !text.contains("gone") && !text.contains("edited"));
            super::super::backups::check_history(text.as_bytes())?;
            Ok(((), data::BackupStatus::Saved))
        }).unwrap();
        assert!(held.is_some());
        assert_eq!((plan.count(), plan.skipped), (1, 1));
        for bad in ["\\sub\nname", "\\[unsafe]", "\\..", "|other"] {
            assert!(!history_key(&format!("{}{bad}", group.path)));
        }
        let mut removed = Vec::new();
        assert_eq!(plan.keys[0].apply(|_| Ok(Some((3, vec![9]))), |n| { removed.push(n.to_string()); Ok(()) }), (0, 1));
        assert!(removed.is_empty());
    }

    #[test]
    fn registry_cleanup_only_removes_unchanged_scanned_values() {
        let old = (1, vec![1, 2]);
        let values = ["same", "edited", "type", "gone", "locked", "denied"].into_iter()
            .map(|name| (name.into(), value_revision(&old))).collect();
        let group = RegistryValues { path: "test".into(), values };
        let live = HashMap::from([
            ("same", old.clone()), ("edited", (1, vec![1, 3])), ("type", (2, vec![1, 2])),
            ("new", old.clone()), ("denied", old),
        ]);
        let mut deleted = Vec::new();
        let result = group.apply(
            |name| if name == "locked" { Err(io::Error::other("locked")) } else { Ok(live.get(name).cloned()) },
            |name| {
                if name == "denied" { return Err(io::Error::other("denied")); }
                deleted.push(name.to_owned());
                Ok(())
            },
        );
        assert_eq!(result, (1, 4));
        assert_eq!(deleted, ["same"]);
        let mut target = CleanTarget::default();
        target.reg.push(EXPLORER_KEYS[0].into());
        assert!(target.refresh_before_confirm());
    }

    #[test]
    fn registry_details_count_only_readable_unchanged_entries() {
        let old = (1, vec![9]);
        let values = ["same", "gone", "type", "edited", "unreadable"].into_iter()
            .map(|name| (name.into(), value_revision(&old))).collect();
        let group = RegistryValues { path: "test".into(), values };
        let read = |name: &str| match name {
            "same" | "new" => Ok(Some(old.clone())),
            "gone" => Ok(None),
            "type" => Ok(Some((2, vec![9]))),
            "edited" => Ok(Some((1, vec![8]))),
            _ => Err(io::Error::other("locked")),
        };
        assert_eq!(group.matching_count(read, &AtomicBool::new(false)), (1, true));
        assert_eq!(group.matching_count(read, &AtomicBool::new(true)), (0, false));
    }

    #[test]
    fn unreadable_details_are_distinct_from_empty_registry_results() {
        let stop = AtomicBool::new(false);
        let group = RegistryValues { path: "test".into(), values: vec![("item".into(), value_revision(&(1, vec![1])))] };
        assert_eq!(group.matching_count(|_| Ok(None), &stop), (0, false));
        assert_eq!(group.matching_count(|_| Err(io::ErrorKind::PermissionDenied.into()), &stop), (0, true));
        assert_eq!(RegistryPlan { keys: vec![], skipped: 1 }.current_count(&stop), (0, true));
    }

    #[test]
    fn guarded_temp_folder_preserves_files_and_reports_incomplete() -> io::Result<()> {
        let name = format!("wisping-scan-{}", std::process::id());
        let base = PathBuf::from(fsx::expand_env("%TEMP%")).join(&name);
        let folder = base.join("CacheFolder");
        let marker = folder.join("example.tmp");
        let data_dir = base.join("data");
        fs::create_dir(&base)?;
        fs::create_dir(&folder)?;
        fs::create_dir(&data_dir)?;
        fs::write(&marker, b"qa-fixture")?;
        data::with_test_root(&data_dir, || {
            let mut t = CleanTarget { id: "usertemp".into(), selected: true, ..Default::default() };
            let pattern = format!(r"%TEMP%\{name}\CacheFolder");
            assert_eq!(fsx::expand_dirs(&pattern), (vec![folder.clone()], Vec::new()));
            t.add(pattern, "*", true, 0);
            scan(&mut t);
            assert_eq!((t.scanned, t.scan_skipped, t.count), (false, 1, 0));
            clean_target(&mut t);
            assert_eq!(fs::read(&marker)?, b"qa-fixture");
            t.sources[0].dir = folder.to_str().unwrap().to_owned();
            scan(&mut t);
            assert!(t.scan_complete() && t.file_notice().is_none());
            assert_eq!((t.count, t.bytes), (1, 10));
            Ok(())
        })?;
        fs::remove_file(marker)?;
        fs::remove_dir(folder)?;
        fs::remove_dir(data_dir)?;
        fs::remove_dir(base)
    }

    #[test]
    fn a_linked_or_closed_cache_folder_is_reported_once_and_left_alone() -> io::Result<()> {
        let folder = std::env::current_exe()?.parent().unwrap().with_file_name(format!("unreachable-test-{}", std::process::id()));
        let [cache, link, closed, cloud, missing, data_dir] = ["cache", "link", "closed", "cloud", "missing", "data"].map(|name| folder.join(name));
        for dir in [&cache.join("sub"), &closed, &cloud, &data_dir] { fs::create_dir_all(dir)?; }
        let kept = [cache.join("a.tmp"), cache.join("sub").join("b.tmp"), closed.join("c.tmp"), cloud.join("d.tmp")];
        for file in &kept { fs::write(file, b"kept")?; }
        let access = |option: &str| sys::hidden("icacls.exe").arg(&closed).arg(option).output().is_ok_and(|output| output.status.success());
        assert!(sys::hidden("cmd.exe").args(["/d", "/c", "mklink", "/J"]).args([&link, &cache]).output()?.status.success());
        assert!(access("/inheritance:r"));
        fsx::mark_as_cloud_folder(&cloud)?;
        data::with_test_root(&data_dir, || {
            for (dir, skipped) in [(&link, 1), (&closed, 1), (&cloud, 0), (&missing, 0)] {
                for patterns in [&[""][..], &["*"], &["", "sub", "*"]] {
                    let mut t = CleanTarget { id: "optional".into(), selected: true, ..Default::default() };
                    for pattern in patterns { t.add(dir.join(pattern).to_str().unwrap().trim_end_matches('\\'), "*", true, 0); }
                    scan(&mut t);
                    assert_eq!((t.scanned, t.scan_skipped, t.count), (true, skipped, 0), "{} {patterns:?}", dir.display());
                    clean_target(&mut t);
                    assert_eq!((t.failed, t.removed), (skipped, 0), "{} {patterns:?}", dir.display());
                }
            }
            Ok(())
        })?;
        assert!(access("/reset"));
        assert!(kept.iter().all(|file| fs::read(file).is_ok_and(|text| text == b"kept")));
        fs::remove_dir(link)?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn store_app_caches_follow_the_package_name_only() {
        let targets = targets();
        let sources = &targets.iter().find(|target| target.id == "appcache").unwrap().sources;
        let covered = |name: &str| sources.iter().filter_map(|source| source.dir.split_once("\\Packages\\")).any(|(_, rest)| Mask::new(rest.split('\\').next().unwrap()).matches(name.as_ref()));
        for name in ["MSTeams_8wekyb3d8bbwe", "MSTeams_other", "SpotifyAB.SpotifyMusic_zpdnekdrzrea0", "SpotifyAB.SpotifyMusic_other"] { assert!(covered(name), "{name}"); }
        for name in ["MicrosoftTeams_8wekyb3d8bbwe", "SpotifyAB.Other_zpdnekdrzrea0"] { assert!(!covered(name), "{name}"); }
    }

    #[test]
    fn skipped_temp_is_unavailable_and_cannot_be_cleaned() {
        assert!(temp_named("%TEMP%", Path::new(r"C:\User\Temp")));
        assert!(temp_named("%TMP%", Path::new(r"C:\Tmp\1")));
        assert!(!temp_named("%TEMP%", Path::new(r"C:\User\CacheFolder")));
        let mut t = CleanTarget { id: "usertemp".into(), selected: true, ..Default::default() };
        t.add("invalid:temp", "*", true, 24);
        scan(&mut t);
        assert!(!t.scanned && t.scan_skipped == 1 && t.file_notice().is_some());
        assert!(!t.can_inspect(false) && !t.scan_complete());
        let total = crate::clean_run::SelectionTotals::collect(std::slice::from_ref(&t), false);
        assert!(!total.complete && total.ready == 0);
        clean_target(&mut t);
        assert_eq!((t.removed, t.freed, t.failed), (0, 0, 0));
        t.id = "optional".into();
        scan(&mut t);
        assert!(t.scan_complete() && t.file_notice().is_none());
    }

    #[test]
    fn temp_cleanup_leaves_recoverable_recordings_out_of_analysis_and_deletion() -> io::Result<()> {
        use std::os::windows::fs::FileTimesExt;
        use std::time::{Duration, SystemTime};

        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("recording-test-{}", std::process::id()));
        let folder = root.join("Temp");
        let data_dir = root.join("data");
        let path = folder.to_str().unwrap();
        assert!(!path.contains('%'));
        fs::create_dir(&root)?;
        fs::create_dir(&folder)?;
        fs::create_dir(&data_dir)?;
        let keep = [
            "snipping-kept-123-1.gif", "snipping-kept-123-2.webp", "snipping-kept-123-3.mp4",
            "snipping-rec-123-4.gif.part", "snipping-rec-123-5.webp.part", "snipping-rec-123-6.mp4.part",
            "snipping-rec-123-6.mp4.first", "snipping-rec-123-6.mp4.frames", "snipping-rec-123-6.mp4.prefix",
            "snipping-rec-123-6.mp4.mux", "snipping-rec-123-6.mp4.recover-lock",
            "snipping-rec-123-4.gif.recover-lock", "snipping-rec-123-5.webp.recover-lock",
            "snipping-kept-4294967295-340282366920938463463374607431768211455.mp4",
            "snipping-kept-123-1.gif.discard", "snipping-kept-123-2.webp.discard", "snipping-kept-123-3.mp4.discard",
            "snipping-rec-123-4.gif.part.discard", "snipping-rec-123-5.webp.part.discard", "snipping-rec-123-6.mp4.part.discard",
        ];
        let remove = [
            "old.tmp", "snipping-estimate-123-1.gif", "snipping-rec-123-notes.gif.part", "snipping-kept-123-1.mp4.bak",
            "snipping-rec-+123-1.gif.part", "snipping-rec-123-+1.mp4.part", "snipping-kept-4294967296-1.gif",
            "snipping-rec-123-6.mp4.first.discard", "snipping-rec-123-6.mp4.recover-lock.discard",
            "snipping-kept-123-1.gif.discard.discard", "snipping-kept-123-1.mp4.bak.discard",
        ];
        data::with_test_root(&data_dir, || {
            for (id, age) in [("usertemp", 24), ("wintemp", 0)] {
                let mut t = CleanTarget { id: id.into(), ..Default::default() };
                t.add(path, "*", true, age);
                let stamp = SystemTime::now() - Duration::from_secs((age + 1) * 3600);
                for name in keep.into_iter().chain(remove) {
                    let mut file = fs::File::create_new(folder.join(name))?;
                    std::io::Write::write_all(&mut file, name.as_bytes())?;
                    file.set_times(fs::FileTimes::new().set_created(stamp).set_modified(stamp))?;
                }
                scan(&mut t);
                let details = details_until(&t, &AtomicBool::new(false));
                clean_target(&mut t);
                for name in keep {
                    assert_eq!(fs::read(folder.join(name))?, name.as_bytes());
                    fs::remove_file(folder.join(name))?;
                }
                assert!(t.scan_complete());
                assert_eq!((t.count, t.removed, t.failed), (remove.len() as u64, remove.len() as u64, 0));
                assert_eq!(details.rows.len(), remove.len());
                assert!(details.rows.iter().all(|row| remove.contains(&row.name.as_str())));
                assert!(remove.iter().all(|name| !folder.join(name).exists()));
            }
            Ok(())
        })?;
        fs::remove_dir(folder)?;
        fs::remove_dir(data_dir)?;
        fs::remove_dir(root)
    }

    #[test]
    fn cleanup_keeps_conversations_named_sessions_and_sign_ins() -> io::Result<()> {
        let targets = targets();
        let sources = |id: &str| &targets.iter().find(|target| target.id == id).unwrap().sources;
        let covered = |id: &str, folder: &str, name: &str| sources(id).iter().any(|source| {
            let dir = source.dir.to_lowercase();
            let folder = folder.to_lowercase();
            (folder == dir || source.recurse && fsx::key_within(&folder, &dir)) && Mask::new(&source.mask).matches(name.as_ref())
        });
        assert!(targets.iter().flat_map(|target| &target.sources).all(|source| !source.dir.to_lowercase().contains(".gemini")));
        let vivaldi = "%LOCALAPPDATA%\\Vivaldi\\User Data\\*\\Sessions";
        for name in ["Session_13400000000000000", "Tabs_13400000000000000", "Apps_13400000000000000"] { assert!(covered("sessions", vivaldi, name)); }
        for name in ["sessions.json", "20261223120000.bin"] { assert!(!covered("sessions", vivaldi, name)); }
        for id in ["cookies", "history", "sessions"] {
            assert!(sources(id).iter().any(|source| source.dir.starts_with("%APPDATA%\\Opera Software\\Opera Stable\\Default")));
        }
        let steam = "%LOCALAPPDATA%\\Steam\\htmlcache\\Default";
        assert!(covered("steam", &format!("{steam}\\Cache\\Cache_Data"), "data_0"));
        for folder in ["Network", "Local Storage\\leveldb"] { assert!(!covered("steam", &format!("{steam}\\{folder}"), "Cookies")); }
        assert!(!covered("steam", steam, "Login Data"));
        assert!(covered("logs", "%PROGRAMDATA%\\USOShared\\Logs\\System", "a.etl"));
        assert!(sources("drivershader").iter().any(|source| source.dir == "%USERPROFILE%\\AppData\\LocalLow\\NVIDIA\\DXCache"));

        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("recent-test-{}", std::process::id()));
        fs::create_dir(&root)?;
        let names = ["f01b4d95cf55d32a.automaticDestinations-ms", "5f7b5f1e01b83767.automaticDestinations-ms"];
        for name in names { fs::write(root.join(name), b"list")?; }
        let mut target = CleanTarget { id: "recent".into(), ..Default::default() };
        target.add(root.to_str().unwrap(), "*", false, 0);
        data::with_temp_root(|| { scan(&mut target); clean_target(&mut target); });
        assert_eq!((target.removed, target.failed), (1, 0));
        assert!(root.join(names[0]).exists() && !root.join(names[1]).exists());
        fs::remove_file(root.join(names[0]))?;
        fs::remove_dir(root)
    }

    #[test]
    fn a_partial_recycle_clean_reports_what_was_removed() {
        let set = |names: &[&str]| names.iter().map(|name| blake3::hash(name.as_bytes())).collect::<fsx::ScanSet>();
        let before = set(&["a", "b", "c"]);
        for (left, bytes, failed, expected) in [
            (set(&["c"]), 4, 1, (2, 6, 1)), (set(&["b", "c"]), 7, 1, (1, 3, 2)), (set(&[]), 0, 1, (3, 10, 1)),
            (set(&["new"]), 5, 0, (3, 10, 0)), (set(&["a", "b", "c", "new"]), 12, 1, (0, 0, 3)),
        ] {
            let mut target = CleanTarget { recycle: true, failed, ..Default::default() };
            for _ in 0..2 {
                target.settle_recycle((&before, 10), (&left, bytes));
                assert_eq!((target.removed, target.freed, target.failed), expected);
            }
        }
    }

    #[test]
    fn web_and_store_caches_keep_attachments_and_recordings() -> io::Result<()> {
        let targets = targets();
        let web: Vec<_> = targets.iter().find(|target| target.id == "iecache").unwrap().sources.iter().map(|source| source.dir.as_str()).collect();
        assert_eq!(web, ["%LOCALAPPDATA%\\Microsoft\\Windows\\INetCache\\IE", "%LOCALAPPDATA%\\Microsoft\\Windows\\INetCache\\Low"]);
        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("content-test-{}", std::process::id()));
        let kept = [
            root.join("Office_1\\INetCache\\Content.Outlook\\A1B2\\contract.docx"),
            root.join("Microsoft.ScreenSketch_8wekyb3d8bbwe\\TempState\\Recordings\\clip.mp4"),
        ];
        let removed = [root.join("Office_1\\INetCache\\X1\\page.htm"), root.join("Other_1\\TempState\\Recordings\\clip.tmp")];
        for path in kept.iter().chain(&removed) {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"data")?;
        }
        let mut target = CleanTarget { id: "storeapps".into(), ..Default::default() };
        for folder in ["INetCache", "TempState"] { target.add(format!("{}\\*\\{folder}", root.display()), "*", true, 0); }
        data::with_temp_root(|| { scan(&mut target); clean_target(&mut target); });
        assert_eq!((target.count, target.bytes, target.removed, target.failed), (2, 8, 2, 0));
        assert!(kept.iter().all(|path| path.exists()) && !removed.iter().any(|path| path.exists()));
        fs::remove_dir_all(root)
    }

    #[test]
    fn names_windows_cannot_open_are_reported() -> io::Result<()> {
        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("dot-test-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let raw = |name: &str| PathBuf::from(format!("\\\\?\\{}\\{name}", root.display()));
        let mut target = CleanTarget { id: "test".into(), sources: vec![Source::new(root.to_string_lossy(), "*", true, 0)], ..CleanTarget::default() };
        fs::write(root.join("plain"), b"x")?;
        data::with_temp_root(|| measure(&mut target));
        assert_eq!((target.count, target.scan_skipped), (1, 0));
        fs::write(raw("a."), b"x")?;
        fs::create_dir(raw("sub."))?;
        let mut target = CleanTarget { id: "test".into(), sources: target.sources, ..CleanTarget::default() };
        data::with_temp_root(|| measure(&mut target));
        let seen = (target.count, target.scan_skipped);
        fs::remove_file(raw("a."))?;
        fs::remove_dir(raw("sub."))?;
        fs::remove_dir_all(&root)?;
        assert_eq!(seen, (1, 2));
        Ok(())
    }

    #[test]
    fn a_skipped_temp_folder_is_named_beside_other_issues() {
        let folder = Some(Path::new("D:\\Temp"));
        assert_eq!(with_skipped_temp(None, None), None);
        assert_eq!(with_skipped_temp(Some("2 in use".into()), None).as_deref(), Some("2 in use"));
        assert_eq!(with_skipped_temp(None, folder).as_deref(), Some("D:\\Temp is cleaned only without administrator rights."));
        assert_eq!(with_skipped_temp(Some("2 in use".into()), folder).as_deref(), Some("2 in use. D:\\Temp is cleaned only without administrator rights."));
    }

    #[test]
    fn items_that_vanish_during_a_scan_are_not_unreadable() -> io::Result<()> {
        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("vanish-test-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let plan = Plan { root: root.clone(), rules: Vec::new(), only_broken: false, keep: None, keep_dir: user_content_dir, fence: None, _pin: None };
        let read = |dir: &Path| list(&plan, 0, dir, &mut Vec::new(), &mut (), &AtomicBool::new(false), &|_: Match<'_>, _: &mut ()| {});
        assert_eq!((read(&root), read(&root.join("gone"))), (0, 0));
        assert_eq!(fsx::observe_file(&root.join("gone.tmp"), 0).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::write(root.join("file"), b"x")?;
        assert_eq!(read(&root.join("file")), 1);
        fs::remove_dir_all(&root)?;
        assert_eq!(read(&root), 1);
        Ok(())
    }

    #[test]
    fn scans_leave_out_linked_files_and_measure_files_being_written() -> io::Result<()> {
        use std::io::Write;
        let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("link-test-{}", std::process::id()));
        let cache = root.join("cache");
        fs::create_dir_all(&cache)?;
        fs::write(cache.join("linked"), vec![0; 1000])?;
        fs::hard_link(cache.join("linked"), root.join("copy"))?;
        fs::write(cache.join("plain"), vec![0; 10])?;
        let mut writer = fs::File::create(cache.join("open"))?;
        writer.write_all(&[0; 500])?;
        let mut target = CleanTarget { id: "devcache".into(), ..Default::default() };
        target.add(cache.to_str().unwrap(), "*", true, 0);
        data::with_temp_root(|| scan(&mut target));
        assert!(target.scan_complete());
        assert_eq!((target.count, target.bytes), (2, 510));
        data::with_temp_root(|| clean_target(&mut target));
        assert_eq!((target.removed, target.freed, target.failed, target.in_use()), (1, 10, 1, 1));
        drop(writer);
        assert!(cache.join("linked").exists());
        fs::remove_dir_all(root)
    }

    #[test]
    fn details_exclude_new_or_edited_files() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("detail-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let original = folder.join("original.tmp");
        let new = folder.join("new.tmp");
        fs::write(&original, b"old")?;
        let scanned = fsx::ScanSet::from([fsx::observe_file(&original, 0)?.unwrap().0]);
        assert_eq!(size_in_scan(&original, 0, &scanned), Some(3));
        assert_eq!(size_in_scan(&original, 24, &scanned), None);
        fs::write(&original, b"updated")?;
        fs::write(&new, b"old")?;
        assert_eq!(size_in_scan(&original, 0, &scanned), None);
        assert_eq!(size_in_scan(&new, 0, &scanned), None);
        fs::remove_file(original)?;
        fs::remove_file(new)?;
        fs::remove_dir(folder)
    }
}
