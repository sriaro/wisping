use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use windows::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW};
use windows::core::PCWSTR;

use super::fsx;
use super::programs;
use super::regbackup::Hive;
use super::registry;
use super::startup;

const DATA_AGE_DAYS: u64 = 90;
const PROGRAM_AGE_DAYS: u64 = 30;
const WALK_LIMIT: usize = 200_000;

const DENY: &[&str] = &[
    "microsoft", "microsoft shared", "windows", "windowsapps", "modifiablewindowsapps", "packages", "temp", "tmp", "programs", "publishers",
    "common files", "internet explorer", "windows defender", "windows defender advanced threat protection", "windows mail", "windows media player",
    "windows nt", "windows photo viewer", "windows portable devices", "windows security", "windowspowershell", "windows sidebar", "windows kits",
    "dotnet", "msbuild", "reference assemblies", "uninstall information", "package cache", "ssh", "systemcertificates", "connecteddevicesplatform",
    "d3dscache", "history", "comms", "crashdumps", "diagnostics", "peerdistrepub", "placeholdertilelogofolder", "pip", "npm", "npm-cache", "nuget",
    "wisping", "my games", "saved games", "documents", "desktop", "downloads", "nvidia", "nvidia corporation", "intel", "amd",
    "virtualstore", "softwaredistribution", "usoprivate", "usoshared", "application data", "start menu", "templates", "favorites", "windowsholographicdevices",
    "microsoft help", "system volume information", "recovery", "boot", "perflogs", "sentinel", "oracle", "java", "docker", "dockerdesktop",
];

struct Root { dir: PathBuf, program: bool, admin: bool }

pub struct Leftover { pub path: PathBuf, pub size: u64, pub newest: Option<SystemTime>, pub admin: bool, pub risky: bool }

fn env_dir(name: &str) -> Option<PathBuf> { super::winenv::var(name).filter(|v| !v.is_empty()).map(PathBuf::from) }

fn roots() -> Vec<Root> {
    let entries = [("LOCALAPPDATA", false, false), ("APPDATA", false, false), ("ProgramData", false, true),
        ("ProgramFiles", true, true), ("ProgramFiles(x86)", true, true), ("ProgramW6432", true, true)];
    let mut out: Vec<_> = entries.into_iter().filter_map(|(n, program, admin)| env_dir(n).map(|dir| Root { dir, program, admin })).collect();
    let mut seen = HashSet::new();
    out.retain(|r| fsx::local_drive_path(&r.dir.to_string_lossy()) && fsx::norm_key(&r.dir).is_some_and(|k| seen.insert(k)));
    out
}

fn norm(text: &str) -> String { text.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect() }

fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric()).map(str::to_lowercase).filter(|t| t.chars().count() >= 3)
}

fn denied(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with(['.', '{']) || lower.starts_with("regid.") || lower.starts_with("windows") || lower.starts_with("microsoft") || DENY.contains(&lower.as_str())
}

#[derive(Default)]
struct NameSet { names: HashSet<String>, tokens: HashSet<String> }

impl NameSet {
    fn add(&mut self, text: &str) {
        let n = norm(text);
        if n.chars().count() >= 3 { self.names.insert(n); }
        self.tokens.extend(tokens(text));
    }

    fn matches(&self, name: &str) -> bool {
        let n = norm(name);
        let len = n.chars().count();
        len < 4
            || self.names.contains(&n)
            || self.tokens.contains(&n)
            || self.names.iter().any(|x| x.starts_with(n.as_str()) || (x.chars().count() >= 4 && n.starts_with(x.as_str())))
            || (len >= 5 && self.names.iter().any(|x| x.chars().count() >= 5 && (x.contains(&n) || n.contains(x.as_str()))))
            || tokens(name).any(|t| self.tokens.contains(&t) || self.names.contains(&t))
    }
}

#[derive(Default)]
struct Links { strict: NameSet, vendor: NameSet, paths: Vec<String> }

