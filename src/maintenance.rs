use std::io;

use crate::engine::regbackup::Hive;
use crate::engine::registry::{self, RegIssue};
use crate::engine::startup::{self, StartupEntry, StartupKind};
use crate::engine::{data, history, tools};
use crate::i18n;

pub fn disk_locations() -> Vec<(String, std::path::PathBuf)> {
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use std::path::PathBuf;

    let mut v = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{}:\\", letter);
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let kind = unsafe { GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr())) };
        if kind == 2 || kind == 3 {
            let system = crate::engine::winenv::var("SystemDrive").is_some_and(|d| d.to_ascii_uppercase().starts_with(letter));
            let name = if system { i18n::get("disk.loc.system") } else { i18n::fmt("disk.loc.fixed", &[&letter.to_string()]) };
            v.push((name, PathBuf::from(root)));
        }
    }
    if let Some(p) = crate::engine::winenv::var("USERPROFILE") {
        let path = PathBuf::from(p);
        if crate::engine::fsx::local_drive_path(&path.to_string_lossy()) {
            v.push((i18n::get("disk.loc.user"), path));
        }
    }
    if let Some(p) = crate::engine::winenv::var("LOCALAPPDATA") {
        let path = PathBuf::from(p);
        if crate::engine::fsx::local_drive_path(&path.to_string_lossy()) {
            v.push((i18n::get("disk.loc.appdata"), path));
        }
    }
    v
}

pub fn disk_extra_locations(shown: &[(String, std::path::PathBuf)]) -> Vec<(String, std::path::PathBuf)> {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let mut seen: HashSet<String> = shown.iter().take(4).map(|(_, p)| norm(p)).collect();
    let mut out = Vec::new();
    let mut push_unique = |label: String, path: PathBuf| {
        let key = norm(&path);
        if seen.insert(key) {
            out.push((label, path));
        }
    };
    for (label, path) in disk_locations() {
        push_unique(label, path);
    }
    let mut push_dir = |label: String, path: PathBuf| {
        if crate::engine::fsx::local_drive_path(&path.to_string_lossy())
            && crate::engine::fsx::plain_dir(&path) == Some(true)
        {
            push_unique(label, path);
        }
    };
    if let Some(home) = crate::engine::winenv::var("USERPROFILE") {
        let home = PathBuf::from(home);
        for (sub, key) in [("Desktop", "disk.loc.desktop"), ("Downloads", "disk.loc.downloads"), ("Documents", "disk.loc.documents")] {
            push_dir(i18n::get(key), home.join(sub));
        }
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(val) = crate::engine::winenv::var(var) {
            let path = PathBuf::from(&val);
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(val);
            push_dir(name, path);
        }
    }
    if let Some(tmp) = crate::engine::winenv::var("TEMP") {
        push_dir(i18n::get("disk.loc.temp"), PathBuf::from(tmp));
    }
    out
}

pub fn low_disk_warning(drives: &[crate::engine::drives::Drive]) -> Option<String> {
    let system = crate::engine::winenv::var("SystemDrive").unwrap_or_else(|| "C:".into());
    let drive = drives.iter().find(|drive| drive.total > 0 && drive.name.eq_ignore_ascii_case(&system))?;
    let percent = 100.0 * drive.free.min(drive.total) as f64 / drive.total as f64;
    (percent < 10.0 || drive.free < 10 * 1024 * 1024 * 1024).then(|| {
        i18n::fmt("lowdisk.text", &[&drive.name, &data::format_size(drive.free), &format!("{percent:.0}%")])
    })
}

pub fn startup_style(e: &StartupEntry) -> (&'static str, &'static str, usize) {
    match e.kind {
        StartupKind::Run if e.approved_sub.is_empty() && e.key_path.to_lowercase().contains("windows nt\\currentversion\\windows") => ("s.legacyrun", "power", 1),
        StartupKind::Run if e.approved_sub.is_empty() && e.key_path.to_lowercase().contains("\\policies\\") => ("s.policyrun", "power", 1),
        StartupKind::Run if e.approved_sub.is_empty() => ("s.runonce", "power", 1),
        StartupKind::Run => ("s.run", "power", 1),
        StartupKind::Advanced => ("s.advanced", "shield", 6),
        StartupKind::Folder => ("s.folder", "power", 5),
        StartupKind::Packaged => ("s.packaged", "power", 2),
        StartupKind::Task => ("s.task", "clock", 3),
        StartupKind::Context => ("s.context", "wrench", 4),
        StartupKind::Service => ("s.service", "cpu", 6),
    }
}

