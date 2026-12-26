use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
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

pub struct Leftover { pub path: PathBuf, pub(super) evidence: Evidence, pub admin: bool, pub risky: bool }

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
struct NameSet {
    names: HashSet<String>,
    tokens: HashSet<String>,
    heads: HashSet<[u8; 5]>,
    fragments: HashSet<[u8; 5]>,
}

impl NameSet {
    fn add(&mut self, text: &str) {
        let n = norm(text);
        if n.chars().nth(4).is_some() && let Some(&head) = n.as_bytes().first_chunk() {
            self.heads.insert(head);
            self.fragments.extend(n.as_bytes().array_windows::<5>().copied());
        }
        if n.chars().nth(2).is_some() { self.names.insert(n); }
        self.tokens.extend(tokens(text));
    }

    fn matches(&self, name: &str) -> bool {
        let n = norm(name);
        if n.chars().nth(3).is_none() || self.names.contains(&n) || self.tokens.contains(&n) { return true; }
        if tokens(name).any(|t| self.tokens.contains(&t) || self.names.contains(&t)) { return true; }
        let Some((four, _)) = n.char_indices().nth(4) else {
            return self.names.iter().any(|x| x.starts_with(&n));
        };
        if self.names.contains(&n[..four]) { return true; }
        let longer = self.fragments.contains(&n.as_bytes()[..5]);
        let shorter = n.as_bytes().array_windows::<5>().any(|part| self.heads.contains(part));
        (longer || shorter) && self.names.iter().any(|x| {
            (longer && x.contains(&n)) || (shorter && x.chars().nth(4).is_some() && n.contains(x))
        })
    }
}

#[derive(Default)]
struct Links { strict: NameSet, vendor: NameSet, paths: Vec<String> }

impl Links {
    fn add_path(&mut self, text: &str) {
        let trimmed = text.trim().trim_matches('"');
        if trimmed.is_empty() { return; }
        let folder = fsx::plain_dir(Path::new(&fsx::expand_env(trimmed))) == Some(true);
        let raw = if folder { None } else { registry::first_path(text) }.unwrap_or_else(|| trimmed.to_string());
        let key = fsx::expand_env(&raw).replace('/', "\\").to_lowercase();
        if key.len() > 3 { self.paths.push(key); }
    }

    fn linked(&self, dir: &Path, own: &[String]) -> bool {
        let Some(name) = dir.file_name() else { return true };
        if self.strict.matches(&name.to_string_lossy()) { return true; }
        let Some(key) = fsx::norm_key(dir) else { return true };
        own.iter().any(|o| *o == key || fsx::key_within(o, &key) || fsx::key_within(&key, o))
            || references(&self.paths, key)
    }
}

fn references(sorted: &[String], mut key: String) -> bool {
    if sorted.binary_search(&key).is_ok() { return true; }
    key.push('\\');
    let index = sorted.partition_point(|path| path < &key);
    sorted.get(index).is_some_and(|path| path.starts_with(&key))
}

fn walk_start_menu(dir: &Path, depth: usize, l: &mut Links) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        if fsx::attrs_reparse(meta.file_attributes()) { continue; }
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
    for e in startup::snapshot().entries.iter() { l.strict.add(&e.name); l.strict.add(&e.publisher); l.add_path(&e.command); }
    for r in startup::advanced_references() { l.strict.add(&r.name); l.strict.add(&r.publisher); l.add_path(&r.command); }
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Evidence {
    identity: fsx::FileIdentity,
    size: u64,
    newest: SystemTime,
    has_code: bool,
    entries: blake3::Hash,
}

fn measure(dir: &Path, stop_at_code: bool, days: u64, admin_only: bool) -> Option<Evidence> {
    let cutoff = SystemTime::now().checked_sub(Duration::from_secs(days.checked_mul(86_400)?))?;
    let pin = fsx::PinnedDir::open(dir).ok()?;
    if admin_only && (!fsx::is_admin_only_handle(pin.handle()) || !fsx::admin_can_delete_handle(pin.handle())) { return None; }
    let root = fs::symlink_metadata(dir).ok()?;
    let mut newest = fsx::newest(&root)?;
    if !root.is_dir() || fsx::attrs_reparse(root.file_attributes()) || fsx::attrs_cloud(root.file_attributes()) || newest > cutoff { return None; }
    let (mut size, mut has_code) = (0u64, false);
    let mut entries = blake3::Hasher::new();
    let (mut stack, mut seen) = (vec![dir.to_path_buf()], 0usize);
    while let Some(d) = stack.pop() {
        if admin_only {
            let sub = fsx::PinnedDir::open(&d).ok()?;
            if !fsx::is_admin_only_handle(sub.handle()) || !fsx::admin_can_delete_handle(sub.handle()) { return None; }
        }
        for e in fs::read_dir(d).ok()? {
            let e = e.ok()?;
            seen += 1;
            if seen > WALK_LIMIT { return None; }
            let meta = e.metadata().ok()?;
            let attrs = meta.file_attributes();
            if fsx::attrs_reparse(attrs) || fsx::attrs_cloud(attrs) { return None; }
            let path = e.path();
            let relative = path.strip_prefix(dir).ok()?.as_os_str().as_encoded_bytes();
            entries.update(&(relative.len() as u64).to_le_bytes()).update(relative);
            entries.update(&attrs.to_le_bytes()).update(&meta.creation_time().to_le_bytes());
            entries.update(&meta.last_write_time().to_le_bytes()).update(&meta.len().to_le_bytes());
            let stamp = fsx::newest(&meta)?;
            if stamp > cutoff { return None; }
            newest = newest.max(stamp);
            if meta.is_dir() { stack.push(path); continue; }
            size = size.checked_add(meta.len())?;
            let lower = e.file_name().to_string_lossy().to_lowercase();
            if [".exe", ".dll", ".sys", ".msi", ".com", ".scr", ".bat", ".cmd", ".ps1", ".lnk", ".jar", ".py"].iter().any(|x| lower.ends_with(x)) {
                if stop_at_code { return None; }
                has_code = true;
            }
        }
    }
    Some(Evidence { identity: pin.identity().ok()?, size, newest, has_code, entries: entries.finalize() })
}