impl Links {
    fn add_path(&mut self, text: &str) {
        let trimmed = text.trim().trim_matches('"');
        if trimmed.is_empty() { return; }
        let raw = registry::first_path(text).unwrap_or_else(|| trimmed.to_string());
        let key = fsx::expand_env(&raw).replace('/', "\\").to_lowercase();
        if key.len() > 3 { self.paths.push(key); }
    }

    fn linked(&self, dir: &Path) -> bool {
        let Some(name) = dir.file_name().map(|n| n.to_string_lossy().to_string()) else { return true };
        if self.strict.matches(&name) { return true; }
        let Some(key) = fsx::norm_key(dir) else { return true };
        let prefix = format!("{key}\\");
        self.paths.iter().any(|p| *p == key || p.starts_with(&prefix))
    }
}

fn walk_start_menu(dir: &Path, depth: usize, l: &mut Links) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if fsx::attrs_reparse(std::os::windows::fs::MetadataExt::file_attributes(&meta)) { continue; }
        let path = e.path();
        if let Some(stem) = path.file_stem() { l.strict.add(&stem.to_string_lossy()); }
        if meta.is_dir() {
            if depth < 4 { walk_start_menu(&path, depth + 1, l); }
        } else if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) {
            for target in super::shortcuts::file_targets(&path) { l.add_path(&target.to_string_lossy()); }
        }
    }
}

fn links() -> Links {
    let mut l = Links::default();
    for p in programs::list_all() { l.strict.add(&p.name); l.strict.add(&p.publisher); l.add_path(&p.location); l.add_path(&p.command); }
    for e in startup::list_cached() { l.strict.add(&e.name); l.strict.add(&e.publisher); l.add_path(&e.command); }
    for (hive, path) in [(Hive::User, "Software"), (Hive::Machine, "SOFTWARE"), (Hive::Machine, "SOFTWARE\\WOW6432Node")] {
        if let Ok(key) = hive.open(path) { for name in key.enum_keys().flatten() { l.vendor.add(&name); } }
    }
    for (hive, apps) in [(Hive::User, "Software\\Classes\\Applications"), (Hive::Machine, "SOFTWARE\\Classes\\Applications")] {
        if let Ok(root) = hive.open(apps) {
            for name in root.enum_keys().flatten() {
                if let Ok(cmd) = hive.open(&format!("{apps}\\{name}\\shell\\open\\command"))
                    && let Some(raw) = super::regbackup::read_string(&cmd, "") { l.add_path(&raw); }
            }
        }
    }
    for dir in [env_dir("ProgramData"), env_dir("APPDATA")].into_iter().flatten() {
        walk_start_menu(&dir.join("Microsoft\\Windows\\Start Menu\\Programs"), 0, &mut l);
    }
    l.paths.sort_unstable();
    l.paths.dedup();
    l
}

struct Measure { size: u64, newest: Option<SystemTime>, has_code: bool }

fn measure(dir: &Path, stop_at_code: bool, days: u64) -> Option<Measure> {
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(days.saturating_mul(86_400)));
    let mut m = Measure { size: 0, newest: None, has_code: false };
    let (mut stack, mut seen) = (vec![dir.to_path_buf()], 0usize);
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(d).ok()? {
            let e = e.ok()?;
            seen += 1;
            if seen > WALK_LIMIT { return None; }
            let meta = e.metadata().ok()?;
            if fsx::attrs_reparse(std::os::windows::fs::MetadataExt::file_attributes(&meta)) { return None; }
            let stamp = fsx::newest(&meta);
            if cutoff.is_some_and(|cutoff| stamp.is_some_and(|stamp| stamp > cutoff)) { return None; }
            m.newest = m.newest.max(stamp);
            if meta.is_dir() { stack.push(e.path()); continue; }
            m.size += meta.len();
            let lower = e.file_name().to_string_lossy().to_lowercase();
            if [".exe", ".dll", ".sys", ".msi", ".com", ".scr", ".bat", ".cmd", ".ps1", ".lnk", ".jar", ".py"].iter().any(|x| lower.ends_with(x)) {
                if stop_at_code { return None; }
                m.has_code = true;
            }
        }
    }
    Some(m)
}

