use std::cell::{Cell, RefCell};
use std::mem::size_of_val;
use std::ptr::from_ref;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DWMWINDOWATTRIBUTE,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{BeginPaint, DRAW_TEXT_FORMAT, EndPaint, HDC, IntersectClipRect, NULLREGION, PAINTSTRUCT,
    BLACK_BRUSH, GetStockObject, HBRUSH, RestoreDC, SaveDC, SetBkColor, SetBkMode, SetTextColor, SetViewportOrgEx, TRANSPARENT, WHITE_BRUSH};
use windows::Win32::UI::Controls::{BufferedPaintInit, BufferedPaintUnInit, CloseThemeData, DTT_COMPOSITED, DTT_TEXTCOLOR,
    DTTOPTS, DrawThemeTextEx, HTHEME, MARGINS, OpenThemeData};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, PRF_CLIENT, PRF_ERASEBKGND, WM_ERASEBKGND, WM_NCDESTROY, WM_PAINT, WM_PRINTCLIENT};
use windows::core::{BOOL, w};

use super::paint::{Scratch, Surface, ValidatedAlpha, rect, size};

const REDIRECTION_BITMAP_ALPHA: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(39);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaintMode { Opaque, Alpha, Failed }

thread_local! {
    static MODE: Cell<PaintMode> = const { Cell::new(PaintMode::Opaque) };
    static TEXT: RefCell<Option<TextTheme>> = const { RefCell::new(None) };
    static TEXT_BUFFER: RefCell<Option<BufferedPaint>> = const { RefCell::new(None) };
    static EDIT_MATTE: Cell<Option<(u32, bool)>> = const { Cell::new(None) };
}

struct PaintScope(PaintMode);

impl Drop for PaintScope {
    fn drop(&mut self) { MODE.set(self.0); }
}

struct BufferedPaint;

impl Drop for BufferedPaint {
    fn drop(&mut self) { unsafe { let _ = BufferedPaintUnInit(); } }
}

struct TextTheme(HTHEME);

impl Drop for TextTheme {
    fn drop(&mut self) { unsafe { let _ = CloseThemeData(self.0); } }
}

pub(super) fn reset_text_theme() { TEXT.with_borrow_mut(|cache| *cache = None); }

pub(super) fn shutdown() {
    let _ = TEXT.try_with(|cache| cache.try_borrow_mut().map(|mut v| *v = None));
    let _ = TEXT_BUFFER.try_with(|cache| cache.try_borrow_mut().map(|mut v| *v = None));
}


pub(super) fn painting() -> bool { MODE.get() != PaintMode::Opaque }
pub(super) fn alpha_valid() -> bool { MODE.get() == PaintMode::Alpha }

pub(super) fn fail() {
    if painting() { MODE.set(PaintMode::Failed); }
}

pub(super) fn clear_paint_mode<T>(draw: impl FnOnce() -> T) -> T {
    let _scope = PaintScope(MODE.replace(PaintMode::Opaque));
    draw()
}

pub(super) fn draw_alpha<T>(draw: impl FnOnce() -> T) -> (T, bool) {
    let _scope = PaintScope(MODE.replace(PaintMode::Alpha));
    let result = draw();
    (result, alpha_valid())
}

pub(super) fn text_ready() -> bool {
    TEXT.with_borrow_mut(|cache| {
        if cache.is_none() {
            let theme = unsafe { OpenThemeData(None, w!("WINDOW")) };
            if theme.is_invalid() { return false; }
            TEXT_BUFFER.with_borrow_mut(|buffer| {
                if buffer.is_none() && unsafe { BufferedPaintInit() }.is_ok() {
                    *buffer = Some(BufferedPaint);
                }
            });
            *cache = Some(TextTheme(theme));
        }
        true
    })
}

