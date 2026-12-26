use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{DT_CENTER, DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, HDC, IntersectClipRect, RestoreDC, SaveDC};
use windows::Win32::Graphics::GdiPlus::RectF;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

use crate::engine::{cleaner, data::format_size, drives::Drive, settings, startup::{StartupCounts, StartupEntry}};
use crate::{i18n, maintenance};
use super::{child, invalidate, move_control, set_text, show_control};
use super::paint::{Font, Fonts, Layout, PaintCtx, Scratch, Surface, alpha, cached_button_width, contains, draw_managed_base, draw_text, from_end, rect, scale, size, text};
use super::rows::{LabelSlot::Title, RowAnimation, RowBuffer, RowGate, RowMarquees, RowText};
use super::shell::{ButtonState, draw_action_button, owner_button, owner_buttons, populate_list, selected_index, set_enabled, set_list_font, track_row_hover};
use super::motion::{self, SpringSpec};
use super::skin::{Canvas, Icon, PRESS_CARD, PRESS_ICON, PressScope, Theme, color, faded_ink, icon};
use super::textmotion;

pub const DRIVES: u16 = 141;
pub const REFRESH_DRIVES: u16 = 142;
pub const OPEN_DRIVE: u16 = 143;
pub const DISMISS_WARNING: u16 = 144;
pub const SCAN_ALL: u16 = 145;
pub const CLEAN_NOW: u16 = 146;
pub const CLEAN_CARD: u16 = 147;
pub const REGISTRY_CARD: u16 = 148;
pub const STARTUP_CARD: u16 = 149;
pub const TOP_ITEMS: u16 = 169;

#[derive(Clone, PartialEq, Eq, Default)]
pub(super) enum OverviewStatus {
    #[default]
    None,
    Key(&'static str),
    Skipped(u64),
    Custom(String),
}

impl OverviewStatus {
    fn visible(&self, scanning: bool) -> bool {
        match self {
            Self::None => false,
            Self::Key("hero.busy.text") if scanning => false,
            Self::Custom(text) => !text.is_empty(),
            _ => true,
        }
    }

    pub fn auto_dismiss(&self) -> bool {
        match self {
            Self::None => false,
            Self::Key("hero.busy.text" | "native.overview.reading" | "status.cleaning" | "native.cancelling") => false,
            Self::Custom(text) => !text.is_empty(),
            _ => true,
        }
    }

    fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::None => std::borrow::Cow::Borrowed(""),
            Self::Key(key) => std::borrow::Cow::Borrowed(i18n::get_ref(key)),
            Self::Skipped(count) => std::borrow::Cow::Owned(i18n::fmt("clean.scan.partial", &[&count.to_string()])),
            Self::Custom(text) => std::borrow::Cow::Borrowed(text),
        }
    }
}

#[derive(Default, PartialEq, Eq)]
pub struct Summary {
    bytes: Option<u64>,
    selected: usize,
    entries: u64,
    partial: Option<&'static str>,
    actionable: bool,
    registry: Option<usize>,
    startup: Option<StartupCounts>,
    top: Vec<(String, u64)>,
}

impl Summary {
    pub fn new(targets: &[cleaner::CleanTarget], admin: bool, registry: Option<usize>, startup: Option<&[StartupEntry]>) -> Self {
        let total = crate::clean_run::SelectionTotals::collect(targets, admin);
        let bytes = targets.iter().any(|target| target.scanned).then_some(total.bytes);
        let startup = startup.map(|entries| entries.iter()
            .filter(|entry| entry.kind.group() == 0)
            .fold(StartupCounts::default(), |mut counts, entry| {
                counts.record(entry.enabled);
                counts
            }));
        let mut targets: Vec<_> = targets.iter().filter(|target| target.scanned && target.bytes > 0).collect();
        targets.sort_by_key(|target| std::cmp::Reverse(target.bytes));
        let top = targets.into_iter().take(4).map(|target| (target.id.clone(), target.bytes)).collect();
        let partial = total.deferred.or((!total.complete).then_some("native.clean.summary.partial"));
        let actionable = total.ready > 0 || total.deferred.is_some();
        Self { bytes, selected: total.ready, entries: total.count, partial, actionable, registry, startup, top }
    }

    pub fn can_clean(&self) -> bool {
        self.registry.is_some() && self.bytes.is_some() && self.actionable
    }

    fn value(&self, index: usize) -> String {
        match index {
            0 if self.bytes == Some(0) && self.entries > 0 => Some(crate::clean_run::count_label(true, self.entries)),
            0 => self.bytes.map(format_size),
            1 => self.registry.map(|count| count.to_string()),
            _ => self.startup.map(|counts| if counts.unknown == 0 { counts.on.to_string() } else { format!("{}+", counts.on) }),
        }.unwrap_or_else(|| "—".into())
    }

    fn hero(&self, scanning: bool) -> (String, String) {
        if scanning {
            return (i18n::get("hero.busy.title"), i18n::get("hero.busy.text"));
        }
        if let (Some(_), Some(registry)) = (self.bytes, self.registry) {
            if let Some(message) = self.partial {
                return (i18n::get("hero.partial.title"), i18n::get(message));
            }
            let StartupCounts { on, known: total, unknown } = self.startup.unwrap_or_default();
            if unknown > 0 {
                let title = if self.selected > 0 { "hero.done.title" } else if registry > 0 { "hero.registry.title" } else { "hero.clean.title" };
                let body = i18n::fmt("hero.startup.partial", &[&registry.to_string(), &on.to_string(), &unknown.to_string()]);
                return (i18n::get(title), body);
            }
            if self.selected > 0 {
                let body = if self.selected == 1 {
                    i18n::fmt("hero.done.text.one", &[&registry.to_string(), &on.to_string(), &total.to_string()])
                } else {
                    i18n::fmt("hero.done.text.items", &[&self.selected.to_string(), &registry.to_string(), &on.to_string(), &total.to_string()])
                };
                return (i18n::get("hero.done.title"), body);
            }
            let body = i18n::fmt("hero.done.text", &[&registry.to_string(), &on.to_string(), &total.to_string()]);
            if registry > 0 {
                return (i18n::get("hero.registry.title"), body);
            }
            return (i18n::get("hero.clean.title"), body);
        }
        (i18n::get("hero.idle.title"), i18n::get("hero.idle.text"))
    }
}

