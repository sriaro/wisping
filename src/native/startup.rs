use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::HDC;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::clean_run::ltr;
use crate::engine::{classify::{self, Advice}, startup::{StartupAction, StartupCounts, StartupEntry, StartupKind}};
use crate::{i18n, maintenance};
use super::paint::{Font, Fonts, Layout, PaintCtx, Surface, alpha, cached_button_width, center_y, contains, draw_managed_base, from_end, overlaps, rect, scale, scale_half, size, text};
use super::rows::{LabelSlot::{Secondary, Title}, RowMarquees, RowText};
use super::segments::Segments;
use super::shell::{PageFrame, RightCols, draw_badge, draw_chip_box, draw_footer_glass, draw_progress_track, draw_refresh_button, draw_row_icon_button, draw_row_shell, draw_status_marquee, footer_metrics, footer_status, owner_button, owner_buttons, owner_list, patch_clipped, populate_list, row_chip, selected_index, set_enabled, set_list_font, touches_area};
use super::skin::{self, Canvas, Icon, Theme, color};
use super::{invalidate, move_control, send, set_text, show_control};

const ROW_HEIGHT: i32 = 60;
pub(super) const LIST: u16 = 200;
pub(super) const TAB_FIRST: u16 = 201;
pub(super) const TAB_LAST: u16 = 204;
pub(super) const REFRESH: u16 = 205;
pub(super) const ROW_CLICK: u32 = WM_APP + 7;
pub(super) const TOGGLE: u8 = 1;
pub(super) const REMOVE: u8 = 2;

#[derive(Default)]
pub(super) struct Startup {
    pub entries: Vec<StartupEntry>,
    pub loaded: bool,
    tasks_partial: bool,
    pub group: usize,
    pub status: String,
}

impl Startup {
    pub fn update(&mut self, scan: crate::engine::startup::StartupList) {
        self.entries = scan.entries;
        self.tasks_partial = scan.tasks_partial;
        self.loaded = true;
        self.update_summary();
    }

    pub fn invalidate(&mut self) {
        self.entries.clear();
        self.tasks_partial = false;
        self.loaded = false;
        self.update_summary();
    }

    fn visible(&self, entry: &StartupEntry) -> bool {
        entry.kind.group() == self.group
    }

    pub fn visible_index(&self, row: usize) -> Option<usize> {
        self.entries.iter().enumerate().filter(|(_, entry)| self.visible(entry)).map(|(index, _)| index).take(row + 1).last()
    }

    pub fn subtitle(&self) -> String {
        if self.group == 1 && self.tasks_partial { return i18n::get("start.tasks.partial"); }
        if self.group == 1 && !crate::engine::settings::backups_on() { return i18n::get("start.sub.1.nobackup"); }
        i18n::get(&format!("start.sub.{}", self.group))
    }

    pub fn row(&self, index: usize) -> Option<&StartupEntry> {
        self.entries.get(index).filter(|entry| self.loaded && self.visible(entry))
    }

    pub fn entry_for_action(&self, index: usize, action: u8, admin: bool) -> Option<&StartupEntry> {
        let entry = self.row(index)?;
        let allowed = match action {
            TOGGLE => entry.check_action(StartupAction::Toggle, admin).is_ok(),
            REMOVE => entry.check_action(StartupAction::Delete, admin).is_ok(),
            _ => false,
        };
        allowed.then_some(entry)
    }

    pub fn replace_entry(&mut self, entry: StartupEntry) -> Option<usize> {
        let index = self.entries.iter().position(|item| item.same_target(&entry));
        if let Some(index) = index {
            if entry.kind == StartupKind::Context && !entry.value_name.is_empty() {
                for alias in &mut self.entries {
                    if alias.kind == StartupKind::Context && alias.value_name.eq_ignore_ascii_case(&entry.value_name) {
                        alias.enabled = entry.enabled;
                    }
                }
            }
            self.entries[index] = entry;
        }
        self.update_summary();
        index
    }

    fn counts(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for e in &self.entries { counts[e.kind.group()] += 1; }
        counts
    }

    pub fn update_summary(&mut self) {
        if !self.loaded {
            self.status = i18n::get("start.loading");
            return;
        }
        let mut counts = StartupCounts::default();
        let mut safe = 0usize;
        for entry in self.entries.iter().filter(|entry| self.visible(entry)) {
            counts.record(entry.enabled);
            safe += usize::from(entry.enabled == Some(true) && !entry.policy && classify::classify(entry).1 == Advice::Safe);
        }
        self.status = if counts.unknown > 0 {
            i18n::fmt("start.count.partial", &[&counts.on.to_string(), &counts.unknown.to_string()])
        } else {
            i18n::fmt(if safe > 0 { "start.count.safe" } else { "start.count" }, &[&counts.on.to_string(), &counts.known.to_string(), &safe.to_string()])
        };
    }
}

