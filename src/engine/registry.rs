use std::collections::HashMap;
use std::path::{Path, PathBuf};

use winreg::{RegKey, enums::*};

use super::data;
use super::fsx::{self, direct_child};
use super::regbackup::{self, Hive};
use super::leftovers;
use super::regscan;

pub(super) mod target;

const CV: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion";
const WOW_CV: &str = "software\\wow6432node\\microsoft\\windows\\currentversion";
const TRAY_ICONS: &str = "Control Panel\\NotifyIconSettings";
const MUI_PATH: &str = "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\Shell\\MuiCache";

#[derive(Clone, PartialEq, Eq, Hash)]
enum IssueTarget {
    Registry { key: String, value: Option<String> },
    Directory(PathBuf, leftovers::Evidence),
}

#[derive(Clone)]
pub struct RegIssue {
    pub hive: Hive,
    pub kind: String,
    target: IssueTarget,
    pub detail: String,
    pub selected: bool,
}

impl RegIssue {
    pub fn new(hive: Hive, kind: &str, key_path: &str, value_name: Option<&str>, detail: &str) -> RegIssue {
        RegIssue {
            hive,
            kind: kind.to_string(),
            target: IssueTarget::Registry { key: key_path.to_owned(), value: value_name.map(str::to_owned) },
            detail: detail.to_string(),
            selected: false,
        }
    }

    fn id(&self) -> (&'static str, IssueTarget) {
        let target = match &self.target {
            IssueTarget::Directory(..) => self.target.clone(),
            IssueTarget::Registry { key, value } => IssueTarget::Registry {
                key: key.to_lowercase(),
                value: value.as_ref().map(|name| name.to_lowercase()),
            },
        };
        (self.hive.short_name(), target)
    }

    fn same_evidence(&self, other: &Self) -> bool {
        self.kind == other.kind && self.detail == other.detail
    }

    pub fn display(&self) -> String {
        match &self.target {
            IssueTarget::Directory(path, _) => path.to_str().map_or_else(|| format!("{path:?}"), str::to_owned),
            IssueTarget::Registry { key, value: Some(value) } => format!("{}\\{key}  [{value}]", self.hive.short_name()),
            IssueTarget::Registry { key, value: None } => format!("{}\\{key}", self.hive.short_name()),
        }
    }
}

pub fn first_path(command: &str) -> Option<String> {
    let Some(path) = module_path(command, &[".exe"], true) else { return unquoted_program(command) };
    if fsx::plain_file(Path::new(&path)) == Some(false) && let Some(program) = unquoted_program(command) { return Some(program); }
    Some(runnable(path))
}

fn with_exe(path: &str) -> Option<String> {
    (!path.get(path.len().saturating_sub(4)..).is_some_and(|end| end.eq_ignore_ascii_case(".exe"))).then(|| format!("{path}.exe"))
}

pub(super) fn runnable(path: String) -> String {
    match with_exe(&path) {
        Some(full) if fsx::plain_file(Path::new(&path)) == Some(false) && fsx::plain_file(Path::new(&full)) == Some(true) => full,
        _ => path,
    }
}

const MAX_COMMAND_PREFIXES: usize = 64;

fn unquoted_program(command: &str) -> Option<String> {
    let text = fsx::expand_env(command.trim());
    if !fsx::local_drive_path(&text) { return None; }
    for end in text.match_indices(' ').map(|(at, _)| at).chain([text.len()]).take(MAX_COMMAND_PREFIXES) {
        let path = text[..end].trim_end();
        for candidate in std::iter::once(path.to_owned()).chain(with_exe(path)) {
            match fsx::plain_file(Path::new(&candidate)) {
                Some(true) => return Some(candidate),
                Some(false) => {}
                None => return None,
            }
        }
    }
    None
}

