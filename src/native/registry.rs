use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::HDC;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::clean_run::ltr;
use crate::engine::registry::RegIssue;
use crate::{i18n, maintenance};
use super::paint::{Font, Fonts, Layout, PaintCtx, Surface, alpha, cached_button_width, center_y, draw_managed_base, overlaps, rect, scale, size};
use super::rows::{LabelSlot::{Secondary, Title}, RowMarquees, RowText};
use super::shell::{ButtonState, PageFrame, RightCols, draw_action_button, draw_badge, draw_footer_glass, draw_progress_track, draw_row_shell, draw_status_marquee, footer_buttons, footer_metrics, footer_status, owner_buttons, owner_list, patch_footer, populate_list, selected_index, set_enabled, set_list_font};
use super::skin::{self, Canvas, Icon, Theme, color};
use super::{invalidate, invalidate_area, move_control, send, set_text, show_control};

const ROW_HEIGHT: i32 = 58;
pub(super) const LIST: u16 = 210;
pub(super) const BACKUPS: u16 = 211;
pub(super) const STANDARD: u16 = 212;
pub(super) const SCAN: u16 = 213;
pub(super) const FIX: u16 = 214;
pub(super) const ROW_CLICK: u32 = WM_APP + 8;

const LABELS: [&str; 4] = ["btn.backups", "select.all", "btn.scan", "btn.fix"];

#[derive(Default)]
pub(super) struct Registry {
    pub issues: Vec<RegIssue>,
    pub loaded: bool,
    pub status: String,
    selected: usize,
}

impl Registry {
    pub fn update(&mut self, mut issues: Vec<RegIssue>, admin: bool) {
        for issue in &mut issues {
            if maintenance::issue_locked(issue, admin) { issue.selected = false; }
        }
        self.issues = issues;
        self.loaded = true;
        self.update_summary(admin);
    }

    pub fn update_summary(&mut self, admin: bool) {
        self.selected = self.issues.iter().filter(|issue| issue.selected && !maintenance::issue_locked(issue, admin)).count();
        self.summarize();
    }

    fn summarize(&mut self) {
        self.status = if self.loaded {
            format!("{}  ·  {}", i18n::fmt("reg.found", &[&self.issues.len().to_string()]),
                i18n::fmt("reg.selected", &[&self.selected.to_string()]))
        } else { i18n::get(if crate::engine::settings::backups_on() { "reg.note" } else { "reg.note.nobackup" }) };
    }

    pub fn toggle(&mut self, index: usize, admin: bool) -> bool {
        let Some(issue) = self.issues.get_mut(index) else { return false; };
        if maintenance::issue_locked(issue, admin) { return false; }
        issue.selected = !issue.selected;
        self.selected = if issue.selected { self.selected + 1 } else { self.selected.saturating_sub(1) };
        self.summarize();
        true
    }

    pub fn select_standard(&mut self, admin: bool) {
        maintenance::toggle_standard_issues(&mut self.issues, admin);
        self.update_summary(admin);
    }
}

struct Measurements {
    buttons: [i32; 4],
    admin: i32,
    badge_font: Font,
}

thread_local! {
    static WIDTHS: RefCell<Option<Measurements>> = const { RefCell::new(None) };
}

pub(super) fn clear_caches() {
    let _ = WIDTHS.try_with(|widths| widths.try_borrow_mut().map(|mut v| *v = None));
}

fn measurements<T>(read: impl FnOnce(&Measurements) -> T) -> T {
    WIDTHS.with_borrow_mut(|widths| {
        let metrics = widths.get_or_insert_with(|| {
            let badge_font = Font::new(88, 600);
            let buttons = std::array::from_fn(|index| cached_button_width(LABELS[index], [53, 32, 53, 56][index]));
            let admin = 16 + badge_font.logical_width(i18n::get_ref("badge.admin"));
            Measurements { buttons, admin, badge_font }
        });
        read(metrics)
    })
}

pub(super) struct Bounds {
    pub list: RECT,
    pub footer: RECT,
    pub buttons: [RECT; 4],
    pub status: RECT,
    pub progress: RECT,
}

impl Bounds {
    pub fn new(layout: &Layout) -> Self {
        let f = PageFrame::new(layout, false, true);
        let (buttons, inset) = footer_buttons(layout, f.footer, measurements(|metrics| metrics.buttons));
        let (status, progress) = footer_metrics(layout, f.footer, inset, 18, 50);
        Self { list: f.list, footer: f.footer, buttons, status, progress }
    }
}

struct Row {
    title: String,
    detail: String,
    kind: String,
    tint: usize,
    kind_width: Cell<Option<i32>>,
}

impl Row {
    fn new(issue: &RegIssue) -> Self {
        let detail = if issue.kind == "riskyleft" { format!("{}  ·  {}", issue.detail, i18n::get_ref("risky.note")) }
            else { issue.detail.clone() };
        Self { title: ltr(&issue.display()), detail: ltr(&detail), kind: i18n::get(&format!("r.{}",issue.kind)),
            tint: maintenance::issue_tint(&issue.kind) as usize, kind_width: Cell::default() }
    }

