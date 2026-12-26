use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HDC};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, EM_SETLIMITTEXT, ODS_FOCUS};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Result, w};

use crate::engine::{data, programs::{self, Program}};
use crate::i18n;
use crate::program_catalog::{Catalog, Row};
use super::motion::{self, SpringSpec};
use super::paint::{Fonts, Layout, PaintCtx, Surface, alpha, cached_button_width, center_y, contains, draw_managed_base, draw_text, from_end, overlaps, rect, scale, scale_half, size};
use super::rows::{LabelSlot::{Secondary, Title}, RowText};
use super::segments::Segments;
use super::shell::{ButtonState, PageFrame, RightCols, draw_chip_box, draw_footer_glass, draw_progress_track, draw_refresh_button, draw_row_button, draw_row_icon_button, draw_row_shell, footer_buttons, footer_metrics, footer_status, owner_button, owner_buttons, owner_list, patch_clipped, populate_list, row_chip, selected_index, set_enabled, set_font, set_list_font, touches_area, track_row_switches};
use super::skin::{self, Canvas, Icon, PRESS_ICON, PressScope, Theme, color, faded_ink, icon};
use super::textmotion;
use super::{child, invalidate, move_control, send, set_text, show_control, wide};

const ROW_HEIGHT: i32 = 60;
pub(super) const LIST: u16 = 170;
pub(super) const SEARCH: u16 = 171;
pub(super) const SORT_FIRST: u16 = 172;
pub(super) const SORT_LAST: u16 = 174;
pub(super) const REFRESH: u16 = 175;
pub(super) const CLEAR_SEARCH: u16 = 176;
pub(super) const ROW_CLICK: u32 = WM_APP + 6;
pub(super) const OPEN_FOLDER: u8 = 1;
pub(super) const UNINSTALL: u8 = 2;

const SORT_LABELS: [&str; 3] = ["uninst.sort.name", "uninst.sort.size", "uninst.sort.date"];

pub(super) struct Bounds {
    pub search_frame: RECT,
    search_icon: RECT,
    pub search: RECT,
    clear: RECT,
    pub sort_frame: RECT,
    pub list: RECT,
    pub footer: RECT,
    pub refresh: RECT,
    pub status: RECT,
    pub progress: RECT,
}

impl Bounds {
    pub fn new(layout: &Layout) -> Self {
        let px = |n| scale(n, layout.dpi);
        let f = PageFrame::new(layout, true, true);
        let sort_width = px(300).min(f.width * 55 / 100);
        let sort_frame = rect(f.right - sort_width, f.top, sort_width, px(38));
        let search_frame = rect(f.left, f.top, sort_frame.left - f.left - px(10), px(38));
        let search_icon = rect(f.left + px(14), f.top + scale_half(23, layout.dpi), px(15), px(15));
        let clear_left = from_end(search_frame.right, 32.0, layout.dpi);
        let clear = rect(clear_left, f.top + px(10), from_end(search_frame.right, 14.0, layout.dpi) - clear_left, px(18));
        let search_x = f.left + px(37);
        let search = rect(search_x, f.top + px(9), from_end(search_frame.right, 40.0, layout.dpi) - search_x, px(20));
        let ([refresh], inset) = footer_buttons(layout, f.footer, [cached_button_width("btn.refresh", 53)]);
        let (status, progress) = footer_metrics(layout, f.footer, inset, 18, 50);
        Self { search_frame, search_icon, search, clear, sort_frame, list: f.list, footer: f.footer, refresh, status, progress }
    }
}

struct RowBounds {
    mark: RECT,
    name: RECT,
    subtitle: RECT,
    date: RECT,
    amount: RECT,
    folder: RECT,
    uninstall: RECT,
}

impl RowBounds {
    fn new(area: RECT, dpi: u32) -> Self {
        let px = |n| scale(n, dpi);
        let y = |offset: f64| center_y(area, offset, dpi);
        let mark = row_chip(area, dpi);
        let mut cols = RightCols::new(area, dpi, 13);
        let uninstall = cols.col(cached_button_width("uninst.btn", 32), 13, 32);
        let folder = cols.col(32, 13, 32);
        let amount = cols.col(72, 13, 0);
        let date = cols.col(78, 13, 0);
        let left = area.left + px(66);
        let title_width = cols.x() - left;
        let subtitle_height = 15.0;
        let top = -(20.0 + subtitle_height) / 2.0;
        let name = rect(left, y(top), title_width, y(top + 18.0) - y(top));
        let subtitle = rect(left, y(top + 20.0), title_width, y(-top) - y(top + 20.0));
        Self { mark, name, subtitle, date, amount, folder, uninstall }
    }
}