pub(super) fn draw_text(dc: HDC, mut bounds: RECT, ink: COLORREF, value: &[u16], flags: DRAW_TEXT_FORMAT) {
    let options = DTTOPTS { dwSize: size_of_val(&DTTOPTS::default()) as u32,
        dwFlags: DTT_COMPOSITED | DTT_TEXTCOLOR, crText: ink, ..Default::default() };
    if !text_ready() || !TEXT.with_borrow(|cache| cache.as_ref().is_some_and(|theme| unsafe {
        DrawThemeTextEx(theme.0, dc, 0, 0, value, flags, &mut bounds, Some(&options)).is_ok()
    })) {
        fail();
    }
}

#[cfg(test)]
pub(super) static MISSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn enable(hwnd: HWND) -> bool {
    #[cfg(test)]
    if MISSING.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    let kind = DWMSBT_TRANSIENTWINDOW;
    let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    let use_alpha = BOOL(1);
    unsafe {
        if DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, from_ref(&kind).cast(), size_of_val(&kind) as u32).is_err() {
            return false;
        }
        if DwmExtendFrameIntoClientArea(hwnd, &margins).is_ok() {
            let _ = DwmSetWindowAttribute(hwnd, REDIRECTION_BITMAP_ALPHA, from_ref(&use_alpha).cast(), size_of_val(&use_alpha) as u32);
            return true;
        }
    }
    disable(hwnd);
    false
}

pub(super) fn disable(hwnd: HWND) {
    let kind = DWMSBT_NONE;
    let use_alpha = BOOL(0);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, REDIRECTION_BITMAP_ALPHA, from_ref(&use_alpha).cast(), size_of_val(&use_alpha) as u32);
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS::default());
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, from_ref(&kind).cast(), size_of_val(&kind) as u32);
    }
}

pub(super) fn attach_edit(hwnd: HWND) -> bool {
    unsafe { SetWindowSubclass(hwnd, Some(edit_proc), 1, 0).as_bool() }
}

struct EditMatte(Option<(u32, bool)>);

impl Drop for EditMatte {
    fn drop(&mut self) { EDIT_MATTE.set(self.0); }
}

pub(super) fn edit_brush(dc: HDC, ink: COLORREF) -> Option<HBRUSH> {
    let (matte, _) = EDIT_MATTE.get()?;
    unsafe {
        let brush = HBRUSH(GetStockObject(if matte == 0 { BLACK_BRUSH } else { WHITE_BRUSH }).0);
        if brush.is_invalid() || SetBkColor(dc, COLORREF(matte)).0 == u32::MAX
            || SetBkMode(dc, TRANSPARENT) == 0 || SetTextColor(dc, ink).0 == u32::MAX
        {
            return None;
        }
        EDIT_MATTE.set(Some((matte, true)));
        Some(brush)
    }
}

pub(super) fn edit_sprite(width: i32, height: i32, print: impl Fn(HDC)) -> Option<Surface> {
    Surface::translucent_on(width, height, |surface, matte| {
        surface.write_pixels(|pixels| pixels.fill(matte));
        let _matte = EditMatte(EDIT_MATTE.replace(Some((matte, false))));
        print(surface.dc);
        EDIT_MATTE.get().filter(|&(_, painted)| painted).map(|_| ())
    })
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _: usize, _: usize) -> LRESULT {
    super::guard_window(msg, || edit_message(hwnd, msg, wp, lp))
}

