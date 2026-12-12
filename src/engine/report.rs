use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::PathBuf;

use super::cleaner::CleanTarget;
use super::{data, fsx, settings, sys};

pub struct Line<'a> {
    pub name: String,
    pub before: &'a CleanTarget,
    pub after: &'a CleanTarget,
}

const KEEP: usize = 20;
const HEADER: &str = "Wisping - clean report ";

pub fn write_clean(lines: &[Line]) -> Option<PathBuf> {
    let _location = data::use_location();
    if !settings::reports_on() { return None; }
    let s = sys::now_local();
    let directory = fsx::PinnedDir::create_private(&data::root()).and_then(|root| root.private_child("reports".as_ref())).ok()?;
    let mut out = String::new();
    let _ = write!(out,
        "{HEADER}{:04}-{:02}-{:02} {:02}:{:02}:{:02}\r\n\r\n\
         How cleaning works\r\n\
         - File rules use the locations and masks shown below.\r\n\
         - Windows Disk Cleanup provides estimates without file counts. Reclaimed space is checked against a new estimate.\r\n\
         - Temp locations keep every file newer than the age shown. Junctions and symbolic links are never followed.\r\n\
         - Files are deleted for good (not moved to the Recycle Bin). Files in use are skipped.\r\n\
         - Remaining sizes come from a new scan after cleaning.\r\n\r\n",
        s.year, s.month, s.day, s.hour, s.minute, s.second);
    let (mut before_bytes, mut before_count, mut freed, mut failed, mut left, mut left_count, mut scan_before, mut scan_after) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for l in lines {
        before_bytes = before_bytes.saturating_add(l.before.bytes);
        before_count = before_count.saturating_add(l.before.count);
        freed = freed.saturating_add(l.after.freed);
        failed = failed.saturating_add(l.after.failed);
        left = left.saturating_add(l.after.bytes);
        left_count = left_count.saturating_add(l.after.count);
        scan_before = scan_before.saturating_add(l.before.scan_skipped);
        scan_after = scan_after.saturating_add(l.after.scan_skipped);
    }
    let _ = write!(out,
        "Totals\r\n  Before: {} ({} counted items)\r\n  Freed: {}\r\n  Skipped or failed: {} entries\r\n  Left after a new scan: {} ({} counted items)\r\n\r\n",
        data::format_size(before_bytes), before_count, data::format_size(freed), failed, data::format_size(left), left_count);
    if scan_before > 0 || scan_after > 0 {
        let _ = write!(out, "Incomplete scans\r\n  Unreadable entries before cleaning: {}\r\n  Unreadable entries after cleaning: {}\r\n\r\n", scan_before, scan_after);
    }
    let admin = sys::is_admin();
    for l in lines {
        let _ = write!(out, "[{}]\r\n", l.name);
        if l.before.windows_estimate() {
            let amount = |t: &CleanTarget| if t.scanned { data::format_size(t.bytes) } else { "Unavailable".to_owned() };
            let _ = write!(out,
                "  Managed by Windows Disk Cleanup\r\n  Estimated before: {}\r\n  Estimated space reclaimed: {}\r\n  Skipped or failed: {}\r\n  Estimated after: {}\r\n",
                amount(l.before), data::format_size(l.after.freed), l.after.failed, amount(l.after));
            if l.after.update_unchanged {
                out.push_str("  Windows completed the request. The estimate did not change. No space was counted for this category.\r\n");
            }
            continue;
        }
        if l.before.is_delivery() {
            out.push_str("  Location: Windows Delivery Optimization cache (completed, unpinned files only)\r\n");
        }
        if l.before.recycle {
            out.push_str("  Location: Recycle Bin of every drive (emptied through Windows)\r\n");
        }
        if l.before.shortcuts {
            out.push_str("  Only shortcuts whose target is missing from a fixed drive are deleted.\r\n");
        }
        for key in &l.before.reg {
            match key.split_once('|') {
                Some((k, v)) => { let _ = write!(out, "  Location: HKCU\\{}  (only the value \"{}\", the key is kept)\r\n", k, v); }
                None => { let _ = write!(out, "  Location: HKCU\\{}  (values only, keys are kept)\r\n", key); }
            }
        }
        for src in &l.before.sources {
            let hours = super::cleaner::effective_age(src);
            let age = if hours > 0 { format!(", keeps files newer than {} h", hours) } else { String::new() };
            let skipped = if src.admin && !admin { ", skipped without administrator rights" } else { "" };
            let _ = write!(out, "  Location: {}  mask {}{}{}{}\r\n", src.dir, src.mask, if src.recurse { ", subfolders included" } else { "" }, age, skipped);
        }
        let _ = write!(out,
            "  Before: {} in {} files\r\n  Deleted: {} in {} items\r\n  Skipped or failed: {}\r\n  Left after a new scan: {} in {} items\r\n",
            data::format_size(l.before.bytes), l.before.count, data::format_size(l.after.freed), l.after.removed, l.after.failed, data::format_size(l.after.bytes), l.after.count);
        if l.before.scan_skipped > 0 || l.after.scan_skipped > 0 {
            let _ = write!(out, "  Unreadable entries before cleaning: {}\r\n  Unreadable entries after cleaning: {}\r\n", l.before.scan_skipped, l.after.scan_skipped);
        }
        if settings::log_on() {
            for p in &l.after.fail_samples {
                let _ = write!(out, "    skipped: {}\r\n", p);
            }
        }
        out.push_str("\r\n");
    }
    save_report(&directory, &sys::stamp_name(), out.as_bytes()).ok()
}

