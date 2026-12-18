use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::engine::cleaner::{self, CleanTarget};
use crate::engine::{data, history, report};
use crate::i18n;

pub struct Outcome {
    pub freed: u64,
    pub removed: u64,
    pub failed: u64,
    pub in_use: u64,
    pub estimated: bool,
    pub notes: Vec<String>,
    pub left: u64,
    pub scan_skipped: u64,
    pub before_skipped: u64,
    pub report: Option<PathBuf>,
    pub save_errors: Vec<String>,
}

impl Outcome {
    pub fn incomplete(&self) -> bool {
        self.failed > 0 || self.before_skipped > 0 || self.scan_skipped > 0 || !self.save_errors.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![if self.freed == 0 && self.removed > 0 {
            i18n::fmt("toast.removed.entries", &[&count_label(true, self.removed)])
        } else { i18n::fmt("toast.freed", &[&data::format_size(self.freed)]) }];
        if self.in_use > 0 { parts.push(i18n::fmt("clean.in_use", &[&self.in_use.to_string()])); }
        let other = self.failed.saturating_sub(self.in_use);
        if other > 0 { parts.push(i18n::fmt("clean.failed", &[&other.to_string()])); }
        if self.before_skipped > 0 || self.scan_skipped > 0 {
            parts.push(i18n::get("clean.incomplete"));
        } else if self.freed > 0 || self.removed == 0 || self.left > 0 {
            let key = if self.estimated { "clean.remaining.estimate" } else { "clean.remaining" };
            parts.push(i18n::fmt(key, &[&data::format_size(self.left)]));
        }
        parts.join(" · ")
    }
}

