use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, E_FAIL, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, BeginPaint, EndPaint, HGDIOBJ, IntersectClipRect, PAINTSTRUCT, RestoreDC, SaveDC, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, HDC, ScreenToClient};
use windows::Win32::Graphics::GdiPlus::RectF;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODA_DRAWENTIRE, ODS_DISABLED, ODS_FOCUS, ODS_HOTLIGHT, ODS_SELECTED, ODT_LISTBOX, WM_MOUSELEAVE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetActiveWindow, GetCapture, GetFocus, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus, TRACKMOUSEEVENT, TME_LEAVE, TrackMouseEvent};
use windows::Win32::UI::Shell::{DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, Result, w};

use crate::i18n;
use super::{Page, child, high, invalidate, invalidate_area, low, lp_xy, move_control, send, set_text, show_control, window_dpi};
use super::motion::{self, Spring, SpringSpec};
use super::scroll::{HIDE_AFTER, ListScroll};
use super::paint::{Font, Fonts, Layout, PaintCtx, Surface, Tint, alpha, center_y, contains, draw_text, from_end, overlaps, rect, scale, scale_half, size, text};
use super::rows::{LabelSlot::Title, RowMarquees, RowText, fade_hover};
use super::skin::{ButtonPose, ButtonShadow, Canvas, Icon, PRESS_BUTTON, PRESS_ICON, PressScope, SwitchPose, Theme, Tone, argb, color, faded_ink, icon};

pub(super) const PAGE_FIRST: u16 = 180;
pub(super) const THEME: u16 = 188;
pub(super) const ELEVATE: u16 = 190;
pub(super) const MINIMIZE: u16 = 191;
pub(super) const MAXIMIZE: u16 = 192;
pub(super) const CLOSE: u16 = 193;
pub(super) const PAGE_ICONS: [Icon; 8] = [
    Icon::Sparkles, Icon::Trash, Icon::Disk, Icon::Programs, Icon::Startup, Icon::Registry, Icon::Tools, Icon::Backups,
];

#[derive(Clone, Copy, PartialEq)]
struct PlacedButtonShadow {
    control: HWND,
    parent: HWND,
    area: RECT,
    dpi: u32,
    shadow: ButtonShadow,
}

impl PlacedButtonShadow {
    fn locate(control: HWND, shadow: ButtonShadow, dpi: u32) -> Option<Self> {
        if !unsafe { GetWindowSubclass(control, Some(button_proc), 1, None) }.as_bool()
            || !unsafe { IsWindowVisible(control) }.as_bool()
        {
            return None;
        }
        let parent = unsafe { GetParent(control) }.ok()?;
        let mut area = RECT::default();
        unsafe { GetWindowRect(control, &mut area) }.ok()?;
        let mut origin = POINT { x: area.left, y: area.top };
        if !unsafe { ScreenToClient(parent, &mut origin) }.as_bool() { return None; }
        let (w, h) = size(area);
        Some(Self { control, parent, area: rect(origin.x, origin.y, w, h), dpi, shadow })
    }

    fn moved(mut self, position: &WINDOWPOS) -> Option<Self> {
        if position.flags.contains(SWP_HIDEWINDOW) { return None; }
        let (x, y) = if position.flags.contains(SWP_NOMOVE) { (self.area.left, self.area.top) } else { (position.x, position.y) };
        let (w, h) = if position.flags.contains(SWP_NOSIZE) { size(self.area) } else { (position.cx, position.cy) };
        self.area = rect(x, y, w, h);
        (w > 0 && h > 0).then_some(self)
    }

    fn damage(self) -> (HWND, RECT) { (self.parent, self.shadow.bounds(self.area, self.dpi)) }
}

thread_local! {
    static BUTTON_SHADOWS: RefCell<Vec<PlacedButtonShadow>> = const { RefCell::new(Vec::new()) };
}

fn change_button_shadow(control: HWND, change: impl FnOnce(Option<PlacedButtonShadow>) -> Option<PlacedButtonShadow>) {
    let damage = BUTTON_SHADOWS.with_borrow_mut(|buttons| {
        let index = buttons.iter().position(|button| button.control == control);
        let old = index.map(|i| buttons[i]);
        let new = change(old);
        if old == new { return [None, None]; }
        match (index, new) {
            (Some(i), Some(button)) => buttons[i] = button,
            (None, Some(button)) => buttons.push(button),
            (Some(i), None) => { buttons.remove(i); }
            (None, None) => {}
        }
        let after = new.map(PlacedButtonShadow::damage);
        [old.map(PlacedButtonShadow::damage).filter(|&area| Some(area) != after), after]
    });
    for (parent, area) in damage.into_iter().flatten() { invalidate_area(parent, area); }
}

pub(super) fn draw_button_shadows(parent: HWND, dc: HDC, damage: RECT, dpi: u32, theme: Theme) {
    if theme.contrast { return; }
    BUTTON_SHADOWS.with_borrow(|buttons| {
        for button in buttons {
            if button.parent == parent && button.dpi == dpi && overlaps(damage, button.shadow.bounds(button.area, dpi)) {
                button.shadow.draw(dc, button.area, dpi, theme);
            }
        }
    });
}

pub(super) fn owner_button(parent: HWND, id: u16) -> Result<HWND> {
    let button = child(parent, id, w!("BUTTON"), w!(""), WS_TABSTOP.0 | BS_OWNERDRAW as u32, false)?;
    unsafe { let _ = SetWindowSubclass(button, Some(button_proc), 1, usize::from(id)); }
    Ok(button)
}

pub(super) fn owner_buttons<const N: usize>(parent: HWND, first: u16) -> Result<[HWND; N]> {
    let mut buttons = [HWND::default(); N];
    for (index, slot) in buttons.iter_mut().enumerate() { *slot = owner_button(parent, first + index as u16)?; }
    Ok(buttons)
}

unsafe extern "system" fn button_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, control: usize) -> LRESULT {
    super::guard_window(msg, || button_message(hwnd, msg, wp, lp, id, control))
}

fn button_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, control: usize) -> LRESULT {
    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }
    if msg == WM_NCDESTROY {
        change_button_shadow(hwnd, |_| None);
        unsafe { let _ = RemoveWindowSubclass(hwnd, Some(button_proc), id); }
    } else if msg == WM_SHOWWINDOW && wp.0 == 0 {
        change_button_shadow(hwnd, |_| None);
    }
    if msg == WM_SETCURSOR && !(usize::from(MINIMIZE)..=usize::from(CLOSE)).contains(&control)
        && unsafe { IsWindowEnabled(hwnd) }.as_bool() && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) }
    {
        unsafe { SetCursor(Some(cursor)); }
        return LRESULT(1);
    }
    if msg == WM_MOUSEMOVE { track_leave(hwnd); }
    let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    if msg == WM_WINDOWPOSCHANGED && let Some(position) = unsafe { (lp.0 as *const WINDOWPOS).as_ref() } {
        change_button_shadow(hwnd, |button| button.and_then(|button| button.moved(position)));
    }
    if control == usize::from(super::overview::TOP_ITEMS) && matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE) {
        let (x, y) = lp_xy(lp);
        super::with_app(|app| app.top_pointer((msg == WM_MOUSEMOVE).then_some(POINT { x, y })));
    }
    if matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP | WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | WM_CANCELMODE | WM_CAPTURECHANGED) {
        invalidate(hwnd);
    }
    result
}

pub(super) fn owner_list(parent: HWND, id: u16, message: u32, action: RowHit) -> Result<HWND> {
    let list = child(parent, id, w!("LISTBOX"), w!(""), WS_TABSTOP.0
        | (LBS_NOTIFY | LBS_NOINTEGRALHEIGHT | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS) as u32, false)?;
    track_list_rows(list, message, action)?;
    Ok(list)
}

pub(super) fn list_row_height(logical: i32, dpi: u32) -> i32 {
    scale(logical, dpi).clamp(1, 255)
}

pub(super) struct PageFrame {
    pub left: i32,
    pub width: i32,
    pub right: i32,
    pub top: i32,
    pub band: RECT,
    pub list: RECT,
    pub footer: RECT,
}

impl PageFrame {
    pub fn new(layout: &Layout, has_band: bool, has_footer: bool) -> Self {
        let px = |n| scale(n, layout.dpi);
        let (left, width) = (layout.title.left, size(layout.title).0);
        let top = layout.section_y(0);
        let band = rect(left, top, width, px(38));
        let list_y = if has_band { layout.section_y(105) } else { top };
        let floor = layout.floor();
        let list_bottom = if has_footer { from_end(floor, 94.5, layout.dpi) } else { from_end(floor, 22.5, layout.dpi) };
        let footer_top = floor - px(80);
        let footer = rect(left, footer_top, width, from_end(floor, 22.5, layout.dpi) - footer_top);
        Self { left, width, right: left + width, top, band, list: rect(left, list_y, width, list_bottom - list_y), footer }
    }
}

pub(super) fn populate_list<T>(
    list: HWND,
    items: impl IntoIterator<Item = (T, String, Option<isize>)>,
    select: impl FnOnce(&[T]) -> Option<usize>,
    top: impl FnOnce(&[T], Option<usize>) -> Option<usize>,
    clear_missing_sel: bool,
) -> Vec<T> {
    let previous = with_scroll(list, |scroll| scroll.top().map(|row| (row, scroll.frame.offset))).flatten();
    send(list, WM_SETREDRAW, 0, 0);
    send(list, LB_RESETCONTENT, 0, 0);
    let mut out = Vec::new();
    for (item, caption, data) in items {
        let idx = send(list, LB_ADDSTRING, 0, super::wide(&caption).as_ptr() as isize);
        if idx < 0 { break; }
        if let Some(data) = data { send(list, LB_SETITEMDATA, idx as usize, data); }
        out.push(item);
    }
    let sel = select(&out).filter(|&i| i < out.len());
    if sel.is_some() || clear_missing_sel {
        send(list, LB_SETCURSEL, sel.unwrap_or(usize::MAX), 0);
    }
    let top = top(&out, sel).and_then(|row| Some(row.min(out.len().checked_sub(1)?)));
    let offset = previous.filter(|(row, _)| Some(*row) == top).map(|(_, offset)| offset);
    if let Some(row) = top && offset.is_none() { send(list, LB_SETTOPINDEX, row, 0); }
    send(list, WM_SETREDRAW, 1, 0);
    if let Some(offset) = offset { set_row_scroll_offset(list, offset); }
    out
}

pub(super) fn group_bounds(area: RECT, logical_row_height: i32, count: usize, dpi: u32) -> Option<RECT> {
    let row_height = list_row_height(logical_row_height, dpi);
    let (width, height) = size(area);
    let padding = scale(2, dpi);
    if count == 0 || row_height <= 0 || width <= padding || height <= padding { return None; }
    let count = i32::try_from(count).unwrap_or(i32::MAX);
    let content = count.saturating_mul(row_height).saturating_add(padding);
    Some(rect(area.left, area.top, width, height.min(content)))
}

pub(super) fn layout_rows(list: HWND, area: RECT, logical_row_height: i32, count: usize, dpi: u32) {
    let bounds = if let Some(group) = group_bounds(area, logical_row_height, count, dpi) {
        let inset = scale(1, dpi);
        let padding = scale(2, dpi);
        let (width, height) = size(group);
        rect(group.left + inset, group.top + inset, width - padding, height - padding)
    } else {
        rect(area.left, area.top, 0, 0)
    };
    move_control(list, bounds);
    invalidate(list);
}

pub(super) fn draw_row_shell(canvas: &Canvas, area: RECT, dpi: u32, theme: Theme, focused: bool, hover: f32, sep_left: i32, last: bool) {
    let px = |n| scale(n, dpi);
    if focused || hover > 0.004 {
        let (w, h) = size(area);
        let fill = faded_ink(theme.hover, motion::level(hover));
        canvas.rounded(rect(area.left + px(6), area.top + px(3), w - px(12), h - px(6)), px(9), fill, if focused { theme.focus } else { 0 });
    }
    if !last {
        canvas.fill(rect(sep_left, area.bottom - px(1), area.right - sep_left - px(14), px(1)), theme.separator);
    }
}