fn edit_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCDESTROY {
        unsafe { let _ = RemoveWindowSubclass(hwnd, Some(edit_proc), 1); }
    }
    if !matches!(msg, WM_ERASEBKGND | WM_PAINT) || EDIT_MATTE.get().is_some()
        || super::with_app(|app| app.acrylic_enabled.get() || app.page_alpha < 255) != Some(true)
    {
        return unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    }
    if msg == WM_ERASEBKGND { return LRESULT(1); }
    let mut info = PAINTSTRUCT::default();
    let target = unsafe { BeginPaint(hwnd, &mut info) };
    let area = info.rcPaint;
    let (damage_width, damage_height) = size(area);
    if !target.is_invalid() && damage_width > 0 && damage_height > 0 {
        let mut client = RECT::default();
        let rendered = (|| {
            unsafe { GetClientRect(hwnd, &mut client).ok()?; }
            let (width, height) = size(client);
            let sprite = edit_sprite(width, height, |dc| unsafe {
                DefSubclassProc(hwnd, WM_PRINTCLIENT, WPARAM(dc.0 as usize), LPARAM((PRF_CLIENT | PRF_ERASEBKGND) as isize));
            })?;
            super::with_app(|app| app.paint_control(Some(hwnd), target, area, |dc| {
                app.paint_row_background(hwnd, dc, area);
                let drawn = sprite.blend_opacity(dc, area, area, 255);
                if !drawn { fail(); }
                drawn
            }))
        })();
        if rendered != Some(true) {
            super::with_app(|app| if app.acrylic_enabled.get() { app.fail_acrylic(); });
            unsafe { DefSubclassProc(hwnd, WM_PRINTCLIENT, WPARAM(target.0 as usize), LPARAM((PRF_CLIENT | PRF_ERASEBKGND) as isize)); }
        }
    }
    unsafe { let _ = EndPaint(hwnd, &info); }
    LRESULT(0)
}

#[derive(Clone, Default)]
pub(super) struct PaintBuffer(Scratch);

impl PaintBuffer {
    pub(super) fn draw_mode(&self, target: HDC, damage: RECT, clear: bool, alpha: bool,
        draw: impl FnOnce(&mut Surface, POINT) -> Option<ValidatedAlpha>) -> bool {
        self.draw_in_client_mode(None, target, damage, clear, alpha, draw)
    }

    pub(super) fn draw_in_client_mode(&self, client: Option<HWND>, target: HDC, damage: RECT, clear: bool, alpha: bool,
        draw: impl FnOnce(&mut Surface, POINT) -> Option<ValidatedAlpha>) -> bool {
        let (width, height) = size(damage);
        if width <= 0 || height <= 0 { return true; }
        let (Some(x), Some(y)) = (damage.left.min(0).checked_neg(), damage.top.min(0).checked_neg())
        else { return false; };
        let (Some(right), Some(bottom)) = (damage.right.checked_add(x), damage.bottom.checked_add(y))
        else { return false; };
        let local = rect(damage.left + x, damage.top + y, width, height);
        let Ok(mut slot) = self.0.try_borrow_mut() else { return false; };
        if slot.as_ref().is_none_or(|surface| surface.width < right || surface.height < bottom) {
            let (wide, high) = slot.as_ref().map_or((right, bottom), |surface|
                (surface.width.max(right), surface.height.max(bottom)));
            let mut extent = RECT::default();
            let mut reserve = (wide, high);
            if let Some(client) = client && unsafe { GetClientRect(client, &mut extent) }.is_ok() {
                let (w, h) = size(extent);
                reserve = (wide.max(w), high.max(h));
            }
            *slot = Surface::new(reserve.0, reserve.1).ok();
            if slot.is_none() && reserve != (wide, high) {
                *slot = Surface::new(wide, high).ok();
            }
        }
        let Some(buffer) = slot.as_mut() else { return false; };
        if clear {
            let stride = buffer.width as usize;
            buffer.write_pixels(|pixels| {
                for row in pixels.chunks_exact_mut(stride).take(local.bottom as usize).skip(local.top as usize) {
                    row[local.left as usize..local.right as usize].fill(0);
                }
            });
        }
        let dc = buffer.dc;
        let saved = unsafe { SaveDC(dc) };
        if saved == 0 { return false; }
        let ready = unsafe {
            IntersectClipRect(dc, local.left, local.top, local.right, local.bottom).0 > NULLREGION.0
                && ((x == 0 && y == 0) || SetViewportOrgEx(dc, x, y, None).as_bool())
        };
        let (checked, rendered) = if ready {
            if alpha { draw_alpha(|| draw(buffer, POINT { x, y })) } else { (draw(buffer, POINT { x, y }), true) }
        } else { (None, false) };
        let restored = unsafe { RestoreDC(dc, saved) }.as_bool();
        rendered && restored && (!alpha || buffer.valid_alpha_outside(local, checked))
            && buffer.copy(target, damage, local.left, local.top).is_ok()
    }
}