pub(super) fn module_path(command: &str, exts: &[&str], try_whole_path: bool) -> Option<String> {
    let text = fsx::expand_env(command.trim());
    if let Some(rest) = text.strip_prefix('"') {
        return rest.split_once('"').filter(|(path, _)| !path.is_empty()).map(|(path, _)| path.to_owned());
    }
    if text.starts_with('@') {
        return None;
    }
    let local = !text.starts_with("\\\\") && fsx::local_drive_path(&text);
    if local && try_whole_path && fsx::plain_file(Path::new(&text)) == Some(true) {
        return Some(text);
    }
    let prefix = if text.starts_with("\\\\?\\") { 4 } else { 0 };
    let drive = if text.as_bytes().get(prefix + 1) == Some(&b':') { 2 } else { 0 };
    let start = prefix + drive;
    let end = text[start..].find(['"', ':', '<', '>', '|', '*', '?', '\t', '\r', '\n', '\0'])
        .map_or(text.len(), |offset| start + offset);
    let mut ends = module_ends(&text[..end], exts);
    let first = ends.next()?;
    let mut fallback = &text[..first];
    if local {
        let mut later = ends.peekable();
        if later.peek().is_some() {
            for end in std::iter::once(first).chain(later) {
                let path = &text[..end];
                match fsx::plain_file(Path::new(path)) {
                    Some(true) => return Some(path.to_owned()),
                    None => { fallback = path; break; }
                    Some(false) => {}
                }
            }
        }
    }
    Some(fallback.to_owned())
}

pub fn cut_existing_ext(text: &str, exts: &[&str]) -> Option<String> {
    let mut ends = module_ends(text, exts);
    let first = ends.next()?;
    let mut fallback = &text[..first];
    if !text.starts_with("\\\\") && fsx::local_drive_path(text) {
        for end in std::iter::once(first).chain(ends) {
            let path = &text[..end];
            match fsx::plain_file(Path::new(path)) {
                Some(true) => return Some(path.to_owned()),
                None => { fallback = path; break; }
                Some(false) => {}
            }
        }
    }
    Some(fallback.to_owned())
}

fn module_ends<'a>(text: &'a str, exts: &'a [&'a str]) -> impl Iterator<Item = usize> + 'a {
    let bytes = text.as_bytes();
    text.match_indices('.').filter_map(move |(at, _)| {
        if at == 0 {
            return None;
        }
        exts.iter().filter_map(|ext| {
            let end = at + ext.len();
            let matches = bytes.get(at..end).is_some_and(|suffix| suffix.eq_ignore_ascii_case(ext.as_bytes()));
            let glued = bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'\\' | b'/' | b'$'));
            (matches && !glued).then_some(end)
        }).min()
    })
}

pub fn missing(path: &str) -> bool {
    path.matches('%').count() < 2 && fsx::plain_exists(Path::new(path)) == Some(false)
        && with_exe(path).is_none_or(|full| fsx::plain_exists(Path::new(&full)) == Some(false))
}

#[cfg(test)]
#[test]
fn programs_named_without_an_extension_are_not_missing() -> std::io::Result<()> {
    let root = std::env::current_exe()?.parent().unwrap().with_file_name(format!("name test {}", std::process::id()));
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("mysqld.exe"), b"x")?;
    std::fs::write(root.join("run.cmd"), b"x")?;
    let at = |name: &str| root.join(name).to_str().unwrap().to_owned();
    let (bare, full) = (at("mysqld"), at("mysqld.exe"));
    for command in [format!("\"{bare}\" --defaults-file=C:\\my.ini MySQL"), format!("{bare} -service"), bare.clone(), format!("{full} -service"), format!("\"{full}\"")] {
        let program = first_path(&command).unwrap();
        assert!(program.eq_ignore_ascii_case(&full) && !missing(&program), "{command}");
    }
    assert_eq!(first_path(&format!("{} /x", at("run.cmd"))), Some(at("run.cmd")));
    assert!(!missing(&bare) && !missing(&at("%UNKNOWN%\\gone.exe")));
    assert_eq!(first_path(&format!("{bare} /c start helper.exe")).as_ref(), Some(&full));
    std::fs::create_dir_all(root.join("real\\Some Thing"))?;
    std::fs::write(root.join("real\\Some Thing\\ext.dll"), b"x")?;
    let made = super::sys::hidden("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"]).arg(root.join("link")).arg(root.join("real")).output()?;
    assert!(made.status.success());
    assert_eq!(first_path(&at("real\\Some Thing\\ext.dll")), Some(at("real\\Some Thing\\ext.dll")));
    assert_eq!(first_path(&at("link\\Some Thing\\ext.dll")), None);
    std::fs::remove_dir(root.join("link"))?;
    assert_eq!(first_path(&format!("\"{}\" -x", at("gone"))), Some(at("gone")));
    assert!(missing(&at("gone")) && missing(&at("gone.exe")) && first_path(&format!("{} -x", at("gone"))).is_none());
    std::fs::remove_dir_all(root)
}