    fn kind_width(&self, dc: HDC) -> i32 {
        if let Some(width) = self.kind_width.get() { return width; }
        let width = measurements(|metrics| 16 + metrics.badge_font.logical_width_in(dc, &self.kind));
        self.kind_width.set(Some(width));
        width
    }

    fn caption(&self) -> String {
        if self.detail.is_empty() { format!("{}  ·  {}", self.kind, self.title) }
        else { format!("{}\n{}\n{}", self.kind, self.title, self.detail) }
    }
}

struct RowBounds {
    check: RECT,
    title: RECT,
    detail: RECT,
    kind: RECT,
    lock: RECT,
}

impl RowBounds {
    fn new(area: RECT, dpi: u32, locked: bool, kind_width: i32) -> Self {
        let px = |n| scale(n, dpi);
        let factor = f64::from(dpi) / 96.0;
        let y = |offset: f64| center_y(area, offset, dpi);
        let check = rect(area.left + px(16), y(-10.5), px(21), y(10.5) - y(-10.5));
        let left = area.left + px(50);
        let admin = if locked { measurements(|metrics| metrics.admin) } else { 0 };
        let trailing = if locked { 13 + admin } else { 0 };
        let max_kind = ((f64::from(area.right - left) / factor) as i32 - 29 - trailing).max(0);
        let mut cols = RightCols::new(area, dpi, 16);
        let kind = cols.centered(kind_width.min(max_kind), if locked { 13 } else { 0 }, 19);
        let lock = cols.centered(admin, 13, 19);
        let right = cols.x();
        let lower = 15.0;
        let start = -(19.0 + lower) * 0.5;
        let title = rect(left, y(start), right - left, y(start + 17.0) - y(start));
        let detail = rect(left, y(start + 19.0), right - left, y(-start) - y(start + 19.0));
        Self { check, title, detail, kind, lock }
    }
}

pub(super) struct RegistryPage {
    pub list: HWND,
    buttons: [HWND; 4],
    rows: Vec<Row>,
    pub(super) status_motion: RefCell<RowMarquees>,
}

impl RegistryPage {
    pub fn new(parent: HWND) -> Result<Self> {
        let list = owner_list(parent, LIST, ROW_CLICK, |_, _, _, _, _, _| 1)?;
        let buttons = owner_buttons(parent, BACKUPS)?;
        let page = Self { list, buttons, rows: Vec::new(), status_motion: RefCell::default() };
        page.translate();
        Ok(page)
    }

    fn translate(&self) {
        for (button, label) in self.buttons.into_iter().zip(LABELS) { set_text(button, i18n::get_ref(label)); }
        set_text(self.list, i18n::get_ref("reg.title"));
    }

    pub fn font(&self, fonts: &Fonts) {
        set_list_font(self.buttons.into_iter().chain([self.list]), self.list, fonts, ROW_HEIGHT);
    }

    pub fn layout(&self, layout: &Layout) {
        let b = Bounds::new(layout);
        for (control, area) in self.buttons.into_iter().zip(b.buttons) { move_control(control, area); }
        self.layout_rows(layout);
    }

    pub fn layout_rows(&self, layout: &Layout) {
        super::shell::layout_rows(self.list, Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi);
    }

    pub fn group_area(&self, layout: &Layout) -> Option<RECT> {
        super::shell::group_bounds(Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi)
    }

    pub fn show(&self, visible: bool) {
        for button in self.buttons { show_control(button, visible); }
        show_control(self.list, visible && !self.rows.is_empty());
    }

    pub fn sync(&self, model: &Registry, admin: bool, idle: bool) {
        for (button, enabled) in self.buttons.into_iter().zip([true, idle && model.issues.iter().any(|issue| maintenance::issue_bulk_eligible(issue, admin)), idle, idle && model.selected > 0]) {
            set_enabled([button], enabled);
        }
        set_enabled([self.list], idle);
    }

    pub fn button(&self, target: HWND) -> bool { self.buttons.contains(&target) }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool { (u32::from(LIST)..=u32::from(FIX)).contains(&item.CtlID) }

    pub fn row_at(&self, index: usize) -> Option<usize> { self.rows.get(index).map(|_| index) }

    pub fn selected(&self) -> Option<usize> { self.row_at(selected_index(self.list)?) }

    pub fn is_empty(&self) -> bool { self.rows.is_empty() }

    pub fn details_at(&self, index: usize, model: &Registry, admin: bool) -> Option<(String, String)> {
        let row = self.rows.get(index)?;
        let issue = model.issues.get(index)?;
        let status = if maintenance::issue_locked(issue, admin) { "badge.admin" }
            else if issue.selected { "native.clean.included" } else { "native.clean.excluded" };
        Some((row.kind.clone(), format!("{}\n\n{}", row.caption(), i18n::get_ref(status))))
    }

