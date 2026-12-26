use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::{DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
use windows::Win32::Graphics::GdiPlus::RectF;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_MENU, VK_RETURN, VK_SPACE, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::motion::{self, FrameClock, Spring};
use super::paint::{Font, Surface, alpha, contains, rect, scale};
use super::shell::{self, MenuItem};
use super::skin::{self, Canvas, Theme, faded_ink};

const MENU_CLASS: PCWSTR = w!("WispingPopupMenu");
const SHADOW_PAD: i32 = 38;
const PANEL_PAD: i32 = 5;
const ROW_HEIGHT: i32 = 32;
const SEPARATOR_HEIGHT: i32 = 9;
const SCREEN_MARGIN: i32 = 8;
const OPEN_SLIDE: Duration = Duration::from_millis(210);
const OPEN_FADE: Duration = Duration::from_millis(160);
const CLOSE_TIME: Duration = Duration::from_millis(120);
const PILL_MOVE: Duration = Duration::from_millis(145);
const PILL_FADE: Duration = Duration::from_millis(110);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Align {
    Left,
    Right,
}

struct ParsedItem<'a> {
    id: usize,
    separator: bool,
    enabled: bool,
    checked: bool,
    caption: &'a str,
    row_top: i32,
    row_height: i32,
}

struct MenuFonts {
    regular: Font,
    strong: Font,
}

impl MenuFonts {
    fn pick(&self, checked: bool) -> &Font { if checked { &self.strong } else { &self.regular } }
}

struct PopupWindow(HWND);

impl Drop for PopupWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            unsafe { let _ = DestroyWindow(self.0); }
        }
    }
}

unsafe extern "system" fn menu_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    super::guard_window(msg, || match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    })
}

pub(super) fn register(instance: HINSTANCE) {
    let class = WNDCLASSW {
        lpfnWndProc: Some(menu_proc),
        hInstance: instance,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        lpszClassName: MENU_CLASS,
        ..Default::default()
    };
    unsafe { RegisterClassW(&class); }
}

fn work_area_at(point: POINT) -> Option<RECT> {
    if let Some(info) = super::monitor_info(unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) }) {
        return Some(info.rcWork);
    }
    let mut work = RECT::default();
    unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&mut work as *mut RECT).cast()), Default::default()) }
        .ok()
        .map(|()| work)
}