pub fn is_leftover(kind: &str) -> bool {
    kind == "leftover" || kind == "riskyleft"
}

const KINDS: [&str; 10] = ["shareddll", "apppath", "uninstall", "muicache", "trayicon", "com", "extension", "openwith", "leftover", "riskyleft"];

type Scanner = fn(&mut Vec<RegIssue>);

fn scan_kinds(kinds: &[&str]) -> Vec<RegIssue> {
    let scanners: [(&str, Scanner); 9] = [
        ("shareddll", shared_dlls), ("apppath", app_paths), ("uninstall", uninstall),
        ("muicache", mui_cache), ("trayicon", tray_icons), ("com", regscan::com),
        ("extension", regscan::extensions), ("openwith", regscan::open_with), ("leftover", leftover_folders),
    ];
    let active: Vec<Scanner> = scanners.iter()
        .filter(|(kind, _)| kinds.contains(kind) || (*kind == "leftover" && kinds.contains(&"riskyleft")))
        .map(|&(_, scan)| scan).collect();
    let mut slots: Vec<Vec<RegIssue>> = vec![Vec::new(); active.len()];
    super::pool::scope(|s| {
        for (scan, slot) in active.iter().copied().zip(slots.iter_mut()) {
            s.spawn(move || super::fsx::with_path_cache(|| scan(slot)));
        }
    });
    let mut list: Vec<RegIssue> = slots.into_iter().flatten().filter(|i| kinds.contains(&i.kind.as_str())).collect();
    for i in &mut list { i.selected = matches!(i.kind.as_str(), "shareddll" | "apppath" | "muicache" | "trayicon"); }
    list
}

pub fn run() -> Vec<RegIssue> { scan_kinds(&KINDS) }

fn by_target(issues: &[RegIssue]) -> HashMap<(&'static str, IssueTarget), Vec<&RegIssue>> {
    let mut index = HashMap::<_, Vec<_>>::new();
    for issue in issues { index.entry(issue.id()).or_default().push(issue); }
    index
}

fn merge(old: &[RegIssue], kinds: &[&str], mut fresh: Vec<RegIssue>) -> Vec<RegIssue> {
    let prior = by_target(old);
    for issue in &mut fresh {
        if let Some(versions) = prior.get(&issue.id()) {
            issue.selected = versions.iter().any(|old| old.selected && old.same_evidence(issue));
        }
    }
    let rank = |k: &str| KINDS.iter().position(|x| *x == k).unwrap_or(KINDS.len());
    let mut out: Vec<RegIssue> = old.iter().filter(|i| !kinds.contains(&i.kind.as_str())).cloned().chain(fresh).collect();
    out.sort_by_key(|i| rank(&i.kind));
    out
}

fn allowed(i: &RegIssue) -> bool {
    let (key, value) = match &i.target {
        IssueTarget::Directory(path, _) => return leftovers::allowed(path),
        IssueTarget::Registry { key, value } => (key.as_str(), value),
    };
    if key.is_empty() || key.contains("..") || key.starts_with('\\') || key.ends_with('\\')
        || !regbackup::plain_name(key) || value.as_deref().is_some_and(|v| !regbackup::plain_name(v))
    {
        return false;
    }
    let (lower, cv) = (key.to_lowercase(), CV.to_lowercase());
    match i.kind.as_str() {
        "shareddll" => i.hive == Hive::Machine && value.is_some() && lower == format!("{cv}\\shareddlls"),
        "muicache" => i.hive == Hive::User && value.is_some() && lower == MUI_PATH.to_lowercase(),
        "trayicon" => i.hive == Hive::User && value.is_none()
            && direct_child(&lower, &format!("{}\\", TRAY_ICONS.to_lowercase()))
            && lower.rsplit('\\').next().is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())),
        "apppath" => value.is_none() && (direct_child(&lower, &format!("{cv}\\app paths\\"))
            || (i.hive == Hive::Machine && direct_child(&lower, &format!("{WOW_CV}\\app paths\\")))),
        "uninstall" => value.is_none() && (direct_child(&lower, &format!("{cv}\\uninstall\\"))
            || direct_child(&lower, &format!("{WOW_CV}\\uninstall\\"))),
        other => regscan::allowed(other, i.hive, &lower) && value.is_none(),
    }
}

