use std::cell::Cell;
use std::path::PathBuf;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HDC};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::backup_actions::SETTINGS;
use crate::clean_run::ltr;
use crate::engine::{backups, data, history};
use crate::i18n;
use super::paint::{Description, Fonts, Layout, PaintCtx, Surface, cached_button_width, contains, draw_managed_base, draw_row_description, draw_row_label, draw_text, overlaps, rect,
    row_text_bounds, scale, size};
use super::rows::{LabelSlot::Title, RowText};
use super::segments::Segments;
use super::shell::{PageFrame, RightCols, draw_chip_box, draw_progress_track, draw_row_button, draw_row_icon_button, draw_row_shell, list_row_height, owner_buttons, owner_list, patch_clipped, populate_list, row_chip, selected_index, set_list_font, touches_area};
use super::skin::{self, Canvas, Icon, Theme, color};
use super::{invalidate_area, send, set_text, show_control};

pub(super) const LIST: u16 = 224;
pub(super) const TAB_FIRST: u16 = 225;
pub(super) const TAB_LAST: u16 = 227;
pub(super) const ROW_CLICK: u32 = WM_APP + 10;
pub(super) const PRIMARY: u8 = 1;
pub(super) const DELETE: u8 = 2;

const ROW_HEIGHT: i32 = 72;
const TAB_LABELS: [&str; 3] = ["backups.tab.list", "backups.tab.history", "backups.tab.data"];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Tab { #[default] Backups, History, Data }

impl Tab {
    pub const ALL: [Self; 3] = [Self::Backups, Self::History, Self::Data];

    pub fn matches_view(self, page: super::Page, active: Self) -> bool { page == super::Page::Backups && self == active }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DataItem { Flag(usize), Location, Reset, ClearHistory, ClearBackups, Open, Log }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Item { Backup(usize), History, Data(DataItem) }

#[derive(Default)]
pub(super) struct BackupPage {
    pub tab: Tab,
    pub saved: Vec<backups::Backup>,
    history: Vec<history::Entry>,
    history_partial: bool,
    backups_partial: bool,
    freed: u64,
    location: PathBuf,
    saved_clean: Option<Vec<String>>,
    pub default_location: PathBuf,
    custom: bool,
    logged: bool,
    loaded: bool,
    flags: [bool; SETTINGS.len()],
}

impl BackupPage {
    pub fn load() -> Self {
        let (history, freed, history_partial) = history::load();
        let (saved, backups_partial) = backups::list();
        let location = data::root().to_path_buf();
        let custom = data::is_custom();
        Self {
            saved, backups_partial, history, freed, history_partial, location, custom,
            saved_clean: crate::engine::settings::clean_list(),
            default_location: custom.then(data::default_root).unwrap_or_default(),
            logged: data::log_path().is_some(), loaded: true,
            flags: std::array::from_fn(|index| (SETTINGS[index].get)()), ..Self::default()
        }
    }

    pub fn subtitle(&self) -> String {
        match self.tab {
            Tab::Backups if self.backups_partial => i18n::get("backups.partial"),
            Tab::History if self.history_partial => i18n::fmt("history.partial", &[&data::format_size(self.freed)]),
            Tab::Backups => i18n::get("backups.sub.list"),
            Tab::History => i18n::fmt("backups.sub.history", &[&data::format_size(self.freed)]),
            Tab::Data => i18n::get("backups.sub.data"),
        }
    }

    pub fn start_log() -> (std::io::Result<()>, bool) {
        (data::start_log(), data::log_path().is_some())
    }

    pub fn update_log(&mut self, index: usize, available: bool) {
        self.logged = available;
        self.set_flag(index, crate::engine::settings::log_on());
    }

    pub fn set_flag(&mut self, index: usize, value: bool) {
        if let Some(flag) = self.flags.get_mut(index) { *flag = value; }
    }

    pub fn location_changed(&self, next: &Self) -> bool {
        self.loaded && self.location != next.location
    }

    pub fn selection_changed(&self, next: &Self) -> bool {
        self.saved_clean != next.saved_clean
    }

    pub fn same_data(&self, other: &Self) -> bool {
        self.loaded == other.loaded
            && self.freed == other.freed
            && self.location == other.location
            && self.saved_clean == other.saved_clean
            && self.default_location == other.default_location
            && self.custom == other.custom
            && self.logged == other.logged
            && self.flags == other.flags
            && self.backups_partial == other.backups_partial
            && self.history_partial == other.history_partial
            && self.saved == other.saved
            && self.history.len() == other.history.len()
            && self.history.iter().zip(&other.history).all(|(a, b)| {
                a.when == b.when && a.kind == b.kind && a.a == b.a && a.b == b.b && a.c == b.c
            })
    }

    fn empty(&self) -> &'static str {
        match self.tab {
            Tab::Backups if self.backups_partial => "backups.unavailable",
            Tab::History if self.history_partial => "history.unavailable",
            Tab::History if !SETTINGS.iter().zip(self.flags).any(|(setting, on)| setting.id == "history" && on) => "history.off",
            Tab::History => "history.empty",
            _ => "backups.empty",
        }
    }

    fn rows(&self) -> Vec<Row> {
        match self.tab {
            Tab::Backups => self.saved.iter().enumerate().map(|(index, saved)| {
                let mut description = saved.keys.join("  ");
                if saved.files > saved.keys.len() { description.push_str("  ..."); }
                let mut row = Row::new(Item::Backup(index), saved.when.clone(), ltr(&description), Icon::Backups, 1);
                row.backup_id = Some(saved.id.clone());
                row.status = if saved.files == 1 { i18n::get("backups.file.one") }
                    else { i18n::fmt("backups.files", &[&saved.files.to_string()]) };
                if saved.restorable { row.action = Action::Button("backups.restore", true); }
                row.remove = true;
                row
            }).collect(),
            Tab::History => self.history.iter().map(|entry| {
                if entry.kind == "fix" {
                    let desc = i18n::fmt("history.fix.desc", &[&entry.a.to_string(), &entry.b.to_string()]);
                    let mut row = Row::new(Item::History, entry.when.clone(), desc, Icon::Tools, 3);
                    row.status = i18n::get("history.fix");
                    row
                } else {
                    let mut desc = i18n::fmt("history.clean.desc", &[&entry.c.to_string()]);
                    if entry.b > 0 {
                        desc.push_str("  ·  ");
                        desc.push_str(&i18n::fmt("history.failed", &[&entry.b.to_string()]));
                    }
                    let mut row = Row::new(Item::History, entry.when.clone(), desc, Icon::Trash, 0);
                    row.status = data::format_size(entry.a);
                    row
                }
            }).collect(),
            Tab::Data => self.data_rows(),
        }
    }

    fn data_rows(&self) -> Vec<Row> {
        if !self.loaded { return Vec::new(); }
        let styles: [(Icon, usize); SETTINGS.len()] = [
            (Icon::File, 5), (Icon::File, 2), (Icon::Backups, 1), (Icon::Check, 3), (Icon::Backups, 0), (Icon::Shield, 4), (Icon::Alert, 3),
        ];
        let mut rows: Vec<_> = SETTINGS.iter().zip(styles).enumerate().map(|(index, (setting, (glyph, tint)))| {
            let id = setting.id;
            let mut row = Row::new(Item::Data(DataItem::Flag(index)), i18n::get(&format!("backups.{id}.title")),
                i18n::get(&format!("backups.{id}.desc")), glyph, tint);
            row.action = Action::Switch(self.flags[index]);
            row
        }).collect();
        let mut folder = Row::new(Item::Data(DataItem::Location), i18n::get("backups.folder.title"),
            ltr(&self.location.display().to_string()), Icon::Folder, 2).button("backups.folder.change", true);
        if !self.custom { folder.status = i18n::get("backups.folder.default"); }
        rows.push(folder);
        if self.custom {
            rows.push(Row::new(Item::Data(DataItem::Reset), i18n::get("backups.reset.title"),
                ltr(&self.default_location.display().to_string()), Icon::Refresh, 1).button("backups.reset.btn", true));
        }
        rows.extend([
            Row::new(Item::Data(DataItem::ClearHistory), i18n::get("backups.clearhist.title"), i18n::get("backups.clearhist.desc"),
                Icon::Trash, 6).button("backups.clearhist.btn", !self.history_partial && !self.history.is_empty()),
            Row::new(Item::Data(DataItem::ClearBackups), i18n::get("backups.clear.title"),
                i18n::fmt("backups.clear.desc", &[&self.saved.len().to_string()]), Icon::Trash, 6)
                .button("backups.clear.btn", !self.backups_partial && !self.saved.is_empty()),
            Row::new(Item::Data(DataItem::Open), i18n::get("backups.open.title"), i18n::get("backups.open.desc"),
                Icon::Download, 4).button("backups.open.btn", true),
            Row::new(Item::Data(DataItem::Log), i18n::get("backups.viewlog.title"),
                i18n::get(if self.logged { "backups.viewlog.desc" } else { "backups.viewlog.none" }),
                Icon::File, 6).button("backups.open.btn", self.logged),
        ]);
        rows
    }
}

#[derive(Clone, Copy)]
enum Action { None, Switch(bool), Button(&'static str, bool) }

impl Action {
    fn enabled(self) -> bool { matches!(self, Self::Switch(_) | Self::Button(_, true)) }
}

struct Row {
    source: Item,
    title: String,
    description: String,
    status: String,
    glyph: Icon,
    tint: usize,
    action: Action,
    action_width: i32,
    remove: bool,
    backup_id: Option<String>,
    desc_layout: Description,
}

impl Row {
    fn new(source: Item, title: String, description: String, glyph: Icon, tint: usize) -> Self {
        Self { source, title, description, status: String::new(), glyph, tint, action: Action::None,
            action_width: 0, remove: false, backup_id: None, desc_layout: Description::default() }
    }

    fn button(mut self, key: &'static str, enabled: bool) -> Self {
        self.action = Action::Button(key, enabled);
        self
    }

    fn caption(&self) -> String {
        let key = match self.action {
            Action::None => "",
            Action::Switch(on) => if on { "native.start.on" } else { "native.start.off" },
            Action::Button(key, _) => key,
        };
        let delete = if self.remove { i18n::get_ref("backups.delete.btn") } else { "" };
        format!("{}\n{}\n{}\n{}  {}", self.title, self.description, self.status,
            if key.is_empty() { "" } else { i18n::get_ref(key) }, delete)
    }

    fn same_record(&self, other: &Self) -> bool {
        match (self.source, other.source) {
            (Item::Backup(_), Item::Backup(_)) => self.backup_id.is_some() && self.backup_id == other.backup_id,
            (Item::Data(a), Item::Data(b)) => a == b,
            (Item::History, Item::History) => self.title == other.title && self.description == other.description && self.status == other.status,
            _ => false,
        }
    }

    fn controls(&self) -> RowControls {
        RowControls { action_width: self.action_width, switch: matches!(self.action, Action::Switch(_)),
            remove: self.remove, enabled: self.action.enabled() }
    }

    fn accepts(&self, act: u8) -> bool {
        match act { PRIMARY => self.action.enabled(), DELETE => self.remove, _ => false }
    }
}

#[derive(Clone, Copy)]
struct RowControls {
    action_width: i32,
    switch: bool,
    remove: bool,
    enabled: bool,
}

impl RowControls {
    fn packed(self) -> usize {
        self.action_width as usize | (usize::from(self.switch) << 16) | (usize::from(self.remove) << 17)
            | (usize::from(self.enabled) << 18)
    }

    fn unpack(value: usize) -> Self {
        Self { action_width: (value & 0xffff) as i32, switch: value & (1 << 16) != 0,
            remove: value & (1 << 17) != 0, enabled: value & (1 << 18) != 0 }
    }

    fn bounds(self, area: RECT, dpi: u32) -> (RECT, RECT) {
        let mut cols = RightCols::new(area, dpi, 16);
        let remove = cols.centered(if self.remove { 32 } else { 0 }, if self.remove { 13 } else { 0 }, 32);
        let action = cols.centered(self.action_width, 0, if self.switch { 26 } else { 32 });
        (action, remove)
    }
}

fn measure_buttons(rows: &mut [Row]) {
    for row in rows {
        row.action_width = match row.action {
            Action::None => 0,
            Action::Switch(_) => 44,
            Action::Button(key, _) => cached_button_width(key, 32),
        }.clamp(0, i32::from(u16::MAX));
    }
}

fn matching_row(old: &[Row], new: &[Row], index: usize) -> Option<usize> {
    let source = old.get(index)?;
    let occurrence = old[..index].iter().filter(|row| row.same_record(source)).count();
    new.iter().enumerate().filter(|(_, row)| row.same_record(source)).nth(occurrence).map(|(index, _)| index)
}

pub(super) struct Bounds {
    pub band: RECT,
    pub list: RECT,
    pub progress: RECT,
}

impl Bounds {
    pub fn new(layout: &Layout) -> Self {
        let f = PageFrame::new(layout, true, false);
        let progress = rect(f.left, f.list.top, f.width, layout.section_y(107) - f.list.top);
        Self { band: f.band, list: f.list, progress }
    }
}

struct RowBounds {
    chip: RECT,
    title: RECT,
    description: RECT,
    status: RECT,
    action: RECT,
    remove: RECT,
}

impl RowBounds {
    fn new(area: RECT, fonts: &Fonts, row: &Row, canvas: Option<&Canvas>) -> Self {
        let px = |n| scale(n, fonts.dpi);
        let chip = row_chip(area, fonts.dpi);
        let (action, remove) = row.controls().bounds(area, fonts.dpi);
        let right = if row.action_width > 0 { action.left - px(13) }
            else if row.remove { remove.left - px(13) } else { area.right - px(16) };
        let state_width = if row.status.is_empty() { 0 } else { px(70) };
        let status = rect(right - state_width, area.top, state_width, size(area).1);
        let left = area.left + px(66);
        let width = (if state_width > 0 { status.left - left - px(13) } else { right - left }).max(0);
        let (title, description) = row_text_bounds(area, fonts.dpi, left, width, row.desc_layout.lines(fonts, &row.description, width, width as f32, canvas), 34);
        Self { chip, title, description, status, action, remove }
    }
}

fn hit(list: HWND, index: usize, area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    let data = send(list, LB_GETITEMDATA, index, 0);
    if data < 0 { return 0; }
    hit_item(data as usize, area, dpi, x, y)
}

fn hit_item(data: usize, area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    let controls = RowControls::unpack(data);
    let (act, remove) = controls.bounds(area, dpi);
    if controls.remove && contains(remove, x, y) { DELETE }
    else if controls.enabled && contains(act, x, y) { PRIMARY }
    else { 0 }
}

pub(super) struct BackupView {
    pub list: HWND,
    pub(super) tabs: Segments,
    tab: Tab,
    rows: Vec<Row>,
    progress_phase: Cell<Option<u64>>,
}

impl BackupView {
    pub fn new(parent: HWND) -> Result<Self> {
        let tabs = owner_buttons::<3>(parent, TAB_FIRST)?;
        let page = Self { list: owner_list(parent, LIST, ROW_CLICK, hit)?, tabs: Segments::new(parent, tabs, Some(0)),
            tab: Tab::Backups, rows: Vec::new(), progress_phase: Cell::default() };
        page.translate();
        super::shell::track_row_switches(page.list, PRIMARY);
        Ok(page)
    }

    fn translate(&self) {
        for (tab, key) in self.tabs.controls().zip(TAB_LABELS) { set_text(tab, i18n::get_ref(key)); }
        set_text(self.list, i18n::get_ref(TAB_LABELS[self.tab as usize]));
    }

    pub fn font(&mut self, fonts: &Fonts) {
        set_list_font(self.tabs.controls().chain([self.list]), self.list, fonts, ROW_HEIGHT);
        measure_buttons(&mut self.rows);
        for (index, row) in self.rows.iter().enumerate() {
            send(self.list, LB_SETITEMDATA, index, row.controls().packed() as isize);
        }
    }

    pub fn layout(&self, layout: &Layout) {
        let b = Bounds::new(layout);
        self.tabs.layout(b.band, layout.dpi, TAB_LABELS.len());
        super::shell::layout_rows(self.list, b.list, ROW_HEIGHT, self.rows.len(), layout.dpi);
    }

    pub fn show(&self, visible: bool) {
        self.tabs.show(visible);
        show_control(self.list, visible && !self.rows.is_empty());
    }

    pub fn sync(&self) { super::invalidate(self.list); }

    pub fn button(&self, hwnd: HWND) -> bool { self.tabs.controls().any(|tab| tab == hwnd) }

    pub fn selected(&self) -> Option<usize> { selected_index(self.list).filter(|&i| i < self.rows.len()) }

    pub fn item(&self, index: usize, action: u8) -> Option<Item> {
        let row = self.rows.get(index)?;
        row.accepts(action).then_some(row.source)
    }

    pub fn details(&self, index: usize) -> Option<(String, String)> {
        let row = self.rows.get(index)?;
        Some((row.title.clone(), row.caption()))
    }

    pub fn populate(&mut self, state: &BackupPage, fonts: &Fonts, keep: bool) {
        let mut rows = state.rows();
        measure_buttons(&mut rows);
        let keep = keep && self.tab == state.tab;
        let selected = keep.then(|| matching_row(&self.rows, &rows, self.selected()?)).flatten();
        let old_top = keep.then(|| send(self.list, LB_GETTOPINDEX, 0, 0).max(0) as usize);
        let top = old_top.map(|index| matching_row(&self.rows, &rows, index).unwrap_or(index));
        let row_height = i64::from(list_row_height(ROW_HEIGHT, fonts.dpi));
        let in_row = old_top.and_then(|_| super::shell::row_scroll_offset(self.list)).map(|offset| offset % row_height);
        let same_rows = keep && self.rows.len() == rows.len() && self.rows.iter().zip(&rows).all(|(a, b)| a.same_record(b));
        self.tab = state.tab;
        self.tabs.synchronize(Some(state.tab as usize));
        self.rows = super::motion::preserving_row_motion(same_rows, || populate_list(self.list,
            rows.into_iter().map(|row| { let c = row.caption(); let d = row.controls().packed() as isize; (row, c, Some(d)) }),
            |_| selected, |_, _| if in_row.is_none() { top } else { None }, true));
        if let (Some(index), Some(in_row)) = (top.filter(|_| !self.rows.is_empty()), in_row) {
            super::shell::set_row_scroll_offset(self.list, index.min(self.rows.len() - 1) as i64 * row_height + in_row);
        }
        self.translate();
    }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool {
        (u32::from(LIST)..=u32::from(TAB_LAST)).contains(&item.CtlID)
    }

    pub fn group_area(&self, layout: &Layout) -> Option<RECT> {
        super::shell::group_bounds(Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi)
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, state: &BackupPage, group: skin::ListGroup<'_>) {
        let b = Bounds::new(ctx.layout);
        let subtitle = state.subtitle();
        group.draw(ctx.dc, self.group_area(ctx.layout), ctx.dpi(), ctx.theme);
        draw_managed_base(ctx, i18n::get_ref("backups.title"), &subtitle);
        if let Some(canvas) = Canvas::new(ctx.dc) { canvas.segment_track(b.band, ctx.theme); }
        if self.rows.is_empty() {
            let title = if state.loaded { i18n::get_ref(state.empty()) } else { "" };
            skin::empty_state(ctx.dc, b.list, ctx.fonts, ctx.theme, Icon::Backups, title, &subtitle);
        }
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, damage: RECT, busy: bool) {
        let bounds = Bounds::new(ctx.layout);
        self.tabs.draw(ctx.dc, damage, ctx.theme);
        if busy && overlaps(damage, bounds.progress) {
            draw_progress_track(ctx.dc, bounds.progress, ctx.dpi(), ctx.theme, None, self.progress_phase.get());
        }
    }

    fn list_progress(&self, layout: &Layout) -> Option<RECT> {
        let group = self.group_area(layout)?;
        let inset = scale(1, layout.dpi);
        let progress = Bounds::new(layout).progress;
        let (width, height) = size(progress);
        Some(rect(progress.left - group.left - inset, progress.top - group.top - inset, width, height))
    }

    pub fn invalidate_progress(&self, layout: &Layout, phase: Option<u64>) {
        self.progress_phase.set(phase);
        if let Some(strip) = self.list_progress(layout) { invalidate_area(self.list, strip); }
    }

    pub fn draw_row_progress(&self, item: &DRAWITEMSTRUCT, layout: &Layout, theme: Theme) {
        if let Some(strip) = self.list_progress(layout) && overlaps(item.rcItem, strip) {
            draw_progress_track(item.hDC, strip, layout.dpi, theme, Some(item.rcItem), self.progress_phase.get());
        }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, idle: bool, labels: RowText<'_>) {
        let id = item.CtlID as u16;
        if id == LIST {
            let index = item.itemID as usize;
            let Some(row) = self.rows.get(index) else { return; };
            let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
            draw_row(item.hDC, item.rcItem, fonts, theme, row, idle, focused, labels,
                index + 1 == self.rows.len());
            return;
        }
        if let Some(index) = id.checked_sub(TAB_FIRST).map(usize::from)
            && let Some(&label) = TAB_LABELS.get(index)
        {
            self.tabs.draw_item(item, index, &fonts.tab, i18n::get_ref(label), theme);
        }
    }

    pub(super) fn patch_chrome(&self, surface: &mut Surface, area: RECT, layout: &Layout, theme: Theme) {
        let b = Bounds::new(layout);
        if !touches_area(area, b.band, layout.dpi) { return; }
        patch_clipped(surface, area, |canvas, _| canvas.segment_track(b.band, theme));
    }
}

#[cfg(test)]
#[test]
fn log_retry_refreshes_availability_and_unreadable_data_is_not_empty() -> std::io::Result<()> {
    use std::fs;
    let folder = std::env::current_exe()?.with_file_name(format!("log-page-test-{}", std::process::id()));
    crate::engine::fsx::PinnedDir::create_private(&folder)?;
    data::with_test_root(&folder, || {
        let log = folder.join("wisping.log");
        fs::write(&log, b"unrelated")?;
        let before = BackupPage::load();
        assert!(!before.logged);
        let mut page = BackupPage::load();
        let index = SETTINGS.iter().position(|setting| setting.id == "log").unwrap();
        for _ in 0..2 {
            let (result, available) = BackupPage::start_log();
            assert!(result.is_err());
            page.update_log(index, available);
            assert!(!page.logged);
        }
        assert_eq!(fs::read(&log)?, b"unrelated");
        fs::remove_file(&log)?;
        let (result, available) = BackupPage::start_log();
        result?;
        page.update_log(index, available);
        let after = BackupPage::load();
        assert!(page.same_data(&after));
        assert!(after.logged && !before.same_data(&after));
        fs::remove_file(log)?;
        fs::write(folder.join("history.txt"), b"bad")?;
        fs::write(folder.join("backup"), b"unrelated")?;
        let mut page = BackupPage::load();
        page.tab = Tab::History;
        assert_eq!(page.empty(), "history.unavailable");
        page.tab = Tab::Backups;
        assert_eq!(page.empty(), "backups.unavailable");
        fs::remove_file(folder.join("history.txt"))?;
        fs::remove_file(folder.join("backup"))?;
        Ok(())
    })?;
    fs::remove_dir(folder)
}

fn draw_row(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, row: &Row, idle: bool, focus: bool, labels: RowText<'_>, last: bool) {
    let px = |n| scale(n, fonts.dpi);
    let canvas = Canvas::new(dc);
    let b = RowBounds::new(area, fonts, row, canvas.as_ref());
    let tint = theme.tint(row.tint);
    if let Some(canvas) = &canvas {
        draw_row_shell(canvas, area, fonts.dpi, theme, focus, labels.hover(), area.left + px(68), last);
        if let (Action::Switch(on), Item::Data(DataItem::Flag(_))) = (row.action, row.source) {
            skin::draw_switch(canvas, b.action, fonts.dpi, theme, labels.switch_pose(on, idle));
        }
    }
    draw_chip_box(canvas.as_ref(), dc, b.chip, fonts.dpi, theme, row.glyph, tint);
    let description_drawn = canvas.is_some_and(|canvas| row.desc_layout.draw(dc, canvas, b.description, theme.muted));
    if row.remove {
        draw_row_icon_button(dc, b.remove, fonts.dpi, theme, Icon::Trash, true, idle, labels.icon_pose(DELETE, idle));
    }
    draw_row_label(dc, b.title, |dc, bounds| labels.draw(Title, dc, &fonts.row_heading, bounds, color(theme.text), &row.title));
    if !description_drawn { draw_row_description(dc, fonts, b.description, color(theme.muted), &row.description); }
    if !row.status.is_empty() {
        draw_text(dc, &fonts.row_status, b.status, color(theme.muted), &row.status, DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    if let Action::Button(key, enabled) = row.action {
        draw_row_button(dc, b.action, &fonts.button, fonts.dpi, theme, &labels, idle && enabled, i18n::get_ref(key));
    }
}