pub(super) fn draw_chip_box(canvas: Option<&Canvas>, dc: HDC, chip: RECT, dpi: u32, theme: Theme, glyph: Icon, tint: u32) {
    if let Some(canvas) = canvas {
        if theme.contrast { canvas.rounded(chip, scale(9, dpi), theme.card, theme.border); }
        else { canvas.panel(chip, 8.8, dpi, alpha(tint, 34), alpha(tint, 44)); }
    }
    let glyph_px = scale_half(37, dpi);
    let (w, h) = size(chip);
    icon(dc, glyph, chip.left + (w - glyph_px) / 2, chip.top + (h - glyph_px) / 2, glyph_px, tint);
}

thread_local! { static PARKED_FOCUS: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) }; }

fn enable_control(control: HWND, enabled: bool) {
    unsafe {
        if !enabled && !control.is_invalid() && GetFocus() == control {
            PARKED_FOCUS.set(control);
            let _ = SetFocus(Some(GetAncestor(control, GA_ROOT)));
        }
        let _ = EnableWindow(control, enabled);
    }
}

pub(super) fn set_enabled(controls: impl IntoIterator<Item = HWND>, enabled: bool) {
    for control in controls { enable_control(control, enabled); }
}

pub(super) fn keep_focus(parent: HWND) {
    let focus = unsafe { GetFocus() };
    if unsafe { IsChild(parent, focus) }.as_bool() { PARKED_FOCUS.set(focus); }
}

pub(super) fn take_focus(parent: HWND) -> HWND {
    let (focus, parked) = (unsafe { GetFocus() }, PARKED_FOCUS.take());
    if unsafe { IsChild(parent, focus) }.as_bool() { focus } else { parked }
}

pub(super) fn return_focus(parent: HWND, closing: HWND, previous: HWND) {
    let focus = unsafe { GetFocus() };
    if focus == closing || (focus.is_invalid() && PARKED_FOCUS.get() == closing) { PARKED_FOCUS.set(previous); }
    if focus == closing { unsafe { let _ = SetFocus(Some(parent)); } }
}

pub(super) fn restore_focus(parent: HWND) {
    let control = PARKED_FOCUS.get();
    if control.is_invalid() || unsafe { GetActiveWindow() } != parent { return; }
    let focus = unsafe { GetFocus() };
    if !focus.is_invalid() && focus != parent || !unsafe { IsChild(parent, control) }.as_bool() {
        PARKED_FOCUS.take();
    } else if unsafe { IsWindowVisible(control).as_bool() && IsWindowEnabled(control).as_bool() } {
        PARKED_FOCUS.take();
        unsafe { let _ = SetFocus(Some(control)); }
    }
}

pub(super) fn set_font(controls: impl IntoIterator<Item = HWND>, font: HGDIOBJ) {
    for control in controls { send(control, WM_SETFONT, font.0 as usize, 0); }
}

pub(super) fn set_list_font(controls: impl IntoIterator<Item = HWND>, list: HWND, fonts: &Fonts, row_height: i32) {
    set_font(controls, fonts.body_handle());
    send(list, LB_SETITEMHEIGHT, 0, list_row_height(row_height, fonts.dpi) as isize);
}

pub(super) fn selected_index(list: HWND) -> Option<usize> {
    usize::try_from(send(list, LB_GETCURSEL, 0, 0)).ok()
}

pub(super) fn row_chip(area: RECT, dpi: u32) -> RECT {
    let top = center_y(area, -18.5, dpi);
    rect(area.left + scale(16, dpi), top, scale(37, dpi), center_y(area, 18.5, dpi) - top)
}

#[derive(Clone, Copy)]
pub(super) struct RightCols {
    area: RECT,
    dpi: u32,
    inset: i32,
}

impl RightCols {
    pub fn new(area: RECT, dpi: u32, inset: i32) -> Self { Self { area, dpi, inset } }

    fn edge(self, n: i32) -> i32 { from_end(self.area.right, f64::from(n), self.dpi) }

    pub fn col(&mut self, width: i32, gap: i32, height: i32) -> RECT {
        let right = self.edge(self.inset);
        self.inset += width;
        let left = self.edge(self.inset);
        self.inset += gap;
        if height <= 0 { return rect(left, self.area.top, right - left, size(self.area).1); }
        let half = f64::from(height) * 0.5;
        let top = center_y(self.area, -half, self.dpi);
        rect(left, top, right - left, center_y(self.area, half, self.dpi) - top)
    }

    pub fn centered(&mut self, width: i32, gap: i32, height: i32) -> RECT {
        let right = self.edge(self.inset);
        self.inset += width;
        let left = self.edge(self.inset);
        self.inset += gap;
        let top = center_y(self.area, -f64::from(height) * 0.5, self.dpi);
        rect(left, top, right - left, scale(height, self.dpi))
    }

    pub fn x(self) -> i32 { self.edge(self.inset) }
}

pub(super) fn footer_metrics(layout: &Layout, footer: RECT, right_inset: i32, line_base: i32, base_offset: i32) -> (RECT, RECT) {
    let end = from_end(layout.title.left + size(layout.title).0, f64::from(right_inset), layout.dpi);
    let left = layout.title.left + scale(18, layout.dpi);
    let width = end - left;
    let line = line_base;
    let y = |offset| footer.top + scale_half(base_offset - line + 2 * offset, layout.dpi);
    (rect(left, y(0), width, y(line) - y(0)), rect(left, y(line + 5), width, y(line + 8) - y(line + 5)))
}

pub(super) fn footer_status(footer: RECT, busy_status: RECT, busy: bool) -> RECT {
    if busy { return busy_status; }
    let (w, h) = size(busy_status);
    rect(busy_status.left, footer.top + (size(footer).1 - h) / 2, w, h)
}

pub(super) fn footer_buttons<const N: usize>(layout: &Layout, footer: RECT, widths: [i32; N]) -> ([RECT; N], i32) {
    let mut inset = 11.0;
    let mut buttons = [RECT::default(); N];
    let top = footer.top + (size(footer).1 - scale(37, layout.dpi)) / 2;
    for (button, width) in buttons.iter_mut().zip(widths).rev() {
        if width <= 0 { continue; }
        let end = from_end(footer.right, inset, layout.dpi);
        inset += f64::from(width);
        let start = from_end(footer.right, inset, layout.dpi);
        *button = rect(start, top, end - start, scale(37, layout.dpi));
        inset += 9.5;
    }
    (buttons, inset.round() as i32)
}