    pub fn populate(&mut self, model: &Registry, selected: Option<usize>) {
        let top = send(self.list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
        self.clear_motion();
        self.rows = populate_list(self.list,
            model.issues.iter().map(|issue| { let r = Row::new(issue); let c = r.caption(); (r, c, None) }),
            |_| selected, |_, sel| sel.map(|_| top), false);
        self.translate();
    }

    pub fn clear_motion(&self) {
        self.status_motion.replace(RowMarquees::default());
    }

    pub fn repaint_selection(&self, index: Option<usize>) {
        if let Some(index) = index {
            if let Some(area) = super::shell::item_rect(self.list, index) { invalidate_area(self.list, area); }
        } else {
            invalidate(self.list);
        }
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, model: &Registry, busy: bool, group: skin::ListGroup<'_>) {
        group.draw(ctx.dc, self.group_area(ctx.layout), ctx.dpi(), ctx.theme);
        let b = Bounds::new(ctx.layout);
        draw_managed_base(ctx, i18n::get_ref("reg.title"), i18n::get_ref("reg.sub"));
        draw_footer_glass(ctx.dc, b.footer, ctx.dpi(), ctx.theme);
        if self.rows.is_empty() && busy {
            skin::loading_state(ctx.dc, b.list, ctx.fonts, ctx.theme, i18n::get_ref("status.scanning"));
        } else if self.rows.is_empty() {
            let (glyph, title, sub) = if model.loaded { (Icon::Shield, "reg.empty.none", "reg.empty.none.sub") }
                else { (Icon::Registry, "reg.empty.idle", "reg.empty.idle.sub") };
            skin::empty_state(ctx.dc, b.list, ctx.fonts, ctx.theme, glyph, i18n::get_ref(title), i18n::get_ref(sub));
        }
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, status: &str, damage: RECT, busy: bool, now: Option<u64>) {
        let b = Bounds::new(ctx.layout);
        draw_status_marquee(ctx, super::textmotion::REGISTRY_STATUS, damage, footer_status(b.footer, b.status, busy), &ctx.fonts.registry_status, status, &self.status_motion);
        if busy && overlaps(damage, b.progress) { draw_progress_track(ctx.dc, b.progress, ctx.dpi(), ctx.theme, None, now); }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, model: &Registry, admin: bool, labels: RowText<'_>) {
        let id = item.CtlID as u16;
        let area = item.rcItem;
        let dc = item.hDC;
        if id == LIST {
            let index = item.itemID as usize;
            let Some(row) = self.rows.get(index) else { return; };
            let Some(issue) = model.issues.get(index) else { return; };
            let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
            let locked = maintenance::issue_locked(issue, admin);
            draw_row(dc, area, fonts, theme, row, issue.selected && !locked, !locked, focused, labels, index + 1 == self.rows.len());
            return;
        }
        let index = usize::from(id.saturating_sub(BACKUPS));
        let Some(&label) = LABELS.get(index) else { return; };
        let glyph = [Some(Icon::Backups), None, Some(Icon::Search), Some(Icon::Tools)][index];
        draw_action_button(dc, area, &fonts.button, fonts.dpi, theme, &ButtonState::read(item), glyph, i18n::get_ref(label), id == FIX);
    }

    pub(super) fn footer_area(&self, layout: &Layout) -> RECT {
        Bounds::new(layout).footer
    }

    pub(super) fn patch_chrome(&self, surface: &mut Surface, area: RECT, layout: &Layout, theme: Theme, footer_overlap: bool) {
        if footer_overlap { patch_footer(surface, area, Bounds::new(layout).footer, layout.dpi, theme); }
    }
}

fn draw_row(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, row: &Row, checked: bool, enabled: bool, focus: bool, labels: RowText<'_>, last: bool) {
    let locked = !enabled;
    let b = RowBounds::new(area, fonts.dpi, locked, row.kind_width(dc));
    let check_alpha: u32 = if enabled { 255 } else { 89 };
    let tint = theme.tint(row.tint);
    let canvas = Canvas::new(dc);
    if let Some(canvas) = &canvas {
        draw_row_shell(canvas, area, fonts.dpi, theme, focus, labels.hover_if(!locked), b.title.left, last);
        super::skin::draw_check(canvas, b.check, fonts.dpi, theme, labels.check(checked), check_alpha as u8);
    }
    let pill_edge = if theme.contrast { theme.text } else { 0 };
    let kind_fill = if theme.contrast { theme.card } else { alpha(tint, 41) };
    draw_badge(canvas.as_ref(), dc, b.kind, &fonts.pill, size(b.kind).1 / 2, kind_fill, pill_edge, theme.tint_text(row.tint), &row.kind);
    if locked {
        let fill = if theme.contrast { theme.card } else { theme.soft(theme.warn) };
        draw_badge(canvas.as_ref(), dc, b.lock, &fonts.pill, size(b.lock).1 / 2, fill, pill_edge, theme.warn, i18n::get_ref("badge.admin"));
    }
    labels.draw(Title, dc, &fonts.registry_path, b.title, color(theme.text), &row.title);
    labels.draw(Secondary, dc, &fonts.row_body, b.detail, color(theme.muted), &row.detail);
}