const LABELS: [&str; 3] = ["tile.junk", "tile.registry", "tile.startup"];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    warning: RECT,
    dismiss: RECT,
    hero: RECT,
    ring: RECT,
    hero_text: [[RECT; 2]; 2],
    scan: RECT,
    clean: RECT,
    cards: [RECT; 3],
    drive: RECT,
    list: RECT,
    refresh: RECT,
    open: RECT,
    top: RECT,
    status: RECT,
}

const HERO_HEIGHT: f64 = 140.0;
const RING: f64 = 104.0;

fn offset(base: i32, value: f64, dpi: u32) -> i32 {
    base + (value * f64::from(dpi) / 96.0).round() as i32
}

impl Bounds {
    fn new(layout: &Layout, fonts: &Fonts, warning: bool, summary: &Summary, drives: usize) -> Self {
        let dpi = layout.dpi;
        let px = |n| scale(n, dpi);
        let at = |base, value| offset(base, value, dpi);
        let (x, right) = (layout.title.left, layout.title.right);
        let width = right - x;
        let header = 3;
        let warning_y = layout.section_y(header);
        let hero_y = layout.section_y(header + if warning { 124 } else { 0 });
        let hero = rect(x, hero_y, width, at(0, HERO_HEIGHT));
        let ring = rect(at(x, 24.0), at(hero_y, (HERO_HEIGHT - RING) / 2.0), at(0, RING), at(0, RING));
        let scan_width = px(cached_button_width("btn.scanall", 56));
        let clean_width = if summary.can_clean() { px(cached_button_width("btn.cleannow", 56)) } else { 0 };
        let action_y = at(hero_y, (HERO_HEIGHT - 36.0) / 2.0);
        let clean_left = at(right, -24.0) - clean_width;
        let scan_left = clean_left - scan_width - if clean_width > 0 { px(10) } else { 0 };
        let text_left = at(ring.right, 24.0);
        let text_width = (scan_left - px(24) - text_left).max(0);
        let stack = |scanning: bool| {
            let (title, body) = summary.hero(scanning);
            let title_h = 26.0 * f64::from(fonts.hero_title.line_count(text_width, &title));
            let body_h = 19.0 * f64::from(fonts.lead.line_count(text_width, &body));
            let top = ((HERO_HEIGHT - title_h - 4.0 - body_h) / 2.0).max(10.0);
            (top, title_h, body_h)
        };
        let hero_text = [false, true].map(|scanning| {
            let (title_y, title_h, body_h) = stack(scanning);
            let body_y = title_y + title_h + 4.0;
            [rect(text_left, at(hero_y, title_y), text_width, at(hero_y, title_y + title_h) - at(hero_y, title_y)),
                rect(text_left, at(hero_y, body_y), text_width, at(hero_y, body_y + body_h) - at(hero_y, body_y))]
        });
        let gap = 12.0;
        let card_y = at(hero.bottom, 16.0);
        let card_bottom = at(card_y, 105.5);
        let card_width = (f64::from(width) * 96.0 / f64::from(dpi) - 2.0 * gap) / 3.0;
        let cards = std::array::from_fn(|index| {
            let start = at(x, index as f64 * (card_width + gap));
            rect(start, card_y, at(x, index as f64 * (card_width + gap) + card_width) - start, card_bottom - card_y)
        });
        let lower_y = at(card_bottom, 12.0);
        let room = from_end(layout.floor(), 26.0, dpi) - lower_y;
        let lower_height = if room >= at(0, 214.0) { room.min(at(0, 340.0)) } else { 0 };
        let lower_width = (width - at(0, gap)).max(0);
        let heading = f64::from(fonts.panel_title.text_width(i18n::get_ref("home.disks")));
        let top_pref = f64::from(fonts.panel_title.text_width(i18n::get_ref("home.top"))).max(if summary.top.is_empty() {
            f64::from(fonts.subtitle.text_width(i18n::get_ref("home.top.empty")))
        } else {
            summary.top.iter().map(|(id, _)| {
                let risk = cleaner::risk_of(id);
                f64::from(fonts.tab.text_width(&i18n::get(&format!("t.{id}"))) + fonts.pill.text_width(&i18n::get(&format!("risk.{risk}"))) + px(108))
            }).fold(0.0, f64::max)
        });
        let drive_width = (((f64::from(lower_width) + heading - top_pref) / 2.0).round() as i32).clamp(0, lower_width);
        let top_left = x + drive_width + at(0, gap);
        let row = px(42);
        let visible_rows = ((lower_height - at(0, 52.0)).max(0) / row).min(drives as i32);
        let refresh = rect(at(x + drive_width, -46.0), at(lower_y, 13.0), px(26), px(26));
        let status_h = px(16);
        let status_top = if lower_height > 0 {
            lower_y + lower_height + ((layout.floor() - (lower_y + lower_height) - status_h) / 2).max(px(4))
        } else {
            (card_bottom + px(10)).min(layout.floor() - status_h - px(4))
        };
        Self {
            warning: rect(x, warning_y, width, if warning { px(46) } else { 0 }),
            dismiss: rect(right - px(38), warning_y + px(8), px(30), px(30)),
            hero,
            ring,
            hero_text,
            scan: rect(scan_left, action_y, scan_width, at(0, 36.0)),
            clean: rect(clean_left, action_y, clean_width, at(0, 36.0)),
            cards,
            drive: rect(x, lower_y, drive_width, lower_height),
            list: rect(px(20) + x, px(40) + lower_y, drive_width - px(40), visible_rows * row),
            refresh,
            open: rect(refresh.left - px(30), refresh.top, px(26), px(26)),
            top: rect(top_left, lower_y, right - top_left, lower_height),
            status: rect(x + px(20), status_top, (width - px(40)).max(0), status_h),
        }
    }

    fn lower_visible(self) -> bool { self.drive.bottom > self.drive.top }

    fn motion(self) -> RECT {
        let RECT { left, top, right, bottom } = self.ring;
        RECT { left: left - 1, top: top - 1, right: right + 1, bottom: bottom + 1 }
    }
}