pub(super) fn draw_badge(canvas: Option<&Canvas>, dc: HDC, area: RECT, font: &Font, radius: i32, fill: u32, edge: u32, ink: u32, label: &str) {
    if let Some(canvas) = canvas { canvas.rounded(area, radius, fill, edge); }
    draw_text(dc, font, area, color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

pub(super) fn draw_footer_glass(dc: HDC, footer: RECT, dpi: u32, theme: Theme) {
    super::skin::shadow(dc, footer, 15, dpi, theme);
    if let Some(canvas) = Canvas::new(dc) { canvas.glass(footer, 15, dpi, theme, theme.strong, false); }
}

pub(super) fn patch_clipped(surface: &mut Surface, area: RECT, draw: impl FnOnce(&Canvas, HDC)) {
    let saved = unsafe { SaveDC(surface.dc) };
    if saved == 0 { return; }
    if unsafe { IntersectClipRect(surface.dc, area.left, area.top, area.right, area.bottom) }.0 > 0
        && let Some(canvas) = Canvas::new(surface.dc)
    {
        draw(&canvas, surface.dc);
    }
    unsafe { let _ = RestoreDC(surface.dc, saved); }
}

pub(super) fn patch_footer(surface: &mut Surface, area: RECT, footer: RECT, dpi: u32, theme: Theme) {
    patch_clipped(surface, area, |_, dc| draw_footer_glass(dc, footer, dpi, theme));
}

pub(super) fn draw_progress_track(dc: HDC, area: RECT, dpi: u32, theme: Theme, clip: Option<RECT>, now: Option<u64>) {
    let Some(canvas) = Canvas::new(dc) else { return; };
    let radius = scale(2, dpi);
    let draw = || {
        canvas.rounded(area, radius, theme.track, 0);
        canvas.progress(area, radius, theme.accent, now);
        Some(())
    };
    if let Some(clip) = clip { canvas.clip(clip, draw); } else { draw(); }
}

pub(super) fn draw_action_button(dc: HDC, area: RECT, font: &Font, dpi: u32, theme: Theme, state: &ButtonState,
    glyph: Option<Icon>, label: &str, primary: bool)
{
    let (w, h) = size(area);
    let center = (area.left as f32 + w as f32 * 0.5, area.top as f32 + h as f32 * 0.5);
    let text_top = area.top - font.cap_offset(h).round() as i32;
    if let Some(glyph) = glyph {
        let (ink, glyph_ink, _press) = state.draw_text_button(dc, area, dpi, theme, primary);
        let pad = scale(10, dpi);
        let gap = scale(6, dpi);
        let base = scale_half(29, dpi);
        let max_text = (w - 2 * pad - base - gap).max(0);
        let label_w = font.text_width_in(dc, label).min(max_text);
        let start_x = area.left + (w - (base + gap + label_w)) / 2;
        let text_x = start_x + base + gap;
        super::skin::icon_centered(dc, glyph, (start_x as f32 + base as f32 * 0.5, center.1), base, glyph_ink);
        text(dc, font, rect(text_x, text_top, (area.right - pad - text_x).max(0), h), color(ink), label);
    } else {
        let (ink, _, _press) = state.draw_text_button(dc, area, dpi, theme, primary);
        draw_text(dc, font, rect(area.left, text_top, w, h), color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
}

pub(super) fn draw_row_button(dc: HDC, area: RECT, font: &Font, dpi: u32, theme: Theme, labels: &RowText<'_>,
    enabled: bool, label: &str)
{
    let (_, pressed) = labels.action_feedback();
    let pose = (!theme.contrast).then(|| labels.button_pose(enabled));
    let _press = PressScope::new(dc, area, theme, pose.map_or(0.0, ButtonPose::press), PRESS_BUTTON);
    if let Some(shadow) = ButtonShadow::new(theme, false, enabled && pressed, !enabled) {
        shadow.draw(dc, area, dpi, theme);
    }
    let h = size(area).1;
    let radius = (h * 29 + 50) / 100;
    let press = if let Some(pose) = pose {
        if let Some(canvas) = Canvas::new(dc) {
            canvas.text_button_pose(area, dpi, theme, Tone::Secondary, pose);
        }
        pose.press()
    } else {
        if let Some(canvas) = Canvas::new(dc) {
            let (hot, pressed) = labels.action_feedback();
            let fill = if enabled && pressed { theme.pressed } else if enabled && hot { theme.hover } else { theme.card };
            canvas.rounded(area, radius, fill, theme.border);
        }
        0.0
    };
    let ink = if enabled || theme.contrast { pressed_ink(theme.text, theme.muted, press) } else { theme.muted };
    draw_text(dc, font, area, color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

pub(super) fn draw_row_icon_button(dc: HDC, area: RECT, dpi: u32, theme: Theme, glyph: Icon,
    danger: bool, enabled: bool, (hover, press): (f32, f32))
{
    let _press = PressScope::new(dc, area, theme, press, PRESS_ICON);
    let (w, h) = size(area);
    if let Some(canvas) = Canvas::new(dc) {
        if theme.contrast {
            if hover > 0.5 || press > 0.5 { canvas.rounded(area, scale(8, dpi), theme.card, theme.border); }
        } else {
            let (hover_fill, press_fill, edge) = if danger {
                (theme.mix(0x16d70015, 0x22ff453a), alpha(theme.danger, 56),
                    faded_ink(theme.border, motion::level(hover.max(press))))
            } else {
                (theme.hover, theme.pressed, 0)
            };
            let fill = motion::mix_color(faded_ink(hover_fill, motion::level(hover)), press_fill, press);
            if fill >> 24 != 0 || edge >> 24 != 0 {
                canvas.rounded(area, scale(8, dpi), fill, edge);
            }
        }
    }
    let edge = scale(16, dpi).max(1);
    let ink = if danger {
        if enabled || theme.contrast { theme.danger } else { alpha(theme.danger, 89) }
    } else if !enabled && !theme.contrast {
        alpha(theme.muted, 89)
    } else {
        pressed_ink(motion::mix_color(theme.muted, theme.text, hover.max(press)), theme.muted, press)
    };
    icon(dc, glyph, area.left + (w - edge) / 2, area.top + (h - edge) / 2, edge, ink);
}

pub(super) fn draw_refresh_button(item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme) {
    let state = ButtonState::read(item);
    draw_action_button(item.hDC, item.rcItem, &fonts.button, fonts.dpi, theme, &state,
        Some(Icon::Refresh), i18n::get_ref("btn.refresh"), false);
}

pub(super) fn draw_status_marquee(ctx: PaintCtx<'_>, slot: u32, damage: RECT, area: RECT, font: &Font, text: &str, motion: &RefCell<RowMarquees>) {
    if overlaps(damage, area) {
        let active = (!ctx.theme.quiet && !ctx.theme.contrast).then_some(motion);
        let roll = super::textmotion::Rolling::page(slot, area, active.is_some());
        if !super::textmotion::draw(ctx.dc, roll, font, area, ctx.theme.text, text, super::textmotion::line()) {
            RowText::new(0, false, ctx.dpi(), active).draw(Title, ctx.dc, font, area, color(ctx.theme.text), text);
        }
    }
}

pub(super) fn touches_area(area: RECT, target: RECT, dpi: u32) -> bool {
    let pad = scale(2, dpi).max(2);
    let (w, h) = size(target);
    overlaps(area, rect(target.left - pad, target.top - pad, w + pad * 2, h + pad * 2))
}

type RowHit = fn(HWND, usize, RECT, u32, i32, i32) -> u8;

#[derive(Clone, Copy)]
struct RowPress {
    row: usize,
    action: u8,
    double: bool,
}

const SCROLL_TIMER: usize = 0x71c1;

pub(super) struct RowSwitchPaint {
    list: HWND,
    action: u8,
    hovered: Option<u8>,
    pressed: Option<u8>,
}

impl RowSwitchPaint {
    pub fn feedback(&self) -> (bool, bool) { self.feedback_for(self.action) }

    pub fn feedback_for(&self, action: u8) -> (bool, bool) { (self.hovered == Some(action), self.pressed == Some(action)) }

    pub fn list(&self) -> HWND { self.list }
}

pub(super) fn invalidate_row(hwnd: HWND, index: usize) {
    if let Some(area) = item_rect(hwnd, index) { invalidate_area(hwnd, area); }
}
struct RowPointer {
    pressed: Cell<Option<(usize, u8)>>,
    owned_press: Cell<Option<RowPress>>,
    pointer: Cell<Option<(i32, i32)>>,
    redraw: Cell<bool>,
    variable: bool,
    scroll: RefCell<ListScroll>,
    hover: Cell<Option<usize>>,
    marquees: RefCell<RowMarquees>,
    switch_action: Cell<Option<u8>>,
    action_hover: Cell<Option<(usize, u8)>>,
    handler: Option<(u32, RowHit)>,
}

impl RowPointer {
    fn repaint_switch_press(&self, hwnd: HWND, press: Option<(usize, u8)>) {
        if let Some((index, _)) = press && self.switch_action.get().is_some()
            && let Some(area) = item_rect(hwnd, index)
        {
            invalidate_area(hwnd, area);
        }
    }

    fn pressed_action(&self, index: usize) -> Option<u8> {
        self.pressed.get().or_else(|| self.owned_press.get().map(|press| (press.row, press.action)))
            .filter(|&(row, _)| row == index).map(|(_, action)| action)
    }
    fn clear(&self, hwnd: HWND) {
        let stock = self.pressed.take();
        let owned = self.owned_press.take().map(|press| (press.row, press.action));
        self.pointer.set(None);
        self.action_hover.set(None);
        let animated = self.marquees.borrow().active();
        self.marquees.replace(RowMarquees::default());
        let left = self.hover.take();
        if let Some(index) = left { fade_hover(hwnd, index, 0.0); }
        if left.is_some() || animated { invalidate(hwnd); }
        self.repaint_switch_press(hwnd, stock.or(owned));
    }
}

pub(super) fn track_list_rows(hwnd: HWND, message: u32, action: RowHit) -> Result<()> {
    track_rows(hwnd, Some((message, action)))
}

pub(super) fn track_row_hover(hwnd: HWND) -> Result<()> { track_rows(hwnd, None) }

fn track_rows(hwnd: HWND, handler: Option<(u32, RowHit)>) -> Result<()> {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let state = Rc::into_raw(Rc::new(RowPointer {
        pressed: Cell::new(None), owned_press: Cell::new(None), pointer: Cell::new(None), redraw: Cell::new(true),
        variable: style & LBS_OWNERDRAWVARIABLE as u32 != 0, scroll: RefCell::default(),
        hover: Cell::new(None), marquees: RefCell::default(), handler,
        switch_action: Cell::new(None), action_hover: Cell::new(None),
    }));
    if unsafe { SetWindowSubclass(hwnd, Some(row_proc), 1, state as usize) }.as_bool() { Ok(()) }
    else { unsafe { drop(Rc::from_raw(state)); } Err(Error::from_hresult(E_FAIL)) }
}

fn with_row_pointer<T>(hwnd: HWND, read: impl FnOnce(Option<&RowPointer>) -> T) -> T {
    let mut data = 0;
    let tracked = unsafe { GetWindowSubclass(hwnd, Some(row_proc), 1, Some(&mut data)) }.as_bool();
    let state = (tracked && data != 0).then(|| unsafe {
        let ptr = data as *const RowPointer;
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    });
    read(state.as_deref())
}

pub(super) fn track_row_switches(hwnd: HWND, action: u8) {
    with_row_pointer(hwnd, |state| {
        if let Some(state) = state { state.switch_action.set(Some(action)); }
    });
}

pub(super) fn with_row_text<T>(item: &DRAWITEMSTRUCT, dpi: u32, animate: bool, draw: impl FnOnce(RowText<'_>) -> T) -> T {
    let index = item.itemID as usize;
    if item.CtlType != ODT_LISTBOX || item.itemID == u32::MAX { return draw(RowText::plain(dpi)); }
    with_row_pointer(item.hwndItem, |state| {
        let hovered = state.is_some_and(|state| state.hover.get() == Some(index));
        let motion = state.filter(|_| animate).map(|state| &state.marquees);
        let switches = state.and_then(|state| Some(RowSwitchPaint {
            list: item.hwndItem,
            action: state.switch_action.get()?,
            hovered: state.action_hover.get().filter(|&(row, _)| row == index).map(|(_, action)| action),
            pressed: state.pressed_action(index),
        }));
        draw(RowText::new(index, hovered, dpi, motion).in_list(item.hwndItem).with_switches(switches))
    })
}

pub(super) fn row_motion_active(hwnd: HWND) -> bool {
    let now = Instant::now();
    with_row_pointer(hwnd, |state| state.is_some_and(|state| {
        state.marquees.borrow().active() || state.scroll.borrow().moving(now)
    }))
}

pub(super) fn row_sprite_dynamic(item: &DRAWITEMSTRUCT) -> bool {
    let index = item.itemID as usize;
    with_row_pointer(item.hwndItem, |state| state.is_some_and(|state| {
        state.hover.get() == Some(index)
            || state.action_hover.get().is_some_and(|(row, _)| row == index)
            || state.pressed_action(index).is_some()
            || motion::row_tweening(item.hwndItem, index)
            || state.marquees.borrow().active_row(index)
    }))
}

pub(super) fn clear_row_motion(hwnd: HWND) {
    with_row_pointer(hwnd, |state| {
        if let Some(state) = state {
            state.clear(hwnd);
            let now = Instant::now();
            let mut scroll = state.scroll.borrow_mut();
            scroll.scroller.reset_pointer(now);
            scroll.scroller.settle(now);
            scroll.advance(hwnd, now);
            unsafe { let _ = KillTimer(Some(hwnd), SCROLL_TIMER); }
        }
    });
}

pub(super) fn animate_row_motion(hwnd: HWND, now: Instant) {
    with_row_pointer(hwnd, |state| {
        if let Some(state) = state {
            let moved = state.scroll.borrow_mut().advance(hwnd, now);
            if moved {
                state.pressed.set(None);
                state.owned_press.set(None);
                let row = state.pointer.get().and_then(|(x, y)| state.scroll.borrow().hit(x, y)).map(|(row, _)| row);
                hover_row(hwnd, state, row, now);
            }
            state.marquees.borrow_mut().advance(now, |index| {
                if let Some(area) = item_rect(hwnd, index) { invalidate_area(hwnd, area); }
            });
        }
    });
}

pub(super) fn row_scroll_offset(hwnd: HWND) -> Option<i64> {
    with_scroll(hwnd, |scroll| scroll.frame.offset)
}

pub(super) fn set_row_scroll_offset(hwnd: HWND, offset: i64) {
    let now = Instant::now();
    with_row_pointer(hwnd, |state| {
        let Some(state) = state.filter(|state| measure_rows(hwnd, state, now)) else { return; };
        let mut scroll = state.scroll.borrow_mut();
        let Some(view) = scroll.view() else { return; };
        scroll.scroller.jump(offset, view, now);
        scroll.advance(hwnd, now);
    });
}

fn with_scroll<T>(hwnd: HWND, f: impl FnOnce(&ListScroll) -> T) -> Option<T> {
    with_row_pointer(hwnd, |state| {
        let scroll = state?.scroll.try_borrow().ok()?;
        scroll.view()?;
        Some(f(&scroll))
    })
}

pub(super) fn item_rect(hwnd: HWND, index: usize) -> Option<RECT> {
    if let Some(area) = with_scroll(hwnd, |scroll| scroll.area(index)) { return area; }
    let mut area = RECT::default();
    let loaded = send(hwnd, LB_GETITEMRECT, index, (&mut area as *mut RECT) as isize);
    (loaded != LB_ERR as isize).then_some(area)
}

pub(super) fn update_layered(hwnd: HWND, surface: &Surface, (cx, cy): (i32, i32), alpha: u8) -> Option<()> {
    let extent = SIZE { cx, cy };
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
    unsafe {
        UpdateLayeredWindow(hwnd, None, None, Some(&extent), Some(surface.dc), Some(&POINT::default()),
            COLORREF(0), Some(&blend), ULW_ALPHA).ok()
    }
}

pub(super) fn update_layered_at(hwnd: HWND, surface: &Surface, pos: POINT, (cx, cy): (i32, i32), alpha: u8) -> Option<()> {
    let extent = SIZE { cx, cy };
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
    unsafe {
        UpdateLayeredWindow(hwnd, None, Some(&pos), Some(&extent), Some(surface.dc), Some(&POINT::default()),
            COLORREF(0), Some(&blend), ULW_ALPHA).ok()
    }
}

pub(super) fn row_from_screen(hwnd: HWND, mut point: POINT) -> Option<usize> {
    if !unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() { return None; }
    let (x, y) = (i16::try_from(point.x).ok()?, i16::try_from(point.y).ok()?);
    let at = usize::from(x as u16) | (usize::from(y as u16) << 16);
    row_at(hwnd, LPARAM(at as isize)).map(|(index, ..)| index)
}

pub(super) fn release_capture(hwnd: HWND) {
    if unsafe { GetCapture() } == hwnd { unsafe { let _ = ReleaseCapture(); } }
}

fn kill_scroll_timer(hwnd: HWND) {
    unsafe { let _ = KillTimer(Some(hwnd), SCROLL_TIMER); }
}

fn row_at(hwnd: HWND, location: LPARAM) -> Option<(usize, RECT, i32, i32)> {
    let (x, y) = lp_xy(location);
    if let Some(hit) = with_scroll(hwnd, |scroll| scroll.hit(x, y)) {
        return hit.map(|(index, area)| (index, area, x, y));
    }
    let item = send(hwnd, LB_ITEMFROMPOINT, 0, location.0) as usize;
    if high(item) != 0 { return None; }
    let index = usize::from(low(item));
    let area = item_rect(hwnd, index)?;
    contains(area, x, y).then_some((index, area, x, y))
}

unsafe extern "system" fn row_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, data: usize) -> LRESULT {
    let ptr = data as *const RowPointer;
    if msg == WM_NCDESTROY {
        unsafe {
            let _ = KillTimer(Some(hwnd), SCROLL_TIMER);
            let _ = RemoveWindowSubclass(hwnd, Some(row_proc), id);
            drop(Rc::from_raw(ptr));
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
    }
    let state = unsafe {
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    };
    super::guard_window(msg, || scroll_message(hwnd, msg, wp, lp, &state)
        .unwrap_or_else(|| stock_row_message(hwnd, msg, wp, lp, &state)))
}

fn stock_row_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, state: &RowPointer) -> LRESULT {
    if msg == WM_ERASEBKGND { return LRESULT(1); }
    let hit = || {
        state.handler?;
        let (index, area, x, y) = row_at(hwnd, lp)?;
        Some((index, action_at(hwnd, state, index, area, x, y, window_dpi(hwnd))))
    };
    if matches!(msg, WM_VSCROLL | WM_HSCROLL) {
        super::with_app(|app| app.settle_row_input(hwnd));
    }
    if matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
        let press = hit();
        state.repaint_switch_press(hwnd, state.pressed.replace(press));
        state.repaint_switch_press(hwnd, press);
    }
    if matches!(msg, WM_CANCELMODE | WM_CAPTURECHANGED) {
        state.repaint_switch_press(hwnd, state.pressed.take());
    }
    if matches!(msg, WM_VSCROLL | WM_HSCROLL | WM_MOUSEWHEEL | WM_MOUSEHWHEEL) { state.clear(hwnd); }
    if matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE) {
        let hit = (msg == WM_MOUSEMOVE).then(|| row_at(hwnd, lp)).flatten();
        state.pointer.set(hit.map(|(_, _, x, y)| (x, y)));
        hover_row(hwnd, state, hit.map(|(row, ..)| row), Instant::now());
    }
    let click = if msg == WM_LBUTTONUP {
        let down = state.pressed.take();
        state.repaint_switch_press(hwnd, down);
        down.filter(|down| Some(*down) == hit())
    } else { None };
    let top = (msg == WM_KEYDOWN).then(|| send(hwnd, LB_GETTOPINDEX, 0, 0));
    let sel = matches!(msg, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_KEYDOWN | WM_CHAR).then(|| send(hwnd, LB_GETCURSEL, 0, 0));
    let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    if top.is_some_and(|before| send(hwnd, LB_GETTOPINDEX, 0, 0) != before) { clear_row_motion(hwnd); }
    if sel.is_some_and(|before| send(hwnd, LB_GETCURSEL, 0, 0) != before) { invalidate(hwnd); }
    if let Some((row, action)) = click { send_row_action(hwnd, state, row, action); }
    result
}

fn measure_rows(hwnd: HWND, state: &RowPointer, now: Instant) -> bool {
    state.redraw.get() && state.scroll.borrow_mut().measure(hwnd, state.variable, window_dpi(hwnd), now)
}

fn scroll_animations() -> bool {
    super::with_app(|app| app.animates()).unwrap_or(false)
}

fn hide_scrollbar_later(hwnd: HWND) {
    super::arm_timer(hwnd, SCROLL_TIMER, HIDE_AFTER);
}

pub(super) fn track_leave(hwnd: HWND) -> bool {
    let mut event = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE,
        hwndTrack: hwnd, dwHoverTime: 0 };
    unsafe { TrackMouseEvent(&mut event) }.is_ok()
}

fn hover_row(hwnd: HWND, state: &RowPointer, next: Option<usize>, now: Instant) {
    let previous = state.hover.replace(next);
    let action = next.and_then(|index| {
        state.switch_action.get()?;
        let (x, y) = state.pointer.get()?;
        let area = item_rect(hwnd, index)?;
        let dpi = window_dpi(hwnd);
        let action = action_at(hwnd, state, index, area, x, y, dpi);
        (action != 0).then_some((index, action))
    });
    let old_action = state.action_hover.replace(action);
    if previous == next && old_action == action { return; }
    if previous != next {
        state.marquees.borrow_mut().hover(next, now);
        if let Some(index) = previous { fade_hover(hwnd, index, 0.0); }
    }
    if previous.is_none() && next.is_some() { track_leave(hwnd); }
    for index in [previous, next.filter(|next| Some(*next) != previous)].into_iter().flatten() {
        if let Some(area) = item_rect(hwnd, index) { invalidate_area(hwnd, area); }
    }
}

fn action_at(hwnd: HWND, state: &RowPointer, index: usize, area: RECT, x: i32, y: i32, dpi: u32) -> u8 {
    let Some((_, action)) = state.handler else { return 0; };
    let y = super::with_app(|app| app.row_input_y(hwnd, index, y, dpi)).unwrap_or(Some(y));
    y.filter(|&y| contains(area, x, y)).map_or(0, |y| action(hwnd, index, area, dpi, x, y))
}

fn send_parent(hwnd: HWND, msg: u32, wp: usize, lp: isize) {
    if let Ok(parent) = unsafe { GetParent(hwnd) } { send(parent, msg, wp, lp); }
}

fn send_row_action(hwnd: HWND, state: &RowPointer, row: usize, action: u8) {
    if action != 0 && let Some((message, _)) = state.handler {
        let control = unsafe { GetDlgCtrlID(hwnd) } as u16;
        send_parent(hwnd, message, row, (usize::from(action) << 16 | usize::from(control)) as isize);
    }
}

fn send_list_notice(hwnd: HWND, code: u32) {
    let control = unsafe { GetDlgCtrlID(hwnd) } as u16;
    send_parent(hwnd, WM_COMMAND, (code as usize) << 16 | usize::from(control), hwnd.0 as isize);
}

pub(super) fn scrolled_draw(item: &DRAWITEMSTRUCT) -> bool {
    item.CtlType == ODT_LISTBOX && with_row_pointer(item.hwndItem, |state| {
        state.is_some_and(|state| state.scroll.try_borrow().is_ok_and(|scroll| scroll.has_surface()))
    })
}

fn sync_native_top(hwnd: HWND, state: &RowPointer) {
    let candidate = {
        let mut scroll = state.scroll.borrow_mut();
        let top = scroll.top();
        if top == scroll.synced { None } else {
            scroll.synced = top;
            top
        }
    };
    if let Some(top) = candidate {
        unsafe {
            DefSubclassProc(hwnd, WM_SETREDRAW, WPARAM(0), LPARAM(0));
            DefSubclassProc(hwnd, LB_SETTOPINDEX, WPARAM(top), LPARAM(0));
            DefSubclassProc(hwnd, WM_SETREDRAW, WPARAM(1), LPARAM(0));
        }
    }
}

fn paint_rows(hwnd: HWND, state: &RowPointer, scrollable: bool) {
    if scrollable && !state.scroll.borrow().moving(Instant::now()) {
        sync_native_top(hwnd, state);
    }
    let mut paint = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(hwnd, &mut paint) };
    if !dc.is_invalid() {
        let scroll = state.scroll.borrow();
        if let Some(items) = &scroll.items {
            let area = paint.rcPaint;
            let id = unsafe { GetDlgCtrlID(hwnd) } as u32;
            let enabled = unsafe { IsWindowEnabled(hwnd) }.as_bool();
            let focused = unsafe { GetFocus() } == hwnd && keyboard_cues();
            let selected = usize::try_from(send(hwnd, LB_GETCURSEL, 0, 0)).ok();
            let state_bits = if enabled { 0 } else { ODS_DISABLED.0 };
            let offset = if scrollable { scroll.frame.offset } else { 0 };
            let target = if scrollable { super::ItemPaint::ScrolledList } else { super::ItemPaint::BufferedList };
            super::with_app(|app| app.paint_control(Some(hwnd), dc, area, |dc| {
                let theme = app.theme();
                app.paint_row_background(hwnd, dc, area);
                let start = items.index_at(offset + i64::from(area.top.max(0))).unwrap_or(items.count());
                for index in start..items.count() {
                    let Some(bounds) = scroll.paint_area(index) else { break; };
                    if bounds.top >= area.bottom { break; }
                    let flags = if Some(index) == selected {
                        ODS_SELECTED.0 | if focused && enabled { ODS_FOCUS.0 } else { 0 }
                    } else { 0 };
                    app.draw_button(&DRAWITEMSTRUCT {
                        CtlType: ODT_LISTBOX, CtlID: id, itemID: index as u32, itemAction: ODA_DRAWENTIRE,
                        itemState: windows::Win32::UI::Controls::ODS_FLAGS(state_bits | flags),
                        hwndItem: hwnd, hDC: dc, rcItem: bounds, ..Default::default()
                    }, target);
                }
                if let Some(rows) = scroll.rows_nearby() { app.row_buffer.keep_sprites(id, &rows); }
                if scrollable && let Some(thumb) = scroll.frame.thumb && let Some(canvas) = Canvas::new(dc) {
                    let ink = if theme.contrast { theme.text } else { theme.mix(0x7064748b, 0x7a8e98ab) };
                    canvas.pill_f(thumb.left, thumb.top, thumb.width, thumb.height, faded_ink(ink, thumb.opacity));
                }
                true
            }));
        }
    }
    unsafe { let _ = EndPaint(hwnd, &paint); }
}

fn scroll_pointer(hwnd: HWND, message: u32, location: LPARAM, state: &RowPointer, now: Instant) -> Option<LRESULT> {
    let view = state.scroll.borrow().view()?;
    let (x, y) = lp_xy(location);
    let over_track = view.has_thumb() && contains(view.track(), x, y);
    let animate = scroll_animations();
    match message {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            super::with_app(|app| app.settle_row_input(hwnd));
            if state.scroll.borrow_mut().scroller.press(view, x, y, now, animate) {
                state.clear(hwnd);
                kill_scroll_timer(hwnd);
                track_leave(hwnd);
                unsafe { SetCapture(hwnd); }
                if unsafe { GetCapture() } != hwnd {
                    state.scroll.borrow_mut().scroller.release(over_track, now, animate);
                    hide_scrollbar_later(hwnd);
                }
                state.scroll.borrow_mut().advance(hwnd, now);
            } else {
                state.owned_press.set(None);
                let mut scroll = state.scroll.borrow_mut();
                let visible = scroll.frame.offset;
                scroll.scroller.jump(visible, view, now);
                drop(scroll);
                if let Some((row, area, ..)) = row_at(hwnd, location) {
                    let action = action_at(hwnd, state, row, area, x, y, view.dpi);
                    let different = send(hwnd, LB_GETCURSEL, 0, 0) != row as isize;
                    if different { unsafe { DefSubclassProc(hwnd, LB_SETCURSEL, WPARAM(row), LPARAM(0)); } }
                    unsafe {
                        let _ = SetFocus(Some(hwnd));
                        SetCapture(hwnd);
                    }
                    if unsafe { GetCapture() } == hwnd {
                        state.owned_press.set(Some(RowPress { row, action, double: message == WM_LBUTTONDBLCLK }));
                    }
                    invalidate(hwnd);
                    if different { send_list_notice(hwnd, LBN_SELCHANGE); }
                }
            }
        }
        WM_LBUTTONUP => {
            let dragging = state.scroll.borrow_mut().scroller.release(over_track, now, animate);
            let press = state.owned_press.take();
            state.repaint_switch_press(hwnd, press.as_ref().map(|press| (press.row, press.action)));
            if dragging || press.is_some() {
                release_capture(hwnd);
                if dragging {
                    hide_scrollbar_later(hwnd);
                    state.scroll.borrow_mut().advance(hwnd, now);
                } else if let Some(press) = press && let Some((row, area, ..)) = row_at(hwnd, location) && press.row == row {
                    let action = action_at(hwnd, state, row, area, x, y, view.dpi);
                    if press.double { send_list_notice(hwnd, LBN_DBLCLK); }
                    if press.action == action { send_row_action(hwnd, state, row, action); }
                }
            }
        }
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let dragging = {
                let mut scroll = state.scroll.borrow_mut();
                scroll.scroller.hover(message == WM_MOUSEMOVE && over_track, now, animate);
                if message == WM_MOUSEMOVE && scroll.scroller.dragging() { scroll.scroller.drag(view, y, now); }
                let dragging = scroll.scroller.dragging();
                if scroll.advance(hwnd, now) { state.owned_press.set(None); }
                dragging
            };
            let pointer = (message == WM_MOUSEMOVE).then_some((x, y));
            if state.pointer.replace(pointer).is_none() && pointer.is_some() { track_leave(hwnd); }
            let row = if message == WM_MOUSEMOVE && !dragging { row_at(hwnd, location).map(|(row, ..)| row) } else { None };
            hover_row(hwnd, state, row, now);
        }
        _ => return None,
    }
    Some(LRESULT(0))
}

