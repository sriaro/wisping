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

fn mixed_scope(target: &CleanTarget) -> bool {
    target.available(false) && target.sources.iter().any(|s| s.admin)
}

pub fn selection_id(target: &CleanTarget, admin: bool) -> String {
    if mixed_scope(target) {
        let scope = if admin { "admin" } else { "user" };
        format!("{}:{scope}", target.id)
    } else {
        target.id.clone()
    }
}

pub fn apply_saved(targets: &mut [CleanTarget], ids: &[String]) {
    let old_shader = ids.iter().any(|id| id == "shader");
    for target in targets {
        target.selected = ids.contains(&target.id)
            || (mixed_scope(target) && [false, true].iter().any(|&admin| ids.contains(&selection_id(target, admin))))
            || (old_shader && matches!(target.id.as_str(), "directx" | "drivershader"));
    }
}

pub fn apply_silent(targets: &mut [CleanTarget], saved: Option<&[String]>, admin: bool) -> Vec<String> {
    let ids = saved.unwrap_or_default();
    if saved.is_some() { apply_saved(targets, ids); }
    let mut held = Vec::new();
    for t in targets.iter_mut().filter(|t| t.selected && mixed_scope(t)) {
        let authorized = ids.contains(&selection_id(t, true)) && !ids.contains(&t.id) && !ids.contains(&selection_id(t, false));
        if authorized && !admin { held.push(t.id.clone()); }
        if !authorized || !admin { t.sources.retain(|s| !s.admin); }
    }
    held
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
                if t.delivery_pending {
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
    admin: bool,
    items: Vec<ConfirmedItem>,
    total: SelectionTotals,
    keep_recent: bool,
    keep_backups: bool,
    root: Arc<Path>,
}

impl Confirmation {
    pub fn prepare(targets: &[CleanTarget], admin: bool) -> Result<Self, String> {
        let selection = selected(targets, admin);
        if selection.is_empty() { return Err(i18n::get("msg.nothing")); }
        let items = || selection.iter().map(|&index| &targets[index]);
        let keep_recent = cleaner::keep_recent();
        let keep_backups = crate::engine::settings::backups_on();
        let total = SelectionTotals::collect(targets, admin);
        let mut prompt = if total.complete {
            i18n::fmt("confirm.clean.text", &[&total.amount()])
        } else if total.ready > 0 {
            i18n::fmt("native.clean.partial", &[&total.amount()])
        } else {
            i18n::get("native.clean.unmeasured")
        };
        let shared: Vec<_> = items().filter(|t| mixed_scope(t)).map(|t| i18n::get(&format!("t.{}", t.id))).collect();
        if !shared.is_empty() {
            let key = if admin { "confirm.shared" } else { "confirm.user_only" };
            prompt.push('\n');
            prompt.push_str(&i18n::fmt(key, &[&shared.join(", ")]));
        }
        for (warn, key) in [
            (!keep_recent, "confirm.allages"),
            (items().any(|target| target.recycle), "confirm.recycle"),
            (items().any(|target| !target.reg.is_empty()), if keep_backups { "confirm.history.keep" } else { "confirm.history.remove" }),
        ] {
            if warn { prompt.push('\n'); prompt.push_str(&i18n::get(key)); }
        }
        let items = items().map(ConfirmedItem::from).collect();
        Ok(Self { prompt, admin, total, items, keep_recent, keep_backups, root: data::root() })
    }

    pub fn validate(&self, targets: &[CleanTarget], admin: bool) -> Option<Vec<usize>> {
        let selection = selected(targets, admin);
        let items = selection.iter().map(|&i| ConfirmedItem::from(&targets[i]));
        (self.admin == admin && self.keep_recent == cleaner::keep_recent() && self.keep_backups == crate::engine::settings::backups_on() && self.root == data::root()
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
    cleaner::run_parallel(targets, Some(indices), cleaner::clean);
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
    fn confirmation_includes_the_current_scope_and_rejects_a_privilege_change() -> std::io::Result<()> {
        let root = std::env::current_exe()?.with_file_name(format!("scope-test-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        data::with_test_root(&root, || {
            let mut targets = cleaner::targets();
            apply_saved(&mut targets, &["crash:user".into(), "shortcuts:admin".into()]);
            for admin in [false, true] {
                let confirmation = Confirmation::prepare(&targets, admin).unwrap();
                let key = if admin { "confirm.shared" } else { "confirm.user_only" };
                let names = format!("{}, {}", i18n::get("t.crash"), i18n::get("t.shortcuts"));
                assert!(confirmation.prompt.contains(&i18n::fmt(key, &[&names])));
                assert!(confirmation.validate(&targets, !admin).is_none());
                assert_eq!(confirmation.validate(&targets, admin).unwrap(), selected(&targets, admin));
            }
            Ok(())
        })?;
        std::fs::remove_dir(root)
    }

    #[test]
    fn saved_clean_never_adds_shared_sources_without_confirmation() {
        let all = cleaner::targets();
        for id in ["crash", "shortcuts"] {
            let original = all.iter().find(|t| t.id == id).unwrap();
            let ordinary = original.sources.iter().filter(|s| !s.admin).count();
            assert!(ordinary > 0 && ordinary < original.sources.len());
            let user = selection_id(original, false);
            let elevated = selection_id(original, true);
            for (ids, full) in [
                (vec![id.to_owned()], false), (vec![user.clone()], false), (vec![elevated.clone()], true),
                (vec![user, elevated], false),
            ] {
                let mut interactive = [original.clone()];
                apply_saved(&mut interactive, &ids);
                assert!(interactive[0].selected);
                assert_eq!(interactive[0].sources.len(), original.sources.len());
                for admin in [false, true] {
                    let mut silent = [original.clone()];
                    let held = apply_silent(&mut silent, Some(&ids), admin);
                    assert_eq!(selected(&silent, admin), [0]);
                    assert_eq!(held.contains(&id.to_owned()), full && !admin);
                    assert_eq!(silent[0].sources.len(), if full && admin { original.sources.len() } else { ordinary });
                    assert_eq!(silent[0].sources.iter().any(|s| s.admin), full && admin);
                }
            }
        }
        for admin in [false, true] {
            let mut defaults = all.clone();
            assert!(apply_silent(&mut defaults, None, admin).is_empty());
            assert!(defaults.iter().zip(&all).all(|(now, before)| now.selected == before.selected));
            assert!(defaults.iter().filter(|t| t.selected).flat_map(|t| &t.sources).all(|source| !source.admin));
        }
        let mut targets = all;
        let held = apply_silent(&mut targets, Some(&["wintemp".into(), "shader".into(), "crash:unknown".into()]), false);
        assert!(held.is_empty());
        let selected_ids = |admin| selected(&targets, admin).into_iter().map(|i| targets[i].id.as_str()).collect::<Vec<_>>();
        assert_eq!(selected_ids(false), ["directx", "drivershader"]);
        assert_eq!(selected_ids(true), ["wintemp", "directx", "drivershader"]);
    }

    #[test]
    fn saved_selections_ignore_categories_that_windows_cleans_itself() {
        let retired = ["updatecleanup", "defenderfiles"];
        assert!(cleaner::targets().iter().all(|target| !retired.contains(&target.id.as_str())));
        for (extra, expected) in [(None, vec![]), (Some("wintemp"), vec!["wintemp"])] {
            let ids: Vec<String> = retired.into_iter().chain(extra).map(str::to_owned).collect();
            let mut targets = cleaner::targets();
            assert!(apply_silent(&mut targets, Some(&ids), true).is_empty());
            assert_eq!(selected(&targets, true).into_iter().map(|i| targets[i].id.as_str()).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn a_silent_clean_finds_the_saved_selection_or_stops() -> std::io::Result<()> {
        use std::fs;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::process::CommandExt;
        use crate::engine::{sys, winenv};
        const STARTED: &str = "WISPING_TEST_SILENT";
        if std::env::var_os(STARTED).is_some() {
            assert_eq!(winenv::var("LOCALAPPDATA"), std::env::var("LOCALAPPDATA").ok());
            let chosen = |targets: Vec<CleanTarget>| targets.into_iter().filter(|target| target.selected).map(|target| target.id).collect::<Vec<_>>().join(" ");
            println!("chosen {}", crate::silent_selection(false).map_or_else(|error| format!("nothing: {error}"), |(targets, ..)| chosen(targets)));
            return Ok(());
        }
        let test = format!("{}::a_silent_clean_finds_the_saved_selection_or_stops", module_path!().split_once("::").unwrap().1);
        let own = std::env::current_exe()?;
        let home = winenv::profile().filter(|home| sys::is_admin() && !winenv::inside(&own, home)).map(|home| home.join("AppData\\Local\\Temp"));
        let place = home.as_deref().unwrap_or(own.parent().unwrap());
        fs::create_dir_all(place)?;
        let place = std::path::PathBuf::from(fs::canonicalize(place)?.to_str().unwrap().trim_start_matches(r"\\?\"));
        let folder = (0..100).map(|copy| place.join(format!("wisping-silent-{}-{copy}", std::process::id()))).find(|path| fs::create_dir(path).is_ok()).unwrap();
        let [program, local, custom] = ["program", "local", "custom"].map(|name| folder.join(name));
        let (data, other, temp, copy) = (program.join("data"), local.join("Wisping"), local.join("Temp"), program.join("copy.exe"));
        for path in [&program, &temp] { fs::create_dir_all(path)?; }
        for path in [&data, &other, &custom] { crate::engine::fsx::PinnedDir::create_private(path)?; }
        fs::copy(&own, &copy)?;
        let chosen_in = |copy: &Path, local: &Path, temp: &Path, synced: &Path| {
            let output = std::process::Command::new(copy).args([&test, "--exact", "--nocapture"]).env(STARTED, "1").envs(["LOCALAPPDATA", "APPDATA"].map(|name| (name, local)))
                .envs(["TEMP", "TMP"].map(|name| (name, temp))).envs(["OneDrive", "OneDriveConsumer", "OneDriveCommercial"].map(|name| (name, synced)))
                .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0).output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.split_once("chosen ").unwrap_or_else(|| panic!("{text}")).1.lines().next().unwrap().to_owned()
        };
        let chosen_with = |copy: &Path, local: &Path, temp: &Path| chosen_in(copy, local, temp, &folder.join("nowhere"));
        let chosen = || chosen_with(&copy, &local, &temp);
        let link = folder.with_extension("link");
        assert!(sys::hidden("cmd.exe").args(["/d", "/c", "mklink", "/J"]).args([&link, &folder]).output()?.status.success());
        let linked = |path: &Path| link.join(path.strip_prefix(&folder).unwrap());
        let saved = data.join("settings.ini");
        let started = [&copy, &linked(&copy)];
        let pointer = program.join("wisping-location.txt");
        fs::write(custom.join("settings.ini"), "format=wisping-settings-1\nremember=1\nclean=rdp\ncomplete=1\n")?;
        fs::write(&pointer, custom.to_str().unwrap())?;
        for copy in started {
            for (synced, expected) in [(&custom, "nothing"), (&linked(&custom), "rdp")] { assert!(chosen_in(copy, &local, &temp, synced).starts_with(expected), "{}", synced.display()); }
        }
        fs::remove_file(pointer)?;
        fs::write(&saved, "format=wisping-settings-1\nremember=1\nclean=winrar\ncomplete=1\n")?;
        assert_eq!(chosen(), "winrar");
        for (copy, own) in started.into_iter().zip([&folder, &link]) {
            for temp in [&folder, &link] { assert_eq!(chosen_with(copy, &local, temp) == "winrar", own == &folder && temp == &link, "{} {}", copy.display(), temp.display()); }
        }
        assert_eq!(chosen_with(&linked(&copy), &local, &temp), "winrar");
        assert_eq!(chosen_with(&copy, &linked(&local), &temp), "winrar");
        const DELETE: u32 = 0x10000;
        const FOLDERS: u32 = 0x200_0000;
        let held = fs::File::options().access_mode(DELETE).custom_flags(FOLDERS).open(&data)?;
        assert!(chosen().starts_with("nothing"));
        drop(held);
        fs::rename(&saved, other.join("settings.ini"))?;
        assert!(chosen().starts_with("nothing"));
        fs::write(&saved, "format=wisping-settings-1\nremember=1\ncomplete=1\n")?;
        assert!(chosen().starts_with("nothing"));
        for copy in started {
            for synced in [&program, &linked(&program)] { assert_eq!(chosen_in(copy, &local, &temp, synced) == "winrar", copy == started[1] || synced == &program, "{} {}", copy.display(), synced.display()); }
        }
        fs::remove_file(&saved)?;
        fs::remove_dir(&data)?;
        assert!(chosen().starts_with("nothing"));
        fs::write(&data, "")?;
        assert_eq!(chosen(), "winrar");
        assert_eq!(chosen_with(&linked(&copy), &linked(&local), &temp), "winrar");
        crate::engine::fsx::mark_as_cloud_folder(&program)?;
        assert_eq!(chosen(), "winrar");
        fs::remove_file(other.join("settings.ini"))?;
        assert!(chosen().contains("usertemp"));
        fs::remove_file(&data)?;
        assert!(chosen().contains("usertemp"));
        fs::remove_dir(link)?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn the_exit_code_of_a_silent_clean_tells_whether_something_was_left() -> std::io::Result<()> {
        use std::fs;
        use std::os::windows::fs::OpenOptionsExt;
        use crate::engine::settings;
        let folder = std::env::current_exe()?.parent().unwrap().with_file_name(format!("exit-code-test-{}", std::process::id()));
        let [root, cache] = ["root", "cache"].map(|name| folder.join(name));
        let file = cache.join("file.tmp");
        fs::create_dir_all(&cache)?;
        crate::engine::fsx::PinnedDir::create_private(&root)?;
        data::with_test_root(&root, || {
            let source = cleaner::Source { dir: cache.to_str().unwrap().into(), mask: "*.tmp".into(), recurse: true, min_age_hours: 0, admin: false };
            let mut open = CleanTarget::default();
            (open.id, open.selected, open.sources) = ("optional".into(), true, vec![source]);
            let mut closed = cleaner::targets().into_iter().find(|target| !target.available(false) && !target.sources.is_empty()).unwrap();
            closed.selected = true;
            closed.sources.clear();
            let exit = |targets: &[&CleanTarget], shared: &[&str], remembered| {
                fs::write(&file, b"old").unwrap();
                let targets = targets.iter().map(|&target| target.clone()).collect();
                (crate::clean_silently((targets, shared.iter().map(|&id| id.into()).collect(), remembered), false), file.exists())
            };
            for remembered in [false, true] {
                let left = i32::from(remembered);
                assert_eq!(exit(&[], &[], remembered), (2, true));
                assert_eq!(exit(&[&closed], &[], remembered), (2 - left, true));
                assert_eq!(exit(&[&open], &[], remembered), (0, false));
                assert_eq!(exit(&[&open, &closed], &[], remembered), (left, false));
            }
            assert_eq!(exit(&[], &["crash"], true), (1, true));
            assert_eq!(exit(&[&open], &["crash"], true), (1, false));
            fs::write(&file, b"old")?;
            let locked = fs::File::options().read(true).share_mode(3).open(&file)?;
            assert_eq!(exit(&[&open], &[], false), (1, true));
            drop(locked);
            settings::set_log(true);
            fs::create_dir(root.join("wisping.log"))?;
            let unlogged = exit(&[], &[], false);
            settings::set_log(false);
            data::flush();
            let _ = data::take_log_error();
            assert_eq!(unlogged, (1, true));
            assert!(fs::read_dir(root.join("reports"))?.count() > 0);
            fs::remove_dir_all(root.join("reports"))?;
            fs::write(root.join("reports"), b"")?;
            assert_eq!(exit(&[&open], &[], false), (1, false));
            Ok(())
        })?;
        fs::remove_dir_all(folder)
    }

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
        let mut other = item;
        assert!(confirmed == ConfirmedItem::from(&other));
        other.scan_generation += 1;
        assert!(confirmed != ConfirmedItem::from(&other));
    }
}