pub struct Overview {
    pub list: HWND,
    refresh: HWND,
    open: HWND,
    dismiss: HWND,
    pub scan: HWND,
    clean: HWND,
    cards: [HWND; 3],
    top: HWND,
    top_intro: Option<RowAnimation>,
    card_buffer: Scratch,
    top_pointer: Option<POINT>,
    top_hot: Option<usize>,
    top_marquees: RefCell<RowMarquees>,
    drives: Vec<Drive>,
    dismissed: bool,
    warning: Option<String>,
    outdated: bool,
    summary: Summary,
    status: OverviewStatus,
    status_fade: Option<(motion::Spring, f32)>,
    bounds: Option<Bounds>,
    drives_loaded: bool,
}

impl Overview {
    pub fn new(parent: HWND) -> Result<Self> {
        let button = |id| owner_button(parent, id);
        let overview = Self {
            list: child(parent, DRIVES, w!("LISTBOX"), w!(""), WS_GROUP.0 | WS_TABSTOP.0
                | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32, false)?,
            refresh: button(REFRESH_DRIVES)?, open: button(OPEN_DRIVE)?, dismiss: button(DISMISS_WARNING)?,
            scan: button(SCAN_ALL)?, clean: button(CLEAN_NOW)?,
            cards: owner_buttons(parent, CLEAN_CARD)?,
            top: button(TOP_ITEMS)?,
            top_intro: None,
            card_buffer: Scratch::default(),
            top_pointer: None,
            top_hot: None,
            top_marquees: RefCell::default(),
            drives: Vec::new(),
            dismissed: false,
            warning: None,
            outdated: false,
            summary: Summary::default(),
            status: OverviewStatus::None,
            status_fade: None,
            bounds: None,
            drives_loaded: false,
        };
        track_row_hover(overview.list)?;
        set_text(overview.list, i18n::get_ref("home.disks"));
        overview.translate_buttons();
        Ok(overview)
    }

    pub fn set_status(&mut self, status: OverviewStatus) -> bool {
        if self.status == status && self.status_fade.is_none() { return false; }
        self.status = status;
        self.status_fade = None;
        true
    }

    pub fn status_auto_dismisses(&self) -> bool {
        self.status.auto_dismiss()
    }

    pub fn status_animating(&self) -> bool {
        self.status_fade.is_some()
    }

    pub fn status_bounds(&self) -> Option<RECT> {
        Some(self.bounds?.status)
    }

    pub fn begin_status_fade(&mut self, now: Instant) -> bool {
        if !self.status.auto_dismiss() || self.status_fade.is_some() { return false; }
        self.status_fade = Some((motion::Spring::new(now, (1.0, 0.0), 0.0, Duration::from_millis(360)).with_epsilon(0.005), 1.0));
        true
    }

    pub fn advance_status(&mut self, now: Instant) -> bool {
        let Some((spring, alpha)) = &mut self.status_fade else { return false; };
        if spring.active(now).is_none() {
            self.status = OverviewStatus::None;
            self.status_fade = None;
        } else {
            *alpha = spring.sample_to_rest(now).0.clamp(0.0, 1.0) as f32;
        }
        true
    }

    pub fn font(&self, fonts: &Fonts) {
        set_list_font([self.list], self.list, fonts, 42);
    }

    pub fn layout(&mut self, layout: &Layout, fonts: &Fonts) -> bool {
        let bounds = Bounds::new(layout, fonts, self.warning().is_some(), &self.summary, self.drives.len());
        if self.bounds == Some(bounds) { return false; }
        if self.bounds.is_some_and(|before| before.top != bounds.top) { self.settle_top(); }
        self.bounds = Some(bounds);
        for (control, area) in [(self.list, bounds.list), (self.refresh, bounds.refresh), (self.open, bounds.open),
            (self.dismiss, bounds.dismiss), (self.scan, bounds.scan), (self.clean, bounds.clean), (self.top, bounds.top)]
            .into_iter().chain(self.cards.into_iter().zip(bounds.cards)) {
            move_control(control, area);
        }
        true
    }

    pub fn show(&self, visible: bool) {
        let lower = visible && self.bounds.is_some_and(Bounds::lower_visible);
        for control in [self.scan].into_iter().chain(self.cards) {
            show_control(control, visible);
        }
        for control in [self.top, self.refresh, self.open] { show_control(control, lower); }
        show_control(self.list, lower && !self.drives.is_empty());
        show_control(self.clean, visible && self.can_clean());
        show_control(self.dismiss, visible && self.warning().is_some());
    }

    pub fn sync_controls(&mut self, idle: bool, can_cancel: bool, disk_idle: bool) {
        if !idle { self.clear_top_hover(); }
        set_enabled([self.list], idle && !self.drives.is_empty());
        set_enabled([self.open], idle && disk_idle && self.selected().is_some());
        set_enabled([self.clean], idle && self.can_clean());
        set_enabled([self.refresh], idle || can_cancel);
        set_enabled([self.scan, self.dismiss, self.top].into_iter().chain(self.cards), idle);
        set_text(self.refresh, i18n::get_ref(if can_cancel { "native.cancel" } else { "btn.refresh" }));
    }

    pub fn button(&self, target: HWND) -> bool {
        [self.scan, self.clean, self.refresh, self.open, self.dismiss, self.top].contains(&target) || self.cards.contains(&target)
    }

    fn selected(&self) -> Option<&Drive> { self.drives.get(selected_index(self.list)?) }

    pub fn selected_root(&self) -> Option<PathBuf> { Some(PathBuf::from(format!("{}\\", self.selected()?.name))) }

    pub fn grow_drives(&self) { motion::seed_rows(self.list, 6, self.drives.len(), 0.0); }

    pub fn update(&mut self, drives: Vec<Drive>) {
        let selection = self.selected().and_then(|previous| drives.iter().position(|drive| drive.name == previous.name));
        if !self.drives_loaded { motion::seed_rows(self.list, 6, drives.len(), 0.0); }
        self.drives = drives;
        self.drives_loaded = true;
        self.rebuild(selection);
    }

    fn translate_buttons(&self) {
        for (button, key) in [(self.open, "native.overview.scan"), (self.dismiss, "native.lowdisk.dismiss"),
            (self.scan, "btn.scanall"), (self.clean, "btn.cleannow"), (self.top, "home.top")] {
            set_text(button, i18n::get_ref(key));
        }
        for (index, (button, key)) in self.cards.into_iter().zip(LABELS).enumerate() {
            set_text(button, &format!("{} · {}", i18n::get_ref(key), self.summary.value(index)));
        }
    }

