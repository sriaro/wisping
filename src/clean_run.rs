use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::cleaner::{self, CleanTarget};
use crate::engine::{data, history, report};
use crate::i18n;

pub struct Outcome {
    pub freed: u64,
    pub failed: u64,
    pub left: u64,
    pub scan_skipped: u64,
    pub before_skipped: u64,
    pub report: Option<PathBuf>,
}

pub fn apply_saved(targets: &mut [CleanTarget], ids: Vec<String>) {
    for target in targets {
        target.selected = ids.contains(&target.id);
    }
}

pub fn selected(targets: &[CleanTarget], admin: bool) -> Vec<usize> {
    targets.iter().enumerate().filter_map(|(index, target)| {
        (target.selected && (admin || !target.needs_admin)).then_some(index)
    }).collect()
}

pub struct Confirmation {
    pub prompt: String,
    ids: Vec<String>,
    keep_recent: bool,
    root: Arc<Path>,
}

impl Confirmation {
    pub fn prepare(targets: &[CleanTarget], admin: bool) -> Option<Self> {
        let selection = selected(targets, admin);
        if selection.is_empty() { return None; }
        let items = || selection.iter().map(|&index| &targets[index]);
        let keep_recent = cleaner::keep_recent();
        let complete = items().all(|target| target.scanned && target.scan_skipped == 0);
        let mut prompt = if complete {
            let bytes = items().map(|target| target.bytes).fold(0u64, u64::saturating_add);
            i18n::fmt("confirm.clean.text", &[&data::format_size(bytes)])
        } else {
            i18n::get("native.clean.unmeasured")
        };
        for (warn, key) in [(!keep_recent, "confirm.allages"), (items().any(|target| target.recycle), "confirm.recycle")] {
            if warn { prompt.push('\n'); prompt.push_str(&i18n::get(key)); }
        }
        Some(Self { prompt, ids: items().map(|target| target.id.clone()).collect(), keep_recent, root: data::root() })
    }

    pub fn validate(&self, targets: &[CleanTarget], admin: bool) -> Option<Vec<usize>> {
        let selection = selected(targets, admin);
        let ids = selection.iter().map(|&index| &targets[index].id);
        (self.keep_recent == cleaner::keep_recent() && self.root == data::root() && ids.eq(&self.ids)).then_some(selection)
    }
}

pub fn run(targets: &mut [CleanTarget], indices: &[usize]) -> Outcome {
    let before: Vec<_> = indices.iter().map(|&i| targets[i].clone()).collect();
    cleaner::run_parallel(targets, Some(indices), cleaner::clean);
    cleaner::run_parallel(targets, Some(indices), cleaner::scan);
    let lines: Vec<_> = before.iter().zip(indices).map(|(before, &i)| report::Line {
        name: i18n::get(&format!("t.{}", before.id)), before, after: &targets[i],
    }).collect();
    let freed = lines.iter().map(|line| line.after.freed).fold(0u64, u64::saturating_add);
    let failed = lines.iter().map(|line| line.after.failed).fold(0u64, u64::saturating_add);
    history::record("clean", freed, failed, indices.len() as u64);
    Outcome {
        freed,
        failed,
        left: lines.iter().map(|line| line.after.bytes).fold(0u64, u64::saturating_add),
        scan_skipped: lines.iter().map(|line| line.after.scan_skipped).fold(0u64, u64::saturating_add),
        before_skipped: before.iter().map(|target| target.scan_skipped).fold(0u64, u64::saturating_add),
        report: report::write_clean(&lines),
    }
}

pub fn cat_style(id: &str) -> (&'static str, i32) {
    match id {
        "usertemp" => ("folder", 0),
        "wintemp" => ("grid", 1),
        "thumb" => ("image", 2),
        "recent" => ("clock", 7),
        "shortcuts" => ("file", 3),
        "crash" => ("alert", 3),
        "shader" => ("cpu", 2),
        "wu" => ("download", 1),
        "do" => ("share", 5),
        "logs" => ("file", 7),
        "chrome" => ("globe", 5),
        "edge" => ("globe", 1),
        "brave" => ("globe", 3),
        "firefox" => ("globe", 4),
        "otherbrowsers" => ("globe", 2),
        "history" => ("clock", 4),
        "cookies" => ("globe", 6),
        "explorer" => ("folder", 5),
        "prefetch" => ("zap", 3),
        "sessions" => ("clock", 3),
        "metrics" => ("alert", 7),
        "iecache" => ("globe", 1),
        "iedata" => ("globe", 2),
        "wintools" => ("wrench", 7),
        "rdp" => ("share", 1),
        "defender" => ("shield", 1),
        "steam" => ("zap", 1),
        "launchers" => ("zap", 5),
        "onedrive" => ("download", 1),
        "nvidia" => ("cpu", 5),
        "winrar" => ("archive", 3),
        "devcache" => ("box", 2),
        "appcache" => ("box", 5),
        "office" => ("file", 5),
        "adobe" => ("image", 5),
        "storeapps" => ("box", 1),
        "recycle" => ("trash", 6),
        "aiapps" => ("sparkles", 4),
        "aicli" => ("file", 4),
        "aigpu" => ("cpu", 4),
        "aimodelcache" => ("download", 4),
        "aihistory" => ("clock", 4),
        "aimodels" => ("database", 4),
        _ => ("box", 7),
    }
}

pub fn count_label(entries: bool, n: u64) -> String {
    match (n, entries) {
        (1, false) => i18n::get("count.file.one"),
        (1, true) => i18n::get("count.entry.one"),
        (_, false) => i18n::fmt("count.files", &[&n.to_string()]),
        (_, true) => i18n::fmt("count.entries", &[&n.to_string()]),
    }
}

pub fn ltr(text: &str) -> String {
    let control = |c: char| matches!(c as u32, 0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069);
    let clean: String = text.chars().map(|c| if control(c) { '\u{FFFD}' } else { c }).collect();
    let rtl = clean.chars().any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF));
    if rtl { format!("\u{200E}{}", clean) } else { clean }
}

pub fn mid_ellipsis(s: &str, max: usize) -> String {
    if max < 3 {
        return s.chars().take(max).collect();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let head = max / 3;
    let tail = max - head - 1;
    let a: String = chars[..head].iter().collect();
    let b: String = chars[chars.len() - tail..].iter().collect();
    format!("{}…{}", a, b)
}

pub fn detail_style(name: &str, reg: bool) -> (&'static str, i32) {
    if reg {
        return ("database", 2);
    }
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "gguf" | "safetensors" | "onnx" | "pt" | "pth" | "ckpt" => return ("cpu", 2),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" => return ("image", 4),
        "log" | "dmp" | "etl" | "wer" | "tmp" => return ("alert", 3),
        _ => {}
    }
    if name.contains(':') && !name.contains('\\') && !name.contains('/') {
        return ("cpu", 2);
    }
    if !ext.is_empty() && ext.len() <= 5 && !name.contains('\\') && !name.contains('/') {
        return ("file", 7);
    }
    ("folder", 1)
}