fn scroll_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, state: &RowPointer) -> Option<LRESULT> {
    if msg == LB_GETTOPINDEX {
        return state.scroll.try_borrow().ok().and_then(|scroll| scroll.view().and_then(|_| scroll.top())).map(|top| LRESULT(top as isize));
    }
    if matches!(msg, LB_GETCOUNT | LB_GETITEMHEIGHT | LB_GETCURSEL | LB_GETITEMRECT | LB_ITEMFROMPOINT) { return None; }
    let now = Instant::now();
    if msg == WM_SETREDRAW {
        state.redraw.set(wp.0 != 0);
        let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
        if wp.0 != 0 {
            let _ = measure_rows(hwnd, state, now);
            if state.scroll.borrow().has_surface() { invalidate(hwnd); }
        }
        return Some(result);
    }
    if matches!(msg, LB_ADDSTRING | LB_DELETESTRING | LB_INSERTSTRING | LB_RESETCONTENT | LB_SETITEMHEIGHT | LB_SETCOUNT) {
        if msg != LB_SETITEMHEIGHT { motion::forget(hwnd); }
        if msg == LB_RESETCONTENT {
            state.clear(hwnd);
            kill_scroll_timer(hwnd);
            release_capture(hwnd);
        }
        if msg == LB_SETITEMHEIGHT {
            state.scroll.borrow_mut().resized_items(now);
        } else {
            state.scroll.borrow_mut().invalidate_items(msg == LB_RESETCONTENT, now);
        }
        return Some(unsafe { DefSubclassProc(hwnd, msg, wp, lp) });
    }
    if msg == LB_SETTOPINDEX {
        state.clear(hwnd);
        let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
        if result.0 != LB_ERR as isize {
            {
                let mut scroll = state.scroll.borrow_mut();
                scroll.anchor = Some(wp.0);
                scroll.synced = None;
            }
            if measure_rows(hwnd, state, now) { invalidate(hwnd); }
        }
        return Some(result);
    }
    if msg == WM_CAPTURECHANGED {
        state.repaint_switch_press(hwnd, state.owned_press.take().map(|press| (press.row, press.action)));
        let animate = scroll_animations();
        let mut scroll = state.scroll.borrow_mut();
        if scroll.scroller.release(false, now, animate) {
            hide_scrollbar_later(hwnd);
            scroll.advance(hwnd, now);
        }
        return None;
    }
    if matches!(msg, WM_SIZE | WM_DPICHANGED_AFTERPARENT) { state.scroll.borrow_mut().resized_view(); }
    if matches!(msg, WM_SIZE | WM_SHOWWINDOW | WM_CANCELMODE) || msg == WM_ENABLE && wp.0 == 0 {
        state.clear(hwnd);
        let mut scroll = state.scroll.borrow_mut();
        let dragging = scroll.scroller.release(false, now, false);
        if msg != WM_SIZE && !(msg == WM_SHOWWINDOW && wp.0 != 0) {
            scroll.scroller.reset_pointer(now);
            if let Some(view) = scroll.view() {
                let visible = scroll.frame.offset;
                scroll.scroller.jump(visible, view, now);
            }
            kill_scroll_timer(hwnd);
        }
        scroll.advance(hwnd, now);
        drop(scroll);
        if dragging { release_capture(hwnd); }
    }
    if msg == WM_TIMER && wp.0 == SCROLL_TIMER {
        kill_scroll_timer(hwnd);
        let animate = scroll_animations();
        let mut scroll = state.scroll.borrow_mut();
        scroll.scroller.idle(now, animate);
        scroll.advance(hwnd, now);
        return Some(LRESULT(0));
    }
    if matches!(msg, WM_SETFOCUS | WM_KILLFOCUS | WM_UPDATEUISTATE | WM_ENABLE) {
        if state.scroll.borrow().has_surface() { invalidate(hwnd); }
        return None;
    }
    if !matches!(msg, WM_PAINT | WM_ERASEBKGND | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_MOUSEWHEEL | WM_LBUTTONDOWN | WM_LBUTTONUP
        | WM_LBUTTONDBLCLK | WM_KEYDOWN | WM_CHAR | LB_SETCURSEL | WM_VSCROLL)
    {
        return None;
    }
    let scrollable = measure_rows(hwnd, state, now);
    if msg == LB_SETCURSEL || scrollable && matches!(msg, WM_KEYDOWN | WM_CHAR | WM_VSCROLL) {
        if scrollable { sync_native_top(hwnd, state); }
        let before = send(hwnd, LB_GETCURSEL, 0, 0);
        let native_top = || unsafe { DefSubclassProc(hwnd, LB_GETTOPINDEX, WPARAM(0), LPARAM(0)) }.0;
        let previous_top = scrollable.then(native_top);
        let result = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
        let selected = send(hwnd, LB_GETCURSEL, 0, 0);
        let top_changed = previous_top.is_some_and(|top| top != native_top());
        if !state.redraw.get() && msg == LB_SETCURSEL {
            state.scroll.borrow_mut().anchor = None;
        }
        if scrollable && msg != WM_VSCROLL {
            let mut scroll = state.scroll.borrow_mut();
            if let Ok(index) = usize::try_from(selected) {
                let visible = scroll.area(index).is_some_and(|area| area.bottom > 0 && area.top < scroll.view().unwrap().height);
                if selected != before || top_changed || msg == LB_SETCURSEL && !visible {
                    scroll.reveal(index, now);
                    if scroll.advance(hwnd, now) { state.clear(hwnd); }
                }
            }
            if top_changed { scroll.synced = None; }
            if selected != before || top_changed { invalidate(hwnd); }
        } else if scrollable {
            let top = native_top();
            state.scroll.borrow_mut().anchor = usize::try_from(top).ok();
            measure_rows(hwnd, state, now);
            state.clear(hwnd);
            invalidate(hwnd);
        } else if msg == LB_SETCURSEL && selected != before && state.scroll.borrow().has_surface() {
            invalidate(hwnd);
        }
        return Some(result);
    }
    if !scrollable {
        if msg == WM_ERASEBKGND { return Some(LRESULT(1)); }
        if msg == WM_PAINT && state.scroll.borrow().has_surface() {
            paint_rows(hwnd, state, false);
            return Some(LRESULT(0));
        }
        return None;
    }
    match msg {
        WM_PAINT => {
            paint_rows(hwnd, state, true);
            Some(LRESULT(0))
        }
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_MOUSEWHEEL if high(wp.0) != 0 => {
            super::with_app(|app| app.settle_row_input(hwnd));
            state.pressed.set(None);
            state.owned_press.set(None);
            let animate = scroll_animations();
            let (x, y) = lp_xy(lp);
            let mut point = POINT { x, y };
            if unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() {
                state.pointer.set(Some((point.x, point.y)));
                track_leave(hwnd);
            }
            let mut scroll = state.scroll.borrow_mut();
            let view = scroll.view().unwrap();
            scroll.scroller.wheel(high(wp.0) as i16, view, now, animate);
            scroll.advance(hwnd, now);
            if !scroll.scroller.dragging() { hide_scrollbar_later(hwnd); }
            Some(LRESULT(0))
        }
        _ => scroll_pointer(hwnd, msg, lp, state, now),
    }
}