fn result_notes(lines: &[report::Line<'_>]) -> Vec<String> {
    let mut notes = Vec::new();
    let mut skipped = Vec::new();
    for line in lines {
        if let Some(note) = line.after.windows_notice() {
            notes.push(format!("{} · {note}", line.name));
        } else if line.after.failed > 0 {
            skipped.push(line);
        }
    }
    if !skipped.is_empty() {
        skipped.sort_by_key(|line| std::cmp::Reverse(line.after.failed));
        let mut items: Vec<_> = skipped.iter().take(3).map(|line| {
            let reason = line.after.file_notice().unwrap_or_else(|| line.after.failed.to_string());
            format!("{} ({reason})", line.name)
        }).collect();
        if skipped.len() > 3 { items.push(i18n::fmt("clean.more", &[&(skipped.len() - 3).to_string()])); }
        notes.push(items.join(" · "));
    }
    notes
}

pub fn apply_saved(targets: &mut [CleanTarget], ids: Vec<String>) {
    let old_shader = ids.iter().any(|id| id == "shader");
    for target in targets {
        target.selected = ids.contains(&target.id) || (old_shader && matches!(target.id.as_str(), "directx" | "drivershader"));
    }
}

pub fn selected(targets: &[CleanTarget], admin: bool) -> Vec<usize> {
    targets.iter().enumerate().filter_map(|(index, target)| {
        target.selected_for(admin).then_some(index)
    }).collect()
}

#[derive(Default, PartialEq, Eq)]
pub struct SelectionTotals {
    pub categories: usize,
    pub ready: usize,
    pub bytes: u64,
    pub count: u64,
    registry: u64,
    pub complete: bool,
    pub deferred: Option<&'static str>,
}

impl SelectionTotals {
    pub fn collect(targets: &[CleanTarget], admin: bool) -> Self {
        let mut total = Self { complete: true, ..Self::default() };
        for t in targets.iter().filter(|t| t.selected_for(admin)) {
            total.categories += 1;
            total.complete &= t.scan_complete();
            if !t.scanned {
                if t.on_demand() && t.scan_skipped == 0 {
                    total.deferred = Some("native.clean.summary.on_demand");
                } else if t.delivery_pending && total.deferred.is_none() {
                    total.deferred = Some("native.clean.summary.pending");
                }
                continue;
            }
            total.ready += usize::from(t.bytes > 0 || t.count > 0);
            total.bytes = total.bytes.saturating_add(t.bytes);
            total.count = total.count.saturating_add(t.count);
            total.registry = total.registry.saturating_add(t.registry_count);
        }
        total
    }

    pub fn amount(&self) -> String {
        let size = data::format_size(self.bytes);
        if self.registry == 0 {
            return if self.bytes == 0 && self.count > 0 { count_label(false, self.count) } else { size };
        }
        let values = if self.registry == 1 { i18n::get("count.registry.one") }
            else { i18n::fmt("count.registry", &[&self.registry.to_string()]) };
        if self.bytes == 0 && self.registry == self.count { return values; }
        let files = if self.bytes == 0 { count_label(false, self.count.saturating_sub(self.registry)) } else { size };
        i18n::fmt("count.mixed", &[&files, &values])
    }
}

pub fn estimates_to_refresh(targets: &[CleanTarget], admin: bool) -> Vec<usize> {
    let mut refresh = selected(targets, admin);
    refresh.retain(|&i| targets[i].refresh_before_confirm());
    refresh.sort_by_key(|&i| !targets[i].on_demand());
    refresh
}

#[derive(Clone, PartialEq, Eq)]
struct ConfirmedItem {
    id: String,
    generation: u64,
    limit: Option<(u64, u64)>,
}

impl From<&CleanTarget> for ConfirmedItem {
    fn from(target: &CleanTarget) -> Self {
        let limit = ((target.windows_estimate() || target.recycle) && target.scanned).then_some((target.bytes, target.count));
        Self { id: target.id.clone(), generation: target.scan_generation, limit }
    }
}

pub struct Confirmation {
    pub prompt: String,
    items: Vec<ConfirmedItem>,
    total: SelectionTotals,
    keep_recent: bool,
    root: Arc<Path>,
}

impl Confirmation {
    pub fn prepare(targets: &[CleanTarget], admin: bool) -> Result<Self, String> {
        let selection = selected(targets, admin);
        if selection.is_empty() { return Err(i18n::get("msg.nothing")); }
        let items = || selection.iter().map(|&index| &targets[index]);
        let keep_recent = cleaner::keep_recent();
        let total = SelectionTotals::collect(targets, admin);
        let windows_only = items().all(CleanTarget::admin_estimate);
        if windows_only && total.ready == 0 {
            let errors: Vec<_> = items().filter_map(|t| {
                t.windows_notice().map(|reason| format!("{} · {reason}", i18n::get(&format!("t.{}", t.id))))
            }).collect();
            return Err(if errors.is_empty() { i18n::get("clean.windows.empty") } else { errors.join("\n") });
        }
        let mut prompt = if windows_only {
            i18n::get("confirm.windows.only")
        } else if total.complete {
            let key = if items().any(CleanTarget::admin_estimate) { "confirm.windows.mixed" } else { "confirm.clean.text" };
            i18n::fmt(key, &[&total.amount()])
        } else if total.ready > 0 {
            i18n::fmt("native.clean.partial", &[&total.amount()])
        } else {
            i18n::get("native.clean.unmeasured")
        };
        for target in items().filter(|t| t.admin_estimate()) {
            let name = i18n::get(&format!("t.{}", target.id));
            let estimate = if target.scanned { data::format_size(target.bytes) } else { i18n::get("confirm.windows.skipped") };
            prompt.push_str(&format!("\n{name} · {estimate}"));
        }
        for (warn, key) in [
            (!keep_recent && !windows_only, "confirm.allages"),
            (items().any(|target| target.recycle), "confirm.recycle"),
            (items().any(|target| target.on_demand() && target.scanned && target.bytes > 0), "confirm.updatecleanup"),
        ] {
            if warn { prompt.push('\n'); prompt.push_str(&i18n::get(key)); }
        }
        let items = items().map(ConfirmedItem::from).collect();
        Ok(Self { prompt, total, items, keep_recent, root: data::root() })
    }

    pub fn validate(&self, targets: &[CleanTarget], admin: bool) -> Option<Vec<usize>> {
        let selection = selected(targets, admin);
        let items = selection.iter().map(|&i| ConfirmedItem::from(&targets[i]));
        (self.keep_recent == cleaner::keep_recent() && self.root == data::root()
            && items.eq(self.items.iter().cloned()) && self.total == SelectionTotals::collect(targets, admin)).then_some(selection)
    }
}

fn saved_records(history: std::io::Result<()>, report: std::io::Result<Option<PathBuf>>) -> (Option<PathBuf>, Vec<String>) {
    let mut errors = Vec::new();
    if let Err(error) = history {
        errors.push(i18n::fmt("save.history.failed", &[&crate::action_error::error_text(&error)]));
    }
    let saved = report.unwrap_or_else(|error| {
        errors.push(i18n::fmt("save.report.failed", &[&crate::action_error::error_text(&error)]));
        None
    });
    (saved, errors)
}

pub fn run(targets: &mut [CleanTarget], indices: &[usize]) -> Outcome {
    let before: Vec<_> = indices.iter().map(|&i| targets[i].clone()).collect();
    let (updates, others): (Vec<_>, Vec<_>) = indices.iter().copied().partition(|&i| targets[i].on_demand());
    cleaner::run_parallel(targets, Some(&others), cleaner::clean);
    for index in updates { cleaner::clean(&mut targets[index]); }
    cleaner::run_parallel(targets, Some(indices), cleaner::rescan_after_clean);
    let lines: Vec<_> = before.iter().zip(indices).map(|(before, &i)| report::Line {
        name: i18n::get(&format!("t.{}", before.id)), before, after: &targets[i],
    }).collect();
    let freed = lines.iter().map(|line| line.after.freed).fold(0u64, u64::saturating_add);
    let failed = lines.iter().map(|line| line.after.failed).fold(0u64, u64::saturating_add);
    let (report, save_errors) = saved_records(
        history::record("clean", freed, failed, indices.len() as u64), report::write_clean(&lines),
    );
    Outcome {
        freed,
        removed: lines.iter().map(|line| line.after.removed).fold(0u64, u64::saturating_add),
        failed,
        in_use: lines.iter().map(|line| line.after.in_use()).fold(0u64, u64::saturating_add),
        estimated: lines.iter().any(|line| line.after.windows_estimate() && line.after.bytes > 0),
        notes: result_notes(&lines),
        left: lines.iter().map(|line| line.after.bytes).fold(0u64, u64::saturating_add),
        scan_skipped: lines.iter().map(|line| line.after.scan_skipped).fold(0u64, u64::saturating_add),
        before_skipped: before.iter().map(|target| target.scan_skipped).fold(0u64, u64::saturating_add),
        report, save_errors,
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
        "directx" | "drivershader" => ("cpu", 2),
        "updatecleanup" | "wu" => ("download", 1),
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
        "defenderfiles" => ("shield", 1),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_records_are_distinct_from_failed_writes() {
        let fail = || std::io::Error::other("disk full");
        assert_eq!(saved_records(Ok(()), Ok(None)), (None, vec![]));
        let path = PathBuf::from("report.txt");
        let (saved, errors) = saved_records(Err(fail()), Ok(Some(path.clone())));
        assert_eq!(saved, Some(path));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("History"));
        let (saved, errors) = saved_records(Err(fail()), Err(fail()));
        assert!(saved.is_none());
        assert_eq!(errors.len(), 2);
        assert!(errors[1].contains("report"));
    }

    #[test]
    fn equal_totals_do_not_reuse_another_scan() {
        let mut item = CleanTarget::default();
        item.scan_generation = 10;
        let confirmed = ConfirmedItem::from(&item);
        let mut other = item.clone();
        assert!(confirmed == ConfirmedItem::from(&other));
        other.scan_generation += 1;
        assert!(confirmed != ConfirmedItem::from(&other));
    }
}