pub(super) fn rows_that_fit(point: POINT, dpi: u32) -> usize {
    work_area_at(point).map_or(16, |work| {
        let room = work.bottom - work.top - 2 * scale(SCREEN_MARGIN, dpi) - 2 * scale(PANEL_PAD, dpi) - scale(SEPARATOR_HEIGHT, dpi);
        usize::try_from(room / scale(ROW_HEIGHT, dpi).max(1)).unwrap_or(0)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RenderKey {
    pill_y: i32,
    pill_alpha: u8,
    hovered: Option<usize>,
    pressed: Option<usize>,
}

struct Metrics {
    dpi: u32,
    pad_x: i32,
    pad_y: i32,
    row_h: i32,
    shadow_pad: i32,
    panel_w: i32,
    panel_h: i32,
    text_left: i32,
    text_right: i32,
}

impl Metrics {
    fn px(&self, logical: i32) -> i32 { scale(logical, self.dpi) }
}

fn render_base(metrics: &Metrics, items: &[ParsedItem<'_>], theme: Theme) -> Option<Surface> {
    let pad = metrics.shadow_pad;
    let total_w = metrics.panel_w + 2 * pad;
    let total_h = metrics.panel_h + 2 * pad;
    let panel = rect(pad, pad, metrics.panel_w, metrics.panel_h);
    let corner = scale(12, metrics.dpi);
    Surface::translucent_on(total_w, total_h, |surface, matte| {
        surface.write_pixels(|pixels| pixels.fill(matte));
        skin::toast_shadow(surface.dc, panel, metrics.dpi, theme);
        let canvas = Canvas::new(surface.dc)?;
        canvas.rounded(panel, corner, theme.dialog_background(), theme.border);
        if !theme.contrast {
            let inset = metrics.px(14);
            let edge = metrics.px(1).max(1);
            canvas.highlight(
                rect(panel.left + inset, panel.top + edge, metrics.panel_w - 2 * inset, edge),
                theme.mix(0xccffffff, 0x38ffffff),
            );
        }
        for item in items {
            if item.separator {
                let top = panel.top + item.row_top;
                let inset = metrics.px(11);
                let line_h = metrics.px(1).max(1);
                let line_y = top + (item.row_height - line_h) / 2;
                canvas.fill(rect(panel.left + inset, line_y, metrics.panel_w - 2 * inset, line_h), theme.separator);
            }
        }
        Some(())
    })
}

fn render_frame(
    base: &Surface,
    frame: &mut Surface,
    metrics: &Metrics,
    items: &[ParsedItem<'_>],
    fonts: &MenuFonts,
    theme: Theme,
    key: RenderKey,
) -> Option<()> {
    if !frame.copy_from(base) {
        return None;
    }
    let pad = metrics.shadow_pad;
    let panel = rect(pad, pad, metrics.panel_w, metrics.panel_h);
    let canvas = Canvas::new(frame.dc)?;
    let inner_left = panel.left + metrics.pad_x;
    let inner_w = metrics.panel_w - 2 * metrics.pad_x;
    let radius = metrics.px(7);
    if key.pill_alpha > 0 {
        let pill = rect(inner_left, panel.top + key.pill_y, inner_w, metrics.row_h);
        if theme.contrast {
            canvas.rounded(pill, radius, faded_ink(theme.active, key.pill_alpha), faded_ink(theme.border, key.pill_alpha));
        } else {
            canvas.rounded(pill, radius, faded_ink(theme.hover, key.pill_alpha), 0);
            if key.pressed.is_some() {
                canvas.rounded(pill, radius, faded_ink(theme.pressed, key.pill_alpha), 0);
            }
        }
    }
    let unit = metrics.dpi as f32 / 96.0;
    let text_w = (metrics.panel_w - metrics.text_left - metrics.text_right).max(1);
    let flags = (DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS).0;
    for (index, item) in items.iter().enumerate() {
        if item.separator {
            continue;
        }
        let top = panel.top + item.row_top;
        if item.checked {
            let length = (item.row_height as f32 * 0.5).round();
            let pip = RectF { X: inner_left as f32 + 3.0 * unit, Y: top as f32 + (item.row_height as f32 - length) / 2.0, Width: 3.0 * unit, Height: length };
            canvas.pip(pip, shell::pip_ink(theme));
        }
        let ink = item_ink(theme, item.enabled, key.pressed == Some(index));
        let area = RectF {
            X: (panel.left + metrics.text_left) as f32,
            Y: top as f32,
            Width: text_w as f32,
            Height: item.row_height as f32,
        };
        fonts.pick(item.checked).draw_alpha(frame.dc, area, ink, item.caption, flags);
    }
    Some(())
}

fn item_ink(theme: Theme, enabled: bool, pressed: bool) -> u32 {
    if !enabled {
        return alpha(theme.muted, 130);
    }
    if pressed && !theme.contrast {
        return motion::mix_color(theme.text, theme.muted, 0.45);
    }
    theme.text
}

pub(super) fn show(
    owner: HWND,
    anchor: POINT,
    flip_top: Option<i32>,
    raw_items: &[MenuItem<'_>],
    align: Align,
) -> Option<i32> {
    if raw_items.is_empty() {
        return None;
    }
    let (theme, dpi, animate) = super::with_app(|app| (app.theme(), app.layout.dpi, app.animates() && !app.theme().contrast))?;
    let px = |n| scale(n, dpi);
    let fonts = MenuFonts { regular: Font::new(px(13), 400), strong: Font::new(px(13), 600) };
    let pad_x = px(5);
    let pad_y = px(PANEL_PAD);
    let row_h = px(ROW_HEIGHT);
    let sep_h = px(SEPARATOR_HEIGHT);
    let mut has_check = false;
    let mut items = Vec::with_capacity(raw_items.len());
    let mut max_text_w: i32 = 0;
    let mut cursor_y = pad_y;
    for &(id, caption, flags) in raw_items {
        let separator = flags.contains(MF_SEPARATOR);
        let enabled = !separator && !flags.contains(MF_GRAYED) && !flags.contains(MF_DISABLED);
        let checked = !separator && flags.contains(MF_CHECKED);
        has_check |= checked;
        let height = if separator { sep_h } else { row_h };
        if !separator {
            max_text_w = max_text_w.max(fonts.pick(checked).text_width(caption));
        }
        items.push(ParsedItem { id, separator, enabled, checked, caption, row_top: cursor_y, row_height: height });
        cursor_y += height;
    }

    let text_left = pad_x + if has_check { px(16) } else { px(12) };
    let text_right = px(14) + pad_x;
    let panel_w = (max_text_w + text_left + text_right).clamp(px(176), px(340));
    let panel_h = cursor_y + pad_y;
    let metrics = Metrics {
        dpi,
        pad_x,
        pad_y,
        row_h,
        shadow_pad: px(SHADOW_PAD),
        panel_w,
        panel_h,
        text_left,
        text_right,
    };

    let work = work_area_at(anchor).unwrap_or(rect(anchor.x - 1024, anchor.y - 768, 2048, 1536));
    let margin = px(SCREEN_MARGIN);
    let raw_x = match align {
        Align::Right => anchor.x - panel_w,
        Align::Left => anchor.x,
    };
    let max_x = (work.right - panel_w - margin).max(work.left + margin);
    let panel_x = raw_x.clamp(work.left + margin, max_x);
    let mut opened_up = false;
    let mut panel_y = anchor.y;
    if panel_y + panel_h > work.bottom - margin {
        let up_bottom = flip_top.unwrap_or(anchor.y);
        if up_bottom - panel_h >= work.top + margin {
            panel_y = up_bottom - panel_h;
            opened_up = true;
        }
    }
    let max_y = (work.bottom - panel_h - margin).max(work.top + margin);
    panel_y = panel_y.clamp(work.top + margin, max_y);

    let instance = HINSTANCE(unsafe { GetWindowLongPtrW(owner, GWLP_HINSTANCE) } as *mut _);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            MENU_CLASS,
            w!(""),
            WS_POPUP,
            panel_x - metrics.shadow_pad,
            panel_y - metrics.shadow_pad,
            panel_w + 2 * metrics.shadow_pad,
            panel_h + 2 * metrics.shadow_pad,
            Some(owner),
            None,
            Some(instance),
            None,
        )
    }.ok()?;
    let popup = PopupWindow(hwnd);

    let base = render_base(&metrics, &items, theme)?;
    let mut frame = Surface::new(base.width, base.height).ok()?;
    let init_key = RenderKey {
        pill_y: metrics.pad_y,
        pill_alpha: 0,
        hovered: None,
        pressed: None,
    };
    render_frame(&base, &mut frame, &metrics, &items, &fonts, theme, init_key)?;

    let start_slide = if opened_up { 7.0 } else { -7.0 };
    let init_slide_px = if animate { (start_slide * f64::from(dpi) / 96.0).round() as i32 } else { 0 };
    let init_alpha = if animate { 0 } else { 255 };
    let init_y = panel_y + init_slide_px - metrics.shadow_pad;
    let init_x = panel_x - metrics.shadow_pad;
    shell::update_layered_at(popup.0, &frame, POINT { x: init_x, y: init_y }, (frame.width, frame.height), init_alpha)?;
    unsafe { let _ = ShowWindow(popup.0, SW_SHOWNOACTIVATE); }

    let now = Instant::now();
    struct MenuState {
        slide: Spring,
        fade: Spring,
        pill_y: Spring,
        pill_alpha: Spring,
        hovered: Option<usize>,
        pressed: Option<usize>,
        closing: bool,
        choice: Option<i32>,
    }

    impl MenuState {
        fn move_hover(&mut self, items: &[ParsedItem<'_>], next: Option<usize>, at: Instant, animate: bool) {
            if next == self.hovered {
                return;
            }
            self.hovered = next;
            if let Some(index) = next {
                let target_y = items[index].row_top as f64;
                let current_alpha = self.pill_alpha.sample_to_rest(at).0;
                if !animate || current_alpha < 0.08 {
                    self.pill_y = Spring::settled(at, target_y);
                } else {
                    self.pill_y = self.pill_y.retarget(at, target_y, PILL_MOVE, 0.0);
                }
                self.pill_alpha = if animate {
                    self.pill_alpha.retarget(at, 1.0, PILL_FADE, 0.0)
                } else {
                    Spring::settled(at, 1.0)
                };
            } else {
                self.pill_alpha = if animate {
                    self.pill_alpha.retarget(at, 0.0, PILL_FADE, 0.0)
                } else {
                    Spring::settled(at, 0.0)
                };
            }
        }

        fn begin_close(&mut self, result: Option<i32>, at: Instant, animate: bool, opened_up: bool) -> bool {
            if self.closing {
                return false;
            }
            self.choice = result;
            self.closing = true;
            if !animate {
                return true;
            }
            self.fade = self.fade.retarget(at, 0.0, CLOSE_TIME, 0.0);
            self.slide = self.slide.retarget(at, if opened_up { 4.0 } else { -4.0 }, CLOSE_TIME, 0.0);
            false
        }
    }

    let mut state = MenuState {
        slide: if animate {
            Spring::new(now, (start_slide, 0.0), 0.0, OPEN_SLIDE).with_bounce(0.04).with_epsilon(0.15)
        } else {
            Spring::settled(now, 0.0)
        },
        fade: if animate {
            Spring::new(now, (0.0, 0.0), 1.0, OPEN_FADE).with_epsilon(0.004)
        } else {
            Spring::settled(now, 1.0)
        },
        pill_y: Spring::settled(now, metrics.pad_y as f64),
        pill_alpha: Spring::settled(now, 0.0),
        hovered: None,
        pressed: None,
        closing: false,
        choice: None,
    };

    let mut last_key = Some(init_key);
    let mut last_alpha = Some(init_alpha);
    let mut last_y = Some(init_y);

    let hit_item = |screen_pt: POINT| -> (bool, Option<usize>) {
        let lx = screen_pt.x - panel_x;
        let ly = screen_pt.y - panel_y;
        let in_panel = contains(rect(0, 0, panel_w, panel_h), lx, ly);
        if !in_panel || lx < metrics.pad_x || lx >= panel_w - metrics.pad_x {
            return (in_panel, None);
        }
        let hit = items.iter().position(|item| item.enabled && ly >= item.row_top && ly < item.row_top + item.row_height);
        (true, hit)
    };

    let mut frame_clock = FrameClock::new();
    let mut msg = MSG::default();

    loop {
        if unsafe { GetForegroundWindow() } != owner {
            return if state.closing { state.choice } else { None };
        }
        let now = Instant::now();
        let fade_val = state.fade.sample_to_rest(now).0.clamp(0.0, 1.0);
        if state.closing && (!animate || fade_val <= 0.01) {
            break;
        }
        let slide_px = (state.slide.sample_to_rest(now).0 * f64::from(dpi) / 96.0).round() as i32;
        let alpha_u8 = (fade_val * 255.0).round() as u8;
        let key = RenderKey {
            pill_y: state.pill_y.sample_to_rest(now).0.round() as i32,
            pill_alpha: (state.pill_alpha.sample_to_rest(now).0.clamp(0.0, 1.0) * 255.0).round() as u8,
            hovered: state.hovered,
            pressed: state.pressed,
        };
        let target_y = panel_y + slide_px - metrics.shadow_pad;

        let key_changed = last_key != Some(key);
        if key_changed {
            if render_frame(&base, &mut frame, &metrics, &items, &fonts, theme, key).is_none() {
                break;
            }
            last_key = Some(key);
        }
        if key_changed || last_alpha != Some(alpha_u8) || last_y != Some(target_y) {
            shell::update_layered_at(popup.0, &frame, POINT { x: init_x, y: target_y }, (frame.width, frame.height), alpha_u8)?;
            last_alpha = Some(alpha_u8);
            last_y = Some(target_y);
        }

        let active = animate
            && (state.slide.active(now).is_some()
                || state.fade.active(now).is_some()
                || state.pill_y.active(now).is_some()
                || state.pill_alpha.active(now).is_some());
        let (frame_handle, frame_wait) = frame_clock.prepare(owner, active, now);
        let handles = [frame_handle.unwrap_or_default()];
        let count = usize::from(frame_handle.is_some());
        let wait = super::wait_for_input(&handles[..count], frame_wait);
        if wait == WAIT_FAILED {
            break;
        }
        if active && (frame_handle.is_some() && wait == WAIT_OBJECT_0 || frame_handle.is_none() && wait == windows::Win32::Foundation::WAIT_TIMEOUT) {
            frame_clock.fired(Instant::now());
            continue;
        }

        let mut exit_now = false;
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            let event_at = Instant::now();
            match msg.message {
                WM_QUIT => {
                    unsafe { PostQuitMessage(msg.wParam.0 as i32); }
                    return None;
                }
                WM_ACTIVATEAPP if msg.wParam.0 == 0 => {
                    return if state.closing { state.choice } else { None };
                }
                WM_CANCELMODE => {
                    return if state.closing { state.choice } else { None };
                }
                WM_CLOSE if msg.hwnd == owner => {
                    let _ = unsafe { TranslateMessage(&msg) };
                    unsafe { DispatchMessageW(&msg); }
                    return None;
                }
                WM_MOUSEMOVE | WM_NCMOUSEMOVE => {
                    let mut pt = POINT::default();
                    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        let (in_panel, hit) = hit_item(pt);
                        if !state.closing {
                            state.move_hover(&items, hit, event_at, animate);
                        }
                        if in_panel {
                            let cursor = if hit.is_some() { IDC_HAND } else { IDC_ARROW };
                            if let Ok(handle) = unsafe { LoadCursorW(None, cursor) } {
                                unsafe { SetCursor(Some(handle)); }
                            }
                            continue;
                        }
                    }
                    if msg.hwnd == popup.0 {
                        continue;
                    }
                }
                WM_SETCURSOR if msg.hwnd == popup.0 => {
                    let cursor = if state.hovered.is_some() { IDC_HAND } else { IDC_ARROW };
                    if let Ok(handle) = unsafe { LoadCursorW(None, cursor) } {
                        unsafe { SetCursor(Some(handle)); }
                    }
                    continue;
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
                | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK | WM_MBUTTONDBLCLK | WM_NCLBUTTONDBLCLK | WM_NCRBUTTONDBLCLK => {
                    let mut pt = POINT::default();
                    let (in_panel, hit) = if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        hit_item(pt)
                    } else {
                        (false, None)
                    };
                    if in_panel {
                        if msg.message == WM_LBUTTONDOWN && !state.closing {
                            state.pressed = hit;
                            state.move_hover(&items, hit, event_at, animate);
                        }
                    } else if state.begin_close(None, event_at, animate, opened_up) {
                        exit_now = true;
                        break;
                    }
                    continue;
                }
                WM_LBUTTONUP => {
                    let mut pt = POINT::default();
                    let (in_panel, hit) = if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                        hit_item(pt)
                    } else {
                        (false, None)
                    };
                    if !state.closing && in_panel && let Some(index) = hit && state.pressed == Some(index) {
                        if state.begin_close(Some(items[index].id as i32), event_at, animate, opened_up) {
                            exit_now = true;
                            break;
                        }
                    } else if state.pressed.take().is_some() && !in_panel {
                        state.move_hover(&items, None, event_at, animate);
                    }
                    continue;
                }
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    if !state.closing {
                        let code = msg.wParam.0 as u16;
                        if code == VK_ESCAPE.0 || code == VK_MENU.0 {
                            if state.begin_close(None, event_at, animate, opened_up) {
                                exit_now = true;
                                break;
                            }
                        } else if code == VK_RETURN.0 || code == VK_SPACE.0 {
                            if let Some(index) = state.hovered
                                && state.begin_close(Some(items[index].id as i32), event_at, animate, opened_up)
                            {
                                exit_now = true;
                                break;
                            }
                        } else if code == VK_DOWN.0 {
                            let start = state.hovered.map_or(0, |i| i + 1);
                            let next = (start..items.len()).find(|&i| items[i].enabled)
                                .or_else(|| (0..items.len()).find(|&i| items[i].enabled));
                            state.move_hover(&items, next, event_at, animate);
                        } else if code == VK_UP.0 {
                            let end = state.hovered.unwrap_or(items.len());
                            let next = (0..end).rev().find(|&i| items[i].enabled)
                                .or_else(|| (0..items.len()).rev().find(|&i| items[i].enabled));
                            state.move_hover(&items, next, event_at, animate);
                        } else if code == VK_HOME.0 {
                            let next = (0..items.len()).find(|&i| items[i].enabled);
                            state.move_hover(&items, next, event_at, animate);
                        } else if code == VK_END.0 {
                            let next = (0..items.len()).rev().find(|&i| items[i].enabled);
                            state.move_hover(&items, next, event_at, animate);
                        }
                    }
                    continue;
                }
                WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    continue;
                }
                _ => {}
            }
            let _ = unsafe { TranslateMessage(&msg) };
            unsafe { DispatchMessageW(&msg); }
            if unsafe { GetForegroundWindow() } != owner {
                break;
            }
        }
        if exit_now {
            break;
        }
    }
    state.choice
}