struct Measurements {
    refresh: i32,
    badges: [i32; 2],
    badge_font: Font,
}

thread_local! {
    static LABELS: RefCell<Option<Measurements>> = const { RefCell::new(None) };
}

pub(super) fn clear_caches() {
    let _ = LABELS.try_with(|labels| labels.try_borrow_mut().map(|mut v| *v = None));
}

fn measurements<T>(read: impl FnOnce(&Measurements) -> T) -> T {
    LABELS.with_borrow_mut(|labels| {
        let metrics = labels.get_or_insert_with(|| {
            let weight = 600;
            let badge_font = Font::new(88, weight);
            Measurements {
                refresh: cached_button_width("btn.refresh", 53),
                badges: ["badge.admin", "badge.missing"].map(|key| 16 + badge_font.logical_width(i18n::get_ref(key))),
                badge_font,
            }
        });
        read(metrics)
    })
}

pub(super) struct Bounds {
    pub tab_band: RECT,
    pub list: RECT,
    pub footer: RECT,
    pub status: RECT,
    pub progress: RECT,
    pub refresh: RECT,
}

impl Bounds {
    pub fn new(layout: &Layout) -> Self {
        let px = |n| scale(n, layout.dpi);
        let f = PageFrame::new(layout, true, true);
        let width = measurements(|metrics| metrics.refresh);
        let height = px(37);
        let end = from_end(f.right, 11.0, layout.dpi);
        let start = from_end(f.right, 11.0 + f64::from(width), layout.dpi);
        let refresh = rect(start, f.footer.top + (size(f.footer).1 - height) / 2, end - start, height);
        let inset = 11.0 + f64::from(width) + 9.5;
        let (status, progress) = footer_metrics(layout, f.footer, inset.round() as i32, 18, 50);
        Self { tab_band: f.band, list: f.list, footer: f.footer, status, progress, refresh }
    }
}

struct Row {
    index: usize,
    title: String,
    command: String,
    kind: String,
    tag: String,
    glyph: Icon,
    tint: usize,
    tone: usize,
    label_widths: Cell<Option<RowWidths>>,
}

#[derive(Clone, Copy)]
struct RowWidths {
    dpi: u32,
    kind: i32,
    tag: i32,
}

impl Row {
    fn new(index: usize, entry: &StartupEntry) -> Self {
        let (kind, glyph, tint) = maintenance::startup_style(entry);
        let (role, advice) = classify::classify(entry);
        let title = if entry.enabled.is_none() {
            format!("{} · {}", i18n::get("native.start.unknown"), ltr(&entry.name))
        } else { ltr(&entry.name) };
        let command = ltr(&[entry.publisher.as_str(), entry.command.as_str()].into_iter()
            .filter(|value| !value.is_empty()).collect::<Vec<_>>().join("  ·  "));
        let kind = if entry.detail.is_empty() { i18n::get_ref(kind).into() } else { ltr(&entry.detail) };
        let tag = format!("{}  ·  {}", i18n::get(&format!("role.{}", role.key())), i18n::get(&format!("advice.{}", advice.key())));
        Self { index, title, command, kind, tag, glyph: Icon::named(glyph), tint, tone: advice.tone() as usize, label_widths: Cell::default() }
    }

    fn widths(&self, dc: HDC, fonts: &Fonts) -> RowWidths {
        if let Some(widths) = self.label_widths.get().filter(|widths| widths.dpi == fonts.dpi) { return widths; }
        let widths = measurements(|metrics| RowWidths {
            dpi: fonts.dpi,
            kind: 16 + metrics.badge_font.logical_width_in(dc, &self.kind),
            tag: fonts.startup_tag.text_width_in(dc, &self.tag),
        });
        self.label_widths.set(Some(widths));
        widths
    }

    fn caption(&self, entry: &StartupEntry) -> String {
        let state = i18n::get_ref(match entry.enabled { Some(true) => "native.start.on", Some(false) => "native.start.off", None => "native.start.unknown" });
        let mut text = format!("{}  ·  {}  ·  {state}  ·  {}", self.title, self.kind, self.tag);
        for (show, key) in [(entry.missing, "badge.missing"), (entry.policy, "msg.policy")] {
            if show { text.push_str("  ·  "); text.push_str(i18n::get_ref(key)); }
        }
        if !self.command.is_empty() { text.push('\n'); text.push_str(&self.command); }
        text
    }
}