#[derive(Default)]
pub(super) struct ButtonState {
    pub disabled: bool,
    pub hot: bool,
    pub pressed: bool,
    pub focus: bool,
    hwnd: HWND,
}

impl ButtonState {
    pub fn read(item: &DRAWITEMSTRUCT) -> Self {
        let state = item.itemState;
        let has = |flag: windows::Win32::UI::Controls::ODS_FLAGS| state.0 & flag.0 != 0;
        let disabled = has(ODS_DISABLED);
        let mut point = POINT::default();
        let cursor_over = !item.hwndItem.is_invalid() && unsafe { GetCursorPos(&mut point) }.is_ok()
            && unsafe { WindowFromPoint(point) } == item.hwndItem;
        Self {
            disabled, hot: !disabled && (has(ODS_HOTLIGHT) || cursor_over),
            pressed: has(ODS_SELECTED), focus: has(ODS_FOCUS) && keyboard_cues(),
            hwnd: item.hwndItem,
        }
    }

    pub fn fill(&self, theme: Theme) -> u32 {
        if self.pressed { theme.pressed } else if self.hot { theme.hover } else { 0 }
    }

    pub(super) fn draw_switch(&self, canvas: &Canvas, area: RECT, dpi: u32, theme: Theme, on: bool) {
        let pose = SwitchPose::new(on, !self.disabled, self.hot, self.pressed,
            |channel, target, spec| motion::tween(self.hwnd, channel, target, spec));
        super::skin::draw_switch(canvas, area, dpi, theme, pose);
        self.focus(canvas, area, size(area).1 / 2, theme);
    }

    pub(super) fn draw_text_button(&self, dc: HDC, area: RECT, dpi: u32, theme: Theme, primary: bool) -> (u32, u32, PressScope) {
        self.draw_button_tone(dc, area, dpi, theme, if primary { Tone::Primary } else { Tone::Secondary }, true)
    }

    fn draw_sidebar_button(&self, dc: HDC, area: RECT, dpi: u32, theme: Theme) -> (u32, PressScope) {
        let (ink, _, press) = self.draw_button_tone(dc, area, dpi, theme, Tone::Sidebar, false);
        (ink, press)
    }

    fn draw_button_tone(&self, dc: HDC, area: RECT, dpi: u32, theme: Theme, tone: Tone, with_shadow: bool) -> (u32, u32, PressScope) {
        let primary = matches!(tone, Tone::Primary | Tone::Danger);
        let pose = (!theme.contrast).then(|| ButtonPose::new(!self.disabled, self.hot, self.pressed,
            |channel, target, spec| motion::tween(self.hwnd, channel, target, spec)));
        let press = pose.map_or(0.0, ButtonPose::press);
        let scope = PressScope::new(dc, area, theme, press, PRESS_BUTTON);
        let shadow = with_shadow.then(|| ButtonShadow::new(theme, primary, self.pressed, self.disabled)).flatten();
        if !self.hwnd.is_invalid() {
            change_button_shadow(self.hwnd, |current| shadow.and_then(|shadow| {
                current.map(|button| PlacedButtonShadow { shadow, dpi, ..button })
                    .or_else(|| PlacedButtonShadow::locate(self.hwnd, shadow, dpi))
            }));
        }
        if let Some(shadow) = shadow { shadow.draw(dc, area, dpi, theme); }
        let radius = (size(area).1 * 29 + 50) / 100;
        if let Some(canvas) = Canvas::new(dc) {
            if let Some(pose) = pose {
                canvas.text_button_pose(area, dpi, theme, tone, pose);
            } else {
                canvas.rounded(area, radius, theme.card, theme.border);
                canvas.rounded(area, radius, self.fill(theme), 0);
            }
            self.focus(&canvas, area, radius, theme);
        }
        let ink = if primary && !theme.contrast { pressed_ink(0xffffffff, theme.accent, 0.6 * press) } else { pressed_ink(theme.text, theme.muted, press) };
        let opacity: u8 = if self.disabled { 102 } else { 255 };
        if opacity < 255 && !theme.contrast {
            let (w, h) = size(area);
            let pixel = unsafe { windows::Win32::Graphics::Gdi::GetPixel(dc, area.left + w / 2, area.top + h / 2) };
            let glyph = (ink & 0x00ffffff) | (u32::from(opacity) << 24);
            let label = if pixel.0 == u32::MAX { theme.muted } else { Tint::new(glyph).apply(argb(pixel)) };
            (label, glyph, scope)
        } else {
            (ink, ink, scope)
        }
    }

