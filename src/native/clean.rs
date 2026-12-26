use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    DT_BOTTOM, DT_CENTER, DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HDC, IntersectClipRect, RestoreDC, SaveDC,
};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

use crate::clean_run::{self, cat_style, count_label, detail_style, ltr, mid_ellipsis};
use crate::engine::cleaner::{self, CleanTarget, Detail};
use crate::engine::{data, fsx, settings, sys};
use crate::i18n;
use super::{KeyPress, child, invalidate, move_control, send, set_text, show_control, wide};
use super::clean_details::{self, Card, Hit, Placement, RowBounds, RowFonts};
use super::motion::ModalMotion;
use super::paint::{Font, Fonts, Layout, PaintCtx, Surface, alpha, cached_button_width, contains, draw_managed_base, draw_text, from_end, rect, scale, scale_half, size, text};
use super::rows::{LabelSlot::{Secondary, Title}, RowMarquees, RowText};
use super::shell::{ButtonState, PageFrame, draw_action_button, draw_badge, draw_footer_glass, draw_progress_track, draw_row_icon_button, footer_metrics, footer_status, list_row_height, owner_button, selected_index, set_enabled, set_font, track_list_rows, track_row_switches};
use super::skin::{Canvas, Icon, Theme, color, faded_ink, icon};

pub const LIST: u16 = 150;
pub const ANALYZE: u16 = 151;
pub const SAFE: u16 = 152;
pub const APPLY: u16 = 153;
pub const AGE: u16 = 154;
pub const TOGGLE: u16 = 155;
pub const DETAILS: u16 = 156;
pub const REPORT: u16 = 157;
pub const DETAIL_LIST: u16 = 158;
pub const ROW_CLICK: u32 = WM_APP + 5;
const CONTROL_IDS: [u16; 8] = [AGE, LIST, REPORT, SAFE, ANALYZE, APPLY, DETAIL_LIST, DETAILS];

#[derive(Default)]
struct CleanerWidths {
    actions: [i32; 4],
    risks: [i32; 3],
    admin: i32,
}

impl CleanerWidths {
    fn measure() -> Self {
        let badge = Font::new(88, 600);
        let actions = [(56, "btn.clean"), (53, "btn.analyze"), (53, "btn.safe"), (53, "btn.report")]
            .map(|(padding, key)| cached_button_width(key, padding));
        let risks = ["risk.0", "risk.1", "risk.2"].map(|key| 16 + badge.logical_width(i18n::get_ref(key)));
        Self { actions, risks, admin: 16 + badge.logical_width(i18n::get_ref("badge.admin")) }
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    list: RECT,
    age: RECT,
    switch: RECT,
    footer: RECT,
    status: RECT,
    progress: RECT,
    analyze: RECT,
    safe: RECT,
    clean: RECT,
    report: RECT,
}

impl Bounds {
    fn new(layout: &Layout, report: bool, widths: &CleanerWidths) -> Self {
        let px = |n| scale(n, layout.dpi);
        let f = PageFrame::new(layout, false, true);
        let half = |n| scale_half(n, layout.dpi);
        let age = rect(f.left, f.top, f.width, half(96));
        let switch = rect(f.right - px(55), f.top + px(11), px(44), px(26));
        let list_y = f.top + half(122);
        let list = rect(f.left, list_y, f.width, f.list.bottom - list_y);
        let horizontal = |inset| from_end(f.right, inset, layout.dpi);
        let mut inset = 11.0;
        let mut actions = widths.actions;
        if !report { actions[3] = 0; }
        let [clean, analyze, safe, report] = actions.map(|width| {
            if width == 0 { return RECT::default(); }
            let edge = horizontal(inset);
            inset += f64::from(width);
            let left = horizontal(inset);
            inset += 9.5;
            rect(left, f.footer.top + (size(f.footer).1 - px(37)) / 2, edge - left, px(37))
        });
        let (status, progress) = footer_metrics(layout, f.footer, inset.round() as i32, 18, 50);
        Self { list, age, switch, footer: f.footer, status, progress, analyze, safe, clean, report }
    }
}

struct CategoryBounds {
    check: RECT,
    chip: RECT,
    labels: RECT,
    risk: RECT,
    admin: RECT,
    action: RECT,
    amount: RECT,
}

impl CategoryBounds {
    fn new(area: RECT, dpi: u32, risk: i32, admin: i32) -> Self {
        let px = |n| scale(n, dpi);
        let h = size(area).1;
        let center = |left, width, height| rect(left, area.top + (h - height) / 2, width, height);
        let badge = |inset, width| center(area.right - px(inset + width), px(inset + width) - px(inset), px(19));
        let check = center(area.left + px(16), px(21), px(21));
        let chip = center(area.left + px(50), px(37), px(37));
        let risk = badge(149 + if admin > 0 { admin + 13 } else { 0 }, risk);
        let admin = badge(149, admin);
        let left = area.left + px(100);
        let labels = rect(left, area.top, risk.left - px(13) - left, h);
        let amount = rect(area.right - px(93), area.top, px(77), h);
        Self { check, chip, labels, risk, admin, action: row_action(area, dpi), amount }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Group(&'static str),
    Category(usize),
}

impl Row {
    fn height(self) -> i32 {
        match self { Self::Group(_) => 38, Self::Category(_) => 60 }
    }

    fn target(self) -> Option<usize> {
        match self { Self::Category(index) => Some(index), Self::Group(_) => None }
    }
}

fn category_rows(targets: &[CleanTarget]) -> impl Iterator<Item = Row> + '_ {
    targets.iter().enumerate().scan(None, |previous, (index, target)| {
        let group = cleaner::group_of(&target.id);
        let heading = (*previous != Some(group)).then_some(Row::Group(group));
        *previous = Some(group);
        Some(heading.into_iter().chain([Row::Category(index)]))
    }).flatten()
}

const DETAIL_LIFT: f64 = 14.0;
const DETAIL_SHADOW: i32 = 66;

pub(super) enum DetailFrame { Moving, Opened, Closed }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DetailKey { Pass, Consume, FinishOpening, Close }

#[derive(Default)]
struct DetailRender {
    snapshot: Option<((u32, bool), Surface)>,
    composite: Option<Surface>,
    placement: Option<Placement>,
}

struct Details {
    source: usize,
    rows: Option<Vec<Detail>>,
    bytes: u64,
    title: String,
    subtitle: String,
    total: String,
    estimate: bool,
    card: Option<Card>,
    row_fonts: RowFonts,
    motion: Option<ModalMotion>,
    render: RefCell<DetailRender>,
    pressed: Option<Hit>,
    failed: bool,
    registry_partial: bool,
}

impl Details {
    fn accepts_result(&self, index: usize) -> bool {
        self.source == index && !self.motion.as_ref().is_some_and(ModalMotion::closing)
    }