struct RowActions { toggle: RECT, remove: RECT }

impl RowActions {
    fn new(area: RECT, dpi: u32) -> Self {
        let px = |n| scale(n, dpi);
        let x = |inset| from_end(area.right, f64::from(inset), dpi);
        let y = |offset: f64| center_y(area, offset, dpi);
        let remove = rect(x(45), y(-16.0), x(13) - x(45), px(32));
        let toggle = rect(x(102), y(-13.0), x(58) - x(102), px(26));
        Self { toggle, remove }
    }
}

fn hit(area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    let controls = RowActions::new(area, dpi);
    if contains(controls.toggle, x, y) { TOGGLE }
    else if contains(controls.remove, x, y) { REMOVE }
    else { 0 }
}

pub(super) struct StartupPage {
    pub list: HWND,
    pub(super) tabs: Segments,
    refresh: HWND,
    rows: Vec<Row>,
    counts: [usize; 4],
    pub(super) status_motion: RefCell<RowMarquees>,
}

impl StartupPage {
    pub fn new(parent: HWND) -> Result<Self> {
        let tabs = owner_buttons::<4>(parent, TAB_FIRST)?;
        let view = Self {
            list: owner_list(parent, LIST, ROW_CLICK, |_, index, area, dpi, x, y| {
                let action = hit(area, dpi, x, y);
                if action == 0 { 0 } else { super::with_app(|app| app.startup_pointer_action(index, action)).unwrap_or(0) }
            })?,
            tabs: Segments::new(parent, tabs, Some(0)),
            refresh: owner_button(parent, REFRESH)?,
            rows: Vec::new(), counts: [0; 4], status_motion: RefCell::default(),
        };
        view.translate();
        super::shell::track_row_switches(view.list, TOGGLE);
        Ok(view)
    }