    pub fn focus(&self, canvas: &Canvas, area: RECT, radius: i32, theme: Theme) {
        if self.focus { canvas.focus_ring(area, radius as f32, theme.focus); }
    }
}

fn caption_bounds(width: i32, dpi: u32) -> [RECT; 3] {
    let px = |n| scale(n, dpi);
    let (btn_w, btn_h, gap, right, top) = (px(34), px(26), px(4), px(10), px(6));
    std::array::from_fn(|index| {
        let from_right = right + (2 - index as i32) * (btn_w + gap) + btn_w;
        rect(width - from_right, top, btn_w, btn_h)
    })
}
#[derive(Clone, Copy, PartialEq)]
struct Bounds {
    nav: [RECT; 8],
    admin: RECT,
    elevate: RECT,
    tools: [RECT; 1],
    caption: [RECT; 3],
}

impl Bounds {
    fn new(layout: &Layout, admin: bool) -> Self {
        let dpi = layout.dpi;
        let px = |value| scale(value, dpi);
        let (left, width) = (px(12), px(super::skin::SIDEBAR_WIDTH - 24));
        let height = (i64::from(layout.height.max(0)) * 96 / i64::from(dpi.max(1))) as i32;
        let card_height = if admin { 44 } else { 86 };
        let card_top = (height - 54 - card_height).max(nav_top(Page::ALL.len() - 1) + NAV_ITEM + 12);
        let card_bottom = card_top + card_height;
        Self {
            nav: std::array::from_fn(|i| {
                let top = nav_top(i);
                rect(left, px(top), width, px(top + NAV_ITEM) - px(top))
            }),
            admin: rect(left, px(card_top), width, px(card_bottom) - px(card_top)),
            elevate: rect(px(24), px(card_bottom - 44), px(super::skin::SIDEBAR_WIDTH - 48), px(card_bottom - 12) - px(card_bottom - 44)),
            tools: [14].map(|x| rect(px(x), px(card_bottom + 10), px(32), px(32))),
            caption: caption_bounds(layout.width, dpi),
        }
    }

    fn column(&self) -> RECT {
        let (first, last) = (self.nav[0], self.nav[Page::ALL.len() - 1]);
        rect(first.left - 1, first.top - 1, size(first).0 + 2, last.bottom - first.top + 2)
    }
}

const NAV_TOP: i32 = 72;
const NAV_ITEM: i32 = 36;
const NAV_STEP: i32 = 38;
const NAV_BREAK: i32 = 19;
const NAV_GROUPS: [usize; 2] = [3, 6];
const PIP_CHANNEL: u32 = 0x5049;
pub(super) const BUSY_TIMER: usize = 0x4e42;
pub(super) const NAV_SETTLE_TIMER: usize = 0x4e43;
const BUSY_HOLD: Duration = Duration::from_millis(420);
const PIP_LEAD: Duration = Duration::from_millis(175);
const PIP_TRAIL: Duration = Duration::from_millis(285);
const PIP_DRIVE: SpringSpec = SpringSpec::new(340, 0.0);
const PIP_PRESS: f32 = 0.375;
const PRESS_DIM: f32 = 0.45;

fn pressed_ink(ink: u32, rest: u32, press: f32) -> u32 { motion::mix_color(ink, rest, PRESS_DIM * press.clamp(0.0, 1.0)) }

fn nav_top(index: usize) -> i32 {
    NAV_TOP + NAV_STEP * index as i32 + NAV_BREAK * NAV_GROUPS.iter().filter(|&&group| index >= group).count() as i32
}

fn pip_rest(area: RECT, dpi: u32) -> (f32, f32) {
    let length = 16.0 * dpi as f32 / 96.0;
    let top = area.top as f32 + (size(area).1 as f32 - length) * 0.5;
    (top, top + length)
}

fn pip_at(area: RECT, (top, bottom): (f32, f32), dpi: u32) -> RectF {
    RectF { X: area.left as f32 + 3.0 * dpi as f32 / 96.0, Y: top, Width: 3.0 * dpi as f32 / 96.0, Height: bottom - top }
}

pub(super) fn pip_ink(theme: Theme) -> (u32, u32) {
    if theme.contrast { (theme.text, theme.text) } else { theme.action_gradient() }
}

#[derive(Clone, Copy)]
struct PipSprings { top: Spring, bottom: Spring }

struct Texts {
    row: Font,
    title: Font,
    button: Font,
}

impl Texts {
    fn new(dpi: u32) -> Self {
        let strong = 600;
        Self {
            row: Font::new(scale_half(27, dpi), 400),
            title: Font::new(scale(15, dpi), 600),
            button: Font::new(scale(13, dpi), strong),
        }
    }
}

fn nav_damage(area: RECT, dpi: u32) -> RECT {
    let pad = scale(12, dpi) + 1;
    let (width, height) = size(area);
    rect(area.left - pad, area.top - pad, width + 2 * pad, height + 2 * pad)
}

#[derive(Clone, Copy, Default)]
struct NavPose { hover: f32, active: f32, press: f32, icon: f32, label: f32 }

impl NavPose {
    fn settled(selected: bool) -> Self {
        let on = if selected { 1.0 } else { 0.0 };
        Self { active: on, icon: on, label: on, ..Self::default() }
    }

    fn animate(hwnd: HWND, state: &ButtonState, selected: bool) -> Self {
        let on = |flag: bool| if flag { 1.0 } else { 0.0 };
        let (hot, pressed) = (!state.disabled && state.hot, !state.disabled && state.pressed);
        let rise = |channel, spec| motion::tween(hwnd, channel, on(selected), if selected { spec } else { SpringSpec::INSTANT });
        Self {
            hover: motion::tween(hwnd, 0, on(hot && !selected), SpringSpec::INTERACTIVE),
            active: rise(1, SpringSpec::SNAPPY),
            press: motion::tween(hwnd, 2, on(pressed), SpringSpec::press(pressed)),
            icon: rise(4, SpringSpec::INTERACTIVE),
            label: rise(5, SpringSpec::SMOOTH),
        }
    }

    fn peek(hwnd: HWND) -> Self {
        Self { active: motion::peek(hwnd, 1, 1.0), ..Self::settled(true) }
    }
}

thread_local! { static KEYBOARD_CUES: Cell<bool> = const { Cell::new(false) }; }

pub(super) fn keyboard_cues() -> bool { KEYBOARD_CUES.get() }

pub(super) fn set_keyboard_cues(on: bool) {
    if KEYBOARD_CUES.replace(on) == on { return; }
    let focus = unsafe { GetFocus() };
    if !focus.is_invalid() { invalidate(focus); }
}

fn draw_nav_marker(dc: HDC, area: RECT, damage: RECT, dpi: u32, theme: Theme, pose: NavPose, pip: Option<RectF>) {
    let (width, height) = size(area);
    if width <= 0 || height <= 0 || !overlaps(nav_damage(area, dpi), damage) { return; }
    let Some(canvas) = Canvas::new(dc) else { return; };
    if theme.contrast {
        if pose.active >= 0.5 { canvas.rounded(area, scale(9, dpi), theme.active, theme.border); }
    } else {
        for (ink, level) in [(theme.hover, pose.hover), (theme.active, pose.active), (theme.pressed, pose.press)] {
            if level > 0.001 { canvas.panel(area, 9.5, dpi, faded_ink(ink, motion::level(level)), 0); }
        }
    }
    if let Some(pip) = pip {
        let squash = if theme.contrast { 1.0 } else { 1.0 - PIP_PRESS * pose.press.clamp(0.0, 1.0) };
        let pip = RectF { Y: pip.Y + pip.Height * (1.0 - squash) * 0.5, Height: pip.Height * squash, ..pip };
        canvas.pip(pip, pip_ink(theme));
    }
}

fn draw_caption_glyph(canvas: &Canvas, area: RECT, dpi: u32, id: u16, maximized: bool, ink: u32) {
    let unit = dpi as f32 / 96.0;
    let stroke = (1.35 * unit).max(1.0);
    let half = stroke / 2.0;
    let (width, height) = size(area);
    let span = (9.0 * unit).round().max(2.0);
    let left = area.left as f32 + ((width as f32 - span) / 2.0).round();
    let top = area.top as f32 + ((height as f32 - span) / 2.0).round();
    let corner = 2.0 * unit;
    match id {
        MINIMIZE => {
            let y = top + (span / 2.0).round() + half;
            canvas.mark(&[(left, y), (left + span, y)], ink, stroke);
        }
        MAXIMIZE if maximized => {
            let front = (span * 0.78).round();
            let shift = span - front;
            canvas.outline(RectF { X: left + half, Y: top + shift + half, Width: front - stroke, Height: front - stroke }, corner, ink, stroke);
            canvas.mark(&[(left + shift + half, top + shift), (left + shift + half, top + half), (left + span - half, top + half),
                (left + span - half, top + front - half), (left + front, top + front - half)], ink, stroke);
        }
        MAXIMIZE => canvas.outline(RectF { X: left + half, Y: top + half, Width: span - stroke, Height: span - stroke }, corner, ink, stroke),
        _ => {
            canvas.mark(&[(left + 0.5, top + 0.5), (left + span - 0.5, top + span - 0.5)], ink, stroke);
            canvas.mark(&[(left + span - 0.5, top + 0.5), (left + 0.5, top + span - 0.5)], ink, stroke);
        }
    }
}
pub(super) struct Navigation {
    parent: HWND,
    nav: [HWND; 8],
    elevate: HWND,
    tools: [HWND; 1],
    caption: [HWND; 3],
    texts: Texts,
    current: Cell<Option<Page>>,
    bounds: Cell<Option<(Bounds, u32)>>,
    pip: Cell<Option<PipSprings>>,
    moves: Cell<u32>,
    busy: Cell<u8>,
    chosen: Cell<Option<Page>>,
    held: Cell<Option<Page>>,
}

impl Navigation {
    pub fn button(&self, target: HWND) -> bool {
        self.all_controls().any(|control| control == target)
    }

    fn all_controls(&self) -> impl Iterator<Item = HWND> {
        self.nav.into_iter().chain(self.tools).chain(self.caption).chain([self.elevate])
    }

    pub fn new(hwnd: HWND, dpi: u32) -> Result<Self> {
        let navigation = Self {
            parent: hwnd, nav: owner_buttons(hwnd, PAGE_FIRST)?, elevate: owner_button(hwnd, ELEVATE)?,
            tools: owner_buttons(hwnd, THEME)?, caption: owner_buttons(hwnd, MINIMIZE)?,
            texts: Texts::new(dpi), current: Cell::new(None), bounds: Cell::new(None), pip: Cell::new(None), moves: Cell::new(0), busy: Cell::new(0),
            chosen: Cell::new(None), held: Cell::new(None),
        };
        navigation.translate();
        Ok(navigation)
    }

    pub fn font(&mut self, dpi: u32) {
        self.texts = Texts::new(dpi);
    }

    pub fn translate(&self) {
        for (control, page) in self.nav.into_iter().zip(Page::ALL) { set_text(control, i18n::get_ref(page.label())); }
        set_text(self.elevate, i18n::get_ref("btn.admin"));
        set_text(self.tools[0], i18n::get_ref("native.prefs.dark"));
        for (button, label) in self.caption.into_iter().zip(["Minimize", "Maximize or restore", "Close"]) { set_text(button, label); }
        for control in self.all_controls() { invalidate(control); }
    }

    pub fn layout(&self, layout: &Layout, admin: bool) {
        let bounds = Bounds::new(layout, admin);
        if self.bounds.replace(Some((bounds, layout.dpi))).is_some_and(|(_, dpi)| dpi != layout.dpi) { self.pip.set(None); }
        self.drive_pip(bounds.column(), SpringSpec::INSTANT);
        for (control, area) in self.nav.into_iter().zip(bounds.nav)
            .chain(self.tools.into_iter().zip(bounds.tools)).chain(self.caption.into_iter().zip(bounds.caption))
            .chain([(self.elevate, bounds.elevate)])
        {
            move_control(control, area);
        }
    }

    pub fn show(&self, visible: bool, admin: bool) {
        for control in self.nav.into_iter().chain(self.tools).chain(self.caption) { show_control(control, visible); }
        show_control(self.elevate, visible && !admin);
    }