fn candidates(root: &Root, links: &Links, own: &[String]) -> Vec<Leftover> {
    let Ok(rd) = fs::read_dir(&root.dir) else { return Vec::new() };
    let days = if root.program { PROGRAM_AGE_DAYS } else { DATA_AGE_DAYS };
    let now = SystemTime::now();
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        if denied(&e.file_name().to_string_lossy()) || fsx::plain_dir(&path) != Some(true) || links.linked(&path) { continue; }
        if fsx::norm_key(&path).is_some_and(|k| own.iter().any(|o| *o == k || fsx::key_within(o, &k) || fsx::key_within(&k, o))) { continue; }
        let Some(m) = measure(&path, root.program, days) else { continue };
        let stamp = m.newest.or_else(|| fs::symlink_metadata(&path).ok().and_then(|x| fsx::newest(&x)));
        if stamp.is_some_and(|s| now.duration_since(s).is_ok_and(|age| age >= Duration::from_secs(days * 86_400))) {
            let vendor = path.file_name().is_some_and(|n| links.vendor.matches(&n.to_string_lossy()));
            out.push(Leftover { path, size: m.size, newest: stamp, admin: root.admin, risky: vendor || (!root.program && m.has_code) });
        }
    }
    out
}

pub fn scan() -> Vec<Leftover> {
    let links = links();
    let own: Vec<_> = super::data::own_dirs().iter().filter_map(|d| fsx::norm_key(d)).collect();
    let (elevated, user_roots) = (super::sys::is_admin(), super::sys::shell_user_is_self());
    let mut out: Vec<Leftover> = roots().iter().filter(|r| (!elevated || r.admin) && (user_roots || r.admin) && fsx::PinnedDir::open(&r.dir).is_ok())
        .flat_map(|r| candidates(r, &links, &own)).collect();
    out.sort_by_key(|l| std::cmp::Reverse(l.size));
    out
}

fn pinned_parent(path: &Path) -> Option<fsx::PinnedDir> {
    let (Some(key), Some(parent)) = (fsx::norm_key(path), path.parent().and_then(fsx::norm_key)) else { return None };
    let name = path.file_name()?;
    if denied(&name.to_string_lossy()) || key.starts_with("\\\\") || fsx::plain_dir(path) != Some(true) { return None; }
    let root = roots().into_iter().find(|r| fsx::norm_key(&r.dir).is_some_and(|k| k == parent))?;
    if !root.admin && (super::sys::is_admin() || !super::sys::shell_user_is_self()) { return None; }
    let pin = fsx::PinnedDir::open(&root.dir).ok()?;
    pin.child(name, false).ok()?;
    Some(pin)
}

pub fn allowed(path: &Path) -> bool { pinned_parent(path).is_some() }

pub fn recycle(path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (pinned_parent(path), path.file_name()) else { return Err(io::Error::other("refused")); };
    let held = parent.hold_child_dir(name).map_err(|_| io::Error::other("refused"))?;
    let path = parent.path().join(name);
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    let gone = fsx::plain_exists(&path) != Some(true);
    drop(held);
    if code != 0 || op.fAnyOperationsAborted.as_bool() || !gone { return Err(io::Error::other("norecycle")); }
    Ok(())
}

pub fn display(l: &Leftover) -> String {
    let month = l.newest.map_or_else(String::new, |s| {
        let days = s.duration_since(SystemTime::UNIX_EPOCH).map(|d| (d.as_secs() / 86_400) as i64).unwrap_or(0);
        let z = days + 719_468;
        let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        format!("{:04}-{:02}", yoe + era * 400 + i64::from(m <= 2), m)
    });
    format!("{} · {}", super::data::format_size(l.size), month)
}