fn row_action(area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    let bounds = RowBounds::new(area, dpi);
    if contains(bounds.folder, x, y) { OPEN_FOLDER }
    else if contains(bounds.uninstall, x, y) { UNINSTALL }
    else { 0 }
}

pub(super) struct ProgramPage {
    pub list: HWND,
    pub search: HWND,
    clear: HWND,
    pub(super) sort: Segments,
    refresh: HWND,
    rows: Vec<usize>,
}

impl ProgramPage {
    pub fn new(parent: HWND) -> Result<Self> {
        let search = child(parent, SEARCH, w!("EDIT"), w!(""), WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, false)?;
        let clear = owner_button(parent, CLEAR_SEARCH)?;
        let sort = owner_buttons::<3>(parent, SORT_FIRST)?;
        let list = owner_list(parent, LIST, ROW_CLICK, |_, _, area, dpi, x, y| row_action(area, dpi, x, y))?;
        track_row_switches(list, UNINSTALL);
        let refresh = owner_button(parent, REFRESH)?;
        let page = Self { list, search, clear, sort: Segments::new(parent, sort, Some(0)), refresh, rows: Vec::new() };
        send(search, EM_SETLIMITTEXT, 32760, 0);
        page.translate();
        Ok(page)
    }

    fn controls(&self) -> impl Iterator<Item = HWND> + '_ {
        self.sort.controls().chain([self.clear, self.list, self.refresh])
    }

    pub fn translate(&self) {
        let hint = wide(i18n::get_ref("uninst.search"));
        send(self.search, EM_SETCUEBANNER, 1, hint.as_ptr() as isize);
        set_text(self.clear, i18n::get_ref("backups.clearhist.btn"));
        set_text(self.list, i18n::get_ref("uninst.title"));
        set_text(self.refresh, i18n::get_ref("btn.refresh"));
        for (button, key) in self.sort.controls().zip(SORT_LABELS) { set_text(button, i18n::get_ref(key)); }
    }

    pub fn font(&self, fonts: &Fonts) {
        set_list_font(self.controls(), self.list, fonts, ROW_HEIGHT);
        set_font([self.search], fonts.search_handle());
    }

    pub fn layout(&self, layout: &Layout) {
        let b = Bounds::new(layout);
        move_control(self.search, b.search);
        move_control(self.clear, b.clear);
        self.sort.layout(b.sort_frame, layout.dpi, SORT_LABELS.len());
        move_control(self.refresh, b.refresh);
        self.layout_rows(layout);
    }

    pub fn layout_rows(&self, layout: &Layout) {
        super::shell::layout_rows(self.list, Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi);
    }

    pub fn group_area(&self, layout: &Layout) -> Option<RECT> {
        super::shell::group_bounds(Bounds::new(layout).list, ROW_HEIGHT, self.rows.len(), layout.dpi)
    }

    pub fn show(&self, visible: bool) {
        self.sort.show(visible);
        show_control(self.search, visible);
        show_control(self.clear, visible && self.has_query());
        show_control(self.list, visible && !self.rows.is_empty());
        show_control(self.refresh, visible);
    }

    pub fn sync(&self, idle: bool, filtering: bool) {
        set_enabled([self.refresh, self.list], idle);
        set_enabled(self.sort.controls().chain([self.search, self.clear]), filtering);
    }

    pub fn is_empty(&self) -> bool { self.rows.is_empty() }

    pub fn button(&self, target: HWND) -> bool {
        target == self.refresh || target == self.clear || self.sort.controls().any(|button| button == target)
    }

    pub fn owns_item(item: &DRAWITEMSTRUCT) -> bool { matches!(item.CtlID as u16, LIST | SORT_FIRST..=CLEAR_SEARCH) }

    pub fn row_at(&self, index: usize) -> Option<usize> { self.rows.get(index).copied() }

    pub fn selected(&self) -> Option<usize> { self.row_at(selected_index(self.list)?) }

    fn has_query(&self) -> bool { (unsafe { GetWindowTextLengthW(self.search) }) > 0 }

    pub fn clear_query(&self) -> bool {
        if !self.has_query() { return false; }
        set_text(self.search, "");
        true
    }

    pub fn query(&self) -> String {
        String::from_utf16_lossy(&super::window_wide(self.search))
    }

    pub fn populate(&mut self, catalog: &Catalog, selected: Option<usize>) -> String {
        let visible = catalog.visible();
        let sizes: Vec<_> = visible.iter().map(|(_, row)| row.program.size).collect();
        self.rows = populate_list(self.list,
            visible.into_iter().map(|(index, row)| (index, caption(row), None)),
            |rows| selected.and_then(|s| rows.iter().position(|&index| s == index)),
            |_, _| None, false);
        let total = sizes[..self.rows.len()].iter().copied().fold(0u64, u64::saturating_add);
        invalidate(self.list);
        i18n::fmt("uninst.count", &[&self.rows.len().to_string(), &data::format_size(total)])
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, loaded: bool, busy: bool, group: skin::ListGroup<'_>) {
        group.draw(ctx.dc, self.group_area(ctx.layout), ctx.dpi(), ctx.theme);
        let b = Bounds::new(ctx.layout);
        draw_managed_base(ctx, i18n::get_ref("uninst.title"), i18n::get_ref("uninst.sub"));
        draw_footer_glass(ctx.dc, b.footer, ctx.dpi(), ctx.theme);
        if let Some(canvas) = Canvas::new(ctx.dc) {
            let focus = unsafe { GetFocus() } == self.search;
            let edge = if focus { alpha(ctx.theme.accent, 179) } else { ctx.theme.border };
            canvas.rounded(b.search_frame, ctx.px(10), ctx.theme.chip, edge);
            canvas.segment_track(b.sort_frame, ctx.theme);
        }
        icon(ctx.dc, Icon::Search, b.search_icon.left, b.search_icon.top, size(b.search_icon).0, ctx.theme.muted);
        if self.is_empty() && !loaded && busy {
            skin::loading_state(ctx.dc, b.list, ctx.fonts, ctx.theme, i18n::get_ref("status.scanning"));
        } else if self.is_empty() {
            skin::empty_state(ctx.dc, b.list, ctx.fonts, ctx.theme, Icon::Programs, i18n::get_ref(if loaded { "uninst.empty" } else { "uninst.unavailable" }), "");
        }
    }

    pub fn draw_status(&self, ctx: PaintCtx<'_>, status: &str, catalog: &Catalog, admin: bool, busy: bool, damage: RECT, now: Option<u64>) {
        let b = Bounds::new(ctx.layout);
        self.sort.draw(ctx.dc, damage, ctx.theme);
        let selected = if busy { None } else { self.selected().and_then(|index| catalog.row(index)) };
        let top = b.footer.top + (size(b.footer).1 - ctx.px(37)) / 2;
        let status_area = if selected.is_some() {
            rect(b.status.left, top, size(b.status).0, ctx.px(18))
        } else {
            footer_status(b.footer, b.status, busy)
        };
        let selection_area = rect(b.status.left, top + ctx.px(20), size(b.status).0, ctx.px(17));
        if overlaps(damage, status_area) {
            textmotion::text(ctx, textmotion::PROGRAMS_STATUS, &ctx.fonts.button, status_area, ctx.theme.text, status, textmotion::line());
        }
        if overlaps(damage, selection_area) {
            let (ink, detail) = match selected {
                Some(row) if programs::refused_elevated(&row.program, admin) => (ctx.theme.warn, i18n::fmt("uninst.elevated", &[&row.title])),
                Some(row) if !row.can_uninstall => (ctx.theme.warn, i18n::fmt("uninst.unsupported", &[&row.title])),
                Some(row) => (ctx.theme.muted, row.location.clone()),
                None => (ctx.theme.muted, String::new()),
            };
            textmotion::text(ctx, textmotion::PROGRAMS_DETAIL, &ctx.fonts.subtitle, selection_area, ink, &detail, textmotion::line());
        }
        if busy && overlaps(damage, b.progress) { draw_progress_track(ctx.dc, b.progress, ctx.dpi(), ctx.theme, None, now); }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, catalog: &Catalog, admin: bool, labels: RowText<'_>) {
        let id = item.CtlID as u16;
        if id == LIST {
            let index = item.itemID as usize;
            let Some(row) = self.row_at(index).and_then(|index| catalog.row(index)) else { return; };
            let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
            draw_row(item.hDC, item.rcItem, fonts, theme, row, admin, focused, labels, index + 1 == self.rows.len());
            return;
        }
        let area = item.rcItem;
        let dc = item.hDC;
        if id == CLEAR_SEARCH {
            let state = ButtonState::read(item);
            let (w, h) = size(area);
            let (hot, down) = (!state.disabled && state.hot, !state.disabled && state.pressed);
            let flag = |value: bool| if value { 1.0 } else { 0.0 };
            let hover = motion::tween(item.hwndItem, 0, flag(hot), SpringSpec::INTERACTIVE);
            let press = motion::tween(item.hwndItem, 1, flag(down), SpringSpec::press(down));
            let _press = PressScope::new(dc, area, theme, press, PRESS_ICON);
            if let Some(canvas) = Canvas::new(dc) {
                if theme.contrast {
                    let fill = state.fill(theme);
                    if fill >> 24 != 0 { canvas.rounded(area, scale(7, fonts.dpi), fill, 0); }
                } else {
                    let fill = motion::mix_color(faded_ink(theme.hover, motion::level(hover)), theme.pressed, press);
                    if fill >> 24 != 0 { canvas.panel(area, 7.0, fonts.dpi, fill, 0); }
                }
                state.focus(&canvas, area, scale(7, fonts.dpi), theme);
            }
            let glyph = scale(13, fonts.dpi).max(1);
            let glyph_ink = motion::mix_color(motion::mix_color(theme.muted, theme.text, hover.max(press)), theme.muted, 0.45 * press.clamp(0.0, 1.0));
            icon(dc, Icon::Close, area.left + (w - glyph) / 2, area.top + (h - glyph) / 2, glyph, glyph_ink);
            return;
        }
        if id == REFRESH { draw_refresh_button(item, fonts, theme); return; }
        if let Some(index) = id.checked_sub(SORT_FIRST).map(usize::from)
            && let Some(&key) = SORT_LABELS.get(index)
        {
            self.sort.draw_item(item, index, &fonts.tab, i18n::get_ref(key), theme);
        }
    }

    pub(super) fn footer_area(&self, layout: &Layout) -> RECT {
        Bounds::new(layout).footer
    }

    pub(super) fn patch_chrome(&self, surface: &mut Surface, area: RECT, layout: &Layout, theme: Theme, footer_overlap: bool) {
        let b = Bounds::new(layout);
        let px = |n| scale(n, layout.dpi);
        if footer_overlap { super::shell::patch_footer(surface, area, b.footer, layout.dpi, theme); }
        patch_clipped(surface, area, |canvas, dc| {
            if touches_area(area, b.search_frame, layout.dpi) {
                let edge = if unsafe { GetFocus() } == self.search { alpha(theme.accent, 179) } else { theme.border };
                canvas.rounded(b.search_frame, px(10), theme.chip, edge);
            }
            if touches_area(area, b.sort_frame, layout.dpi) {
                canvas.segment_track(b.sort_frame, theme);
            }
            if touches_area(area, b.search_icon, layout.dpi) {
                icon(dc, Icon::Search, b.search_icon.left, b.search_icon.top, size(b.search_icon).0, theme.muted);
            }
        });
    }
}