    fn controls(&self) -> impl Iterator<Item = HWND> + '_ {
        self.tabs.controls().chain([self.list, self.refresh])
    }

    pub fn selected(&self) -> Option<usize> { self.row_at(self.cursor()?) }

    pub fn cursor(&self) -> Option<usize> { selected_index(self.list) }

    pub fn row_at(&self, index: usize) -> Option<usize> { Some(self.rows.get(index)?.index) }

    pub fn selected_details(&self, state: &Startup) -> Option<(String, String)> {
        let cursor = selected_index(self.list)?;
        self.details_at(cursor, state)
    }

    pub fn details_at(&self, cursor: usize, state: &Startup) -> Option<(String, String)> {
        let row = self.rows.get(cursor)?;
        Some((row.title.clone(), row.caption(state.row(row.index)?)))
    }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool { (u32::from(LIST)..=u32::from(REFRESH)).contains(&item.CtlID) }

    pub fn button(&self, hwnd: HWND) -> bool { hwnd == self.refresh || self.tabs.controls().any(|tab| tab == hwnd) }

    pub fn is_empty(&self) -> bool { self.rows.is_empty() }

    fn tab_label(&self, index: usize) -> String {
        format!("{}  {}", i18n::get(&format!("start.tab.{index}")), self.counts[index])
    }

    pub fn translate(&self) {
        set_text(self.refresh, i18n::get_ref("btn.refresh"));
        set_text(self.list, i18n::get_ref("start.title"));
        for (index, button) in self.tabs.controls().enumerate() {
            set_text(button, &self.tab_label(index));
            invalidate(button);
        }
    }

    pub fn show(&self, visible: bool) {
        self.tabs.show(visible);
        show_control(self.list, visible && !self.rows.is_empty());
        show_control(self.refresh, visible);
        if !visible { self.clear_status_motion(); }
    }

    pub fn clear_status_motion(&self) {
        *self.status_motion.borrow_mut() = RowMarquees::default();
    }

    pub fn sync(&self, idle: bool, loading: bool, current: bool) {
        set_enabled(self.tabs.controls(), current);
        set_enabled([self.list], idle);
        set_enabled([self.refresh], idle && !loading);
    }

    pub fn font(&self, fonts: &Fonts) {
        set_list_font(self.controls(), self.list, fonts, ROW_HEIGHT);
    }

    pub fn layout(&self, layout: &Layout) {
        let b = Bounds::new(layout);
        self.tabs.layout(b.tab_band, layout.dpi, self.counts.len());
        move_control(self.refresh, b.refresh);
        self.layout_rows(layout);
    }

    pub fn layout_rows(&self, layout: &Layout) {
        super::shell::layout_rows(self.list, Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi);
    }

    pub fn group_area(&self, layout: &Layout) -> Option<RECT> {
        super::shell::group_bounds(Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi)
    }

    pub fn populate(&mut self, data: &Startup, keep: bool, selected: Option<usize>) {
        self.clear_status_motion();
        self.tabs.synchronize(Some(data.group));
        let top = send(self.list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
        self.counts = data.counts();
        let entries: Vec<_> = data.entries.iter().enumerate().filter(|(_, entry)| data.visible(entry)).map(|(index, entry)| {
            let row = Row::new(index, entry); let cap = row.caption(entry); (row, cap)
        }).collect();
        let same_rows = self.rows.len() == entries.len() && self.rows.iter().zip(&entries).all(|(a, (b, _))| a.index == b.index);
        self.rows = super::motion::preserving_row_motion(same_rows, || populate_list(self.list,
            entries.into_iter().map(|(row, cap)| (row, cap, None)),
            |rows| selected.and_then(|key| rows.iter().position(|row| row.index == key)),
            |_, sel| (keep || sel.is_some()).then_some(top), false));
        self.translate();
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, state: &Startup, loading: bool, group: skin::ListGroup<'_>) {
        group.draw(ctx.dc, self.group_area(ctx.layout), ctx.dpi(), ctx.theme);
        let b = Bounds::new(ctx.layout);
        let subtitle = state.subtitle();
        draw_managed_base(ctx, i18n::get_ref("start.title"), &subtitle);
        draw_footer_glass(ctx.dc, b.footer, ctx.dpi(), ctx.theme);
        if let Some(canvas) = Canvas::new(ctx.dc) { canvas.segment_track(b.tab_band, ctx.theme); }
        if self.is_empty() {
            if loading {
                skin::loading_state(ctx.dc, b.list, ctx.fonts, ctx.theme, i18n::get_ref("start.loading"));
            } else {
                let title = if !state.loaded { "start.unavailable".to_owned() } else if state.group == 1 && state.tasks_partial { "start.tasks.unavailable".to_owned() } else { format!("start.empty.{}", state.group) };
                skin::empty_state(ctx.dc, b.list, ctx.fonts, ctx.theme, Icon::Startup, &i18n::get(&title), &subtitle);
            }
        }
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, state: &Startup, damage: RECT, busy: bool, now: Option<u64>) {
        let b = Bounds::new(ctx.layout);
        self.tabs.draw(ctx.dc, damage, ctx.theme);
        draw_status_marquee(ctx, super::textmotion::STARTUP_STATUS, damage, footer_status(b.footer, b.status, busy), &ctx.fonts.button, &state.status, &self.status_motion);
        if busy && overlaps(damage, b.progress) { draw_progress_track(ctx.dc, b.progress, ctx.dpi(), ctx.theme, None, now); }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, state: &Startup, admin: bool, idle: bool, labels: RowText<'_>) {
        let id = item.CtlID as u16;
        let area = item.rcItem;
        let dc = item.hDC;
        if id == LIST {
            let index = item.itemID as usize;
            let Some(row) = self.rows.get(index) else { return; };
            let Some(entry) = state.row(row.index) else { return; };
            let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
            draw_row(dc, area, fonts, theme, row, entry, admin, idle, focused, labels, index+1==self.rows.len());
            return;
        }
        if (TAB_FIRST..=TAB_LAST).contains(&id) {
            let index = usize::from(id - TAB_FIRST);
            self.tabs.draw_item(item, index, &fonts.tab, &self.tab_label(index), theme);
            return;
        }
        if id == REFRESH { draw_refresh_button(item, fonts, theme); }
    }

    pub(super) fn footer_area(&self, layout: &Layout) -> RECT {
        Bounds::new(layout).footer
    }

    pub(super) fn patch_chrome(&self, surface: &mut Surface, area: RECT, layout: &Layout, theme: Theme, footer_overlap: bool) {
        let b = Bounds::new(layout);
        if footer_overlap { super::shell::patch_footer(surface, area, b.footer, layout.dpi, theme); }
        patch_clipped(surface, area, |canvas, _| {
            if touches_area(area, b.tab_band, layout.dpi) { canvas.segment_track(b.tab_band, theme); }
        });
    }
}

struct RowBounds {
    mark: RECT,
    title: RECT,
    dot: RECT,
    tag: RECT,
    command: RECT,
    badges: [Option<RECT>; 3],
}