    fn rebuild(&mut self, selection: Option<usize>) {
        let warning = maintenance::low_disk_warning(&self.drives);
        self.outdated |= self.warning != warning || self.drives.is_empty();
        self.warning = warning;
        populate_list(self.list, self.drives.iter().map(|drive| {
            let row = format!("{}  {}  ·  {}", drive.name, drive_amount(drive),
                i18n::fmt("native.overview.used", &[&format!("{:.0}%", 100.0 * drive.used_fraction())]));
            ((), row, None)
        }), |items| selection.or_else(|| (!items.is_empty()).then_some(0)), |_, _| None, false);
        invalidate(self.list);
    }

    pub fn warning(&self) -> Option<&str> {
        if self.dismissed || !settings::low_disk_on() { None } else { self.warning.as_deref() }
    }

    pub fn dismiss_warning(&mut self, dismiss: bool) { self.dismissed = dismiss; }

    pub fn update_summary(&mut self, summary: Summary) -> (bool, bool) {
        let outdated = std::mem::take(&mut self.outdated);
        if self.summary == summary { return (outdated, false); }
        let top_changed = self.summary.top != summary.top;
        if top_changed { self.settle_top(); }
        self.summary = summary;
        self.translate_buttons();
        for control in self.cards.into_iter().chain([self.top, self.scan]) { invalidate(control); }
        (true, top_changed)
    }

    pub fn begin_top(&mut self, animation: Option<RowAnimation>, dpi: u32) {
        if let Some(animation) = animation
            && self.bounds.is_some_and(|bounds| self.top_rows(bounds.top, dpi).next().is_some())
        {
            self.top_intro = Some(animation);
            invalidate(self.top);
        }
    }

    pub fn update_top_gate(&mut self, now: Instant, gate: RowGate) {
        if let Some(intro) = &mut self.top_intro { intro.update(now, gate); }
    }

    pub fn top_animating(&self) -> bool {
        self.top_intro.is_some() || self.top_marquees.borrow().active()
    }

    pub fn settle_top(&mut self) {
        if self.top_intro.take().is_some() { invalidate(self.top); }
        self.clear_top_hover();
    }

    pub(super) fn clear_top_hover(&mut self) {
        self.top_pointer = None;
        if self.top_hot.take().is_some() || self.top_marquees.get_mut().active() {
            *self.top_marquees.get_mut() = RowMarquees::default();
            invalidate(self.top);
        }
    }

    pub fn hover_top(&mut self, pointer: Option<POINT>, fonts: &Fonts, now: Instant, animate: bool) {
        self.top_pointer = pointer;
        self.refresh_top_hover(fonts, now, animate);
    }

    fn refresh_top_hover(&mut self, fonts: &Fonts, now: Instant, animate: bool) {
        let dpi = fonts.dpi;
        let next = self.top_pointer.zip(self.bounds).and_then(|(point, bounds)| {
            let (width, height) = size(bounds.top);
            self.top_rows(rect(0, 0, width, height), dpi).find_map(|(order, _, row)| {
                if !contains(row, point.x, point.y) { return None; }
                let y = match &self.top_intro {
                    Some(intro) => intro.pose(order, dpi).input_y(point.y)?,
                    None => point.y,
                };
                (y >= row.top && y < row.top + scale(38, dpi)).then_some(order)
            })
        });
        if next == self.top_hot { return; }
        self.top_hot = next;
        let marquees = self.top_marquees.get_mut();
        if animate { marquees.hover(next, now); } else { *marquees = RowMarquees::default(); }
        invalidate(self.top);
    }

    pub fn advance_top(&mut self, now: Instant, fonts: &Fonts, gate: RowGate) {
        let mut redraw = false;
        if self.top_intro.is_some() {
            let count = self.bounds.map_or(0, |bounds| self.top_rows(bounds.top, fonts.dpi).count());
            if let Some(intro) = &mut self.top_intro {
                let previous = intro.advance(now, gate);
                redraw = previous.iter().take(count).enumerate().any(|(order, &progress)| progress != intro.progress(order));
                if (0..count).all(|order| intro.progress(order) == 1.0) { self.top_intro = None; }
            }
            if redraw { self.refresh_top_hover(fonts, now, true); }
        }
        if self.top_marquees.get_mut().active() {
            self.top_marquees.get_mut().advance(now, |_| redraw = true);
        }
        if redraw { invalidate(self.top); }
    }