fn shared_dlls(list: &mut Vec<RegIssue>) {
    let path = format!("{CV}\\SharedDLLs");
    let Ok(key) = Hive::Machine.open(&path) else { return };
    if !target::admin_has_rights(&key, KEY_SET_VALUE) { return; }
    for (name, value) in key.enum_values().flatten() {
        if value.vtype == REG_DWORD && missing(&name) {
            list.push(RegIssue::new(Hive::Machine, "shareddll", &path, Some(&name), &name));
        }
    }
}

fn scan_version_children(list: &mut Vec<RegIssue>, kind: &str, section: &str, mut check: impl FnMut(&RegKey, bool) -> Option<String>) {
    let (path, wow_path) = (format!("{CV}\\{section}"), format!("{WOW_CV}\\{section}"));
    for (hive, path, wow) in [(Hive::Machine, &path, false), (Hive::Machine, &wow_path, true), (Hive::User, &path, false)] {
        let Ok(key) = hive.open(path) else { continue };
        for name in key.enum_keys().flatten() {
            let Ok(sub) = target::open_read(&key, &name) else { continue };
            if let Some(detail) = check(&sub, wow) {
                if hive == Hive::Machine && !target::tree_deletable_by_admin(&sub) { continue; }
                list.push(RegIssue::new(hive, kind, &format!("{path}\\{name}"), None, &detail));
            }
        }
    }
}

fn version_command(raw: Option<String>, wow: bool) -> Option<String> {
    let raw = raw?;
    if wow && raw.contains('%') { None } else { first_path(&raw) }
}

fn app_paths(list: &mut Vec<RegIssue>) {
    scan_version_children(list, "apppath", "App Paths", |key, wow| {
        version_command(regbackup::read_string(key, ""), wow).filter(|path| missing(path))
    });
}

fn uninstall(list: &mut Vec<RegIssue>) {
    scan_version_children(list, "uninstall", "Uninstall", |key, wow| {
        if regbackup::read_dword(key, "SystemComponent") == Some(1)
            || regbackup::read_dword(key, "WindowsInstaller") == Some(1)
            || regbackup::has_value(key, "ParentKeyName")
        {
            return None;
        }
        let display = regbackup::read_string(key, "DisplayName")?;
        let command = regbackup::read_string(key, "UninstallString").or_else(|| regbackup::read_string(key, "QuietUninstallString"));
        let path = version_command(command, wow)?;
        if path.to_lowercase().contains("msiexec") || !missing(&path) { return None; }
        if let Some(location) = regbackup::read_string(key, "InstallLocation") {
            let location = location.trim().trim_matches('"');
            if !location.is_empty() && !missing(location) { return None; }
        }
        Some(format!("{display} -> {path}"))
    });
}

const KNOWN_FOLDERS: [(&str, &str); 8] = [
    ("{6D809377-6AF0-444B-8957-A3773F02200E}", "%ProgramW6432%"),
    ("{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}", "%ProgramFiles(x86)%"),
    ("{F38BF404-1D43-42F2-9305-67DE0B28FC23}", "%WINDIR%"),
    ("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}", "%WINDIR%\\System32"),
    ("{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}", "%WINDIR%\\SysWOW64"),
    ("{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}", "%APPDATA%"),
    ("{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}", "%LOCALAPPDATA%"),
    ("{62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}", "%PROGRAMDATA%"),
];

fn tray_exe(raw: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix('{') {
        let end = rest.find('}')?;
        let base = KNOWN_FOLDERS.iter().find(|(g, _)| g.len() == end + 2 && g[1..g.len() - 1].eq_ignore_ascii_case(&rest[..end]))?.1;
        let full = format!("{}\\{}", fsx::expand_env(base), rest[end + 1..].trim_start_matches('\\'));
        return (!full.contains('%')).then_some(full);
    }
    Path::new(raw).is_absolute().then(|| raw.to_string())
}