    fn summarize(&mut self) {
        let Some(rows) = &self.rows else { return; };
        let mut files = 0u64;
        let mut entries = 0u64;
        self.bytes = 0;
        for row in rows {
            self.bytes = self.bytes.saturating_add(row.bytes);
            if row.place == "Registry" { entries = entries.saturating_add(row.count); }
            else { files = files.saturating_add(row.count); }
        }
        self.total = if self.bytes == 0 { String::new() } else { data::format_size(self.bytes) };
        self.subtitle = if self.registry_partial {
            if rows.is_empty() { String::new() } else { i18n::get("details.registry.partial") }
        } else if self.estimate && !rows.is_empty() {
            i18n::get("details.sub.windows")
        } else if files == 0 && entries > 0 {
            i18n::fmt("details.sub.reg", &[&entries.to_string()])
        } else if rows.is_empty() {
            String::new()
        } else {
            i18n::fmt("details.sub", &[&data::format_size(self.bytes), &files.to_string()])
        };
    }
}

pub struct Cleaner {
    controls: [HWND; 8],
    pub targets: Vec<CleanTarget>,
    pub admin: bool,
    details: Option<Details>,
    category_rows: Vec<Row>,
    last_report: Option<PathBuf>,
    status: String,
    status_motion: RefCell<RowMarquees>,
    widths: CleanerWidths,
    dpi: u32,
}

impl Cleaner {
    pub fn new(parent: HWND) -> Result<Self> {
        let mut controls = [HWND::default(); CONTROL_IDS.len()];
        for (slot, id) in controls.iter_mut().zip(CONTROL_IDS) {
            *slot = if matches!(id, LIST | DETAIL_LIST) { create_list(parent, id)? }
                else { owner_button(parent, id)? };
        }
        let admin = sys::is_admin();
        let targets = Self::configured_targets();
        let mut page = Self {
            controls, targets, admin, details: None, category_rows: Vec::new(),
            last_report: None, status: String::new(), status_motion: RefCell::default(),
            widths: CleanerWidths::default(), dpi: 96,
        };
        page.translate();
        Ok(page)
    }

    pub fn control(&self, id: u16) -> HWND { self.controls[CONTROL_IDS.iter().position(|&control| control == id).unwrap()] }

    pub fn translate(&mut self) {
        self.widths = CleanerWidths::measure();
        self.clear_status_motion();
        for (id, key) in [(ANALYZE, "btn.analyze"), (SAFE, "btn.safe"), (APPLY, "btn.clean"), (AGE, "age.title"),
            (REPORT, "btn.report"), (DETAILS, "details.close"), (DETAIL_LIST, "native.clean.details")] {
            set_text(self.control(id), i18n::get_ref(key));
        }
        self.rebuild();
        if let Some(details) = &mut self.details {
            if let Some(target) = self.targets.get(details.source) {
                details.title = i18n::get(&format!("t.{}", target.id));
            }
            details.summarize();
        }
        self.update_summary();
    }

    pub fn font(&mut self, fonts: &Fonts) {
        self.clear_status_motion();
        self.dpi = fonts.dpi;
        set_font(self.controls, fonts.body_handle());
        for (index, row) in self.category_rows.iter().enumerate() {
            send(self.control(LIST), LB_SETITEMHEIGHT, index, list_row_height(row.height(), self.dpi) as isize);
        }
        let list = self.control(DETAIL_LIST);
        let count = send(list, LB_GETCOUNT, 0, 0).max(0) as usize;
        for index in 0..count { send(list, LB_SETITEMHEIGHT, index, list_row_height(60, self.dpi) as isize); }
    }

    fn category_height(&self) -> i32 {
        self.category_rows.iter().map(|row| list_row_height(row.height(), self.dpi)).sum()
    }

    pub fn layout(&mut self, layout: &Layout, fonts: &Fonts) {
        let bounds = Bounds::new(layout, self.last_report.is_some(), &self.widths);
        let list = inset_list(bounds.list, self.category_height(), layout.dpi);
        let detail_list = self.control(DETAIL_LIST);
        let count = send(detail_list, LB_GETCOUNT, 0, 0).clamp(0, i32::MAX as isize) as i32;
        let (detail_area, close) = if let Some(details) = &mut self.details {
            details.row_fonts.update(layout.dpi);
            let card = Card::new(layout, fonts, &details.total);
            let area = card.bounds.list;
            let (width, height) = size(area);
            let rows = count.saturating_mul(list_row_height(60, layout.dpi));
            let close = card.bounds.close;
            details.card = Some(card);
            let render = details.render.get_mut();
            render.snapshot = None;
            render.placement = None;
            (rect(area.left, area.top, width, height.min(rows)), close)
        } else { (RECT::default(), RECT::default()) };
        for (control, area) in self.controls.into_iter().zip([bounds.switch, list, bounds.report,
            bounds.safe, bounds.analyze, bounds.clean, detail_area, close])
        {
            move_control(control, area);
        }
    }

    pub fn show(&self, visible: bool) {
        let modal = visible && self.in_details();
        let main = visible && !modal;
        if !main { self.clear_status_motion(); }
        for id in [LIST, ANALYZE, SAFE, APPLY, AGE] { show_control(self.control(id), main); }
        show_control(self.control(REPORT), main && self.last_report.is_some());
        let stationary = modal && !self.details_moving();
        show_control(self.control(DETAILS), stationary);
        show_control(self.control(DETAIL_LIST), stationary && !self.detail_rows().is_empty());
    }

    pub fn sync_controls(&self, idle: bool) {
        let selected = self.targets.iter().any(|t| t.selected_for(self.admin));
        set_enabled([APPLY].map(|id| self.control(id)), idle && selected);
        set_enabled([LIST, ANALYZE, SAFE, AGE, REPORT].map(|id| self.control(id)), idle);
        set_enabled([DETAILS, DETAIL_LIST].map(|id| self.control(id)), true);
    }