    pub fn can_clean(&self) -> bool { self.summary.can_clean() }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool {
        matches!(item.CtlID as u16, DRIVES | REFRESH_DRIVES | OPEN_DRIVE | DISMISS_WARNING | SCAN_ALL |
            CLEAN_NOW | CLEAN_CARD | REGISTRY_CARD | STARTUP_CARD | TOP_ITEMS)
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, scanning: bool) {
        let Some(bounds) = self.bounds else { return; };
        let (dc, fonts, layout, theme) = (ctx.dc, ctx.fonts, ctx.layout, ctx.theme);
        draw_managed_base(ctx, i18n::get_ref("home.title"), i18n::get_ref("home.sub"));
        let dpi = layout.dpi;
        let px = |n| scale(n, dpi);
        let at = |base, value| offset(base, value, dpi);
        let (hero, ring) = (bounds.hero, bounds.ring);
        let done = self.done(scanning);
        for (area, radius) in [(hero, 18)].into_iter()
            .chain(bounds.cards.into_iter().chain([bounds.drive, bounds.top]).map(|area| (area, 15)))
        {
            super::skin::shadow(dc, area, radius, dpi, theme);
        }
        let stroke = 6.5 * dpi as f32 / 96.0;
        let registry = self.summary.registry.unwrap_or_default();
        let halo_ink = if self.summary.selected > 0 || self.summary.partial.is_some() { theme.accent } else if registry > 0 { theme.warn } else { theme.ok };
        if let Some(canvas) = Canvas::new(dc) {
            if bounds.lower_visible() { canvas.glass(bounds.drive, 15, dpi, theme, theme.card, false); }
            canvas.glass(hero, 18, dpi, theme, theme.strong, false);
            if done && !theme.contrast {
                let inset = stroke.ceil() as i32;
                let inner = rect(ring.left + inset, ring.top + inset, size(ring).0 - 2 * inset, size(ring).1 - 2 * inset);
                canvas.rounded(inner, size(inner).0 / 2, alpha(halo_ink, if theme.dark { 18 } else { 11 }), 0);
            }
            let track = if theme.contrast { theme.border } else { theme.track };
            canvas.ring(ring, stroke, None, (track, track), 45.0);
            if size(bounds.warning).1 > 0 {
                if theme.contrast { canvas.rounded(bounds.warning, px(12), theme.card, theme.warn); }
                else { canvas.panel(bounds.warning, 12.0, dpi, theme.soft(theme.warn), alpha(theme.warn, 89)); }
            }
        }
        let glyph = at(0, 26.0);
        if done && self.summary.partial.is_none() && self.summary.selected == 0 && registry == 0 {
            icon(dc, Icon::Check, ring.left + (size(ring).0 - glyph) / 2, at(ring.top, 28.0), glyph, theme.ok);
        } else if !done && !scanning {
            icon(dc, Icon::Sparkles, ring.left + (size(ring).0 - glyph) / 2, at(ring.top, 26.0), glyph, theme.accent);
        }
        let (title, description) = self.summary.hero(scanning);
        let [title_area, description_area] = bounds.hero_text[usize::from(scanning)];
        draw_text(dc, &fonts.hero_title, title_area, color(theme.text), &title, DT_WORDBREAK | DT_END_ELLIPSIS);
        draw_text(dc, &fonts.lead, description_area, color(theme.muted), &description, DT_WORDBREAK);
        if let Some(warning) = self.warning() {
            let area = bounds.warning;
            icon(dc, Icon::Warning, area.left + px(16), area.top + (size(area).1 - px(17)) / 2, px(17), theme.warn);
            text(dc, &fonts.lead, rect(area.left + px(44), area.top, bounds.dismiss.left - area.left - px(44), size(area).1),
                color(theme.text), warning);
        }
        if bounds.lower_visible() {
            let drive = bounds.drive;
            text(dc, &fonts.panel_title, rect(drive.left + px(20), drive.top + px(16), bounds.open.left - drive.left - px(24), px(20)),
                color(theme.text), i18n::get_ref("home.disks"));
            if self.drives_loaded && self.drives.is_empty() {
                draw_text(dc, &fonts.subtitle, rect(drive.left + px(20), drive.top + px(40), size(drive).0 - px(40), px(45)),
                    color(theme.muted), i18n::get_ref("native.overview.none"), DT_WORDBREAK);
            }
        }
    }

    fn top_hover(&self, hwnd: HWND, order: usize, row: RECT, dpi: u32) -> f32 {
        let area = rect(row.left - scale(8, dpi), row.top, size(row).0 + scale(16, dpi), scale(38, dpi));
        let target = if self.top_hot == Some(order) { 1.0 } else { 0.0 };
        motion::tween_area(hwnd, 16 + order as u32, (hwnd, area), target, SpringSpec::INTERACTIVE).clamp(0.0, 1.0)
    }

    pub fn draw_ring_text(&self, ctx: PaintCtx<'_>, scanning: bool) {
        let Some(bounds) = self.bounds else { return; };
        let (fonts, theme, dpi) = (ctx.fonts, ctx.theme, ctx.dpi());
        let px = |n| scale(n, dpi);
        let at = |base, value| offset(base, value, dpi);
        let ring = bounds.ring;
        let done = self.done(scanning);
        let bytes = self.summary.bytes.unwrap_or_default();
        let registry = self.summary.registry.unwrap_or_default();
        let small = i18n::get_ref(if scanning { "ring.busy" }
            else if !done { "ring.idle" }
            else if self.summary.partial.is_some() { "ring.partial" }
            else if bytes > 0 { "ring.done" }
            else if self.summary.entries > 0 { "ring.entries" }
            else if registry > 0 { "ring.issues" }
            else { "ring.clean" });
        let pad = at(0, 12.0);
        let center = |top: f64, height: f64| rect(ring.left + pad, at(ring.top, top), size(ring).0 - 2 * pad, at(ring.top, top + height) - at(ring.top, top));
        let area = center(30.0, 24.0);
        let (mut value, mut unit) = (String::new(), None);
        if done && bytes > 0 {
            value = format_size(bytes);
        } else if done && self.summary.entries > 0 {
            value = crate::clean_run::count_label(true, self.summary.entries);
        } else if done && self.summary.partial.is_none() && registry > 0 {
            value = registry.to_string();
        }
        let max_w = size(ring).0 - at(0, 26.0);
        if let Some((number, suffix)) = value.rsplit_once(' ').filter(|(_, suffix)| suffix.chars().all(char::is_alphabetic)) {
            let mut num_font = &fonts.ring;
            let mut num_w = num_font.text_width(number);
            let unit_w = fonts.subtitle.text_width(suffix);
            let gap = px(2);
            if num_w + gap + unit_w > max_w {
                num_font = &fonts.ring_compact;
                num_w = num_font.text_width(number);
            }
            let total_w = (num_w + gap + unit_w).min(size(area).0);
            let start_x = area.left + (size(area).0 - total_w) / 2;
            textmotion::text(ctx, textmotion::RING_VALUE, num_font, rect(start_x, area.top, num_w, size(area).1), theme.text, number, textmotion::line());
            let unit_x = start_x + num_w + gap;
            unit = Some((rect(unit_x, area.top + px(5), (area.right - unit_x).max(0), size(area).1 - px(5)), suffix.to_owned()));
        } else {
            let font = if fonts.ring.text_width(&value) > max_w { &fonts.ring_compact } else { &fonts.ring };
            textmotion::text(ctx, textmotion::RING_VALUE, font, area, theme.text, &value, textmotion::centered());
        }
        let (unit_area, suffix) = unit.unwrap_or((rect(area.left, area.top + px(5), size(area).0, size(area).1 - px(5)), String::new()));
        textmotion::text(ctx, textmotion::RING_UNIT, &fonts.subtitle, unit_area, theme.muted, &suffix, textmotion::line());
        let caption_top = if scanning { 44.0 } else if done && (self.summary.selected > 0 || registry > 0) { 57.0 } else { 58.0 };
        textmotion::text(ctx, textmotion::RING_CAPTION, &fonts.ring_sub, center(caption_top, 16.0), theme.muted, small, textmotion::centered());
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, scanning: bool) {
        let Some(bounds) = self.bounds else { return; };
        let message = if self.status.visible(scanning) { self.status.text() } else { std::borrow::Cow::Borrowed("") };
        let Some((_, fade)) = self.status_fade else {
            textmotion::text(ctx, textmotion::OVERVIEW_STATUS, &ctx.fonts.ring_sub, bounds.status, ctx.theme.muted, &message, textmotion::line());
            return;
        };
        let roll = textmotion::Rolling::page(textmotion::OVERVIEW_STATUS, bounds.status, false);
        textmotion::draw(ctx.dc, roll, &ctx.fonts.ring_sub, bounds.status, ctx.theme.muted, "", textmotion::line());
        let ink = faded_ink(ctx.theme.muted, motion::level(fade));
        let (w, h) = size(bounds.status);
        if !message.is_empty() && ink >> 24 != 0 && w > 0 && h > 0 {
            ctx.fonts.ring_sub.draw_alpha(
                ctx.dc,
                RectF { X: bounds.status.left as f32, Y: bounds.status.top as f32, Width: w as f32, Height: h as f32 },
                ink,
                &message,
                (DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS).0,
            );
        }
    }

