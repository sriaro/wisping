use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, S_FALSE, WIN32_ERROR};
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHQUERYRBINFO, SHQueryRecycleBinW};
use windows::core::PCWSTR;

use winreg::RegKey;
use winreg::enums::*;

use super::data;
use super::delivery;
use super::fsx::{self, Fence, Mask, Removal, RemovalTarget};
use super::lock::LockExt;
use super::pool::Scope;
use super::registry;
use super::volume::{Handler, Issue};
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
    volume: Option<Handler>,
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
    pub scan_generation: u64,
}

impl CleanTarget {
    pub fn available(&self, admin: bool) -> bool { admin || !self.needs_admin }

    pub fn selected_for(&self, admin: bool) -> bool { self.selected && self.available(admin) }

    pub fn scan_complete(&self) -> bool { self.scanned && self.scan_skipped == 0 }

    pub fn windows_estimate(&self) -> bool {
        self.volume.is_some()
    }

    pub fn on_demand(&self) -> bool {
        self.volume == Some(Handler::Updates)
    }

    pub fn admin_estimate(&self) -> bool {
        self.volume.is_some_and(Handler::needs_admin)
    }

    pub fn refresh_before_confirm(&self) -> bool {
        (!self.scanned && (!self.sources.is_empty() || !self.reg.is_empty()))
            || (self.recycle && !self.scan_complete())
            || (self.admin_estimate() && (!self.on_demand() || !self.scanned || self.bytes == 0))
    }

    fn recycle_unchanged(&self, current: Option<(u64, u64)>) -> bool {
        self.recycle && self.scan_complete() && current == Some((self.bytes, self.count))
    }

    pub fn windows_notice(&self) -> Option<String> {
        self.windows_issue.map(Issue::message)
    }

    pub fn in_use(&self) -> u64 { self.file_issues.in_use }

    pub fn file_notice(&self) -> Option<String> {
        if self.recycle && self.file_issues.protected > 0 {
            return Some("Contents changed. Review and try again.".into());
        }
        self.file_issues.describe(self.failed)
    }

    pub fn can_inspect(&self, admin: bool) -> bool {
        (self.scanned || self.on_demand()) && self.available(admin)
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
    ($t:expr, volume($handler:ident)) => { $t.volume = Some(Handler::$handler); };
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

const OPERA_ROOTS: [&str; 2] = ["@A\\Opera Software\\Opera Stable", "@A\\Opera Software\\Opera GX Stable"];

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
        "recent" | "shortcuts" | "directx" | "drivershader" | "updatecleanup" | "defenderfiles" | "wu" | "logs" | "history" | "cookies" | "sessions" | "iedata" | "explorer" | "wintools" | "rdp" | "winrar" | "steam" | "prefetch" | "aicli" | "aimodelcache" | "devcache" | "office" | "adobe" => 1,
        _ => 0,
    }
}