    pub fn button(&self, target: HWND) -> bool {
        target != self.control(LIST) && target != self.control(DETAIL_LIST) && self.controls.contains(&target)
    }

    fn focused(&self) -> Option<usize> {
        self.category_rows.get(selected_index(self.control(LIST))?)?.target()
    }

    pub fn move_category(&self, key: u16) -> bool {
        let list = self.control(LIST);
        let selected = selected_index(list);
        let page = || {
            let mut client = RECT::default();
            let row = selected.and_then(|index| super::shell::item_rect(list, index)).map_or(0, |area| size(area).1);
            if unsafe { GetClientRect(list, &mut client) }.is_err() || row <= 0 { return 1; }
            usize::try_from(size(client).1 / row - 1).unwrap_or(1).max(1)
        };
        let Some(step) = key_step(key, page) else { return false };
        let rows: Vec<_> = self.category_rows.iter().map(|row| row.target().is_some()).collect();
        if let Some(next) = next_category(&rows, selected, step) {
            send(list, LB_SETCURSEL, next, 0);
            if key == VK_HOME.0 { send(list, LB_SETTOPINDEX, 0, 0); }
        }
        true
    }

    pub(super) fn rebuild(&mut self) {
        let list = self.control(LIST);
        let selection = self.focused();
        let top = send(list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
        let offset = super::shell::row_scroll_offset(list);
        let next_rows: Vec<_> = category_rows(&self.targets).collect();
        let same_rows = self.category_rows == next_rows;
        super::motion::preserving_row_motion(same_rows, || {
            send(list, WM_SETREDRAW, 0, 0);
            send(list, LB_RESETCONTENT, 0, 0);
            self.category_rows.clear();
            for row in next_rows {
                let caption = match row {
                    Row::Group(group) => i18n::get(&format!("g.{group}")),
                    Row::Category(index) => category_caption(&self.targets[index], self.admin),
                };
                if !add_row(list, &caption, row.height(), self.dpi) { break; }
                self.category_rows.push(row);
            }
            let next = self.category_rows.iter().position(|row| row.target().is_some_and(|index| selection.is_none_or(|old| index == old)));
            if let Some(next) = next { send(list, LB_SETCURSEL, next, 0); }
            if offset.is_none() { send(list, LB_SETTOPINDEX, top, 0); }
            send(list, WM_SETREDRAW, 1, 0);
            if let Some(offset) = offset { super::shell::set_row_scroll_offset(list, offset); }
            invalidate(list);
        });
    }

    pub fn update_summary(&mut self) {
        let total = clean_run::SelectionTotals::collect(&self.targets, self.admin);
        let status = if total.categories == 0 { i18n::get("msg.nothing") }
            else if let Some(message) = total.deferred { i18n::get(message) }
            else if total.complete { i18n::fmt("clean.selected", &[&total.amount()]) }
            else if total.ready > 0 { i18n::fmt("native.clean.summary.measured", &[&total.amount()]) }
            else { i18n::fmt("native.clean.summary.unmeasured", &[&total.categories.to_string()]) };
        self.set_status(status);
    }

    pub(super) fn set_status(&mut self, status: String) -> bool {
        if self.status == status { return false; }
        self.status = status;
        self.clear_status_motion();
        true
    }

    pub fn category_click(&mut self, row: usize, detail: bool) -> bool {
        let Some(index) = self.category_rows.get(row).and_then(|row| row.target()) else { return false; };
        if selected_index(self.control(LIST)) != Some(row) { send(self.control(LIST), LB_SETCURSEL, row, 0); }
        if detail { return self.targets[index].can_inspect(self.admin); }
        self.toggle();
        false
    }

    pub fn toggle(&mut self) {
        let Some(index) = self.focused() else { return; };
        let Some(target) = self.targets.get_mut(index) else { return; };
        if !target.available(self.admin) { return; }
        target.selected = !target.selected;
        self.rebuild();
        self.update_summary();
    }

    pub fn select_safe(&mut self) {
        for target in &mut self.targets {
            target.selected = cleaner::risk_of(&target.id) == 0 && target.available(self.admin);
        }
        self.rebuild();
        self.update_summary();
    }

    pub fn age(&mut self) -> bool {
        let keep = !cleaner::keep_recent();
        settings::set_keep_recent(keep);
        self.has_scan()
    }

    pub fn has_scan(&self) -> bool { self.targets.iter().any(|target| target.scanned) }

    fn configured_targets() -> Vec<CleanTarget> {
        let mut targets = cleaner::targets();
        if let Some(ids) = settings::clean_list() { clean_run::apply_saved(&mut targets, &ids); }
        targets
    }

    pub fn reset_location(&mut self, selection_changed: bool) {
        let mut targets = Self::configured_targets();
        if !selection_changed {
            for target in &mut targets {
                if let Some(old) = self.targets.iter().find(|old| old.id == target.id) { target.selected = old.selected; }
            }
        }
        self.details = None;
        self.last_report = None;
        self.finish_scan(targets);
    }

    pub fn finish_scan(&mut self, targets: Vec<CleanTarget>) {
        self.targets = targets;
        self.refresh_scan();
    }

    pub fn refresh_scan(&mut self) {
        self.rebuild();
        self.update_summary();
        let skipped = self.targets.iter().fold(0u64, |n, t| n.saturating_add(t.scan_skipped));
        if skipped > 0 {
            self.status.push_str("  ·  ");
            self.status.push_str(&i18n::fmt("clean.scan.partial", &[&skipped.to_string()]));
        }
    }

    pub fn finish_clean(&mut self, targets: Vec<CleanTarget>, result: clean_run::Outcome) -> String {
        self.targets = targets;
        let status = result.summary();
        self.last_report = result.report;
        self.rebuild();
        let mut notice = status.clone();
        for note in result.notes {
            notice.push('\n');
            notice.push_str(&note);
        }
        self.set_status(status);
        notice
    }

    pub fn detail_source(&mut self, animate: bool, now: Instant) -> Option<(usize, CleanTarget)> {
        if self.in_details() { return None; }
        let index = self.focused()?;
        let target = self.targets.get(index)?;
        if !target.can_inspect(self.admin) { return None; }
        let target = target.clone();
        self.details = Some(Details { source: index, rows: None, bytes: 0, title: i18n::get(&format!("t.{}", target.id)),
            subtitle: String::new(), total: String::new(), estimate: target.windows_estimate(), card: None, motion: animate.then(|| ModalMotion::new(now, DETAIL_LIFT)),
            row_fonts: RowFonts::new(self.dpi), render: RefCell::default(), pressed: None, failed: false, registry_partial: false });
        Some((index, target))
    }

    pub fn show_details(&mut self, index: usize, result: crate::engine::cleaner::DetailResult) {
        if !self.details.as_ref().is_some_and(|d| d.accepts_result(index)) { return; }
        let Some(details) = &mut self.details else { return; };
        let estimate = details.estimate;
        details.registry_partial = result.registry_partial;
        details.rows = Some(result.rows);
        details.summarize();
        let list = self.control(DETAIL_LIST);
        send(list, WM_SETREDRAW, 0, 0);
        send(list, LB_RESETCONTENT, 0, 0);
        for entry in self.detail_rows() {
            let count = if estimate { i18n::get("count.estimate") } else { entry.count.to_string() };
            let label = format!("{}  ·  {}  ·  {}  ·  {}", ltr(&entry.name), data::format_size(entry.bytes), count, ltr(&entry.place));
            if !add_row(list, &label, 60, self.dpi) { break; }
        }
        send(list, LB_SETCURSEL, 0, 0);
        send(list, WM_SETREDRAW, 1, 0);
        invalidate(list);
    }

    pub fn fail_details(&mut self, index: usize) {
        if let Some(details) = &mut self.details && details.accepts_result(index) {
            details.failed = true;
        }
    }

    pub fn in_details(&self) -> bool { self.details.is_some() }

    pub fn close_details(&mut self) -> bool {
        if self.details.take().is_none() { return false; }
        send(self.control(DETAIL_LIST), LB_RESETCONTENT, 0, 0);
        self.update_summary();
        true
    }

    pub fn details_moving(&self) -> bool { self.details.as_ref().is_some_and(|details| details.motion.is_some()) }

    pub fn detail_key(&self, press: KeyPress) -> DetailKey {
        let Some(details) = &self.details else { return DetailKey::Pass; };
        let moving = details.motion.is_some();
        if details.motion.as_ref().is_some_and(ModalMotion::closing) { return DetailKey::Consume; }
        let key = super::low(press.code);
        let activation = key == VK_RETURN.0 || key == VK_SPACE.0;
        if key == VK_ESCAPE.0 || moving && activation {
            return if press.repeated { DetailKey::Consume } else { DetailKey::Close };
        }
        if moving {
            return if key == VK_TAB.0 && !press.repeated { DetailKey::FinishOpening } else { DetailKey::Consume };
        }
        if press.repeated && activation { DetailKey::Consume } else { DetailKey::Pass }
    }

    pub fn dismiss_details(&mut self, animate: bool, now: Instant) -> bool {
        if !animate { return self.close_details(); }
        let Some(details) = &mut self.details else { return false; };
        if details.motion.as_ref().is_some_and(ModalMotion::closing) { return false; }
        details.pressed = None;
        let motion = details.motion.get_or_insert_with(|| ModalMotion::settled(now, DETAIL_LIFT));
        motion.close(now);
        true
    }

    pub fn advance_details(&mut self, now: Instant, animate: bool) -> Option<DetailFrame> {
        let details = self.details.as_mut()?;
        let motion = details.motion.as_ref()?;
        if animate && motion.moving(now, motion.pose(now, true)) { return Some(DetailFrame::Moving); }
        if motion.closing() {
            self.close_details();
            return Some(DetailFrame::Closed);
        }
        details.motion = None;
        *details.render.get_mut() = DetailRender::default();
        Some(DetailFrame::Opened)
    }

    fn detail_hit(&self, x: i32, y: i32) -> Hit {
        let Some(details) = &self.details else { return Hit::Content; };
        let Some(card) = &details.card else { return Hit::Content; };
        if let Some(placement) = details.render.borrow().placement {
            placement.hit(card.bounds, scale(DETAIL_SHADOW, self.dpi), x, y)
        } else { clean_details::hit(card.bounds, x, y) }
    }

    pub fn press_details(&mut self, x: i32, y: i32) -> bool {
        let hit = self.detail_hit(x, y);
        let Some(details) = &mut self.details else { return false; };
        if details.motion.as_ref().is_some_and(ModalMotion::closing) { return false; }
        details.pressed = (hit != Hit::Content).then_some(hit);
        details.pressed.is_some()
    }

    pub fn release_details(&mut self, x: i32, y: i32) -> Option<bool> {
        let hit = self.detail_hit(x, y);
        let pressed = self.details.as_mut()?.pressed.take()?;
        Some(hit == pressed)
    }

    pub fn cancel_detail_press(&mut self) {
        if let Some(details) = &mut self.details { details.pressed = None; }
    }

    fn detail_rows(&self) -> &[Detail] {
        self.details.as_ref().and_then(|details| details.rows.as_deref()).unwrap_or_default()
    }

    pub fn open_detail(&self, row: Option<usize>) {
        if let Some(index) = row.or_else(|| selected_index(self.control(DETAIL_LIST)))
            && let Some(entry) = self.detail_rows().get(index)
            && !entry.path.is_empty()
        {
            open_location(&entry.path);
        }
    }

    pub fn open_report(&self) {
        if let Some(path) = &self.last_report && fsx::plain_file(path) == Some(true) {
            let _ = sys::launch("notepad.exe", &sys::quoted(path));
        }
    }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool {
        (u32::from(LIST)..=u32::from(DETAIL_LIST)).contains(&item.CtlID)
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, surface: Option<&mut Surface>) {
        let (dc, fonts, layout, theme) = (ctx.dc, ctx.fonts, ctx.layout, ctx.theme);
        let bounds = Bounds::new(layout, self.last_report.is_some(), &self.widths);
        draw_managed_base(ctx, i18n::get_ref("clean.title"), i18n::get_ref("clean.sub"));
        let px = |n| scale(n, fonts.dpi);
        let row_content = self.category_height();
        let list = rect(bounds.list.left, bounds.list.top, size(bounds.list).0, size(bounds.list).1.min(row_content + px(2)));
        for (area, radius) in [(bounds.age, 12), (list, 15)] {
            super::skin::shadow(dc, area, radius, fonts.dpi, theme);
        }
        if let Some(canvas) = Canvas::new(dc) {
            canvas.glass(bounds.age, 12, fonts.dpi, theme, theme.card, false);
            canvas.list_panel(list, fonts.dpi, theme);
        }
        draw_footer_glass(dc, bounds.footer, fonts.dpi, theme);
        let half = |n| scale_half(n, fonts.dpi);
        let x = bounds.age.left + px(21);
        let width = bounds.switch.left - x - half(19);
        text(dc, &fonts.caption, rect(x, bounds.age.top + half(15), width, px(16)), color(theme.text), i18n::get_ref("age.title"));
        text(dc, &fonts.row_body, rect(x, bounds.age.top + half(51), width, half(30)), color(theme.muted),
            i18n::get_ref(if cleaner::keep_recent() { "age.on" } else { "age.off" }));
        if self.in_details() {
            self.draw_hidden_controls(ctx);
            if !self.details_moving() {
                super::skin::scrim(dc, rect(0, 0, layout.width, layout.height), theme, surface);
                if let Some(card) = self.details.as_ref().and_then(|details| details.card.as_ref()) {
                    self.draw_detail_card(dc, fonts, theme, card.bounds);
                }
            }
        }
    }

    fn draw_hidden_controls(&self, ctx: PaintCtx<'_>) {
        let (dc, fonts, layout, theme) = (ctx.dc, ctx.fonts, ctx.layout, ctx.theme);
        let bounds = Bounds::new(layout, self.last_report.is_some(), &self.widths);
        let row_content = self.category_height();
        let state = ButtonState::default();
        let area = inset_list(bounds.list, row_content, fonts.dpi);
        let saved = unsafe { SaveDC(dc) };
        if saved != 0 {
            unsafe { IntersectClipRect(dc, area.left, area.top, area.right, area.bottom); }
            let list = self.control(LIST);
            let top = send(list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
            let mut y = area.top + super::shell::item_rect(list, top).map_or(0, |item| item.top);
            for row in self.category_rows.iter().copied().skip(top) {
                if y >= area.bottom { break; }
                let height = list_row_height(row.height(), fonts.dpi);
                self.draw_category(dc, rect(area.left, y, size(area).0, height), row, fonts, theme,
                    false, RowText::plain(fonts.dpi));
                y += height;
            }
            unsafe { let _ = RestoreDC(dc, saved); }
        }
        for (id, area) in [(AGE, bounds.switch), (APPLY, bounds.clean), (ANALYZE, bounds.analyze),
            (SAFE, bounds.safe), (REPORT, bounds.report)] {
            self.draw_button(dc, area, id, fonts, theme, &state);
        }
        self.draw_status(ctx, false);
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, busy: bool) {
        let motion = (!ctx.theme.quiet && !ctx.theme.contrast).then_some(&self.status_motion);
        let bounds = Bounds::new(ctx.layout, self.last_report.is_some(), &self.widths);
        let area = footer_status(bounds.footer, bounds.status, busy);
        let roll = super::textmotion::Rolling::page(super::textmotion::CLEAN_STATUS, area, motion.is_some());
        if !super::textmotion::draw(ctx.dc, roll, &ctx.fonts.button, area, ctx.theme.text, &self.status, super::textmotion::line()) {
            RowText::new(0, false, ctx.dpi(), motion).draw(Title, ctx.dc, &ctx.fonts.button, area, color(ctx.theme.text), &self.status);
        }
    }

    pub fn status_area(&self, layout: &Layout) -> RECT {
        let bounds = Bounds::new(layout, self.last_report.is_some(), &self.widths);
        RECT { bottom: bounds.progress.bottom, ..bounds.status }
    }

    pub(super) fn status_hit(&self, layout: &Layout, busy: bool, x: i32, y: i32) -> bool {
        let bounds = Bounds::new(layout, self.last_report.is_some(), &self.widths);
        contains(footer_status(bounds.footer, bounds.status, busy), x, y)
    }

    pub(super) fn hover_status(&self, hovered: bool, now: Instant) -> bool {
        self.status_motion.borrow_mut().hover(hovered.then_some(0), now)
    }

    pub(super) fn status_animating(&self) -> bool {
        self.status_motion.borrow().active()
    }

    pub(super) fn advance_status(&self, now: Instant) -> bool {
        let mut changed = false;
        self.status_motion.borrow_mut().advance(now, |_| changed = true);
        changed
    }

    pub(super) fn clear_status_motion(&self) {
        *self.status_motion.borrow_mut() = RowMarquees::default();
    }

    pub fn progress_area(&self, layout: &Layout) -> RECT {
        Bounds::new(layout, self.last_report.is_some(), &self.widths).progress
    }

    pub fn draw_progress(&self, dc: HDC, layout: &Layout, theme: Theme, milliseconds: Option<u64>) {
        draw_progress_track(dc, self.progress_area(layout), layout.dpi, theme, None, milliseconds);
    }

    fn draw_detail_card(&self, dc: HDC, fonts: &Fonts, theme: Theme, bounds: clean_details::Bounds) {
        let Some(details) = &self.details else { return; };
        if let Some(card) = &details.card && let Some(target) = self.targets.get(details.source) {
            let (glyph, tint) = cat_style(&target.id);
            card.paint(dc, fonts, theme, bounds, Icon::named(glyph), tint as usize, [&details.title, &details.subtitle, &details.total]);
        }
        if let Some(message) = if details.failed { Some("msg.failed") } else if details.rows.is_none() { Some("details.loading") }
            else if self.detail_rows().is_empty() { Some(if details.registry_partial { "details.registry.partial" } else { "details.empty" }) } else { None }
        {
            draw_text(dc, &fonts.subtitle, bounds.list, color(theme.muted), i18n::get_ref(message), DT_CENTER | DT_SINGLELINE | DT_VCENTER);
        }
    }

    fn detail_snapshot(&self, fonts: &Fonts, theme: Theme, padding: i32) -> Option<Surface> {
        let card = self.details.as_ref()?.card.as_ref()?;
        let bounds = card.bounds.relative(padding);
        let list = self.control(DETAIL_LIST);
        let mut client = RECT::default();
        let usable = unsafe { GetClientRect(list, &mut client) }.is_ok() && client.right > 0;
        let width = if usable { client.right } else { size(bounds.list).0 };
        let top = send(list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
        let offset = super::shell::item_rect(list, top).map_or(0, |item| item.top);
        card.snapshot(padding, |dc, bounds| {
            self.draw_detail_card(dc, fonts, theme, bounds);
            let saved = unsafe { SaveDC(dc) };
            if saved != 0 {
                unsafe { IntersectClipRect(dc, bounds.list.left, bounds.list.top, bounds.list.right, bounds.list.bottom); }
                let row_height = list_row_height(60, fonts.dpi);
                let mut y = bounds.list.top + offset;
                for row in self.detail_rows().iter().skip(top) {
                    if y >= bounds.list.bottom { break; }
                    let area = rect(bounds.list.left, y, width, row_height);
                    self.draw_detail(dc, area, row, fonts, theme, false, RowText::plain(fonts.dpi));
                    y += row_height;
                }
                unsafe { let _ = RestoreDC(dc, saved); }
            }
            draw_action_button(dc, bounds.close, &fonts.button, fonts.dpi, theme, &ButtonState::default(), None, i18n::get_ref("details.close"), false);
            Some(())
        })
    }

    pub fn draw_detail_motion(&self, dc: HDC, damage: RECT, fonts: &Fonts, theme: Theme, now: Instant, base: Option<&Surface>) -> bool {
        let Some(details) = &self.details else { return false; };
        let Some(motion) = &details.motion else { return false; };
        let Some(card) = &details.card else { return false; };
        let padding = scale(DETAIL_SHADOW, fonts.dpi);
        let placement = Placement::new(card.bounds, fonts.dpi, padding, motion.pose(now, true));
        let mut paint = details.render.borrow_mut();
        let DetailRender { snapshot, composite, placement: current, .. } = &mut *paint;
        let style = (theme.night.to_bits(), theme.contrast);
        if snapshot.as_ref().is_none_or(|(cached, _)| *cached != style) {
            *snapshot = self.detail_snapshot(fonts, theme, padding).map(|surface| (style, surface));
        }
        *current = Some(placement);
        let layer = snapshot.as_ref().map(|(_, surface)| (surface, placement.area, placement.opacity));
        let blend = |target: HDC| if let Some((s, area, opacity)) = layer {
            s.blend_opacity(target, area, rect(0, 0, s.width, s.height), opacity);
        };
        if let Some(base) = base {
            if composite.as_ref().is_none_or(|copy| copy.width != base.width || copy.height != base.height) {
                *composite = Surface::new(base.width, base.height).ok();
            }
            let Some(buffer) = composite else { return false; };
            if !buffer.tint_from(base, damage, super::skin::faded_ink(theme.scrim_ink(), placement.opacity)) { return false; }
            blend(buffer.dc);
            return buffer.blit(dc, damage).is_ok();
        }
        super::skin::scrim_fade(dc, damage, theme, placement.opacity);
        blend(dc);
        true
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, labels: RowText<'_>) {
        let area = item.rcItem;
        let dc = item.hDC;
        let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
        match item.CtlID as u16 {
            LIST => {
                if let Some(&row) = self.category_rows.get(item.itemID as usize) { self.draw_category(dc, area, row, fonts, theme, focused, labels); }
            }
            DETAIL_LIST => {
                if let Some(row) = self.detail_rows().get(item.itemID as usize) { self.draw_detail(dc, area, row, fonts, theme, focused, labels); }
            }
            id => self.draw_button(dc, area, id, fonts, theme, &ButtonState::read(item)),
        }
    }

    fn draw_button(&self, dc: HDC, area: RECT, id: u16, fonts: &Fonts, theme: Theme, state: &ButtonState) {
        let (w, h) = size(area);
        if w <= 0 || h <= 0 { return; }
        if id == AGE {
            let Some(canvas) = Canvas::new(dc) else { return; };
            state.draw_switch(&canvas, area, fonts.dpi, theme, cleaner::keep_recent());
            return;
        }
        let (label, glyph) = match id {
            ANALYZE => ("btn.analyze", Some(Icon::Search)),
            SAFE => ("btn.safe", Some(Icon::Shield)),
            APPLY => ("btn.clean", Some(Icon::Sparkles)),
            REPORT => ("btn.report", Some(Icon::File)),
            _ => ("details.close", None),
        };
        draw_action_button(dc, area, &fonts.button, fonts.dpi, theme, state, glyph, i18n::get_ref(label), id == APPLY);
    }

    fn draw_category(&self, dc: HDC, area: RECT, row: Row, fonts: &Fonts, theme: Theme, focused: bool, labels: RowText<'_>) {
        let px = |n| scale(n, fonts.dpi);
        let (w, h) = size(area);
        let index = match row {
            Row::Category(index) => index,
            Row::Group(group) => {
                draw_text(dc, &fonts.group, rect(area.left + px(22), area.top, w - px(32), (h - px(6)).max(0)),
                    color(theme.muted), &i18n::get(&format!("g.{group}")), DT_BOTTOM | DT_SINGLELINE | DT_END_ELLIPSIS);
                return;
            }
        };
        let Some(target) = self.targets.get(index) else { return; };
        let locked = !target.available(self.admin);
        let (glyph, tint) = cat_style(&target.id);
        let risk = cleaner::risk_of(&target.id);
        let risk_width = self.widths.risks[usize::from(risk.min(2))];
        let admin = if locked { self.widths.admin } else { 0 };
        let CategoryBounds { check, chip, labels: label_area, risk: risk_badge, admin, action, amount } =
            CategoryBounds::new(area, fonts.dpi, risk_width, admin);
        let group = cleaner::group_of(&target.id);
        let separator = self.targets.get(index + 1).is_some_and(|next| cleaner::group_of(&next.id) == group);
        if let Some(canvas) = Canvas::new(dc) {
            let hover = labels.hover_if(!locked);
            if focused || hover > 0.004 {
                canvas.rounded(rect(area.left + px(6), area.top + px(3), w - px(12), h - px(6)),
                    px(9), if focused { theme.hover } else { faded_ink(theme.hover, super::motion::level(hover)) }, if focused { theme.focus } else { 0 });
            }
            super::skin::draw_check(&canvas, check, fonts.dpi, theme, labels.check(target.selected && !locked), if locked { 153 } else { 255 });
            if separator {
                canvas.fill(rect(area.left + px(103), area.bottom - px(1), w - px(117), px(1)), theme.separator);
            }
        }
        draw_chip(dc, chip, Icon::named(glyph), faded_ink(theme.tint(tint as usize), if locked { 153 } else { 255 }), fonts.dpi);
        let (label_width, _) = size(label_area);
        let half = |n| scale_half(n, fonts.dpi);
        labels.draw(Title, dc, &fonts.row_heading, rect(label_area.left, area.top + half(25), label_width, half(36)),
            color(if locked { theme.muted } else { theme.text }), &i18n::get(&format!("t.{}", target.id)));
        labels.draw(Secondary, dc, &fonts.row_body, rect(label_area.left, area.top + half(65), label_width, half(30)),
            color(if target.failed > 0 { theme.warn } else { theme.muted }),
            &category_note(target).unwrap_or_else(|| i18n::get(&format!("d.{}", target.id))));
        let accent = [theme.ok, theme.warn, theme.danger][usize::from(risk.min(2))];
        draw_pill(dc, risk_badge, fonts, theme, accent, &i18n::get(&format!("risk.{risk}")));
        if locked {
            draw_pill(dc, admin, fonts, theme, theme.warn, i18n::get_ref("badge.admin"));
        }
        let inspect = target.can_inspect(self.admin);
        draw_row_icon_button(dc, action, fonts.dpi, theme, Icon::Search, false, inspect, labels.icon_pose(2, inspect));
        let (value, count) = category_numbers(target);
        draw_numbers(dc, area, amount.left, size(amount).0, &fonts.amount, &fonts.row_body, fonts.dpi, theme, &value, &count);
    }

    fn draw_detail(&self, dc: HDC, area: RECT, row: &Detail, fonts: &Fonts, theme: Theme, focused: bool, labels: RowText<'_>) {
        let px = |n| scale(n, fonts.dpi);
        let (w, h) = size(area);
        let registry = row.place == "Registry";
        let Some(details) = &self.details else { return; };
        let total = details.bytes;
        let has_share = total > 0 && !registry;
        let share = if has_share { row.bytes as f64 / total as f64 } else { 0.0 };
        let bounds = RowBounds::new(area, fonts.dpi, has_share);
        let (glyph, tint) = detail_style(&row.name, registry);
        let color_tint = theme.tint(tint as usize);
        if let Some(canvas) = Canvas::new(dc) {
            let hover = labels.hover();
            if focused || hover > 0.004 {
                canvas.rounded(rect(area.left, area.top + px(3), w, h - px(6)),
                    px(12), if focused { theme.hover } else { faded_ink(theme.hover, super::motion::level(hover)) }, if focused { theme.focus } else { 0 });
            }
            if share >= 0.03 && !theme.contrast {
                canvas.rounded(rect(area.left, area.top + px(3), (w as f64 * share).round() as i32, h - px(6)),
                    px(12), alpha(if share > 0.5 { theme.tint(3) } else { color_tint }, 26), 0);
            }
        }
        draw_chip(dc, bounds.chip, Icon::named(glyph), color_tint, fonts.dpi);
        if !row.path.is_empty() {
            draw_row_icon_button(dc, bounds.action, fonts.dpi, theme, Icon::Folder, false, true, labels.icon_pose(1, true));
        }
        let (width, _) = size(bounds.labels);
        labels.draw(Title, dc, &details.row_fonts.name, rect(bounds.labels.left, area.top + h / 2 - px(18), width, px(18)),
            color(theme.text), &ltr(&row.name));
        labels.draw(Secondary, dc, &details.row_fonts.place, rect(bounds.labels.left, area.top + h / 2 + px(2), width, px(16)),
            color(theme.muted), &ltr(&mid_ellipsis(&row.place, 62)));
        if let Some(percentage) = bounds.percent {
            let percent = if share < 0.01 { "<1%".into() } else { format!("{:.0}%", share * 100.0) };
            draw_text(dc, &details.row_fonts.percent, percentage, color(theme.muted), &percent, DT_RIGHT | DT_SINGLELINE | DT_VCENTER);
        }
        let amount = if registry { String::new() } else { data::format_size(row.bytes) };
        let count = if details.estimate { i18n::get("count.estimate") } else { count_label(registry, row.count) };
        draw_numbers(dc, area, bounds.amount.left, size(bounds.amount).0, &details.row_fonts.amount, &details.row_fonts.place, fonts.dpi, theme,
            &amount, &count);
    }
}

fn draw_numbers(dc: HDC, area: RECT, left: i32, width: i32, top: &Font, bottom: &Font, dpi: u32, theme: Theme, amount: &str, count: &str) {
    let px = |n| scale(n, dpi);
    let half = |n| scale_half(n, dpi);
    let (h, mid) = (size(area).1, area.top + size(area).1 / 2);
    let flags = DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    match (!amount.is_empty(), !count.is_empty()) {
        (true, true) => {
            draw_text(dc, top, rect(left, mid - half(35), width, px(18)), color(theme.text), amount, flags);
            draw_text(dc, bottom, rect(left, mid + half(5), width, half(30)), color(theme.muted), count, flags);
        }
        (true, false) => draw_text(dc, top, rect(left, area.top, width, h), color(theme.text), amount, flags),
        (false, true) => draw_text(dc, bottom, rect(left, area.top, width, h), color(theme.muted), count, flags),
        (false, false) => {}
    }
}

fn draw_pill(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, ink: u32, caption: &str) {
    let canvas = Canvas::new(dc);
    draw_badge(canvas.as_ref(), dc, area, &fonts.pill, size(area).1 / 2, theme.soft(ink), 0, theme.soft_text(ink), caption);
}

fn draw_chip(dc: HDC, area: RECT, glyph: Icon, ink: u32, dpi: u32) {
    let a = (ink >> 24) as u8;
    if let Some(canvas) = Canvas::new(dc) { canvas.panel(area, 8.8, dpi, faded_ink(alpha(ink, 34), a), faded_ink(alpha(ink, 44), a)); }
    let (w, h) = size(area);
    let d = w / 2;
    icon(dc, glyph, area.left + (w - d) / 2, area.top + (h - d) / 2, d, ink);
}

fn inset_list(area: RECT, height: i32, dpi: u32) -> RECT {
    let edge = scale(1, dpi);
    let borders = scale(2, dpi);
    let (w, h) = size(area);
    rect(area.left + edge, area.top + edge, w - borders, height.min(h - borders))
}

fn category_numbers(target: &CleanTarget) -> (String, String) {
    if !target.scanned {
        let status = if target.scan_skipped > 0 { i18n::get("count.unavailable") }
            else if target.delivery_pending { i18n::get("count.checking") }
            else { String::new() };
        return ("—".into(), status);
    }
    if target.windows_estimate() { return (data::format_size(target.bytes), i18n::get("count.estimate")); }
    let entries = !target.reg.is_empty();
    let registry_only = entries && target.sources.is_empty();
    let amount = if registry_only { String::new() } else { data::format_size(target.bytes) };
    (amount, count_label(entries, target.count))
}

#[derive(Clone, Copy)]
enum Step { Up(usize), Down(usize), First, Last }

fn key_step(key: u16, page: impl Fn() -> usize) -> Option<Step> {
    Some(match VIRTUAL_KEY(key) {
        VK_UP | VK_LEFT => Step::Up(1),
        VK_DOWN | VK_RIGHT => Step::Down(1),
        VK_PRIOR => Step::Up(page()),
        VK_NEXT => Step::Down(page()),
        VK_HOME => Step::First,
        VK_END => Step::Last,
        _ => return None,
    })
}

fn next_category(rows: &[bool], selected: Option<usize>, step: Step) -> Option<usize> {
    let after = |from: usize| (from..rows.len()).find(|&index| rows[index]);
    let before = |from: usize| (0..rows.len().min(from.saturating_add(1))).rev().find(|&index| rows[index]);
    let (first, last) = (after(0), before(rows.len()));
    match (step, selected) {
        (Step::First, _) | (Step::Down(_), None) => first,
        (Step::Last, _) | (Step::Up(_), None) => last,
        (Step::Down(count), Some(old)) => after(old.saturating_add(count)).or(last).filter(|&next| next > old),
        (Step::Up(count), Some(old)) => before(old.saturating_sub(count)).or(first).filter(|&next| next < old),
    }
}

#[cfg(test)]
#[test]
fn list_keys_stop_only_on_categories() {
    let step = |key: VIRTUAL_KEY| key_step(key.0, || 5);
    assert!(matches!((step(VK_UP), step(VK_LEFT)), (Some(Step::Up(1)), Some(Step::Up(1)))));
    assert!(matches!((step(VK_DOWN), step(VK_RIGHT)), (Some(Step::Down(1)), Some(Step::Down(1)))));
    assert!(matches!((step(VK_PRIOR), step(VK_NEXT)), (Some(Step::Up(5)), Some(Step::Down(5)))));
    assert!(matches!((step(VK_HOME), step(VK_END), step(VK_SPACE)), (Some(Step::First), Some(Step::Last), None)));
    let rows = [false, true, true, false, true, true, true, false, true];
    for (selected, step, expected) in [
        (None, Step::First, Some(1)), (None, Step::Down(1), Some(1)), (None, Step::Up(1), Some(8)), (Some(5), Step::Last, Some(8)),
        (Some(2), Step::Down(1), Some(4)), (Some(4), Step::Up(1), Some(2)), (Some(1), Step::Up(1), None), (Some(8), Step::Down(1), None),
        (Some(1), Step::Down(2), Some(4)), (Some(6), Step::Down(4), Some(8)), (Some(6), Step::Up(3), Some(2)), (Some(2), Step::Up(5), Some(1)), (Some(0), Step::Down(1), Some(1)),
    ] {
        assert_eq!(next_category(&rows, selected, step), expected, "{selected:?}");
    }
    assert_eq!(next_category(&[false], None, Step::First), None);
}

fn category_note(target: &CleanTarget) -> Option<String> {
    target.windows_notice().or_else(|| target.file_notice())
        .or_else(|| (target.failed > 0).then(|| i18n::fmt("clean.failed", &[&target.failed.to_string()])))
}

fn category_caption(target: &CleanTarget, admin: bool) -> String {
    let state = if !target.available(admin) { "native.clean.admin" }
        else if target.selected { "native.clean.included" } else { "native.clean.excluded" };
    let name = i18n::get(&format!("t.{}", target.id));
    let risk = i18n::get(&format!("risk.{}", cleaner::risk_of(&target.id)));
    let mut caption = format!("{name}  ·  {}  ·  {risk}", i18n::get_ref(state));
    if let Some(note) = category_note(target) { caption.push_str(&format!("  ·  {note}")); }
    if target.scanned {
        let (amount, count) = category_numbers(target);
        if !amount.is_empty() {
            caption.push_str(&format!("  ·  {amount}"));
        }
        caption.push_str(&format!("  ·  {count}"));
    } else if target.scan_skipped > 0 || target.delivery_pending {
        caption.push_str(&format!("  ·  {}", category_numbers(target).1));
    }
    caption
}

fn row_action(area: RECT, dpi: u32) -> RECT {
    let edge = scale(30, dpi);
    let right = area.right - scale(106, dpi);
    rect(right - edge, area.top + (size(area).1 - edge) / 2, edge, edge)
}

fn add_row(list: HWND, text: &str, height: i32, dpi: u32) -> bool {
    let added = send(list, LB_ADDSTRING, 0, wide(text).as_ptr() as isize);
    let Ok(index) = usize::try_from(added) else { return false; };
    send(list, LB_SETITEMHEIGHT, index, list_row_height(height, dpi) as isize);
    true
}

fn create_list(parent: HWND, id: u16) -> Result<HWND> {
    let list = child(parent, id, w!("LISTBOX"), w!(""), WS_TABSTOP.0
        | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWVARIABLE | LBS_HASSTRINGS) as u32, false)?;
    let hit = if id == DETAIL_LIST { detail_hit } else { category_hit };
    track_list_rows(list, ROW_CLICK, hit)?;
    track_row_switches(list, if id == DETAIL_LIST { 1 } else { 2 });
    Ok(list)
}

fn category_hit(_: HWND, _: usize, area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    if contains(row_action(area, dpi), x, y) { 2 } else { 1 }
}

fn detail_hit(_: HWND, row: usize, area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    let shown = super::with_app(|app| app.cleaner.detail_rows().get(row)
        .is_some_and(|entry| !entry.path.is_empty())) == Some(true);
    u8::from(shown && contains(RowBounds::new(area, dpi, false).action, x, y)) * 2
}

fn open_location(path: &str) {
    if path == "shell:RecycleBinFolder" {
        let _ = sys::launch("explorer.exe", path.as_ref());
    } else if fsx::local_drive_path(path) && fsx::plain_exists(Path::new(path)) == Some(true) {
        let path = Path::new(path);
        sys::reveal(path, fsx::plain_dir(path) == Some(true));
    }
}