fn candidates(root: &Root, links: &Links, own: &[String]) -> Vec<Leftover> {
    let Ok(rd) = fs::read_dir(&root.dir) else { return Vec::new() };
    let days = if root.program { PROGRAM_AGE_DAYS } else { DATA_AGE_DAYS };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        if denied(&e.file_name().to_string_lossy()) || links.linked(&path, own) || fsx::plain_dir(&path) != Some(true) { continue; }
        let Some(m) = measure(&path, root.program, days, root.admin) else { continue };
        let vendor = path.file_name().is_some_and(|n| links.vendor.matches(&n.to_string_lossy()));
        out.push(Leftover { path, evidence: m, admin: root.admin, risky: vendor || (!root.program && m.has_code) });
    }
    out
}

pub fn scan() -> Vec<Leftover> {
    let links = links();
    let own: Vec<_> = super::data::own_dirs().iter().filter_map(|d| fsx::norm_key(d)).collect();
    let (elevated, user_roots) = (super::sys::is_admin(), super::sys::shell_user_is_self());
    let mut out: Vec<Leftover> = roots().iter().filter(|r| (!elevated || r.admin) && (user_roots || r.admin) && fsx::PinnedDir::open(&r.dir).is_ok())
        .flat_map(|r| candidates(r, &links, &own)).collect();
    out.sort_by_key(|l| std::cmp::Reverse(l.evidence.size));
    out
}

fn pinned_parent(path: &Path) -> Option<(fsx::PinnedDir, bool)> {
    let (Some(key), Some(parent)) = (fsx::norm_key(path), path.parent().and_then(fsx::norm_key)) else { return None };
    let name = path.file_name()?;
    if denied(&name.to_string_lossy()) || key.starts_with("\\\\") || fsx::plain_dir(path) != Some(true) { return None; }
    let root = roots().into_iter().find(|r| fsx::norm_key(&r.dir).is_some_and(|k| k == parent))?;
    if !root.admin && (super::sys::is_admin() || !super::sys::shell_user_is_self()) { return None; }
    let pin = fsx::PinnedDir::open(&root.dir).ok()?;
    let child = pin.child(name, false).ok()?;
    if root.admin && (!fsx::is_admin_only_handle(child.handle()) || !fsx::admin_can_delete_handle(child.handle())) { return None; }
    Some((pin, root.admin))
}

pub fn allowed(path: &Path) -> bool { pinned_parent(path).is_some() }

pub(super) fn recycle(path: &Path, expected: &Evidence) -> io::Result<()> {
    let (Some((parent, admin_only)), Some(name)) = (pinned_parent(path), path.file_name()) else { return Err(io::Error::other("refused")); };
    let held = parent.hold_child_dir(name).map_err(|_| io::Error::other("refused"))?;
    if admin_only && (!fsx::is_admin_only_handle(&held) || !fsx::admin_can_delete_handle(&held)) { return Err(io::Error::other("refused")); }
    let path = parent.path().join(name);
    if fsx::file_identity(&held)? != expected.identity || measure(&path, false, 0, admin_only).as_ref() != Some(expected) {
        return Err(io::Error::other("regchanged"));
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    let gone = fsx::plain_exists(&path) == Some(false);
    drop(held);
    if code != 0 || op.fAnyOperationsAborted.as_bool() || !gone { return Err(io::Error::other("norecycle")); }
    Ok(())
}

pub fn display(l: &Leftover) -> String {
    let month = {
        let s = l.evidence.newest;
        let days = s.duration_since(SystemTime::UNIX_EPOCH).map(|d| (d.as_secs() / 86_400) as i64).unwrap_or(0);
        let z = days + 719_468;
        let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        format!("{:04}-{:02}", yoe + era * 400 + i64::from(m <= 2), m)
    };
    format!("{} · {}", super::data::format_size(l.evidence.size), month)
}