pub fn startup_needs_admin(entry: &StartupEntry, delete: bool) -> bool {
    match entry.kind {
        StartupKind::Service => true,
        StartupKind::Task => false,
        StartupKind::Context => entry.hive == Hive::Machine || (!delete && !entry.value_name.is_empty()),
        _ => entry.hive == Hive::Machine,
    }
}

pub fn startup_can_toggle(entry: &StartupEntry, admin: bool) -> bool {
    !(entry.policy || entry.system || entry.kind == StartupKind::Advanced
        || (entry.kind == StartupKind::Run && entry.approved_sub.is_empty())
        || (!admin && startup_needs_admin(entry, false)))
}

pub fn startup_can_delete(entry: &StartupEntry, admin: bool) -> bool {
    !(matches!(entry.kind, StartupKind::Packaged | StartupKind::Advanced) || entry.system
        || (!admin && startup_needs_admin(entry, true)))
}

pub fn startup_visible(entry: &StartupEntry, show_system: bool) -> bool {
    show_system || !(entry.system || entry.kind == StartupKind::Advanced)
}

pub fn remove_startup(entry: &StartupEntry) -> io::Result<Vec<StartupEntry>> {
    let backup = data::new_backup_dir()?;
    let result = startup::delete(entry, &backup);
    tools::remove_empty_backup(&backup);
    drop(backup);
    result?;
    startup::invalidate_cache();
    Ok(startup::list_cached())
}

pub fn issue_tint(kind: &str) -> i32 {
    match kind {
        "shareddll" => 1,
        "apppath" => 2,
        "uninstall" => 3,
        "com" => 4,
        "extension" => 5,
        "openwith" => 6,
        "trayicon" => 3,
        "leftover" => 5,
        "riskyleft" => 6,
        _ => 7,
    }
}

pub fn issue_locked(issue: &RegIssue, admin: bool) -> bool {
    issue.hive == Hive::Machine && !admin
}

pub fn selected_issues(issues: &[RegIssue], admin: bool) -> Vec<RegIssue> {
    issues.iter().filter(|issue| issue.selected && !issue_locked(issue, admin)).cloned().collect()
}

pub fn repair_prompt(chosen: &[RegIssue]) -> (String, String, bool) {
    let title = i18n::fmt("confirm.fix.title", &[&chosen.len().to_string()]);
    let mut text = i18n::get("confirm.fix.text");
    let risky = chosen.iter().any(|issue| issue.kind == "riskyleft");
    if risky {
        text.push_str("\n\n");
        text.push_str(&i18n::get("confirm.fix.risky"));
    }
    (title, text, risky)
}

pub fn issue_bulk_eligible(issue: &RegIssue, admin: bool) -> bool {
    !issue_locked(issue, admin) && !registry::is_leftover(&issue.kind)
}

pub fn toggle_standard_issues(issues: &mut [RegIssue], admin: bool) {
    let chosen = !issues.iter().filter(|issue| issue_bulk_eligible(issue, admin)).all(|issue| issue.selected);
    for issue in issues.iter_mut().filter(|issue| issue_bulk_eligible(issue, admin)) {
        issue.selected = chosen;
    }
}

pub struct Repair {
    pub issues: Vec<RegIssue>,
    pub fixed: usize,
    pub total: usize,
    pub errors: Vec<(String, io::Error)>,
}

pub fn repair(old: &[RegIssue], chosen: &[RegIssue], before: impl FnOnce()) -> io::Result<Repair> {
    let backup = data::new_backup_dir()?;
    before();
    let mut errors = Vec::new();
    let (fixed, issues) = registry::fix_and_rescan(old, chosen, &backup, &mut errors);
    tools::remove_empty_backup(&backup);
    let total = chosen.len();
    history::record("fix", fixed as u64, total as u64, 0);
    Ok(Repair { issues, fixed, total, errors })
}