    pub fn draw_behind_modal(&self, dc: HDC, layout: &Layout, theme: Theme, admin: bool, maximized: bool, page: Page) {
        let bounds = Bounds::new(layout, admin);
        let state = ButtonState::default();
        let dpi = layout.dpi;
        let damage = rect(0, 0, layout.width, layout.height);
        for (id, area) in (PAGE_FIRST..THEME).zip(bounds.nav)
            .chain([THEME].into_iter().zip(bounds.tools))
            .chain((MINIMIZE..=CLOSE).zip(bounds.caption))
            .chain((!admin).then_some((ELEVATE, bounds.elevate))) {
            let item = DRAWITEMSTRUCT { CtlID: u32::from(id), hDC: dc, rcItem: area, ..Default::default() };
            if let Some(target) = Self::page(id) {
                let pose = NavPose::settled(target == page);
                draw_nav_marker(dc, area, damage, dpi, theme, pose, (target == page).then(|| pip_at(area, pip_rest(area, dpi), dpi)));
                self.draw_nav_content(&item, dpi, theme, &state, target, pose);
            } else {
                self.draw_button(&item, dpi, theme, page, maximized, &state);
            }
        }
    }

    pub fn page(id: u16) -> Option<Page> {
        Page::ALL.get(usize::from(id.checked_sub(PAGE_FIRST)?)).copied()
    }

    pub fn sync(&self, page: Page, idle: bool) {
        self.chosen.set(Some(page));
        self.point_at(self.held.get().unwrap_or(page));
        let enabled = !self.hold(idle);
        for control in self.nav.into_iter().chain(self.tools).chain([self.elevate]) {
            if !control.is_invalid() && unsafe { IsWindowEnabled(control) }.as_bool() != enabled {
                enable_control(control, enabled);
            }
        }
    }

    pub fn settle(&self) {
        if self.held.get().is_none() && let Some(page) = self.chosen.get() { self.point_at(page); }
    }

    fn hold_press(&self, target: Page, pressed: bool) {
        if pressed {
            if self.held.replace(Some(target)) != Some(target) { self.point_at(target); }
        } else if self.held.get() == Some(target) {
            self.held.set(None);
            if !super::arm_timer(self.parent, NAV_SETTLE_TIMER, Duration::from_millis(u64::from(USER_TIMER_MINIMUM))) { self.settle(); }
        }
    }

    fn point_at(&self, page: Page) {
        let old = self.current.replace(Some(page));
        if old != Some(page) {
            let index = |page| Page::ALL.iter().position(|&item| item == page);
            if let (Some(from), Some(to), Some((bounds, dpi))) = (old.and_then(index), index(page), self.bounds.get()) && motion::enabled() {
                let now = Instant::now();
                let rest = pip_rest(bounds.nav[to], dpi);
                let start = pip_rest(bounds.nav[from], dpi);
                let moving = self.pip.get().is_some_and(|p| p.top.active(now).is_some() || p.bottom.active(now).is_some());
                let (from_top, from_bottom) = self.pip.get().map_or(
                    ((f64::from(start.0), 0.0), (f64::from(start.1), 0.0)),
                    |p| (p.top.sample_to_rest(now), p.bottom.sample_to_rest(now)),
                );
                let (top_spec, bottom_spec) = if rest.0 > start.0 {
                    ((PIP_TRAIL, 0.04), (PIP_LEAD, 0.06))
                } else {
                    ((PIP_LEAD, 0.06), (PIP_TRAIL, 0.04))
                };
                self.pip.set(Some(PipSprings {
                    top: Spring::new(now, from_top, f64::from(rest.0), top_spec.0).with_bounce(top_spec.1).with_epsilon(0.20),
                    bottom: Spring::new(now, from_bottom, f64::from(rest.1), bottom_spec.0).with_bounce(bottom_spec.1).with_epsilon(0.20),
                }));
                self.moves.set(self.moves.get().wrapping_add(1));
                let column = bounds.column();
                let lane = if moving { column }
                    else { RECT { top: bounds.nav[from.min(to)].top - 1, bottom: bounds.nav[from.max(to)].bottom + 1, ..column } };
                self.drive_pip(lane, PIP_DRIVE);
            }
            if let Some((bounds, dpi)) = self.bounds.get() && !self.parent.is_invalid() {
                for (index, &candidate) in Page::ALL.iter().enumerate() {
                    if Some(candidate) == old || candidate == page {
                        invalidate_area(self.parent, nav_damage(bounds.nav[index], dpi));
                    }
                }
            }
            for (button, candidate) in self.nav.into_iter().zip(Page::ALL) {
                if !button.is_invalid() && (Some(candidate) == old || candidate == page) { invalidate(button); }
            }
        }
    }

    fn hold(&self, idle: bool) -> bool {
        match (idle, self.busy.get()) {
            (true, state) => {
                self.busy.set(0);
                if state == 1 { unsafe { let _ = KillTimer(Some(self.parent), BUSY_TIMER); } }
                false
            }
            (false, 0) => {
                let waiting = !self.parent.is_invalid() && super::arm_timer(self.parent, BUSY_TIMER, BUSY_HOLD);
                self.busy.set(if waiting { 1 } else { 2 });
                !waiting
            }
            (false, state) => state == 2,
        }
    }

    pub fn hold_elapsed(&self) -> bool {
        unsafe { let _ = KillTimer(Some(self.parent), BUSY_TIMER); }
        if self.busy.get() != 1 { return false; }
        self.busy.set(2);
        true
    }

    pub fn refresh_caption(&self) {
        for control in self.caption { invalidate(control); }
    }

    fn drive_pip(&self, area: RECT, spec: SpringSpec) {
        if self.parent.is_invalid() { return; }
        motion::tween_area(self.parent, PIP_CHANNEL, (self.parent, area), self.moves.get() as f32, spec);
    }

    fn pip_span(&self, bounds: &Bounds, dpi: u32) -> Option<(f32, f32)> {
        let page = self.current.get()?;
        let rest = pip_rest(bounds.nav[Page::ALL.iter().position(|&item| item == page)?], dpi);
        if motion::is_calm() { self.pip.set(None); }
        let Some(step) = self.pip.get() else { return Some(rest); };
        let now = Instant::now();
        if step.top.active(now).is_none() && step.bottom.active(now).is_none() {
            self.pip.set(None);
            return Some(rest);
        }
        Some((step.top.sample_to_rest(now).0 as f32, step.bottom.sample_to_rest(now).0 as f32))
    }

    fn pip_in(&self, index: usize, area: RECT) -> Option<RectF> {
        let (bounds, dpi) = self.bounds.get()?;
        let (top, bottom) = self.pip_span(&bounds, dpi)?;
        let item = bounds.nav[index];
        if bottom <= item.top as f32 || top >= item.bottom as f32 { return None; }
        let shift = (area.left - item.left, area.top - item.top);
        Some(pip_at(rect(item.left + shift.0, 0, 0, 0), (top + shift.1 as f32, bottom + shift.1 as f32), dpi))
    }

    pub fn draw_selection(&self, dc: HDC, damage: RECT, theme: Theme) {
        let Some((bounds, dpi)) = self.bounds.get() else { return; };
        if let Some(page) = self.current.get() {
            let index = Page::ALL.iter().position(|&item| item == page).unwrap();
            draw_nav_marker(dc, bounds.nav[index], damage, dpi, theme, NavPose::peek(self.nav[index]), None);
        }
        if overlaps(bounds.column(), damage) && let Some(span) = self.pip_span(&bounds, dpi) && let Some(canvas) = Canvas::new(dc) {
            canvas.pip(pip_at(bounds.nav[0], span, dpi), pip_ink(theme));
        }
    }

    pub fn draw(&self, dc: HDC, layout: &Layout, theme: Theme, admin: bool, logo: HICON) {
        let bounds = Bounds::new(layout, admin);
        let px = |value| scale(value, layout.dpi);
        let card = bounds.admin;
        if let Some(canvas) = Canvas::new(dc) {
            if theme.contrast { canvas.rounded(card, px(12), theme.card, theme.border); }
            else { canvas.panel(card, 12.0, layout.dpi, theme.mix(0x58ffffff, 0x10ffffff), theme.mix(0x180f172a, 0x1effffff)); }
            let first = bounds.nav[0];
            for group in NAV_GROUPS {
                let y = bounds.nav[group].top - px(11);
                canvas.fill(rect(first.left + px(10), y, size(first).0 - px(20), px(1).max(1)), theme.separator);
            }
        }
        if !super::skin::brand_logo(dc, layout.dpi) && !logo.is_invalid() {
            unsafe { let _ = DrawIconEx(dc, px(20), px(18), logo, px(34), px(34), 0, None, DI_NORMAL); }
        }
        let logo_center = px(18) as f32 + 17.0 * layout.dpi as f32 / 96.0 + 0.5;
        let title_top = (logo_center - px(34) as f32 * 0.5 - self.texts.title.cap_offset(px(34))).round() as i32;
        text(dc, &self.texts.title, rect(px(64), title_top, px(super::skin::SIDEBAR_WIDTH - 76), px(34)), color(theme.text), "Wisping");
        let y = card.top + px(12);
        let label = i18n::get_ref(if admin { "admin.yes" } else { "admin.no" });
        let (glyph, gap, edge) = (px(15), px(8), px(12));
        let centered = card.left + (size(card).0 - self.texts.button.text_width(label)) / 2;
        let label_left = centered.max(card.left + edge + glyph + gap);
        let glyph_top = y + (px(20) - glyph) / 2;
        icon(dc, if admin { Icon::Shield } else { Icon::Warning }, label_left - gap - glyph, glyph_top, glyph, if admin { theme.ok } else { theme.warn });
        let label_top = self.texts.button.cap_top(glyph_top as f32 + glyph as f32 * 0.5, px(20));
        text(dc, &self.texts.button, rect(label_left, label_top, (card.right - edge - label_left).max(0), px(20)), color(theme.text), label);
    }

    fn draw_nav_content(&self, item: &DRAWITEMSTRUCT, dpi: u32, theme: Theme, state: &ButtonState, page: Page, pose: NavPose) {
        let area = item.rcItem;
        let dc = item.hDC;
        let px = |value| scale(value, dpi);
        let (width, height) = size(area);
        let (hot, pressed) = (!state.disabled && state.hot, !state.disabled && state.pressed);
        let filled = theme.contrast && (pressed || hot && pose.active < 0.5);
        if (filled || state.focus) && let Some(canvas) = Canvas::new(dc) {
            if filled { canvas.rounded(area, px(8), state.fill(theme), 0); }
            state.focus(&canvas, area, px(8), theme);
        }
        let lit = motion::mix_color(motion::mix_color(theme.muted, theme.text, pose.hover.clamp(0.0, 1.0)), theme.accent, pose.icon);
        let icon_ink = if theme.contrast { lit } else { pressed_ink(lit, theme.muted, pose.press) };
        let text_ink = if state.disabled { theme.muted } else {
            let base = motion::mix_color(motion::mix_color(theme.muted, theme.text, pose.hover.clamp(0.0, 1.0)), theme.text, pose.label);
            if theme.contrast { base } else { pressed_ink(base, theme.muted, pose.press) }
        };
        let index = usize::from(item.CtlID as u16 - PAGE_FIRST);
        let unit = dpi as f32 / 96.0;
        let slot = px(17);
        let icon_cx = area.left as f32 + (px(20) - px(12)) as f32 + 17.0 * unit;
        let icon_center = (icon_cx, area.top as f32 + height as f32 * 0.5);
        super::skin::icon_centered(dc, PAGE_ICONS[index], icon_center, slot, icon_ink);
        let icon_left = (icon_cx - slot as f32 * 0.5).round();
        let pip_right = area.left as f32 + 6.0 * unit;
        let text_left = (icon_left + slot as f32 + (icon_left - pip_right)).round() as i32;
        let text_top = area.top - self.texts.row.cap_offset(height).round() as i32;
        text(dc, &self.texts.row, rect(text_left, text_top, (area.left + width - px(4) - text_left).max(0), height), color(text_ink), i18n::get_ref(page.label()));
    }
    fn draw_caption(&self, item: &DRAWITEMSTRUCT, dpi: u32, theme: Theme, maximized: bool, state: &ButtonState) {
        let area = item.rcItem;
        let dc = item.hDC;
        let id = item.CtlID as u16;
        let (hot, down, danger) = (state.hot && !state.disabled, state.pressed && !state.disabled, id == CLOSE);
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let hover = motion::tween(state.hwnd, 0, flag(hot), SpringSpec::INTERACTIVE);
        let press = motion::tween(state.hwnd, 1, flag(down), SpringSpec::press(down));
        let fill = if danger {
            let red = motion::mix_color(0xffd70015, 0xffff3b30, press);
            motion::mix_color(faded_ink(red, motion::level(hover)), red, press)
        } else {
            motion::mix_color(faded_ink(theme.hover, motion::level(hover)), theme.pressed, press)
        };
        let ink = if danger && (hover > 0.35 || down) { 0xffffffff }
            else if state.disabled { theme.muted } else { pressed_ink(motion::mix_color(theme.muted, theme.text, hover.max(press)), theme.muted, press) };
        if let Some(canvas) = Canvas::new(dc) {
            if fill >> 24 != 0 {
                if theme.contrast { canvas.rounded(area, scale_half(15, dpi), fill, theme.border); }
                else { canvas.panel(area, 7.5, dpi, fill, 0); }
            }
            state.focus(&canvas, area, scale_half(15, dpi), theme);
            draw_caption_glyph(&canvas, area, dpi, id, maximized, ink);
        }
    }