fn draw_row(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, row: &Row, admin: bool, focused: bool, labels: RowText<'_>, last: bool) {
    let px = |n| scale(n, fonts.dpi);
    let b = RowBounds::new(area, fonts.dpi);
    let tint = theme.tint(row.tint);
    let disabled = !row.can_uninstall || programs::refused_elevated(&row.program, admin);
    let canvas = Canvas::new(dc);
    if let Some(canvas) = &canvas {
        draw_row_shell(canvas, area, fonts.dpi, theme, focused, labels.hover(), area.left + px(68), last);
    }
    draw_chip_box(canvas.as_ref(), dc, b.mark, fonts.dpi, theme, Icon::Programs, tint);
    draw_row_icon_button(dc, b.folder, fonts.dpi, theme, Icon::Folder, false, row.can_open, labels.icon_pose(OPEN_FOLDER, row.can_open));
    labels.draw(Title, dc, &fonts.row_heading, b.name, color(theme.text), &row.title);
    labels.draw(Secondary, dc, &fonts.row_body, b.subtitle, color(theme.muted), &row.subtitle);
    let right = DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    draw_text(dc, &fonts.date, b.date, color(theme.muted), &row.program.date, right);
    draw_text(dc, &fonts.amount, b.amount, color(theme.text), &row.amount, right);
    draw_row_button(dc, b.uninstall, &fonts.button, fonts.dpi, theme, &labels, !disabled, i18n::get_ref("uninst.btn"));
}

pub(super) fn program_uninstall(catalog: &Catalog, index: usize, admin: bool) -> Option<std::result::Result<Program, String>> {
    let row = catalog.row(index)?;
    Some(if programs::refused_elevated(&row.program, admin) {
        Err(i18n::fmt("uninst.elevated", &[&row.title]))
    } else if !row.can_uninstall {
        Err(i18n::fmt("uninst.unsupported", &[&row.title]))
    } else { Ok(row.program.clone()) })
}

fn caption(row: &Row) -> String {
    [&row.title, &row.subtitle, &row.program.date, &row.amount].into_iter()
        .filter(|part| !part.is_empty()).map(String::as_str).collect::<Vec<_>>().join("  ·  ")
}