    pub fn motion_bounds(&self) -> Option<RECT> {
        Some(self.bounds?.motion())
    }

    fn done(&self, scanning: bool) -> bool {
        !scanning && self.summary.bytes.is_some() && self.summary.registry.is_some()
    }

    pub fn draw_motion(&self, hwnd: HWND, dc: HDC, dpi: u32, theme: Theme, milliseconds: Option<u64>, scanning: bool) {
        let Some(bounds) = self.bounds else { return; };
        let ring = bounds.ring;
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let repaint = (hwnd, motion::translated(bounds.motion(), motion::offset()));
        let done = flag(self.done(scanning));
        let sweep = motion::tween_area(hwnd, 0x10, repaint, done, SpringSpec::GENTLE).clamp(0.0, 1.0);
        let full = motion::tween_area(hwnd, 0x12, repaint, done, SpringSpec::SMOOTH).clamp(0.0, 1.0);
        let arc = motion::tween_area(hwnd, 0x11, repaint, flag(scanning), SpringSpec::SMOOTH).clamp(0.0, 1.0);
        if (full <= 0.004 || sweep <= 0.004) && arc <= 0.004 { return; }
        let Some(canvas) = Canvas::new(dc) else { return; };
        let stroke = 6.5 * dpi as f32 / 96.0;
        let ring_colors = if self.done(scanning) && self.summary.partial.is_none() && self.summary.selected == 0 {
            if self.summary.registry == Some(0) {
                (theme.ok, if theme.contrast { theme.ok } else { theme.mix(0xff34c759, 0xff63e6be) })
            } else {
                (theme.warn, if theme.contrast { theme.warn } else { theme.mix(0xffffb340, 0xffffd60a) })
            }
        } else {
            theme.ring_gradient()
        };
        let faded = |colors: (u32, u32), level: f32| (faded_ink(colors.0, motion::level(level)), faded_ink(colors.1, motion::level(level)));
        if full > 0.004 && sweep > 0.004 {
            canvas.ring(ring, stroke, (sweep < 0.999).then_some((-90.0, 360.0 * sweep)), faded(ring_colors, full), 45.0);
        }
        if arc > 0.004 {
            let spin = milliseconds.map_or(0.0, |ms| (ms % 1200) as f32 * (360.0 / 1200.0));
            canvas.ring(ring, stroke, Some((spin - 90.0, 110.0)), faded(theme.ring_gradient(), arc), 45.0 + spin);
        }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, can_cancel: bool) {
        let id = item.CtlID as u16;
        if id == DRIVES { self.draw_drive(item, fonts, theme); return; }
        let area = item.rcItem;
        let state = ButtonState::read(item);
        let px = |n| scale(n, fonts.dpi);
        let (width, height) = size(area);
        let x = area.left;
        let y = area.top;
        let dc = item.hDC;
        let ink = if state.disabled { theme.muted } else { theme.text };
        match id {
            CLEAN_CARD | REGISTRY_CARD | STARTUP_CARD => {
                let index = usize::from(id - CLEAN_CARD);
                let tint = theme.tint([0, 2, 3][index]);
                let at = |base, value| offset(base, value, fonts.dpi);
                let unit = fonts.dpi as f32 / 96.0;
                let slide = motion::tween(item.hwndItem, 7, if state.hot && !state.disabled { 1.0 } else { 0.0 }, SpringSpec::INTERACTIVE);
                let down = state.pressed && !state.disabled;
                let squeeze = motion::tween(item.hwndItem, 8, if down { 1.0 } else { 0.0 }, SpringSpec::press(down));
                let _press = PressScope::new(dc, area, theme, squeeze, PRESS_CARD);
                let chip = rect(at(x, 18.0), at(y, 16.0), px(30), px(30));
                let card = area;
                if let Some(canvas) = Canvas::new(dc) {
                    canvas.glass(card, 15, fonts.dpi, theme, theme.card, state.hot || state.pressed);
                    if !theme.contrast && squeeze > 0.001 {
                        canvas.panel(card, 15.0, fonts.dpi, faded_ink(theme.mix(0x100f172a, 0x18ffffff), motion::level(squeeze)), 0);
                    }
                    if theme.contrast {
                        canvas.rounded(card, px(15), state.fill(theme), 0);
                        canvas.rounded(chip, px(9), theme.card, theme.border);
                    } else {
                        canvas.panel(chip, 8.8, fonts.dpi, alpha(tint, 34), alpha(tint, 44));
                    }
                    state.focus(&canvas, area, px(15), theme);
                    let cx = (area.right - px(22)) as f32 + 3.0 * unit * slide;
                    let cy = (chip.top + size(chip).1 / 2) as f32;
                    let reach = 3.5 * unit;
                    let chevron = if theme.contrast { theme.muted } else { motion::mix_color(theme.muted, theme.text, slide) };
                    canvas.mark(&[(cx - reach * 0.5, cy - reach), (cx + reach * 0.5, cy), (cx - reach * 0.5, cy + reach)], chevron, 1.6 * unit);
                }
                let glyph = scale(16, fonts.dpi).max(1);
                let glyph_top = chip.top + (size(chip).1 - glyph) / 2;
                icon(dc, [Icon::Trash, Icon::Registry, Icon::Startup][index], chip.left + (size(chip).0 - glyph) / 2, glyph_top, glyph, tint);
                let label_left = chip.right + px(10);
                let label_top = fonts.lead.cap_top(glyph_top as f32 + glyph as f32 * 0.5, size(chip).1);
                text(dc, &fonts.lead, rect(label_left, label_top, (area.right - px(34) - label_left).max(0), size(chip).1),
                    color(theme.muted), i18n::get_ref(LABELS[index]));
                let value = self.summary.value(index);
                let value_area = rect(chip.left, at(y, 56.0), width - at(0, 36.0), px(36));
                let still = !theme.contrast && !theme.quiet;
                let rolled = |slot: u32, font: &Font, area: RECT, ink: u32, value: &str| {
                    let roll = textmotion::Rolling::child(item.hwndItem, slot, area, still);
                    if !textmotion::draw(dc, roll, font, area, ink, value, textmotion::line()) {
                        text(dc, font, area, color(ink), value);
                    }
                };
                let (number, unit) = value.rsplit_once(' ').filter(|(_, unit)| unit.chars().all(char::is_alphabetic)).unwrap_or((&value, ""));
                rolled(0, &fonts.stat, value_area, ink, number);
                let unit_left = value_area.left + fonts.stat.text_width(number) + px(4);
                rolled(1, &fonts.lead, rect(unit_left, value_area.top + px(9), (value_area.right - unit_left).max(0), size(value_area).1 - px(9)), theme.muted, unit);
            }
            TOP_ITEMS => {
                let down = state.pressed && !state.disabled;
                let squeeze = motion::tween(item.hwndItem, 8, if down { 1.0 } else { 0.0 }, SpringSpec::press(down));
                self.draw_top_frame(dc, area, fonts, theme, &state, squeeze);
                let motion = (!theme.quiet && !theme.contrast).then_some(&self.top_marquees);
                for (order, entry, row) in self.top_rows(area, fonts.dpi) {
                    let hover = self.top_hover(item.hwndItem, order, row, fonts.dpi);
                    draw_top_row(dc, row, fonts, theme, entry, RowText::new(order, self.top_hot == Some(order), fonts.dpi, motion), hover);
                }
            }
            SCAN_ALL | CLEAN_NOW => {
                let glyph = if id == CLEAN_NOW { Icon::Sparkles } else { Icon::Search };
                let primary = id == CLEAN_NOW || !self.can_clean();
                draw_action_button(dc, area, &fonts.button, fonts.dpi, theme, &state, Some(glyph),
                    i18n::get_ref(if id == CLEAN_NOW { "btn.cleannow" } else { "btn.scanall" }), primary);
            }
            _ => {
                let glyph = match id {
                    OPEN_DRIVE => Icon::Disk,
                    REFRESH_DRIVES if !can_cancel => Icon::Refresh,
                    _ => Icon::Close,
                };
                let (hot, down) = (!state.disabled && state.hot, !state.disabled && state.pressed);
                let flag = |value: bool| if value { 1.0 } else { 0.0 };
                let hover = motion::tween(item.hwndItem, 0, flag(hot), SpringSpec::INTERACTIVE);
                let press = motion::tween(item.hwndItem, 1, flag(down), SpringSpec::press(down));
                let _press = PressScope::new(dc, area, theme, press, PRESS_ICON);
                if let Some(canvas) = Canvas::new(dc) {
                    if theme.contrast {
                        let fill = state.fill(theme);
                        if fill >> 24 != 0 { canvas.rounded(area, px(10), fill, 0); }
                    } else {
                        let fill = motion::mix_color(faded_ink(theme.hover, motion::level(hover)), theme.pressed, press);
                        if fill >> 24 != 0 { canvas.panel(area, 9.0, fonts.dpi, fill, 0); }
                    }
                    state.focus(&canvas, area, px(8), theme);
                }
                let edge = scale(15, fonts.dpi).max(1);
                let icon_ink = if state.disabled { alpha(theme.muted, 100) }
                    else { motion::mix_color(motion::mix_color(theme.muted, theme.text, hover.max(press)), theme.muted, 0.45 * press.clamp(0.0, 1.0)) };
                icon(dc, glyph, x + (width - edge) / 2, y + (height - edge) / 2, edge, icon_ink);
            }
        }
    }