impl RowBounds {
    fn new(area: RECT, dpi: u32, widths: RowWidths, entry: &StartupEntry, admin: bool) -> Self {
        let px = |n| scale(n, dpi);
        let factor = f64::from(dpi) / 96.0;
        let y = |offset: f64| center_y(area, offset, dpi);
        let left = area.left + px(66);
        let mark = row_chip(area, dpi);
        let admin_badge = !admin
            && (entry.needs_admin(StartupAction::Toggle) || entry.needs_admin(StartupAction::Delete));
        let fixed = measurements(|metrics| {
            let visible = [admin_badge, entry.missing];
            std::array::from_fn::<_, 2, _>(|index| if visible[index] { metrics.badges[index] } else { 0 })
        });
        let reserved = fixed.iter().copied().filter(|&width| width > 0).map(|width| width + 13).sum::<i32>();
        let mut cols = RightCols::new(area, dpi, 13 + 89 + 13);
        let room_x = RightCols::new(area, dpi, 13 + 89 + 13 + reserved + 13).x();
        let kind_room = ((f64::from(room_x - left - px(90))) / factor).floor().max(0.0) as i32;
        let badges = std::array::from_fn(|index| {
            let width = if index == 0 { widths.kind.min(kind_room) } else { fixed[index - 1] };
            (width > 0).then(|| cols.centered(width, 13, 19))
        });
        let right = cols.x().max(left);
        let subtitle_height = 15.0;
        let top = -(20.0 + subtitle_height) / 2.0;
        let subtitle = top + 20.0;
        let line_y = y(subtitle);
        let line_height = y(-top) - line_y;
        let title = rect(left, y(top), right - left, y(top + 18.0) - y(top));
        let dot = rect(left, y(subtitle + (subtitle_height - 7.0) / 2.0), px(7), px(7));
        let tag_x = left + px(13);
        let tag = rect(tag_x, line_y, widths.tag.min(right - tag_x - px(6)), line_height);
        let command_x = tag.right + px(6);
        let command = rect(command_x, line_y, right - command_x, line_height);
        Self { mark, title, dot, tag, command, badges }
    }
}

fn draw_row(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, row: &Row, entry: &StartupEntry,
    admin: bool, idle: bool, focus: bool, labels: RowText<'_>, last: bool)
{
    let px = |n| scale(n, fonts.dpi);
    let bounds = RowBounds::new(area, fonts.dpi, row.widths(dc, fonts), entry, admin);
    let tint = theme.tint(row.tint);
    let tone = [theme.ok, theme.warn, theme.danger, theme.muted][row.tone.min(3)];
    let actions = RowActions::new(area, fonts.dpi);
    let can_toggle = entry.check_action(StartupAction::Toggle, admin).is_ok() && idle;
    let can_remove = entry.check_action(StartupAction::Delete, admin).is_ok() && idle;
    let inks = [theme.tint_text(7), theme.warn, theme.soft_text(theme.danger)];
    let fills = [alpha(theme.tint(7), 41), theme.soft(theme.warn), theme.soft(theme.danger)];
    let canvas = Canvas::new(dc);
    if let Some(canvas) = &canvas {
        draw_row_shell(canvas, area, fonts.dpi, theme, focus, labels.hover(), area.left + px(68), last);
        if entry.switchable() && let Some(enabled) = entry.enabled {
            skin::draw_switch(canvas, actions.toggle, fonts.dpi, theme, labels.switch_pose(enabled, can_toggle));
        }
        canvas.rounded(bounds.dot, scale_half(7, fonts.dpi), tone, 0);
    }
    draw_chip_box(canvas.as_ref(), dc, bounds.mark, fonts.dpi, theme, row.glyph, tint);
    if entry.removable() {
        draw_row_icon_button(dc, actions.remove, fonts.dpi, theme, Icon::Trash, true, can_remove, labels.icon_pose(REMOVE, can_remove));
    }
    let captions = [row.kind.as_str(), i18n::get_ref("badge.admin"), i18n::get_ref("badge.missing")];
    for (index, badge) in bounds.badges.into_iter().enumerate() {
        if let Some(badge) = badge {
            let (fill, edge) = if theme.contrast { (theme.card, theme.border) } else { (fills[index], 0) };
            draw_badge(canvas.as_ref(), dc, badge, &fonts.pill, size(badge).1 / 2, fill, edge, inks[index], captions[index]);
        }
    }
    labels.draw(Title, dc, &fonts.row_heading, bounds.title, color(theme.text), &row.title);
    text(dc, &fonts.startup_tag, bounds.tag, color(theme.soft_text(tone)), &row.tag);
    labels.draw(Secondary, dc, &fonts.row_body, bounds.command, color(theme.muted), &row.command);
}
