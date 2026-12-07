use std::fmt::Write as _;
use std::path::PathBuf;

use super::cleaner::CleanTarget;
use super::{data, fsx, settings, sys};

pub struct Line<'a> {
    pub name: String,
    pub before: &'a CleanTarget,
    pub after: &'a CleanTarget,
}

const KEEP: usize = 20;

pub fn write_clean(lines: &[Line]) -> Option<PathBuf> {
    let _location = data::use_location();
    if !settings::reports_on() { return None; }
    let s = sys::now_local();
    let directory = fsx::PinnedDir::create_private(&data::root()).and_then(|root| root.private_child("reports".as_ref())).ok()?;
    let name = format!("clean-{}.txt", sys::stamp_name());
    let path = directory.path().join(&name);
    let mut out = String::new();
    let _ = write!(out,
        "Wisping - clean report {:04}-{:02}-{:02} {:02}:{:02}:{:02}\r\n\r\n\
         How cleaning works\r\n\
         - Only files inside the locations listed below are deleted, with the masks shown.\r\n\
         - Temp locations keep every file newer than the age shown. Junctions and symbolic links are never followed.\r\n\
         - Files are deleted for good (not moved to the Recycle Bin). Files in use are skipped.\r\n\
         - After cleaning, every selected location is scanned again; the remaining size below is that new scan, not an estimate.\r\n\r\n",
        s.year, s.month, s.day, s.hour, s.minute, s.second);
    let (mut before_bytes, mut before_count, mut freed, mut failed, mut left, mut left_count, mut scan_before, mut scan_after) = (0, 0, 0, 0, 0, 0, 0, 0);
    for l in lines {
        before_bytes += l.before.bytes;
        before_count += l.before.count;
        freed += l.after.freed;
        failed += l.after.failed;
        left += l.after.bytes;
        left_count += l.after.count;
        scan_before += l.before.scan_skipped;
        scan_after += l.after.scan_skipped;
    }
    let _ = write!(out,
        "Totals\r\n  Before: {} in {} files\r\n  Deleted: {}\r\n  Skipped or failed: {} entries\r\n  Left after a new scan: {} in {} files\r\n\r\n",
        data::format_size(before_bytes), before_count, data::format_size(freed), failed, data::format_size(left), left_count);
    if scan_before > 0 || scan_after > 0 {
        let _ = write!(out, "Incomplete scans\r\n  Unreadable entries before cleaning: {}\r\n  Unreadable entries after cleaning: {}\r\n\r\n", scan_before, scan_after);
    }
    let admin = sys::is_admin();
    for l in lines {
        let _ = write!(out, "[{}]\r\n", l.name);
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
    directory.write_file(name.as_ref(), out.as_bytes()).ok()?;
    let mut names: Vec<_> = std::fs::read_dir(directory.path()).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name())
        .filter(|n| n.to_str().is_some_and(|n| n.starts_with("clean-") && n.ends_with(".txt")))
        .collect();
    names.sort();
    for name in names.iter().rev().skip(KEEP) {
        let _ = directory.remove_file(name);
    }
    Some(path)
}