    fn draw_drive(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme) {
        let Some(drive) = self.drives.get(item.itemID as usize) else { return; };
        let dc = item.hDC;
        let area = item.rcItem;
        let px = |n| scale(n, fonts.dpi);
        let at = |base, value| offset(base, value, fonts.dpi);
        let left = area.left + px(40);
        let width = (area.right - left).max(0);
        let used = drive.used_fraction();
        let grown = motion::tween_row(item.hwndItem, item.itemID as usize, 6, used, SpringSpec::GENTLE).clamp(0.0, 1.0);
        let track = rect(left, at(area.top, 26.0), width, px(6));
        let tint = if used >= 0.92 { theme.danger } else if used >= 0.8 { theme.warn } else { theme.ok };
        if let Some(canvas) = Canvas::new(dc) {
            if item.itemState.0 & ODS_FOCUS.0 != 0 {
                canvas.rounded(rect(area.left, area.top, size(area).0, px(38)), px(10), theme.hover, theme.focus);
            }
            canvas.rounded(track, px(3), if theme.contrast { theme.card } else { theme.track }, if theme.contrast { theme.text } else { 0 });
            let fill = (width as f32 * grown).round() as i32;
            if fill > 0 { canvas.rounded(rect(left, track.top, fill.max(px(6)), size(track).1), px(3), tint, 0); }
        }
        text(dc, &fonts.drive, rect(area.left, area.top, px(28), px(38)), color(theme.text), &drive.name);
        text(dc, &fonts.date, rect(left, at(area.top, 5.0), width, at(0, 17.0)), color(theme.muted), &drive_amount(drive));
    }