fn report_id(name: &str) -> Option<(&str, u32)> {
    let stem = name.strip_prefix("clean-")?.strip_suffix(".txt")?;
    let (stamp, suffix) = stem.split_at_checked(15)?;
    if !sys::valid_stamp(stamp) { return None; }
    if suffix.is_empty() { return Some((stamp, 0)); }
    let digits = suffix.strip_prefix('_')?;
    if digits.len() != 10 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let sequence: u32 = digits.parse().ok()?;
    (sequence > 0).then_some((stamp, sequence))
}

fn open_report(directory: &fsx::PinnedDir, name: &str) -> io::Result<std::fs::File> {
    let mut file = directory.open_removable_file(name.as_ref(), true)?;
    fsx::ensure_default_stream(&file)?;
    let mut head = [0; HEADER.len()];
    file.read_exact(&mut head)?;
    if head != HEADER.as_bytes() { return Err(io::Error::other("unrecognized report")); }
    Ok(file)
}

fn save_report(directory: &fsx::PinnedDir, stamp: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writer = super::lock::LockExt::locked(&WRITER);
    let exhausted = || io::Error::other("report sequence exhausted");
    let mut names = Vec::new();
    let mut sequence = 0u32;
    for entry in std::fs::read_dir(directory.path())? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some((date, serial)) = report_id(&name) else { continue };
        if entry.file_type()?.is_file() && open_report(directory, &name).is_ok() {
            if date == stamp && let Some(next) = serial.checked_add(1) { sequence = sequence.max(next); }
            names.push(name);
        }
    }
    let name = loop {
        let name = if sequence == 0 { format!("clean-{stamp}.txt") } else { format!("clean-{stamp}_{sequence:010}.txt") };
        match directory.write_new_file(name.as_ref(), bytes) {
            Ok(()) => break name,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => sequence = sequence.checked_add(1).ok_or_else(exhausted)?,
            Err(error) => return Err(error),
        }
    };
    names.sort_unstable();
    for old in names.iter().rev().skip(KEEP - 1) {
        let _ = open_report(directory, old).and_then(fsx::remove_open_file);
    }
    Ok(directory.path().join(name))
}