fn tray_icons(list: &mut Vec<RegIssue>) {
    let Ok(key) = Hive::User.open(TRAY_ICONS) else { return };
    for id in key.enum_keys().flatten() {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) { continue; }
        let Ok(sub) = target::open_read(&key, &id) else { continue };
        let Some(raw) = regbackup::read_string(&sub, "ExecutablePath") else { continue };
        let Some(exe) = tray_exe(&raw) else { continue };
        if exe.to_lowercase().contains("\\windowsapps\\") || !missing(&exe) { continue; }
        let tip = regbackup::read_string(&sub, "InitialTooltip").unwrap_or_default();
        let detail = if tip.is_empty() { exe } else { format!("{tip} -> {exe}") };
        list.push(RegIssue::new(Hive::User, "trayicon", &format!("{TRAY_ICONS}\\{id}"), None, &detail));
    }
}

fn leftover_folders(list: &mut Vec<RegIssue>) {
    for l in leftovers::scan() {
        let detail = leftovers::display(&l);
        list.push(RegIssue {
            hive: if l.admin { Hive::Machine } else { Hive::User },
            kind: if l.risky { "riskyleft" } else { "leftover" }.to_owned(),
            target: IssueTarget::Directory(l.path, l.evidence), detail, selected: false,
        });
    }
}

fn mui_cache(list: &mut Vec<RegIssue>) {
    let Ok(key) = Hive::User.open(MUI_PATH) else { return };
    for (name, value) in key.enum_values().flatten() {
        let lower = name.to_lowercase();
        if value.vtype != REG_SZ || (!lower.ends_with(".friendlyappname") && !lower.ends_with(".applicationcompany")) { continue; }
        let Some(cut) = name.rfind('.') else { continue };
        if missing(&name[..cut]) { list.push(RegIssue::new(Hive::User, "muicache", MUI_PATH, Some(&name), &name[..cut])); }
    }
}

pub fn fix_and_rescan(old: &[RegIssue], issues: &[RegIssue], backup_dir: &Path, errors: &mut Vec<(String, std::io::Error)>) -> (usize, Vec<RegIssue>) {
    let leftovers = issues.iter().any(|issue| is_leftover(&issue.kind));
    if leftovers { super::startup::invalidate_cache(); }
    let kinds: Vec<_> = KINDS.into_iter().filter(|k| (leftovers && is_leftover(k)) || issues.iter().any(|i| i.kind == *k)).collect();
    let scanned = scan_kinds(&kinds);
    let live = by_target(&scanned);
    let (mut fixed, mut attempted) = (0, false);
    for i in issues {
        if !allowed(i) {
            errors.push((i.display(), std::io::Error::other("refused")));
            data::log(&format!("registry refused {}", i.display()));
            continue;
        }
        if i.hive == Hive::Machine && !super::sys::is_admin() {
            errors.push((i.display(), std::io::Error::new(std::io::ErrorKind::PermissionDenied, "needs administrator rights")));
            continue;
        }
        let skipped = match live.get(&i.id()) {
            Some(versions) if versions.iter().any(|current| current.same_evidence(i)) => None,
            Some(_) => Some("regchanged"),
            None => Some("skipped"),
        };
        if let Some(reason) = skipped {
            errors.push((i.display(), std::io::Error::other(reason)));
            data::log(&format!("registry skipped {} {reason}", i.display()));
            continue;
        }
        attempted = true;
        match fix_one(i, backup_dir) {
            Ok(()) => { data::log(&format!("registry fixed {}", i.display())); fixed += 1; }
            Err(error) => { data::log(&format!("registry fix failed {} {error}", i.display())); errors.push((i.display(), error)); }
        }
    }
    let fresh = if attempted { scan_kinds(&kinds) } else { scanned };
    (fixed, merge(old, &kinds, fresh))
}

fn fix_one(i: &RegIssue, backup_dir: &Path) -> std::io::Result<()> {
    let (key_path, value) = match &i.target {
        IssueTarget::Directory(path, evidence) => return leftovers::recycle(path, evidence),
        IssueTarget::Registry { key, value } => (key, value),
    };
    match value {
        None => {
            let tree = i.hive.tree(key_path)?;
            regbackup::remove_tree(i.hive, key_path, &tree, backup_dir)
        }
        Some(v) => {
            let key = i.hive.open_write(key_path)?;
            regbackup::remove_value(i.hive, key_path, &key, v, backup_dir, &|| Ok(()))
        }
    }
}