    fn card_surface(&self, width: i32, height: i32) -> Option<std::cell::RefMut<'_, Surface>> {
        let mut slot = self.card_buffer.try_borrow_mut().ok()?;
        let (capacity_w, capacity_h) = self.bounds.map_or((width, height), |bounds| size(bounds.top));
        Surface::ensure(&mut slot, width.max(capacity_w), height.max(capacity_h))?;
        std::cell::RefMut::filter_map(slot, Option::as_mut).ok()
    }

    pub(super) fn draw_top_motion(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme,
        background: &super::paint::Surface, origin: POINT, rows: &RowBuffer) -> bool
    {
        let Some(intro) = &self.top_intro else { return false; };
        let area = item.rcItem;
        let (width, height) = size(area);
        if width <= 0 || height <= 0 { return false; }
        let local = rect(0, 0, width, height);
        let Some(card) = self.card_surface(width, height) else { return false; };
        if background.copy(card.dc, local, origin.x, origin.y).is_err() { return false; }
        let saved = unsafe { SaveDC(card.dc) };
        if saved == 0 { return false; }
        if unsafe { IntersectClipRect(card.dc, 0, 0, width, height) }.0 == 0 {
            unsafe { let _ = RestoreDC(card.dc, saved); }
            return false;
        }
        let state = ButtonState::read(item);
        self.draw_top_frame(card.dc, local, fonts, theme, &state, 0.0);
        unsafe { let _ = RestoreDC(card.dc, saved); }
        if card.copy(item.hDC, area, 0, 0).is_err() { return false; }
        let motion = (!theme.quiet && !theme.contrast).then_some(&self.top_marquees);
        for (order, entry, row) in self.top_rows(area, fonts.dpi) {
            let pose = intro.pose(order, fonts.dpi);
            let origin = POINT { x: row.left - area.left, y: row.top - area.top };
            let labels = RowText::new(order, self.top_hot == Some(order), fonts.dpi, motion);
            let hover = self.top_hover(item.hwndItem, order, row, fonts.dpi);
            if pose.settled() || !rows.draw(&card, origin, &DRAWITEMSTRUCT { rcItem: row, ..*item }, pose,
                |item| draw_top_row(item.hDC, row, fonts, theme, entry, RowText::plain(fonts.dpi), 0.0))
            {
                draw_top_row(item.hDC, row, fonts, theme, entry, labels, hover);
            }
        }
        true
    }

    fn top_rows(&self, area: RECT, dpi: u32) -> impl Iterator<Item = (usize, &(String, u64), RECT)> {
        let px = move |n| scale(n, dpi);
        self.summary.top.iter().enumerate().map(move |(i, item)| {
            let top = area.top + px(40 + 42 * i as i32);
            let next = area.top + px(40 + 42 * (i as i32 + 1));
            (i, item, rect(area.left + px(20), top, size(area).0 - px(40), next.min(area.bottom) - top))
        }).take_while(move |(_, _, row)| row.top + px(38) <= area.bottom - px(12))
    }

    fn draw_top_frame(&self, dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, state: &ButtonState, squeeze: f32) {
        let px = |n| scale(n, fonts.dpi);
        let width = size(area).0;
        let card = area;
        let left = area.left + px(20);
        let inner_width = width - px(40);
        if let Some(canvas) = Canvas::new(dc) {
            canvas.glass(card, 15, fonts.dpi, theme, theme.card, state.hot || state.pressed);
            if !theme.contrast && squeeze > 0.001 {
                canvas.panel(card, 15.0, fonts.dpi, faded_ink(theme.mix(0x0d0f172a, 0x14ffffff), motion::level(squeeze)), 0);
            }
            if theme.contrast { canvas.rounded(card, px(15), state.fill(theme), 0); }
            state.focus(&canvas, area, px(15), theme);
        }
        text(dc, &fonts.panel_title, rect(left, area.top + px(16), inner_width, px(20)), color(theme.text), i18n::get_ref("home.top"));
        if self.summary.top.is_empty() {
            draw_text(dc, &fonts.subtitle, rect(left, area.top + px(40), inner_width, px(45)), color(theme.muted), i18n::get_ref("home.top.empty"), DT_WORDBREAK);
        }
    }
}

fn draw_top_row(dc: HDC, row: RECT, fonts: &Fonts, theme: Theme, (id, bytes): &(String, u64), labels: RowText<'_>, hover: f32) {
    let px = |n| scale(n, fonts.dpi);
    let risk = cleaner::risk_of(id);
    let tint = [theme.ok, theme.warn, theme.danger][usize::from(risk.min(2))];
    let label = i18n::get(&format!("risk.{risk}"));
    let height = px(38);
    let size_left = row.right - px(72);
    let pill_width = fonts.pill.text_width(&label) + px(16);
    let pill_height = offset(0, 19.0, fonts.dpi);
    let pill = rect(size_left - px(10) - pill_width, row.top + (height - pill_height) / 2, pill_width, pill_height);
    if let Some(canvas) = Canvas::new(dc) {
        if hover > 0.004 { canvas.rounded(rect(row.left - px(8), row.top, size(row).0 + px(16), height), px(10), faded_ink(theme.hover, motion::level(hover)), 0); }
        if theme.contrast { canvas.rounded(pill, pill_height / 2, 0, theme.text); }
        else { canvas.rounded(pill, pill_height / 2, theme.soft(tint), 0); }
    }
    draw_text(dc, &fonts.pill, pill, color(theme.soft_text(tint)), &label, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    labels.draw(Title, dc, &fonts.tab, rect(row.left, row.top, pill.left - px(10) - row.left, height), color(theme.text), &i18n::get(&format!("t.{id}")));
    draw_text(dc, &fonts.strong, rect(size_left, row.top, px(72), height), color(theme.text), &format_size(*bytes), DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
}

fn drive_amount(drive: &Drive) -> String {
    i18n::fmt("home.drive.free", &[&format_size(drive.free), &format_size(drive.total)])
}

#[cfg(test)]
#[test]
fn a_new_low_disk_space_warning_is_drawn() {
    let window = super::idle_tests::hidden_window();
    let mut overview = Overview::new(window.0).unwrap();
    let name = crate::engine::winenv::var("SystemDrive").unwrap_or_else(|| "C:".into());
    for (free, drawn) in [(500, true), (500, false), (400, true), (1 << 39, true), (1 << 39, false), (1 << 38, false)] {
        overview.update(vec![Drive { name: name.clone(), total: 1 << 40, free }]);
        assert_eq!(overview.update_summary(Summary::default()), (drawn, false), "{free}");
    }
}

#[cfg(test)]
#[test]
fn a_message_stays_until_it_is_replaced_and_repainted() {
    let window = super::idle_tests::hidden_window();
    let mut overview = Overview::new(window.0).unwrap();
    overview.set_status(OverviewStatus::Key("native.overview.reading"));
    overview.update(Vec::new());
    assert!(overview.set_status(OverviewStatus::None) && !overview.set_status(OverviewStatus::None));
}