    fn draw_footer_button(&self, item: &DRAWITEMSTRUCT, dpi: u32, theme: Theme, state: &ButtonState) {
        let area = item.rcItem;
        let dc = item.hDC;
        let (hot, down) = (state.hot && !state.disabled, state.pressed && !state.disabled);
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let hover = motion::tween(state.hwnd, 0, flag(hot), SpringSpec::INTERACTIVE);
        let press = motion::tween(state.hwnd, 1, flag(down), SpringSpec::press(down));
        let ink = if state.disabled { alpha(theme.muted, 96) } else {
            pressed_ink(motion::mix_color(theme.muted, theme.text, hover.clamp(0.0, 1.0)), theme.muted, press)
        };
        let _press = PressScope::new(dc, area, theme, press, PRESS_ICON);
        let (width, height) = size(area);
        if let Some(canvas) = Canvas::new(dc) {
            if theme.contrast {
                let fill = if down { theme.pressed } else if hot { theme.hover } else { 0 };
                canvas.rounded(area, scale(9, dpi), fill, if hot || down { theme.border } else { 0 });
            } else {
                let hover_fill = theme.mix(0x52ffffff, 0x20ffffff);
                let fill = motion::mix_color(faded_ink(hover_fill, motion::level(hover)), theme.pressed, press.clamp(0.0, 1.0));
                let edge = faded_ink(theme.mix(0x1a0f172a, 0x26ffffff), motion::level(hover.max(press)));
                if fill >> 24 != 0 || edge >> 24 != 0 { canvas.panel(area, 9.0, dpi, fill, edge); }
            }
            state.focus(&canvas, area, scale(9, dpi), theme);
        }
        if theme.contrast {
            let edge = scale(16, dpi).max(1);
            icon(dc, if theme.dark { Icon::Sun } else { Icon::Moon }, area.left + (width - edge) / 2, area.top + (height - edge) / 2, edge, ink);
        } else {
            let t = theme.night.clamp(0.0, 1.0);
            let unit = dpi as f32 / 96.0;
            let base = 16.0 * unit;
            let cx = area.left as f32 + width as f32 * 0.5;
            let cy = area.top as f32 + height as f32 * 0.5;
            if t < 0.65 {
                let fade = (1.0 - t / 0.65).clamp(0.0, 1.0);
                let scale = 0.55 + 0.45 * fade;
                super::skin::icon_rotated(dc, Icon::Moon, cx, cy, base * scale, t * 180.0, faded_ink(ink, motion::level(fade)));
            }
            if t > 0.35 {
                let fade = ((t - 0.35) / 0.65).clamp(0.0, 1.0);
                let scale = 0.55 + 0.45 * fade;
                super::skin::icon_rotated(dc, Icon::Sun, cx, cy, base * scale, (t - 1.0) * 180.0, faded_ink(ink, motion::level(fade)));
            }
        }
    }

    pub fn draw_button(&self, item: &DRAWITEMSTRUCT, dpi: u32, theme: Theme, page: Page, maximized: bool, state: &ButtonState) {
        let id = item.CtlID as u16;
        if let Some(target) = Self::page(id) {
            self.hold_press(target, state.pressed && !state.disabled);
            let pose = NavPose::animate(item.hwndItem, state, target == self.current.get().unwrap_or(page));
            let index = usize::from(id - PAGE_FIRST);
            draw_nav_marker(item.hDC, item.rcItem, item.rcItem, dpi, theme, pose, self.pip_in(index, item.rcItem));
            self.draw_nav_content(item, dpi, theme, state, target, pose);
            return;
        }
        match id {
            MINIMIZE..=CLOSE => self.draw_caption(item, dpi, theme, maximized, state),
            THEME => self.draw_footer_button(item, dpi, theme, state),
            ELEVATE => {
                let dc = item.hDC;
                let area = item.rcItem;
                let (ink, _press) = if theme.contrast {
                    if let Some(canvas) = Canvas::new(dc) {
                        let fill = if state.hot || state.pressed { state.fill(theme) } else { theme.chip };
                        canvas.rounded(area, scale(14, dpi), fill, theme.text);
                        state.focus(&canvas, area, scale(14, dpi).saturating_sub(2), theme);
                    }
                    (if state.disabled { theme.muted } else { theme.text }, PressScope::new(dc, area, theme, 0.0, PRESS_BUTTON))
                } else {
                    state.draw_sidebar_button(dc, area, dpi, theme)
                };
                draw_text(dc, &self.texts.button, area, color(ink), i18n::get_ref("btn.admin"), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            }
            _ => {}
        }
    }
}

pub(super) fn hit_test(hwnd: HWND, mut point: POINT, dpi: u32) -> Option<isize> {
    if !unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() { return None; }
    let mut client = RECT::default();
    unsafe { GetClientRect(hwnd, &mut client) }.ok()?;
    let ((width, height), (x, y)) = (size(client), (point.x, point.y));
    if !contains(rect(0, 0, width, height), x, y) { return None; }
    if !unsafe { IsZoomed(hwnd) }.as_bool() {
        let edge = |position, length, band| {
            let thickness = scale(band, dpi);
            if position < thickness { -1 } else if position >= length - thickness { 1 } else { 0 }
        };
        let axes = match (edge(x, width, 8), edge(y, height, 8)) {
            (a, b) if a != 0 && b != 0 => (a, b),
            _ => (edge(x, width, 4), edge(y, height, 4)),
        };
        let hit = match axes {
            (-1, -1) => HTTOPLEFT, (1, -1) => HTTOPRIGHT, (-1, 1) => HTBOTTOMLEFT, (1, 1) => HTBOTTOMRIGHT,
            (_, -1) => HTTOP, (_, 1) => HTBOTTOM, (-1, _) => HTLEFT, (1, _) => HTRIGHT, _ => HTCLIENT,
        };
        if hit != HTCLIENT { return Some(hit as isize); }
    }
    let grip = y < scale(super::skin::SHEET_TOP, dpi) || x < scale(super::skin::SIDEBAR_WIDTH, dpi) && y < scale(NAV_TOP - 4, dpi);
    (grip && !caption_bounds(width, dpi).iter().any(|&area| contains(area, x, y))).then_some(HTCAPTION as isize)
}

pub(super) type MenuItem<'a> = (usize, &'a str, MENU_ITEM_FLAGS);

pub(super) fn popup(hwnd: HWND, button: HWND, items: &[MenuItem<'_>]) -> Option<i32> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(button, &mut bounds).ok()?; }
    let gap = scale(5, window_dpi(hwnd));
    super::menu::show(hwnd, POINT { x: bounds.right, y: bounds.bottom + gap }, Some(bounds.top - gap), items, super::menu::Align::Right)
}

pub(super) fn popup_rows(hwnd: HWND, button: HWND) -> usize {
    let mut bounds = RECT::default();
    unsafe { let _ = GetWindowRect(button, &mut bounds); }
    super::menu::rows_that_fit(POINT { x: bounds.left, y: bounds.bottom }, window_dpi(hwnd))
}

pub(super) fn popup_left(hwnd: HWND, button: HWND, items: &[MenuItem<'_>]) -> Option<i32> {
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(button, &mut bounds).ok()?; }
    let gap = scale(5, window_dpi(hwnd));
    super::menu::show(hwnd, POINT { x: bounds.left, y: bounds.bottom + gap }, Some(bounds.top - gap), items, super::menu::Align::Left)
}

pub(super) fn popup_at(hwnd: HWND, point: POINT, items: &[MenuItem<'_>]) -> Option<i32> {
    super::menu::show(hwnd, point, None, items, super::menu::Align::Left)
}

pub(super) fn system_menu(hwnd: HWND, point: POINT) {
    let zoomed = unsafe { IsZoomed(hwnd) }.as_bool();
    let state = |on: bool| if on { MF_ENABLED } else { MF_GRAYED };
    let items = [
        (SC_RESTORE as usize, i18n::get_ref("sys.restore"), state(zoomed)),
        (SC_MOVE as usize, i18n::get_ref("sys.move"), state(!zoomed)),
        (SC_SIZE as usize, i18n::get_ref("sys.size"), state(!zoomed)),
        (SC_MINIMIZE as usize, i18n::get_ref("sys.minimize"), MF_ENABLED),
        (SC_MAXIMIZE as usize, i18n::get_ref("sys.maximize"), state(!zoomed)),
        (0, "", MF_SEPARATOR),
        (SC_CLOSE as usize, i18n::get_ref("sys.close"), MF_ENABLED),
    ];
    if let Some(command) = super::menu::show(hwnd, point, None, &items, super::menu::Align::Left) {
        unsafe { let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::idle_tests::hidden_window;

    fn moving_marker() -> Option<PipSprings> {
        let moving = Spring::new(Instant::now(), (0.0, 0.0), 500.0, Duration::from_secs(60));
        Some(PipSprings { top: moving, bottom: moving })
    }

    #[test]
    fn the_page_marker_moves_on_in_a_new_size_but_not_in_a_new_scale() {
        let window = hidden_window();
        let navigation = Navigation::new(window.0, 96).unwrap();
        for (width, dpi, moves) in [(1080, 96, true), (1280, 96, true), (1280, 120, false), (1080, 96, false)] {
            navigation.pip.set(moving_marker());
            navigation.layout(&Layout::new(width, 740, dpi), false);
            assert_eq!(navigation.pip.get().is_some(), moves, "{width} {dpi}");
        }
    }

    #[test]
    fn a_row_that_the_pointer_leaves_ends_its_highlight() {
        let window = hidden_window();
        let list = window.0;
        track_row_hover(list).unwrap();
        with_row_pointer(list, |state| {
            let (state, now) = (state.unwrap(), Instant::now());
            let leave: [&dyn Fn(); 3] = [&|| hover_row(list, state, None, now), &|| hover_row(list, state, Some(2), now), &|| state.clear(list)];
            for leave in leave {
                hover_row(list, state, Some(1), now);
                motion::calm(true);
                fade_hover(list, 1, 1.0);
                motion::calm(false);
                assert!(!motion::row_tweening(list, 1));
                leave();
                assert!(motion::row_tweening(list, 1));
            }
        });
    }

    #[test]
    fn the_page_marker_stands_at_its_page_without_animation() {
        let window = hidden_window();
        let navigation = Navigation::new(window.0, 96).unwrap();
        let bounds = Bounds::new(&Layout::new(1080, 740, 96), false);
        navigation.current.set(Some(Page::ALL[7]));
        for calm in [true, false] {
            navigation.pip.set(moving_marker());
            motion::calm(calm);
            assert_eq!(navigation.pip_span(&bounds, 96) == Some(pip_rest(bounds.nav[7], 96)), calm);
            assert_eq!(navigation.pip.get().is_none(), calm);
        }
    }
}