const APP_ROOTS: [&str; 13] = [
    "@A\\Code", "@A\\discord", "@A\\Microsoft\\Teams",
    "@L\\Packages\\MSTeams_8wekyb3d8bbwe\\LocalCache\\Microsoft\\MSTeams\\EBWebView\\*",
    "@A\\Slack", "@L\\Spotify\\Browser",
    "@L\\Packages\\SpotifyAB.SpotifyMusic_zpdnekdrzrea0\\LocalCache\\Spotify\\Browser",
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
            !full.contains('%') && fsx::local_drive_path(&full) && !fsx::is_protected(&full)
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
        if target.on_demand() || target.is_delivery() {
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

const AI_APP_CACHES: [&str; 15] = [
    "Cache", "Code Cache", "GPUCache", "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache",
    "GrShaderCache", "ShaderCache", "GPUPersistentCache", "CachedData", "CachedExtensionVSIXs",
    "Service Worker\\CacheStorage", "Service Worker\\ScriptCache", "logs", "Crashpad\\reports",
];

pub fn targets() -> Vec<CleanTarget> {
    let mut targets = Vec::new();
    define_targets!(&mut targets;
        ("usertemp", false, true) => [add("%TEMP%", "*", true, 24)];
        ("wintemp", true, true) => [add("@W\\Temp", "*", true, 24)];
        ("thumb", false, true) => [volume(Thumbnails)];
        ("recent", false, false) => [add("@A\\Microsoft\\Windows\\Recent", "*.lnk", false, 0), add("@A\\Microsoft\\Windows\\Recent\\AutomaticDestinations", "*", false, 0), add("@A\\Microsoft\\Windows\\Recent\\CustomDestinations", "*", false, 0)];
        ("crash", false, true) => [add("@L\\CrashDumps", "*", true, 0), add("@L\\Microsoft\\Windows\\WER\\ReportArchive", "*", true, 0), add("@L\\Microsoft\\Windows\\WER\\ReportQueue", "*", true, 0), admin("@P\\Microsoft\\Windows\\WER\\ReportArchive", "*", true, 0), admin("@P\\Microsoft\\Windows\\WER\\ReportQueue", "*", true, 0), admin("@W\\Minidump", "*", true, 0), admin("@W", "MEMORY.DMP", false, 0)];
        ("updatecleanup", true, false) => [volume(Updates)];
        ("wu", true, false) => [add("@W\\SoftwareDistribution\\Download", "*", true, 24)];
        ("do", true, true) => [delivery()];
        ("logs", true, false) => [add("@W\\Logs\\CBS", "*.log", false, 24), add("@W\\Logs\\DISM", "*.log", false, 24), add("@W\\Logs\\WindowsUpdate", "*.etl", false, 24), add("@P\\USOShared\\Logs", "*.etl", false, 24)];
        ("iecache", false, true) => [add("@L\\Microsoft\\Windows\\INetCache", "*", true, 24)];
        ("storeapps", false, false) => [add("@L\\Packages\\*\\AC\\INetCache", "*", true, 0), add("@L\\Packages\\*\\AC\\Temp", "*", true, 24), add("@L\\Packages\\*\\TempState", "*", true, 24)];
        ("defenderfiles", true, false) => [volume(Defender)];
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
        ("drivershader", false, false) => [sub("@L", ["NVIDIA\\DXCache", "NVIDIA\\GLCache", "AMD\\DxCache"], 0)];
    );
    for (id, root) in ["chrome", "edge", "brave"].into_iter().zip(CHROMIUM_ROOTS) { add_chromium(make(&mut targets, id, false, true), root); }
    let ob = make(&mut targets, "otherbrowsers", false, true);
    add_chromium(ob, CHROMIUM_ROOTS[3]);
    for root in ["Opera Stable", "Opera GX Stable"] { ob.subtrees(&format!("@L\\Opera Software\\{root}"), &["Cache", "Code Cache", "GPUCache"], 0); }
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
    for r in &cp { ses.add(format!("{r}\\Sessions"), "*", true, 0); ses.files(r, &["Current Session", "Current Tabs", "Last Session", "Last Tabs"]); }
    for r in OPERA_ROOTS { ses.add(format!("{r}\\Sessions"), "*", true, 0); }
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
    steam.add("@L\\Steam\\htmlcache", "*", true, 0);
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
    for r in APP_ROOTS { ac.subtrees(r, &AI_APP_CACHES, 0); }
    ac.subtrees("@A\\Telegram Desktop\\tdata\\user_data*", &["cache", "media_cache"], 0);
    ac.add("@A\\Zoom\\logs", "*", true, 0);
    let ai = make(&mut targets, "aiapps", false, true);
    for r in AI_APP_ROOTS { ai.subtrees(r, &AI_APP_CACHES, 0); }

    define_targets!(&mut targets;
        ("aicli", false, false) => [sub("@U", [".claude\\cache", ".codex\\cache"], 0), sub("@U", [".claude\\shell-snapshots", ".codex\\.tmp", ".gemini\\tmp"], 24)];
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
    fence: Option<Fence>,
    _pin: Option<fsx::PinnedDir>,
}

fn prune_age(rules: &[Rule]) -> Option<u64> {
    rules.iter().filter(|rule| rule.recurse && rule.any).map(|rule| rule.age).min()
}

impl Plan {
    fn file_age(&self, entry: &fs::DirEntry, metadata: &fs::Metadata, nested: bool) -> Option<u64> {
        let mut name = None;
        let age = self.rules.iter().filter(|rule| !nested || rule.recurse).filter_map(|rule| {
            (rule.any || rule.masks.iter().any(|mask| mask.matches(name.get_or_insert_with(|| entry.file_name())))).then_some(rule.age)
        }).min()?;
        ((age == 0 || !fsx::too_new(fsx::newest(metadata), age))
            && (!self.only_broken || super::shortcuts::broken(&entry.path()))).then_some(age)
    }
}

fn broad(mask: &Mask) -> bool {
    matches!(mask, Mask::Any | Mask::General(_))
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
    let mut skipped = 0;
    let guarded = if fenced { Fence::guard_paths(&own) } else { Vec::new() };
    'groups: for (dir, recurse, age, masks) in groups {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let base = fenced.then(|| fsx::fixed_prefix(dir).and_then(|p| fsx::PinnedDir::open(&p).ok())).flatten();
        let (roots, unreadable) = fsx::expand_dirs(dir);
        skipped += unreadable;
        for root in roots {
            if stop.load(Ordering::Relaxed) {
                break 'groups;
            }
            if !fsx::local_drive_path(&root.to_string_lossy()) || !temp_named(dir, &root) {
                continue;
            }
            let pin = if fenced { base.as_ref().and_then(|b| b.under(&root).ok()).or_else(|| fsx::PinnedDir::open(&root).ok()) } else { None };
            let plain = if fenced { !has_reparse_ancestor(&root) } else { fsx::plain_dir(&root) == Some(true) };
            if !plain || data::is_own(&root) {
                continue;
            }
            let wide_ok = !masks.iter().any(broad) || is_safe(&root, "*") || steam_subtree(&root);
            let masks: Vec<Mask> = masks.iter().filter(|m| wide_ok || !broad(m)).cloned().collect();
            if masks.is_empty() {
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
                out.push(Plan { root, rules: Vec::new(), only_broken: t.shortcuts, fence, _pin: pin });
                index
            });
            out[index].rules.push(Rule { masks, any, recurse, age });
        }
    }
    (out, refused, skipped)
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
    let result = (t.failed, t.file_issues);
    scan(t);
    (t.failed, t.file_issues) = result;
    if t.recycle && t.removed > 0 {
        if t.scan_skipped != 0 {
            t.freed = 0;
            t.removed = 0;
        } else {
            t.freed = t.freed.saturating_sub(t.bytes);
            t.removed = t.removed.saturating_sub(t.count);
        }
    }
}

fn measure(t: &mut CleanTarget) {
    t.reset_measurement(true);
    if let Some(handler) = t.volume {
        match handler.scan() {
            Ok(bytes) => t.bytes = bytes,
            Err(error) => {
                t.scanned = false;
                t.scan_skipped = u64::from(handler != Handler::Updates || sys::is_admin());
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
        if let Some((bytes, items)) = recycle_info() {
            t.bytes = bytes;
            t.count = items;
        } else {
            t.scan_skipped = 1;
        }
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
    let walk = walk(&plans, true, &stop, |item, acc: &mut ScanBatch| {
        let target = RemovalTarget::File { observed: fsx::FileRevision::of(item.metadata), shortcut: t.shortcuts };
        match fsx::observe_target(&item.entry.path(), target) {
            Ok(key) => {
                acc.files.push(key);
                acc.bytes = acc.bytes.saturating_add(item.metadata.len());
            }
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
        if let Ok(key) = fsx::observe_target(&dir.path, RemovalTarget::Directory { created: dir.created }) {
            scanned.insert(key);
        }
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    t.scan_generation = NEXT.fetch_add(1, Ordering::Relaxed);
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
        let Ok(directory) = fsx::PinnedDir::open(&dir) else { continue };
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

fn in_scan(path: &Path, target: RemovalTarget, scanned: &fsx::ScanSet) -> bool {
    fsx::observe_target(path, target).is_ok_and(|key| scanned.contains(&key))
}

fn details(t: &CleanTarget, stop: &AtomicBool, registry_partial: &mut bool) -> Vec<Detail> {
    if stop.load(Ordering::Relaxed) {
        return Vec::new();
    }
    if let Some(handler) = t.volume {
        if !t.scanned || t.bytes == 0 { return Vec::new(); }
        return vec![Detail {
            name: handler.description().to_owned(), place: "Windows Disk Cleanup".to_owned(),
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
        return vec![Detail { name: "Recycle Bin".to_string(), place: String::new(), bytes: t.bytes, count: t.count, path: "shell:RecycleBinFolder".to_string() }];
    }
    let (plans, _, _) = plans(t, false, stop);
    let depth = match t.id.as_str() {
        "aimodels" => 2,
        "shortcuts" => 16,
        _ => 1,
    };
    let walk = walk(&plans, false, stop, |item, acc: &mut Groups| {
        let target = RemovalTarget::File { observed: fsx::FileRevision::of(item.metadata), shortcut: t.shortcuts };
        if !in_scan(&item.entry.path(), target, &t.scanned_files) { return; }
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
        slot.bytes = slot.bytes.saturating_add(item.metadata.len());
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
    clean_target(t);
    let reason = t.windows_notice().or_else(|| t.file_notice()).unwrap_or_default();
    data::log(&format!("cleaned {} freed {} failed {} {reason}", t.id, t.freed, t.failed));
}

fn clean_target(t: &mut CleanTarget) {
    if let Some(handler) = t.volume {
        if t.scan_complete() {
            let receipt = handler.clean(t.bytes).map_err(|e| Issue::Cleanup(e.code())).and_then(|r| r.ok_or(Issue::Changed));
            scan(t);
            if handler == Handler::Thumbnails && receipt.is_ok() && matches!(t.windows_issue, Some(Issue::Estimate(S_FALSE))) {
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
        let current = recycle_info();
        if !t.recycle_unchanged(current) {
            t.failed = 1;
            if current.is_none() || !t.scan_complete() {
                t.file_issues.unreadable = 1;
            } else {
                t.file_issues.protected = 1;
            }
        } else if t.count > 0 {
            if unsafe { SHEmptyRecycleBinW(None, PCWSTR::null(), 7) }.is_ok() {
                t.freed = t.bytes;
                t.removed = t.count;
            } else {
                t.failed = 1;
            }
        }
        return;
    }
    for p in t.reg.iter().filter(|p| reg_path_ok(p)) {
        let Some(plan) = t.scanned_registry.get(p) else { t.failed += 1; continue };
        let (done, failed) = plan.clean();
        t.removed += done;
        t.failed += failed;
    }
    let stop = AtomicBool::new(false);
    let (plans, refused, skipped) = plans(t, true, &stop);
    t.failed += refused.len() as u64 + skipped;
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
    let Ok(entries) = fs::read_dir(dir) else { return 1 };
    let nested = dir != p.root;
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
                if !data::is_own(&path) {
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
    fn summary_selection_and_inspection_share_access_and_scan_state() {
        use crate::clean_run::{SelectionTotals, selected};
        for state in 0..32 {
            let admin = state & 1 != 0;
            let target = CleanTarget {
                selected: state & 2 != 0, needs_admin: state & 4 != 0,
                scanned: state & 8 != 0, scan_skipped: (state >> 4) & 1,
                count: 2, bytes: 17, recycle: true, ..Default::default()
            };
            let allowed = admin || !target.needs_admin;
            let included = allowed && target.selected;
            let complete = target.scanned && target.scan_skipped == 0;
            assert_eq!(target.can_inspect(admin), allowed && target.scanned);
            assert_eq!(target.recycle_unchanged(Some((17, 2))), complete);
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
    fn details_exclude_new_or_edited_files() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("detail-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let original = folder.join("original.tmp");
        let new = folder.join("new.tmp");
        let target = |path: &Path| -> io::Result<RemovalTarget> {
            Ok(RemovalTarget::File { observed: fsx::FileRevision::of(&fs::metadata(path)?), shortcut: false })
        };
        fs::write(&original, b"old")?;
        let scanned = fsx::ScanSet::from([fsx::observe_target(&original, target(&original)?)?]);
        assert!(in_scan(&original, target(&original)?, &scanned));
        fs::write(&original, b"updated")?;
        fs::write(&new, b"old")?;
        assert!(!in_scan(&original, target(&original)?, &scanned));
        assert!(!in_scan(&new, target(&new)?, &scanned));
        fs::remove_file(original)?;
        fs::remove_file(new)?;
        fs::remove_dir(folder)
    }
}
