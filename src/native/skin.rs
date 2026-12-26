use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::null_mut;
use windows::Win32::Foundation::{COLORREF, POINT, RECT};
use windows::Win32::Graphics::{Gdi::{DT_BOTTOM, DT_CENTER, DT_END_ELLIPSIS, DT_NOCLIP, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    GetGraphicsMode, GetLayout, GetMapMode, GetObjectType, GM_COMPATIBLE, HDC, HGDIOBJ, IntersectClipRect, MM_TEXT, NULLREGION, OBJ_MEMDC, RestoreDC, SaveDC}, GdiPlus::*};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::PCWSTR;

use super::motion::{self, SpringSpec};
use super::paint::{Fonts, Palette, Scratch, Surface, Tint, draw_text, rect, rgb, scale, size};

struct Library(usize);

impl Library {
    fn start() -> Option<Self> {
        let mut token = 0;
        let input = GdiplusStartupInput { GdiplusVersion: 1, SuppressExternalCodecs: true.into(), ..Default::default() };
        (unsafe { GdiplusStartup(&mut token, &input, null_mut()) }.0 == 0).then_some(Self(token))
    }
}

impl Drop for Library {
    fn drop(&mut self) { unsafe { GdiplusShutdown(self.0); } }
}

type LineSizes = HashMap<usize, HashMap<Vec<u16>, (f32, f32, i32)>>;

thread_local! {
    static LIBRARY: RefCell<Option<Library>> = const { RefCell::new(None) };
    static SHUTDOWN: Cell<bool> = const { Cell::new(false) };
    static BRAND_LOGO: RefCell<Option<(u32, Surface)>> = const { RefCell::new(None) };
    static ICONS: RefCell<HashMap<(Icon, i32), IconRaster>> = RefCell::new(HashMap::new());
    static SHADOWS: RefCell<[Option<(u32, Surface)>; 10]> = const { RefCell::new([const { None }; 10]) };
    static BUTTON_SHADOW_TEXTURES: RefCell<[Option<(u32, Surface)>; 16]> = const { RefCell::new([const { None }; 16]) };
    static SCRIMS: RefCell<[Option<(u32, Surface)>; 2]> = const { RefCell::new([const { None }; 2]) };
    static TEXT_FORMATS: RefCell<HashMap<u32, GpFormatHandle>> = RefCell::new(HashMap::new());
    static MEASURE_SURFACE: RefCell<Option<Surface>> = const { RefCell::new(None) };
    static LINE_SIZES: RefCell<LineSizes> = RefCell::new(HashMap::new());
    static PRESS: Cell<Option<PressScale>> = const { Cell::new(None) };
}

pub(super) const PRESS_BUTTON: f32 = 0.05;
pub(super) const PRESS_ICON: f32 = 0.1;
pub(super) const PRESS_CARD: f32 = 0.025;

#[derive(Clone, Copy)]
struct PressScale {
    dc: HDC,
    factor: f32,
    center: (f32, f32),
}

impl PressScale {
    fn active(dc: HDC) -> Option<Self> { PRESS.get().filter(|scale| scale.dc == dc) }

    fn point(self, (x, y): (f32, f32)) -> (f32, f32) {
        (self.center.0 + (x - self.center.0) * self.factor, self.center.1 + (y - self.center.1) * self.factor)
    }

    fn rect(self, area: RECT) -> RECT {
        let (left, top) = self.point((area.left as f32, area.top as f32));
        let (right, bottom) = self.point((area.right as f32, area.bottom as f32));
        RECT { left: left.round() as i32, top: top.round() as i32, right: right.round() as i32, bottom: bottom.round() as i32 }
    }
}

pub(super) struct PressScope(Option<PressScale>);

impl PressScope {
    pub fn new(dc: HDC, area: RECT, theme: Theme, press: f32, depth: f32) -> Self {
        let previous = PRESS.get();
        let factor = 1.0 - depth * press.clamp(0.0, 1.0);
        let (width, height) = size(area);
        let next = (!theme.contrast && factor < 0.9995 && width > 0 && height > 0).then_some(PressScale {
            dc,
            factor,
            center: (area.left as f32 + width as f32 * 0.5, area.top as f32 + height as f32 * 0.5),
        });
        PRESS.set(next);
        Self(previous)
    }
}

impl Drop for PressScope {
    fn drop(&mut self) { PRESS.set(self.0); }
}

pub(super) struct GpFontHandle(*mut GpFont, f32, Option<Box<GpFontHandle>>, LineMetrics);

#[derive(Clone, Copy)]
struct LineMetrics { ascent: f32, height: f32 }

impl LineMetrics {
    fn new(family: *mut GpFontFamily, style: i32, size: f32) -> Option<Self> {
        let (mut em, mut ascent, mut spacing) = (0, 0, 0);
        let read = unsafe {
            GdipGetEmHeight(family, style, &mut em).0 == 0
                && GdipGetCellAscent(family, style, &mut ascent).0 == 0
                && GdipGetLineSpacing(family, style, &mut spacing).0 == 0
        };
        let unit = size / f32::from(em);
        (read && em > 0).then(|| Self { ascent: (f32::from(ascent) * unit).round(), height: f32::from(spacing) * unit })
    }

    fn settle(self, area: RectF, flags: u32, size: f32) -> (RectF, u32) {
        if flags & DT_SINGLELINE.0 == 0 {
            if flags & (DT_VCENTER.0 | DT_BOTTOM.0) != 0 { return (area, flags); }
            return (RectF { Y: area.Y.round(), Height: area.Height + 0.5, ..area }, flags);
        }
        if area.Height < size { return (area, flags); }
        let spare = area.Height - self.height;
        let top = area.Y + if flags & DT_VCENTER.0 != 0 { spare * 0.5 } else if flags & DT_BOTTOM.0 != 0 { spare } else { 0.0 };
        (RectF { Y: top.round(), Height: self.height * 1.5, ..area }, flags & !(DT_VCENTER.0 | DT_BOTTOM.0))
    }
}

fn heavy_face(face: &str) -> Option<&'static str> {
    Some(match face {
        "Segoe UI Variable Text Semibold" => "Segoe UI Variable Text",
        "Segoe UI Variable Display Semib" => "Segoe UI Variable Display",
        "Segoe UI Semibold" => "Segoe UI",
        "Cascadia Mono SemiBold" => "Cascadia Mono",
        _ => return None,
    })
}

fn east_asian(unit: u16) -> bool {
    matches!(unit, 0x1100..=0x11ff | 0x2e80..=0xa4cf | 0xa960..=0xa97f | 0xac00..=0xd7ff | 0xd840..=0xd87f | 0xf900..=0xfaff | 0xfe30..=0xfe4f | 0xff00..=0xffef)
}

pub(super) fn has_east_asian(text: &str) -> bool { text.encode_utf16().any(east_asian) }

fn script_runs(text: &[u16]) -> Vec<(bool, &[u16])> {
    let (mut runs, mut start, mut current) = (Vec::new(), 0, None);
    for (index, &unit) in text.iter().enumerate() {
        let wide = if (0xdc00..=0xdfff).contains(&unit) { current.unwrap_or(false) } else { east_asian(unit) };
        if let Some(previous) = current && previous != wide {
            runs.push((previous, &text[start..index]));
            start = index;
        }
        current = Some(wide);
    }
    if let Some(wide) = current { runs.push((wide, &text[start..])); }
    runs
}

impl GpFontHandle {
    fn runs<'a>(&'a self, text: &'a [u16]) -> Option<impl Iterator<Item = (&'a Self, &'a [u16])>> {
        let heavy = self.2.as_deref()?;
        text.iter().any(|&unit| east_asian(unit))
            .then(|| script_runs(text).into_iter().map(move |(wide, run)| (if wide { heavy } else { self }, run)))
    }
}

impl Drop for GpFontHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = LINE_SIZES.try_with(|sizes| sizes.try_borrow_mut().map(|mut sizes| sizes.remove(&(self.0 as usize))));
            unsafe { GdipDeleteFont(self.0); }
        }
    }
}

struct GpFormatHandle(*mut GpStringFormat);

impl Drop for GpFormatHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GdipDeleteStringFormat(self.0); }
        }
    }
}

fn clone_typographic_format() -> Option<*mut GpStringFormat> {
    let mut generic = null_mut();
    let mut cloned = null_mut();
    unsafe {
        if GdipStringFormatGetGenericTypographic(&mut generic).0 != 0
            || GdipCloneStringFormat(generic, &mut cloned).0 != 0
            || cloned.is_null()
        {
            return None;
        }
    }
    Some(cloned)
}

fn gp_text_hint(size: f32) -> TextRenderingHint {
    if size <= 16.0 { TextRenderingHintAntiAliasGridFit } else { TextRenderingHintAntiAlias }
}

fn gp_font_raw(face: PCWSTR, size: f32, bold: bool) -> Option<(*mut GpFont, LineMetrics)> {
    if !gdiplus_ready() { return None; }
    let mut family = null_mut();
    let mut font = null_mut();
    unsafe {
        if GdipCreateFontFamilyFromName(face, null_mut(), &mut family).0 != 0
            && GdipGetGenericFontFamilySansSerif(&mut family).0 != 0
        {
            return None;
        }
        let style = if bold { FontStyleBold } else { FontStyleRegular };
        let status = GdipCreateFont(family, size, style.0, UnitPixel, &mut font);
        let line = LineMetrics::new(family, style.0, size).unwrap_or(LineMetrics { ascent: size.round(), height: size * 1.33 });
        GdipDeleteFontFamily(family);
        (status.0 == 0 && !font.is_null()).then_some((font, line))
    }
}

pub(super) fn create_gp_font(face: &str, size: f32, bold: bool) -> Option<GpFontHandle> {
    let wide: Vec<u16> = face.encode_utf16().chain(Some(0)).collect();
    let heavy = heavy_face(face).and_then(|face| create_gp_font(face, size, true)).map(Box::new);
    gp_font_raw(PCWSTR(wide.as_ptr()), size, bold).map(|(font, line)| GpFontHandle(font, size, heavy, line))
}

fn gp_format_raw(flags: u32) -> Option<GpFormatHandle> {
    if !gdiplus_ready() { return None; }
    let format = clone_typographic_format()?;
    unsafe {
        let align = if flags & DT_CENTER.0 != 0 {
            StringAlignmentCenter
        } else if flags & DT_RIGHT.0 != 0 {
            StringAlignmentFar
        } else {
            StringAlignmentNear
        };
        let line_align = if flags & DT_VCENTER.0 != 0 {
            StringAlignmentCenter
        } else if flags & DT_BOTTOM.0 != 0 {
            StringAlignmentFar
        } else {
            StringAlignmentNear
        };
        let mut fmt_flags = StringFormatFlagsNoFitBlackBox.0 | StringFormatFlagsMeasureTrailingSpaces.0;
        if flags & DT_SINGLELINE.0 != 0 {
            fmt_flags |= StringFormatFlagsNoWrap.0;
        } else if flags & DT_WORDBREAK.0 != 0 {
            fmt_flags |= StringFormatFlagsLineLimit.0;
        }
        if flags & DT_NOCLIP.0 != 0 {
            fmt_flags |= StringFormatFlagsNoClip.0;
        }
        let trimming = if flags & DT_END_ELLIPSIS.0 != 0 {
            StringTrimmingEllipsisCharacter
        } else {
            StringTrimmingNone
        };
        GdipSetStringFormatAlign(format, align);
        GdipSetStringFormatLineAlign(format, line_align);
        GdipSetStringFormatFlags(format, fmt_flags);
        GdipSetStringFormatTrimming(format, trimming);
    }
    Some(GpFormatHandle(format))
}

fn with_gp_format<R>(flags: u32, f: impl FnOnce(*mut GpStringFormat) -> R) -> Option<R> {
    TEXT_FORMATS.with_borrow_mut(|formats| {
        if !formats.contains_key(&flags) {
            let handle = gp_format_raw(flags)?;
            if formats.len() >= 32 { formats.clear(); }
            formats.insert(flags, handle);
        }
        formats.get(&flags).map(|handle| f(handle.0))
    })
}

fn snap_utf16(text: &[u16], mut index: usize) -> usize {
    while index > 0 && index < text.len() && (0xDC00..=0xDFFF).contains(&text[index]) {
        index -= 1;
    }
    index
}

fn ellipsize_gp(font: &GpFontHandle, text: &[u16], max_width: f32) -> Option<Vec<u16>> {
    if max_width <= 0.0 { return Some(Vec::new()); }
    let (full_w, _, _) = measure_gp_text(font, text, None)?;
    if full_w <= max_width + 0.25 { return None; }
    let mut lo = 0_usize;
    let mut hi = text.len();
    let mut best = Vec::new();
    let mut buf = Vec::with_capacity(text.len() + 1);
    while lo <= hi {
        let raw_mid = lo + (hi - lo) / 2;
        let mid = snap_utf16(text, raw_mid);
        buf.clear();
        buf.extend_from_slice(&text[..mid]);
        while buf.last() == Some(&0x0020) { buf.pop(); }
        buf.push(0x2026);
        let fits = measure_gp_text(font, &buf, None).is_some_and(|(w, _, _)| w <= max_width + 0.25);
        if fits {
            best.clear();
            best.extend_from_slice(&buf);
            if raw_mid >= text.len() { break; }
            lo = raw_mid + 1;
        } else if raw_mid == 0 {
            break;
        } else {
            hi = raw_mid - 1;
        }
    }
    Some(best)
}

pub(super) fn draw_gp_text_f(dc: HDC, font: &GpFontHandle, area: RectF, argb: u32, text: &[u16], flags: u32, subpixel: bool) -> bool {
    if text.is_empty() { return true; }
    let (truncated, area, flags) = prepare_gp_text(font, area, text, flags);
    if flags & DT_WORDBREAK.0 != 0 && flags & (DT_VCENTER.0 | DT_BOTTOM.0) == 0 && let Some(rows) = wrapped_rows(dc, font, area, text) {
        return rows.into_iter().enumerate().all(|(index, row)| {
            let cell = RectF { Y: (area.Y + index as f32 * font.3.height).round(), Height: font.3.height * 1.5, ..area };
            draw_gp_line(dc, font, cell, argb, row, flags, subpixel)
        });
    }
    draw_gp_line(dc, font, area, argb, truncated.as_deref().unwrap_or(text), flags, subpixel)
}

fn wrapped_rows<'a>(dc: HDC, font: &GpFontHandle, area: RectF, text: &'a [u16]) -> Option<Vec<&'a [u16]>> {
    if area.Height < font.3.height { return None; }
    let canvas = Canvas::new(dc)?;
    let cell = RectF { Height: font.3.height * 1.5, ..area };
    let limit = ((area.Height - font.3.height) / font.3.height) as usize + 1;
    let first_line = |rest: &[u16]| with_gp_format(DT_WORDBREAK.0, |format| fitted_line(&canvas, font.0, font.1, format, rest, &cell)).flatten();
    split_rows(text, limit, first_line).filter(|rows| rows_fit(rows, first_line))
}

fn rows_fit(rows: &[&[u16]], first_line: impl Fn(&[u16]) -> Option<usize>) -> bool {
    rows.len() > 1 && rows[..rows.len() - 1].iter().all(|row| row.is_empty() || first_line(row) == Some(row.len()))
}

fn split_rows(text: &[u16], limit: usize, first_line: impl Fn(&[u16]) -> Option<usize>) -> Option<Vec<&[u16]>> {
    let (mut rows, mut rest) = (Vec::new(), text);
    while !rest.is_empty() && rows.len() < limit {
        let taken = if rows.len() + 1 == limit { rest.len() } else { first_line(rest)? };
        let (head, tail) = rest.split_at(taken.min(rest.len()));
        let end = head.iter().rposition(|&unit| !matches!(unit, 9 | 10 | 13 | 32)).map_or(0, |index| index + 1);
        rows.push(&head[..end]);
        rest = tail;
    }
    Some(rows)
}

fn fitted_line(canvas: &Canvas, font: *const GpFont, size: f32, format: *const GpStringFormat, text: &[u16], cell: &RectF) -> Option<usize> {
    let length = text.len().try_into().ok()?;
    let (mut bounds, mut fitted, mut lines) = (RectF::default(), 0, 0);
    let measured = unsafe {
        GdipSetTextRenderingHint(canvas.0, gp_text_hint(size));
        GdipSetTextContrast(canvas.0, 0);
        GdipMeasureString(canvas.0, PCWSTR(text.as_ptr()), length, font, cell, format, &mut bounds, &mut fitted, &mut lines).0 == 0
    };
    (measured && fitted > 0).then_some(fitted as usize)
}

fn draw_gp_line(dc: HDC, font: &GpFontHandle, area: RectF, argb: u32, text: &[u16], flags: u32, subpixel: bool) -> bool {
    if text.is_empty() { return true; }
    if unsafe { GetGraphicsMode(dc) != GM_COMPATIBLE.0 } { return false; }
    if flags & DT_SINGLELINE.0 != 0 && let Some(runs) = font.runs(text) {
        let runs: Vec<_> = runs.map(|(font, run)| (font, run, measure_gp_text(font, run, None).map_or(0.0, |(width, _, _)| width))).collect();
        let spare = area.Width - runs.iter().map(|(_, _, width)| width).sum::<f32>();
        let mut left = area.X + if flags & DT_CENTER.0 != 0 { spare * 0.5 } else if flags & DT_RIGHT.0 != 0 { spare } else { 0.0 };
        let flags = flags & !(DT_CENTER.0 | DT_RIGHT.0);
        let baseline = area.Y + font.3.ascent;
        let settled = flags & (DT_VCENTER.0 | DT_BOTTOM.0) == 0;
        return runs.into_iter().all(|(font, run, width)| {
            let top = if settled { baseline - font.3.ascent } else { area.Y };
            let cell = RectF { X: left, Y: top, Width: (area.X + area.Width - left).max(0.0) + 1.0, ..area };
            left += width;
            draw_gp_line(dc, font, cell, argb, run, flags, subpixel)
        });
    }
    let std::result::Result::Ok(length) = i32::try_from(text.len()) else { return false; };
    let Some(canvas) = Canvas::new(dc) else { return false; };
    let hint = if subpixel || PressScale::active(dc).is_some() { TextRenderingHintAntiAlias } else { gp_text_hint(font.1) };
    with_gp_format(flags, |format| {
        canvas.with_brush(argb, |brush| unsafe {
            GdipSetTextRenderingHint(canvas.0, hint);
            GdipSetTextContrast(canvas.0, 0);
            GdipDrawString(canvas.0, PCWSTR(text.as_ptr()), length, font.0, &area, format, brush).0 == 0
        }) == Some(true)
    }) == Some(true)
}

fn prepare_gp_text(font: &GpFontHandle, area: RectF, text: &[u16], flags: u32) -> (Option<Vec<u16>>, RectF, u32) {
    let no_clip = flags & DT_NOCLIP.0 != 0;
    let single_ellipsis = !no_clip && flags & (DT_SINGLELINE.0 | DT_END_ELLIPSIS.0) == (DT_SINGLELINE.0 | DT_END_ELLIPSIS.0);
    let truncated = single_ellipsis.then(|| ellipsize_gp(font, text, area.Width)).flatten();
    let draw_flags = if single_ellipsis || flags & DT_SINGLELINE.0 != 0 { flags & !DT_END_ELLIPSIS.0 } else { flags };
    let open = single_ellipsis && area.Height >= font.1 && !text.iter().any(|unit| matches!(unit, 10 | 13));
    let area = RectF { Width: if no_clip { f32::from(u16::MAX) } else { area.Width }, ..area };
    let (area, draw_flags) = font.3.settle(area, draw_flags, font.1);
    (truncated, area, if open { draw_flags | DT_NOCLIP.0 } else { draw_flags })
}

pub(super) fn draw_gp_text(dc: HDC, font: &GpFontHandle, bounds: RECT, argb: u32, text: &[u16], flags: u32) -> bool {
    draw_gp_text_f(dc, font, rect_f(bounds), argb, text, flags, false)
}

pub(super) fn draw_gp_text_shifted(dc: HDC, font: &GpFontHandle, bounds: RECT, (dx, dy): (f32, f32), argb: u32, text: &[u16], flags: u32) -> bool {
    if text.is_empty() { return true; }
    let (truncated, mut area, draw_flags) = prepare_gp_text(font, rect_f(bounds), text, flags);
    area.X += dx;
    area.Y += dy;
    draw_gp_line(dc, font, area, argb, truncated.as_deref().unwrap_or(text), draw_flags, false)
}

pub(super) fn measure_gp_text(font: &GpFontHandle, text: &[u16], max_width: Option<f32>) -> Option<(f32, f32, i32)> {
    if text.is_empty() { return Some((0.0, 0.0, 1)); }
    if max_width.is_some() { return measure_gp(font, text, max_width); }
    if let Some(runs) = font.runs(text) {
        return runs.map(|(font, run)| measure_gp_text(font, run, None))
            .try_fold((0.0_f32, 0.0_f32, 1), |(width, height, _), run| run.map(|(w, h, _)| (width + w, height.max(h), 1)));
    }
    let key = font.0 as usize;
    let cached = LINE_SIZES.with_borrow(|sizes| sizes.get(&key).and_then(|lines| lines.get(text)).copied());
    if cached.is_some() { return cached; }
    let measured = measure_gp(font, text, None)?;
    LINE_SIZES.with_borrow_mut(|sizes| {
        let lines = sizes.entry(key).or_default();
        if lines.len() >= 1024 { lines.clear(); }
        lines.insert(text.to_vec(), measured);
    });
    Some(measured)
}

fn measure_gp(font: &GpFontHandle, text: &[u16], max_width: Option<f32>) -> Option<(f32, f32, i32)> {
    let length = i32::try_from(text.len()).ok()?;
    let flags = if max_width.is_some() { DT_WORDBREAK.0 } else { DT_SINGLELINE.0 };
    MEASURE_SURFACE.with_borrow_mut(|slot| {
        if slot.is_none() { *slot = Surface::new(1, 1).ok(); }
        let surface = slot.as_ref()?;
        let canvas = Canvas::new(surface.dc)?;
        let area = RectF {
            X: 0.0,
            Y: 0.0,
            Width: max_width.unwrap_or(f32::from(u16::MAX)),
            Height: f32::from(u16::MAX),
        };
        let mut bounds = RectF::default();
        let mut lines = 0;
        with_gp_format(flags, |format| unsafe {
            GdipSetTextRenderingHint(canvas.0, gp_text_hint(font.1));
            GdipSetTextContrast(canvas.0, 0);
            (GdipMeasureString(canvas.0, PCWSTR(text.as_ptr()), length, font.0, &area, format,
                &mut bounds, null_mut(), &mut lines).0 == 0).then_some((bounds.Width, bounds.Height, lines.max(1)))
        }).flatten()
    })
}

fn rect_f(bounds: RECT) -> RectF {
    let (w, h) = size(bounds);
    RectF { X: bounds.left as f32, Y: bounds.top as f32, Width: w as f32, Height: h as f32 }
}

fn gdiplus_ready() -> bool {
    if SHUTDOWN.get() { return false; }
    LIBRARY.with_borrow_mut(|slot| {
        if slot.is_none() {
            *slot = Library::start();
            if slot.is_none() {
                SHUTDOWN.set(true);
            }
        }
        slot.is_some()
    })
}

pub(super) fn shutdown() {
    SHUTDOWN.set(true);
    let _ = TEXT_FORMATS.try_with(|c| c.try_borrow_mut().map(|mut m| m.clear()));
    let _ = LINE_SIZES.try_with(|c| c.try_borrow_mut().map(|mut m| m.clear()));
    let _ = BRAND_LOGO.try_with(|c| c.try_borrow_mut().map(|mut v| *v = None));
    let _ = ICONS.try_with(|c| c.try_borrow_mut().map(|mut m| m.clear()));
    let _ = SHADOWS.try_with(|c| c.try_borrow_mut().map(|mut a| *a = [const { None }; 10]));
    let _ = BUTTON_SHADOW_TEXTURES.try_with(|c| c.try_borrow_mut().map(|mut a| *a = [const { None }; 16]));
    let _ = SCRIMS.try_with(|c| c.try_borrow_mut().map(|mut a| *a = [const { None }; 2]));
    let _ = MEASURE_SURFACE.try_with(|c| c.try_borrow_mut().map(|mut v| *v = None));
    let _ = LIBRARY.try_with(|c| c.try_borrow_mut().map(|mut v| *v = None));
}

pub(super) struct Canvas(*mut GpGraphics);

impl Canvas {
    pub fn new(dc: HDC) -> Option<Self> {
        if !gdiplus_ready() { return None; }
        let mut graphics = null_mut();
        if unsafe { GdipCreateFromHDC(dc, &mut graphics) }.0 != 0 { return None; }
        unsafe { GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias); }
        if let Some(scale) = PressScale::active(dc) {
            unsafe {
                GdipTranslateWorldTransform(graphics, scale.center.0, scale.center.1, MatrixOrderPrepend);
                GdipScaleWorldTransform(graphics, scale.factor, scale.factor, MatrixOrderPrepend);
                GdipTranslateWorldTransform(graphics, -scale.center.0, -scale.center.1, MatrixOrderPrepend);
            }
        }
        Some(Self(graphics))
    }

    fn with_brush<R>(&self, color: u32, draw: impl FnOnce(*mut GpBrush) -> R) -> Option<R> {
        let mut brush = null_mut();
        unsafe { (GdipCreateSolidFill(color, &mut brush).0 == 0).then(|| { let out = draw(brush.cast()); GdipDeleteBrush(brush.cast()); out }) }
    }

    fn with_pen<R>(&self, color: u32, width: f32, draw: impl FnOnce(*mut GpPen) -> R) -> Option<R> {
        let mut pen = null_mut();
        unsafe { (GdipCreatePen1(color, width, UnitPixel, &mut pen).0 == 0).then(|| { let out = draw(pen); GdipDeletePen(pen); out }) }
    }

    fn with_line_brush<R>(&self, area: &RectF, from: u32, to: u32, angle: Option<f32>, draw: impl FnOnce(*mut GpLineGradient) -> R) -> Option<R> {
        let mut brush = null_mut();
        unsafe {
            let status = match angle {
                Some(angle) => GdipCreateLineBrushFromRectWithAngle(area, from, to, angle, false, WrapModeTileFlipXY, &mut brush),
                None => GdipCreateLineBrushFromRect(area, from, to, LinearGradientModeVertical, WrapModeTileFlipXY, &mut brush),
            };
            if status.0 != 0 { return None; }
            let out = draw(brush);
            GdipDeleteBrush(brush.cast());
            Some(out)
        }
    }

    pub(super) fn press_scaled<R>(&self, area: RECT, theme: Theme, press: f32, depth: f32, draw: impl FnOnce() -> Option<R>) -> Option<R> {
        let factor = 1.0 - depth * press.clamp(0.0, 1.0);
        let (width, height) = size(area);
        if theme.contrast || factor >= 0.9995 || width <= 0 || height <= 0 { return draw(); }
        let center = (area.left as f32 + width as f32 * 0.5, area.top as f32 + height as f32 * 0.5);
        self.with_state(|| {
            unsafe {
                GdipTranslateWorldTransform(self.0, center.0, center.1, MatrixOrderPrepend);
                GdipScaleWorldTransform(self.0, factor, factor, MatrixOrderPrepend);
                GdipTranslateWorldTransform(self.0, -center.0, -center.1, MatrixOrderPrepend);
            }
            draw()
        })
    }

    fn with_state<R>(&self, draw: impl FnOnce() -> Option<R>) -> Option<R> {
        let mut state = 0;
        if unsafe { GdipSaveGraphics(self.0, &mut state) }.0 != 0 { return None; }
        let out = draw();
        unsafe { GdipRestoreGraphics(self.0, state); }
        out
    }

    pub fn fill(&self, bounds: RECT, color: u32) -> bool {
        let (w, h) = size(bounds);
        if w <= 0 || h <= 0 || color >> 24 == 0 { return true; }
        let draw = || self.with_brush(color, |b| unsafe { GdipFillRectangleI(self.0, b, bounds.left, bounds.top, w, h).0 == 0 });
        self.with_state(|| {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            draw()
        }).or_else(draw) == Some(true)
    }

    pub(super) fn solid_rect(dc: HDC, bounds: RECT, color: u32) -> bool {
        Self::new(dc).is_some_and(|canvas| {
            unsafe { GdipSetSmoothingMode(canvas.0, SmoothingModeNone) }.0 == 0 && canvas.fill(bounds, color)
        })
    }

    pub fn rounded(&self, bounds: RECT, radius: i32, color: u32, edge: u32) {
        if (color | edge) >> 24 == 0 { return; }
        let stroke = if edge >> 24 == 0 { 0.0 } else { 1.0 };
        if let Some(path) = Path::rounded(bounds, radius, stroke) { self.shape_centered(&path, color, edge, stroke); }
    }

    fn shape(&self, path: &Path, color: u32, edge: u32, stroke: f32) {
        if color >> 24 != 0 { self.with_brush(color, |b| unsafe { GdipFillPath(self.0, b, path.0) }); }
        if edge >> 24 != 0 { self.with_pen(edge, stroke, |p| unsafe { GdipDrawPath(self.0, p, path.0) }); }
    }

    fn shape_centered(&self, path: &Path, color: u32, edge: u32, stroke: f32) {
        let centered = self.with_state(|| {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            self.shape(path, color, edge, stroke);
            Some(())
        });
        if centered.is_none() { self.shape(path, color, edge, stroke); }
    }

    pub(super) fn panel(&self, bounds: RECT, radius: f32, dpi: u32, color: u32, edge: u32) {
        self.panel_f(rect_f(bounds), radius, dpi, color, edge);
    }

    pub(super) fn panel_f(&self, bounds: RectF, radius: f32, dpi: u32, color: u32, edge: u32) {
        let unit = dpi as f32 / 96.0;
        let stroke = if edge >> 24 == 0 { 0.0 } else { unit };
        if let Some(path) = Path::squircle(bounds, radius * unit, stroke) { self.shape_centered(&path, color, edge, stroke); }
    }

    pub fn glass(&self, bounds: RECT, radius: i32, dpi: u32, theme: Theme, color: u32, hot: bool) {
        if theme.contrast {
            self.rounded(bounds, scale(radius, dpi), color, theme.border);
            return;
        }
        let edge = if hot { theme.hot_border() } else { theme.border };
        self.panel(bounds, radius.max(4) as f32, dpi, color, edge);
        let width = size(bounds).0;
        let inset = scale(radius.max(8), dpi);
        if width > 2 * inset + scale(8, dpi) {
            let edge_px = scale(1, dpi).max(1);
            self.highlight(rect(bounds.left + inset, bounds.top + edge_px, width - 2 * inset, edge_px),
                theme.mix(0x88ffffff, 0x20ffffff));
        }
    }

    pub fn list_panel(&self, bounds: RECT, dpi: u32, theme: Theme) {
        if theme.contrast {
            self.rounded(bounds, scale(15, dpi), theme.card, theme.border);
            return;
        }
        self.panel(bounds, 15.0, dpi, theme.card, theme.border);
    }

    pub(super) fn pill_f(&self, x: f32, y: f32, w: f32, h: f32, color: u32) {
        if w <= 0.0 || h <= 0.0 || color >> 24 == 0 { return; }
        let area = RectF { X: x, Y: y, Width: w, Height: h };
        let Some(path) = Path::pill(area, 0.0) else { return; };
        if self.with_state(|| {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            self.shape(&path, color, 0, 0.0);
            Some(())
        }).is_none() {
            self.shape(&path, color, 0, 0.0);
        }
    }

    pub(super) fn text_button_pose(&self, bounds: RECT, dpi: u32, theme: Theme, tone: Tone, pose: ButtonPose) {
        let primary = matches!(tone, Tone::Primary | Tone::Danger);
        let stroke = dpi as f32 / 96.0;
        let opacity = motion::level(0.45 + 0.55 * pose.en);
        let area = rect_f(bounds);
        let radius = (area.Height * 0.285).min(10.5 * stroke);
        let (Some(fill), Some(border_path)) = (Path::squircle(area, radius, 0.0), Path::squircle(area, radius, stroke)) else { return; };
        let overlays = match tone {
            Tone::Primary | Tone::Danger => [(0x1cffffff, pose.hover), (0x32000000, pose.press)],
            Tone::Sidebar => [(theme.mix(0x3affffff, 0x1affffff), pose.hover), (theme.mix(0x1c0f172a, 0x2cffffff), pose.press)],
            Tone::Secondary => [(theme.hover, pose.hover), (theme.mix(0x180f172a, 0x26ffffff), pose.press)],
        };
        let (from, to) = match tone {
            Tone::Primary => theme.action_gradient(),
            Tone::Danger => (theme.mix(0xffff453a, 0xffff5147), theme.danger),
            Tone::Sidebar => (theme.mix(0x84ffffff, 0x20ffffff), theme.mix(0x5cffffff, 0x12ffffff)),
            Tone::Secondary => theme.glass_button(),
        };
        self.clip(bounds, || {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            self.with_line_brush(&area, faded_ink(from, opacity), faded_ink(to, opacity), None, |brush| unsafe {
                GdipFillPath(self.0, brush.cast(), fill.0);
            });
            for (overlay, level) in overlays {
                if level > 0.001 { self.shape(&fill, faded_ink(faded_ink(overlay, motion::level(level)), opacity), 0, stroke); }
            }
            if theme.contrast {
                self.shape(&border_path, 0, theme.border, stroke);
            } else if primary {
                let shine = faded_ink(0x40ffffff, opacity);
                let clear = shine & 0x00ffffff;
                self.with_line_brush(&area, shine, clear, None, |brush| unsafe {
                    if GdipSetLinePresetBlend(brush, [shine, clear, clear].as_ptr(), [0.0, 0.45, 1.0].as_ptr(), 3).0 != 0 { return; }
                    let mut pen = null_mut();
                    if GdipCreatePen2(brush.cast(), stroke, UnitPixel, &mut pen).0 != 0 { return; }
                    GdipDrawPath(self.0, pen, border_path.0);
                    GdipDeletePen(pen);
                });
            } else {
                let edge = if tone == Tone::Sidebar { theme.mix(0x200f172a, 0x28ffffff) } else { theme.mix(0x180f172a, 0x22ffffff) };
                self.shape(&border_path, 0, faded_ink(edge, opacity), stroke);
            }
            Some(())
        });
    }

    pub fn tile(&self, bounds: RectF, radius: f32, from: u32, to: u32, edge: u32, stroke: f32) -> bool {
        if bounds.Width <= stroke || bounds.Height <= stroke { return true; }
        let Some(path) = Path::squircle(bounds, radius, stroke) else { return false; };
        let filled = self.with_line_brush(&bounds, from, to, Some(70.0), |b| unsafe {
            GdipFillPath(self.0, b.cast(), path.0).0 == 0
        }) == Some(true);
        if !filled { return false; }
        if stroke > 0.01 && edge >> 24 != 0 {
            return self.with_pen(edge, stroke, |p| unsafe { GdipDrawPath(self.0, p, path.0).0 == 0 }) == Some(true);
        }
        true
    }

    pub fn progress(&self, strip: RECT, radius: i32, ink: u32, milliseconds: Option<u64>) {
        let (width, height) = size(strip);
        if width <= 0 || height <= 0 { return; }
        let indicator = ((i64::from(width) * 35 + 50) / 100) as i32;
        if indicator <= 0 { return; }
        let travel = i64::from(width) + i64::from(indicator);
        let offset = milliseconds.map_or(width / 3, |time| {
            ((travel * (time % 1300) as i64 + 650) / 1300 - i64::from(indicator)) as i32
        });
        if offset >= width || offset + indicator <= 0 { return; }
        let fill = rect(strip.left + offset, strip.top, indicator, height);
        if offset >= 0 && offset + indicator <= width {
            self.rounded(fill, radius, ink, 0);
        } else {
            self.clip(strip, || { self.rounded(fill, radius, ink, 0); Some(()) });
        }
    }

    pub(super) fn ring(&self, bounds: RECT, stroke: f32, arc: Option<(f32, f32)>, (from, to): (u32, u32), angle: f32) {
        let area = rect_f(bounds);
        let inset = stroke / 2.0;
        let (x, y, w, h) = (area.X + inset, area.Y + inset, area.Width - stroke, area.Height - stroke);
        if w <= 0.0 || h <= 0.0 { return; }
        self.with_state(|| self.with_line_brush(&area, from, to, Some(angle), |brush| unsafe {
            GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf);
            let mut pen = null_mut();
            if GdipCreatePen2(brush.cast(), stroke, UnitPixel, &mut pen).0 != 0 { return; }
            GdipSetPenStartCap(pen, LineCapRound);
            GdipSetPenEndCap(pen, LineCapRound);
            match arc {
                Some((start, sweep)) => GdipDrawArc(self.0, pen, x, y, w, h, start, sweep),
                None => GdipDrawEllipse(self.0, pen, x, y, w, h),
            };
            GdipDeletePen(pen);
        }));
    }

    pub fn clip<T>(&self, bounds: RECT, draw: impl FnOnce() -> Option<T>) -> Option<T> {
        let (w, h) = size(bounds);
        self.with_state(|| {
            (unsafe { GdipSetClipRectI(self.0, bounds.left, bounds.top, w, h, CombineModeIntersect) }.0 == 0).then(draw).flatten()
        })
    }

    pub fn highlight(&self, bounds: RECT, ink: u32) {
        let (width, height) = size(bounds);
        if width < 2 || height < 1 { return; }
        let clear = ink & 0x00ffffff;
        let area = RectF { X: bounds.left as f32, Y: bounds.top as f32, Width: width as f32, Height: height as f32 };
        let mut brush = null_mut();
        unsafe {
            if GdipCreateLineBrushFromRect(&area, clear, clear, LinearGradientModeHorizontal, WrapModeTileFlipXY, &mut brush).0 == 0 {
                if GdipSetLinePresetBlend(brush, [clear, ink, clear].as_ptr(), [0.0, 0.5, 1.0].as_ptr(), 3).0 == 0 {
                    GdipFillRectangleI(self.0, brush.cast(), bounds.left, bounds.top, width, height);
                }
                GdipDeleteBrush(brush.cast());
            }
        }
    }

    pub fn modal_panel(&self, bounds: RECT, dpi: u32, theme: Theme, details: bool) {
        let (width, height) = size(bounds);
        let stroke = dpi as f32 / 96.0;
        let Some(path) = Path::squircle(rect_f(bounds), MODAL_CORNER * stroke, stroke) else { return; };
        self.shape(&path, theme.dialog_background(), theme.border, stroke);
        let edge = scale(1, dpi);
        if details && !theme.contrast {
            self.rounded(rect(bounds.left + edge, bounds.top + edge, width - 2 * edge, height - 2 * edge), scale(15, dpi), theme.mix(0xf0ffffff, 0xf0131a29), 0);
        }
        if !theme.contrast {
            let inset = scale(20, dpi);
            self.highlight(rect(bounds.left + inset, bounds.top + edge, width - 2 * inset, edge), theme.mix(0xccffffff, 0x40ffffff));
        }
    }

    pub(super) fn mark(&self, points: &[(f32, f32)], color: u32, width: f32) {
        let points: Vec<PointF> = points.iter().map(|&(x, y)| PointF { X: x, Y: y }).collect();
        if points.len() < 2 { return; }
        self.with_pen(color, width, |p| unsafe {
            GdipSetPenLineJoin(p, LineJoinRound);
            GdipSetPenStartCap(p, LineCapRound);
            GdipSetPenEndCap(p, LineCapRound);
            GdipDrawLines(self.0, p, points.as_ptr(), points.len() as i32);
        });
    }

    pub(super) fn segment_track(&self, bounds: RECT, theme: Theme) {
        let (fill, edge) = if theme.contrast { (theme.chip, theme.border) } else { (theme.track, 0) };
        let radius = (size(bounds).1 * 28 + 50) / 100;
        self.rounded(bounds, radius, fill, edge);
    }

    pub(super) fn segment_thumb(&self, bounds: RECT, dpi: u32, theme: Theme, press: f32) {
        let (width, height) = size(bounds);
        if width <= 0 || height <= 0 { return; }
        let radius = (height * 24 + 50) / 100;
        if theme.contrast {
            self.rounded(bounds, radius, theme.active, theme.border);
            return;
        }
        let lift = faded_ink(theme.mix(0x1e000000, 0x45000000), motion::level(1.0 - 0.6 * press));
        self.rounded(rect(bounds.left, bounds.top + scale(1, dpi).max(1), width, height), radius, lift, 0);
        self.rounded(bounds, radius, theme.mix(0xffffffff, 0x36ffffff), theme.mix(0x12000000, 0x22ffffff));
    }

    pub(super) fn outline(&self, bounds: RectF, radius: f32, color: u32, width: f32) {
        if let Some(path) = Path::squircle(bounds, radius, 0.0) {
            self.with_pen(color, width, |p| unsafe { GdipDrawPath(self.0, p, path.0) });
        }
    }

    pub(super) fn focus_ring(&self, bounds: RECT, radius: f32, color: u32) {
        let stroke = 2.0;
        let Some(path) = Path::squircle(rect_f(bounds), radius, stroke) else { return; };
        self.with_state(|| {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            self.shape(&path, 0, color, stroke);
            Some(())
        });
    }

    pub(super) fn pip(&self, bounds: RectF, (from, to): (u32, u32)) {
        let Some(path) = Path::pill(bounds, 0.0) else { return; };
        self.with_state(|| {
            unsafe { GdipSetPixelOffsetMode(self.0, PixelOffsetModeHalf); }
            self.with_line_brush(&bounds, from, to, None, |brush| unsafe { GdipFillPath(self.0, brush.cast(), path.0); })
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
struct WrappedTextStyle {
    size: (i32, i32),
    line_width: f32,
    ink: u32,
}

struct WrappedTextRaster {
    style: WrappedTextStyle,
    image: Surface,
    bounds: RECT,
}

#[derive(Default)]
struct WrappedTextCache {
    previous: Option<WrappedTextStyle>,
    raster: Option<Scratch<WrappedTextRaster>>,
}

pub(super) struct TextLayout {
    text: Vec<u16>,
    font: *mut GpFont,
    size: f32,
    line: LineMetrics,
    format: *mut GpStringFormat,
    pitch: f32,
    wrapped: RefCell<WrappedTextCache>,
}

impl TextLayout {
    pub fn ui(value: &str, size: f32, weight: i32, display: bool) -> Option<Self> {
        let (face, bold) = super::paint::ui_face(if weight >= 550 && has_east_asian(value) { 700 } else { weight }, display);
        let wide: Vec<u16> = face.encode_utf16().chain(Some(0)).collect();
        Self::new(value, PCWSTR(wide.as_ptr()), size, bold)
    }

    pub fn new(value: &str, face: PCWSTR, size: f32, bold: bool) -> Option<Self> {
        let (font, line) = gp_font_raw(face, size, bold)?;
        let Some(format) = clone_typographic_format() else {
            unsafe { GdipDeleteFont(font); }
            return None;
        };
        let text = Self { text: value.encode_utf16().collect(), font, size, line, format, pitch: 0.0,
            wrapped: RefCell::default() };
        unsafe {
            GdipSetStringFormatFlags(text.format, StringFormatFlagsNoFitBlackBox.0 | StringFormatFlagsLineLimit.0);
            GdipSetStringFormatTrimming(text.format, StringTrimmingEllipsisCharacter);
        }
        Some(text)
    }

    pub fn spaced(mut self, pitch: f32) -> Self {
        self.pitch = pitch;
        self
    }

    fn metrics(&self, canvas: &Canvas, width: f32) -> Option<(RectF, i32)> {
        if self.text.is_empty() { return Some((RectF::default(), 0)); }
        let area = RectF { X: 0.0, Y: 0.0, Width: width, Height: f32::from(u16::MAX) };
        let mut bounds = RectF::default();
        let mut lines = 0;
        let length = self.text.len().try_into().ok()?;
        unsafe {
            GdipSetTextRenderingHint(canvas.0, gp_text_hint(self.size));
            GdipSetTextContrast(canvas.0, 0);
            (GdipMeasureString(canvas.0, PCWSTR(self.text.as_ptr()), length, self.font, &area, self.format,
                &mut bounds, null_mut(), &mut lines).0 == 0).then_some((bounds, lines))
        }
    }

    pub fn measure(&self, canvas: &Canvas, width: f32) -> Option<(f32, f32)> {
        self.metrics(canvas, width).map(|(bounds, _)| (bounds.Width, bounds.Height))
    }

    pub fn lines(&self, canvas: &Canvas, width: f32) -> Option<i32> {
        self.metrics(canvas, width).map(|(_, lines)| lines)
    }

    pub fn draw(&self, canvas: &Canvas, bounds: RECT, color: u32) -> Option<()> {
        let area = self.line.settle(rect_f(bounds), DT_WORDBREAK.0, self.size).0;
        let cell = RectF { Height: self.line.height * 1.5, ..area };
        let limit = if area.Height < self.line.height { 0 } else { ((area.Height - self.line.height) / self.line.height) as usize + 1 };
        let Some(rows) = self.rows(canvas, &cell, limit).filter(|rows| rows_fit(rows, |row| self.first_line(canvas, row, &cell))) else {
            return self.draw_in(canvas, area, color, &self.text);
        };
        rows.iter().enumerate().try_for_each(|(index, row)| {
            self.draw_in(canvas, RectF { Y: (area.Y + index as f32 * self.line.height).round(), ..cell }, color, row)
        })
    }

    pub fn draw_scaled(&self, canvas: &Canvas, bounds: RECT, origin: (f32, f32), scale: f32, color: u32) -> Option<()> {
        if (scale - 1.0).abs() < 0.002 {
            return self.draw(canvas, bounds, color);
        }
        if self.text.is_empty() { return Some(()); }
        let length = self.text.len().try_into().ok()?;
        let area = rect_f(bounds);
        let factor = scale.max(0.05);
        canvas.with_state(|| {
            canvas.with_brush(color, |brush| unsafe {
                GdipTranslateWorldTransform(canvas.0, origin.0, origin.1, MatrixOrderPrepend);
                GdipScaleWorldTransform(canvas.0, factor, factor, MatrixOrderPrepend);
                GdipTranslateWorldTransform(canvas.0, -origin.0, -origin.1, MatrixOrderPrepend);
                GdipSetTextRenderingHint(canvas.0, TextRenderingHintAntiAlias);
                GdipSetTextContrast(canvas.0, 0);
                (GdipDrawString(canvas.0, PCWSTR(self.text.as_ptr()), length, self.font, &area, self.format, brush).0 == 0)
                    .then_some(())
            }).flatten()
        })
    }

    pub fn draw_cached_wrapped(&self, dc: HDC, canvas: Option<Canvas>, bounds: RECT, width: f32, color: u32) -> Option<()> {
        if self.text.is_empty() { return Some(()); }
        let (w, h) = size(bounds);
        let style = WrappedTextStyle { size: (w, h), line_width: width, ink: color };
        if super::acrylic::alpha_valid() && w > 0 && h > 0 && i64::from(w) * i64::from(h) <= 262_144
            && width.is_finite() && width > 0.0 && unsafe {
                GetGraphicsMode(dc) == GM_COMPATIBLE.0 && GetMapMode(dc) == MM_TEXT && GetLayout(dc) == 0
                    && GetObjectType(HGDIOBJ(dc.0)) == OBJ_MEMDC.0 as u32
            }
            && let std::result::Result::Ok(mut cache) = self.wrapped.try_borrow_mut()
        {
            let current = |raster: &WrappedTextRaster| raster.style == style;
            if cache.previous.replace(style) == Some(style)
                && cache.raster.as_ref().is_none_or(|raster| !raster.borrow().as_ref().is_some_and(current))
            {
                *cache.raster.get_or_insert_default().borrow_mut() = self.rasterize_wrapped(style);
            }
            let raster = cache.raster.as_ref().map(|raster| raster.borrow());
            if let Some(raster) = raster.as_deref().and_then(Option::as_ref).filter(|&raster| current(raster)) {
                drop(canvas);
                let (width, height) = size(raster.bounds);
                let target = rect(bounds.left + raster.bounds.left, bounds.top + raster.bounds.top, width, height);
                if raster.image.blend_opacity(dc, target, raster.bounds, 255) { return Some(()); }
                super::acrylic::fail();
                return None;
            }
        }
        let canvas = canvas.or_else(|| Canvas::new(dc))?;
        self.draw_wrapped(&canvas, bounds, width, color)
    }

    fn rasterize_wrapped(&self, style: WrappedTextStyle) -> Option<WrappedTextRaster> {
        let (width, height) = style.size;
        let mut image = Surface::new(width, height).ok()?;
        image.write_pixels(|pixels| pixels.fill(0));
        self.draw_wrapped(&Canvas::new(image.dc)?, rect(0, 0, width, height), style.line_width, style.ink)?;
        let mut bounds = RECT { left: width, top: height, right: 0, bottom: 0 };
        let mut valid = true;
        image.write_pixels(|pixels| {
            for (y, row) in pixels.chunks_exact(width as usize).enumerate() {
                for (x, &pixel) in row.iter().enumerate() {
                    if pixel == 0 { continue; }
                    let [b, g, r, a] = pixel.to_le_bytes();
                    if b.max(g).max(r) > a {
                        valid = false;
                        return;
                    }
                    bounds.left = bounds.left.min(x as i32);
                    bounds.top = bounds.top.min(y as i32);
                    bounds.right = bounds.right.max(x as i32 + 1);
                    bounds.bottom = bounds.bottom.max(y as i32 + 1);
                }
            }
        });
        valid.then_some(WrappedTextRaster { style, image, bounds })
    }

    fn draw_wrapped(&self, canvas: &Canvas, bounds: RECT, width: f32, color: u32) -> Option<()> {
        let area = RectF { X: bounds.left as f32, Y: bounds.top as f32, Width: width, Height: size(bounds).1 as f32 + 0.5 };
        if self.pitch <= 0.0 { return canvas.clip(bounds, || self.draw_in(canvas, area, color, &self.text)); }
        let mut line = 0.0;
        if unsafe { GdipGetFontHeight(self.font, canvas.0, &mut line) }.0 != 0 || line <= 0.0 { return None; }
        let cell = RectF { Height: line * 1.5, ..area };
        let limit = if area.Height < line { 0 } else { ((area.Height - line) / self.pitch) as usize + 1 };
        let rows = self.rows(canvas, &cell, limit)?;
        canvas.clip(bounds, || rows.iter().enumerate().try_for_each(|(index, row)| {
            self.draw_in(canvas, RectF { Y: (area.Y + index as f32 * self.pitch).round(), ..cell }, color, row)
        }))
    }

    fn rows(&self, canvas: &Canvas, cell: &RectF, limit: usize) -> Option<Vec<&[u16]>> {
        split_rows(&self.text, limit, |rest| self.first_line(canvas, rest, cell))
    }

    fn first_line(&self, canvas: &Canvas, text: &[u16], cell: &RectF) -> Option<usize> {
        unsafe { GdipSetStringFormatTrimming(self.format, StringTrimmingNone); }
        let fitted = fitted_line(canvas, self.font, self.size, self.format, text, cell);
        unsafe { GdipSetStringFormatTrimming(self.format, StringTrimmingEllipsisCharacter); }
        fitted
    }

    fn draw_in(&self, canvas: &Canvas, area: RectF, color: u32, text: &[u16]) -> Option<()> {
        if text.is_empty() { return Some(()); }
        let length = text.len().try_into().ok()?;
        canvas.with_brush(color, |brush| unsafe {
            GdipSetTextRenderingHint(canvas.0, gp_text_hint(self.size));
            GdipSetTextContrast(canvas.0, 0);
            GdipDrawString(canvas.0, PCWSTR(text.as_ptr()), length, self.font, &area, self.format, brush).0 == 0
        })?.then_some(())
    }
}

impl Drop for TextLayout {
    fn drop(&mut self) {
        unsafe {
            if !self.font.is_null() { GdipDeleteFont(self.font); }
            if !self.format.is_null() { GdipDeleteStringFormat(self.format); }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) { unsafe { GdipDeleteGraphics(self.0); } }
}

struct Path(*mut GpPath);

impl Path {
    fn new() -> Option<Self> {
        let mut path = null_mut();
        (unsafe { GdipCreatePath(FillModeWinding, &mut path) }.0 == 0).then_some(Self(path))
    }

    fn contour(chains: &[Chain]) -> Option<Self> {
        let path = Self::new()?;
        let complete = chains.iter().all(|chain| {
            let points: Vec<PointF> = chain.iter().map(|&(x, y)| PointF { X: x, Y: y }).collect();
            unsafe { GdipAddPathBeziers(path.0, points.as_ptr(), points.len() as i32) }.0 == 0
        }) && unsafe { GdipClosePathFigure(path.0) }.0 == 0;
        complete.then_some(path)
    }

    fn squircle(bounds: RectF, radius: f32, stroke: f32) -> Option<Self> {
        let inset = stroke * 0.5;
        let (w, h) = (bounds.Width - stroke, bounds.Height - stroke);
        if w <= 0.0 || h <= 0.0 { return None; }
        Self::contour(&g2_contour(bounds.X + inset, bounds.Y + inset, w, h, radius))
    }

    fn pill(bounds: RectF, inset: f32) -> Option<Self> {
        let (w, h) = (bounds.Width - 2.0 * inset, bounds.Height - 2.0 * inset);
        if w <= 0.0 || h <= 0.0 { return None; }
        Self::contour(&capsule(bounds.X + inset, bounds.Y + inset, w, h))
    }

    fn rounded(bounds: RECT, radius: i32, stroke: f32) -> Option<Self> {
        let (w, h) = size(bounds);
        if w < 2 || h < 2 { return None; }
        if radius < 1 {
            let path = Self::new()?;
            unsafe { GdipAddPathRectangleI(path.0, bounds.left, bounds.top, w, h); }
            return Some(path);
        }
        Self::squircle(rect_f(bounds), radius as f32, stroke)
    }
}

impl Drop for Path {
    fn drop(&mut self) { unsafe { GdipDeletePath(self.0); } }
}

type Chain = Vec<(f32, f32)>;

fn g2_contour(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Vec<Chain> {
    let e = radius.max(0.0) * G2_REACH;
    if 2.0 * e >= w.min(h) { return capsule(x, y, w, h); }
    [(x, y, 1.0, 1.0, false), (x, y + h, 1.0, -1.0, true), (x + w, y + h, -1.0, -1.0, false), (x + w, y, -1.0, 1.0, true)]
        .iter()
        .map(|&(cx, cy, sx, sy, reverse)| {
            let mut chain = g2_corner(cx, cy, sx, sy, e);
            if reverse { chain.reverse(); }
            chain
        })
        .collect()
}

fn g2_corner(cx: f32, cy: f32, sx: f32, sy: f32, e: f32) -> Chain {
    const G2_CORNER: [(f32, f32); 10] = [
        (1.0, 0.0), (0.718753, 0.0), (0.522644, 0.0), (0.348245, 0.094690),
        (0.240995, 0.152923), (0.152923, 0.240995), (0.094690, 0.348245),
        (0.0, 0.522644), (0.0, 0.718753), (0.0, 1.0),
    ];
    G2_CORNER.iter().map(|&(u, v)| (cx + sx * u * e, cy + sy * v * e)).collect()
}

fn capsule(x: f32, y: f32, w: f32, h: f32) -> Vec<Chain> {
    let vertical = h > w;
    let (long, short) = if vertical { (h, w) } else { (w, h) };
    let half = short * 0.5;
    let r = CAPSULE_RADIUS * half;
    let (sn, cs) = CAPSULE_SWEEP.sin_cos();
    let (ax, ay) = (r - r * cs, half - r * sn);
    let bx = ax + ay * sn / cs;
    let reach = 1.5 * (ay / cs).powi(2) / (r * cs);
    let (cx, dx) = (bx + reach, bx + 1.9 * reach);
    if 2.0 * dx > long { return vec![ellipse(x, y, w, h)]; }
    let mut end = vec![(dx, 0.0), (cx, 0.0), (bx, 0.0), (ax, ay)];
    let turn = std::f32::consts::PI;
    arc(&mut end, (r, half), r, turn + CAPSULE_SWEEP, turn);
    arc(&mut end, (r, half), r, turn, turn - CAPSULE_SWEEP);
    end.extend([(bx, short), (cx, short), (dx, short)]);
    let place = |&(u, v): &(f32, f32)| if vertical { (x + v, y + u) } else { (x + u, y + v) };
    vec![end.iter().map(place).collect(), end.iter().map(|&(u, v)| place(&(long - u, short - v))).collect()]
}

fn arc(chain: &mut Chain, (cx, cy): (f32, f32), r: f32, from: f32, to: f32) {
    let k = 4.0 / 3.0 * ((to - from) / 4.0).tan() * r;
    let ((s0, c0), (s1, c1)) = (from.sin_cos(), to.sin_cos());
    chain.extend([(cx + r * c0 - k * s0, cy + r * s0 + k * c0), (cx + r * c1 + k * s1, cy + r * s1 - k * c1), (cx + r * c1, cy + r * s1)]);
}

fn ellipse(x: f32, y: f32, w: f32, h: f32) -> Chain {
    let (rx, ry) = (w * 0.5, h * 0.5);
    let (cx, cy) = (x + rx, y + ry);
    let mut chain = vec![(cx + rx, cy)];
    for quarter in 0..4 {
        let from = quarter as f32 * std::f32::consts::FRAC_PI_2;
        let mut part = Vec::with_capacity(3);
        arc(&mut part, (0.0, 0.0), 1.0, from, from + std::f32::consts::FRAC_PI_2);
        chain.extend(part.iter().map(|&(u, v)| (cx + u * rx, cy + v * ry)));
    }
    chain
}

pub(super) fn g2_outline(width: i32, height: i32, radius: f32) -> Vec<POINT> {
    const STEPS: usize = 8;
    let mut points = Vec::new();
    for chain in g2_contour(0.0, 0.0, width as f32, height as f32, radius) {
        points.push(chain[0]);
        for segment in chain.windows(4).step_by(3) {
            for step in 1..=STEPS {
                let t = step as f32 / STEPS as f32;
                let s = 1.0 - t;
                let (a, b, c, d) = (s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t);
                points.push((
                    a * segment[0].0 + b * segment[1].0 + c * segment[2].0 + d * segment[3].0,
                    a * segment[0].1 + b * segment[1].1 + c * segment[2].1 + d * segment[3].1,
                ));
            }
        }
    }
    points.iter().map(|&(x, y)| POINT { x: x.round() as i32, y: y.round() as i32 }).collect()
}

pub(super) const fn argb(color: COLORREF) -> u32 {
    0xff000000 | ((color.0 & 255) << 16) | (color.0 & 0xff00) | ((color.0 >> 16) & 255)
}

pub(super) const fn color(argb: u32) -> COLORREF { rgb(argb) }

#[derive(Clone, Copy)]
pub(super) struct Theme {
    pub dark: bool,
    pub night: f32,
    pub quiet: bool,
    pub contrast: bool,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub card: u32,
    pub strong: u32,
    pub border: u32,
    pub hover: u32,
    pub pressed: u32,
    pub active: u32,
    pub chip: u32,
    pub separator: u32,
    pub focus: u32,
    pub warn: u32,
    pub ok: u32,
    pub danger: u32,
    pub track: u32,
}

impl Theme {
    pub fn new(palette: &Palette, dark: bool) -> Self {
        Self::at(palette, dark, f32::from(dark), false)
    }

    pub fn at(palette: &Palette, dark: bool, night: f32, quiet: bool) -> Self {
        let pick = |light, dark_color| super::motion::mix_color(light, dark_color, night);
        if palette.high_contrast {
            let text = argb(palette.text);
            let base = argb(palette.base);
            return Self {
                dark, night: f32::from(dark), quiet: false, contrast: true, text, muted: text, accent: text, card: base, strong: base, border: text,
                hover: base, pressed: base, active: base, chip: base, separator: text,
                focus: text, warn: text, ok: text, danger: text, track: text,
            };
        }
        Self {
            dark, night, quiet, contrast: false,
            text: pick(0xff1d1d1f, 0xfff5f5f7), muted: pick(0xff48484d, 0xffa8aab3),
            accent: pick(0xff007aff, 0xff0a84ff),
            card: pick(0xd6ffffff, 0x16ffffff), strong: pick(0xecffffff, 0x20ffffff),
            border: pick(0x140f172a, 0x1fffffff), hover: pick(0x0c000000, 0x12ffffff),
            pressed: pick(0x28007aff, 0x3a0a84ff), active: pick(0x18007aff, 0x260a84ff),
            chip: pick(0xbaffffff, 0x14ffffff), separator: pick(0x12000000, 0x14ffffff),
            focus: pick(0xff007aff, 0xff0a84ff),
            warn: pick(0xff9e5200, 0xffff9f0a), ok: pick(0xff187533, 0xff30d158),
            danger: pick(0xffc40013, 0xffff453a), track: pick(0x16767680, 0x2c767680),
        }
    }

    pub fn mix(self, light: u32, dark: u32) -> u32 { super::motion::mix_color(light, dark, self.night) }

    pub fn hot_border(self) -> u32 { self.mix(0x70007aff, 0x800a84ff) }

    fn glass_button(self) -> (u32, u32) {
        (self.mix(0xf7ffffff, 0x2cffffff), self.mix(0xd8ffffff, 0x18ffffff))
    }

    pub fn dialog_background(self) -> u32 {
        if self.contrast { self.card } else { self.mix(0xfffafafc, 0xff1c1e26) }
    }

    fn shadow_ink(self) -> u32 { self.mix(0x120f172a, 0x2a000000) }

    pub fn soft(self, ink: u32) -> u32 {
        if self.contrast { return self.chip; }
        if ink == self.ok { self.mix(0x201e8e3e, 0x2630d158) }
        else if ink == self.warn { self.mix(0x24c96900, 0x26ff9f0a) }
        else if ink == self.danger { self.mix(0x1ed70015, 0x2cff453a) }
        else { ink & 0x00ffffff | 0x28000000 }
    }

    pub fn soft_text(self, ink: u32) -> u32 {
        if !self.contrast && ink == self.danger { self.mix(0xffc40013, 0xffff7971) } else { ink }
    }

    pub fn tile_ink(self, index: usize) -> u32 {
        if matches!(index, 3 | 5 | 7) { 0xff1d1d1f } else { 0xffffffff }
    }

    pub fn check_border(self) -> u32 { self.mix(0x4d3c3c43, 0x4debebf5) }

    pub fn scrim_ink(self) -> u32 {
        if self.contrast { self.card } else { self.mix(0x5210141c, 0x99000000) }
    }

    pub fn action_gradient(self) -> (u32, u32) {
        (self.mix(0xff1a88ff, 0xff2692ff), self.mix(0xff006ee6, 0xff0073e6))
    }

    pub fn ring_gradient(self) -> (u32, u32) {
        if self.contrast { return (self.accent, self.accent); }
        (self.mix(0xff007aff, 0xff0a84ff), self.mix(0xff30b0c7, 0xff64d2ff))
    }

    pub fn tint(self, index: usize) -> u32 {
        if self.contrast { return self.text; }
        let light = [0xff007aff, 0xff5856d6, 0xffaf52de, 0xffff9500, 0xffff2d55, 0xff28cd41, 0xffff3b30, 0xff8e8e93];
        let dark = [0xff0a84ff, 0xff5e5ce6, 0xffbf5af2, 0xffff9f0a, 0xffff375f, 0xff30d158, 0xffff453a, 0xff98989d];
        self.mix(light[index], dark[index])
    }

    pub fn tint_text(self, index: usize) -> u32 {
        if self.contrast { return self.text; }
        let light = [0xff005fc6, 0xff5351cb, 0xff8b41b1, 0xff985900, 0xffba203e, 0xff177826, 0xffb72a22, 0xff646468];
        let dark = [0xff53a8ff, 0xff9998ef, 0xffd088f5, 0xffff9f0a, 0xffff7590, 0xff30d158, 0xffff7971, 0xffaaaaae];
        self.mix(light[index], dark[index])
    }
}

#[cfg(test)]
#[test]
fn small_colored_text_has_enough_contrast() {
    let channel = |ink: u32, shift: u32| f64::from((ink >> shift) & 255) / 255.0;
    let over = |ink: u32, base: [f64; 3]| {
        let opacity = f64::from(ink >> 24) / 255.0;
        [16, 8, 0].map(|shift| channel(ink, shift)).into_iter().zip(base).map(|(ink, base)| ink * opacity + base * (1.0 - opacity)).collect::<Vec<_>>()
    };
    let light = |rgb: &[f64]| rgb.iter().map(|&v| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) })
        .zip([0.2126, 0.7152, 0.0722]).map(|(v, share)| v * share).sum::<f64>();
    let ratio = |ink: u32, fill: u32, base: [f64; 3]| {
        let (ink, base) = (light(&over(ink, [0.0; 3])), light(&over(fill, base)));
        (ink.max(base) + 0.05) / (ink.min(base) + 0.05)
    };
    for (dark, base) in [(false, [0.965, 0.969, 0.984]), (true, [0.165, 0.173, 0.212])] {
        let theme = Theme::new(&Palette::at_night(f32::from(dark), false), dark);
        let mut pairs: Vec<_> = (0..8).map(|index| (theme.tint_text(index), super::paint::alpha(theme.tint(index), 41))).collect();
        pairs.extend([theme.ok, theme.warn, theme.danger].map(|ink| (theme.soft_text(ink), theme.soft(ink))));
        for (ink, fill) in pairs {
            assert!(ratio(ink, fill, base) >= 4.5, "{ink:08x} on {fill:08x}: {:.2}", ratio(ink, fill, base));
        }
        for index in 0..8 {
            let fill = super::paint::alpha(theme.tint(index), 219);
            assert!(ratio(theme.tile_ink(index), fill, base) >= 3.0, "tile {index}: {:.2}", ratio(theme.tile_ink(index), fill, base));
            assert!(ratio(theme.tint_text(index), 0, base) >= 4.5, "total {index}: {:.2}", ratio(theme.tint_text(index), 0, base));
        }
    }
}

pub(super) fn faded_ink(ink: u32, opacity: u8) -> u32 {
    let alpha = ((ink >> 24) * u32::from(opacity) + 127) / 255;
    (ink & 0x00ffffff) | (alpha << 24)
}

fn tinted(argb: u32, coverage: u8) -> u32 {
    let alpha = ((argb >> 24) * u32::from(coverage) + 127) / 255;
    let channel = |shift: u32| ((((argb >> shift) & 255) * alpha + 127) / 255) << shift;
    (alpha << 24) | channel(16) | channel(8) | channel(0)
}

pub(super) fn scrim(dc: HDC, area: RECT, theme: Theme, surface: Option<&mut Surface>) {
    if theme.contrast {
        super::paint::fill(dc, area, color(theme.card));
        return;
    }
    if let Some(surface) = surface {
        surface.tint(theme.scrim_ink());
    } else {
        scrim_fade(dc, area, theme, 255);
    }
}

pub(super) fn scrim_fade(dc: HDC, area: RECT, theme: Theme, opacity: u8) {
    if opacity == 0 { return; }
    let ink = theme.scrim_ink();
    SCRIMS.with_borrow_mut(|cache| {
        let slot = &mut cache[usize::from(theme.dark)];
        if slot.is_none() { *slot = Surface::new(1, 1).ok().map(|surface| (0, surface)); }
        let Some((cached, texture)) = slot else { return; };
        if *cached != ink {
            texture.write_pixels(|pixels| pixels[0] = tinted(ink, 255));
            *cached = ink;
        }
        texture.blend_opacity(dc, area, rect(0, 0, 1, 1), opacity);
    });
}

const MODAL_CORNER: f32 = 18.0;
const G2_REACH: f32 = 1.528665;
const CAPSULE_RADIUS: f32 = 0.94;
const CAPSULE_SWEEP: f32 = 50.0 * std::f32::consts::PI / 180.0;
const DIALOG_SHADOW_SLICE: i32 = 82;
const DIALOG_SHADOW_REACH: i32 = 50;
const DIALOG_SHADOW_SHIFT: i32 = 16;
const DIALOG_SHADOW_SIZE: usize = (DIALOG_SHADOW_SLICE * 2 + 2) as usize;
const DIALOG_SHADOW_MASK: &[u8; DIALOG_SHADOW_SIZE * DIALOG_SHADOW_SIZE] =
    include_bytes!(concat!(env!("OUT_DIR"), "/shadow-3.mask"));

#[derive(Clone, Copy)]
enum Shadow { Small, Large, Toast, Dialog, Sidebar }

pub(super) fn shadow(dc: HDC, area: RECT, radius: i32, dpi: u32, theme: Theme) {
    draw_shadow(dc, area, Shadow::panel(radius), dpi, theme, 255);
}

pub(super) fn toast_shadow(dc: HDC, area: RECT, dpi: u32, theme: Theme) {
    draw_shadow(dc, area, Shadow::Toast, dpi, theme, 255);
}

pub(super) fn dialog_shadow(dc: HDC, area: RECT, dpi: u32, theme: Theme) {
    draw_shadow(dc, area, Shadow::Dialog, dpi, theme, 255);
}

struct ShadowMask {
    slice: i32,
    reach: i32,
    offset: i32,
    coverage: &'static [u8],
}

impl Shadow {
    fn panel(radius: i32) -> Self {
        if radius >= 22 { Self::Sidebar } else if radius >= 19 { Self::Large } else { Self::Small }
    }

    fn mask(&self) -> ShadowMask {
        const SMALL: &[u8; 74 * 74] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-0.mask"));
        const LARGE: &[u8; 78 * 78] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-2.mask"));
        const TOAST: &[u8; 110 * 110] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-4.mask"));
        const SIDEBAR: &[u8; 86 * 86] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-1.mask"));
        const SPECS: [(i32, i32, i32, &[u8]); 5] = [
            (36, 18, 4, SMALL), (38, 18, 4, LARGE), (54, 30, 8, TOAST),
            (DIALOG_SHADOW_SLICE, DIALOG_SHADOW_REACH, DIALOG_SHADOW_SHIFT, DIALOG_SHADOW_MASK),
            (42, 18, 4, SIDEBAR),
        ];
        let (slice, reach, offset, coverage) = SPECS[*self as usize];
        ShadowMask { slice, reach, offset, coverage }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonShadowKind { Secondary, Primary }

#[derive(Clone, Copy, PartialEq)]
pub(super) struct ButtonShadow {
    kind: ButtonShadowKind,
    pressed: bool,
    opacity: f32,
}

impl ButtonShadow {
    pub(super) fn new(theme: Theme, primary: bool, pressed: bool, disabled: bool) -> Option<Self> {
        if theme.contrast || (primary && disabled) { return None; }
        let kind = if primary { ButtonShadowKind::Primary } else { ButtonShadowKind::Secondary };
        Some(Self { kind, pressed: pressed && !disabled, opacity: if disabled { 0.4 } else { 1.0 } })
    }

    fn ink(self, theme: Theme) -> u32 {
        let color = if self.kind == ButtonShadowKind::Primary { theme.mix(0x30007aff, 0x380a84ff) }
            else { theme.mix(0x28000000, 0x3c000000) };
        let lift = if self.pressed { 0.38 } else { 1.0 };
        let alpha = ((color >> 24) as f32 * 0.62 * self.opacity * lift) as u32;
        (color & 0x00ffffff) | (alpha << 24)
    }

    fn mask(self) -> ShadowMask {
        const SECONDARY: &[u8; 54 * 54] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-5.mask"));
        const PRIMARY: &[u8; 74 * 74] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow-6.mask"));
        if self.kind == ButtonShadowKind::Primary { ShadowMask { slice: 36, reach: 20, offset: 5, coverage: PRIMARY } }
        else { ShadowMask { slice: 26, reach: 10, offset: 2, coverage: SECONDARY } }
    }

    pub(super) fn bounds(self, area: RECT, dpi: u32) -> RECT { self.mask().bounds(area, dpi) }

    pub(super) fn draw(self, dc: HDC, area: RECT, dpi: u32, theme: Theme) {
        let color = self.ink(theme);
        if theme.contrast || size(area).0 <= 0 || size(area).1 <= 0 || color >> 24 == 0 { return; }
        let area = PressScale::active(dc).map_or(area, |scale| scale.rect(area));
        let (dark, kind) = (usize::from(theme.dark), self.kind as usize);
        BUTTON_SHADOW_TEXTURES.with_borrow_mut(|cache| {
            let slot = &mut cache[2 * (2 * dark + kind) + usize::from(self.pressed)];
            draw_cached_shadow(dc, slot, self.mask(), area, dpi, color, false);
        });
    }
}

#[derive(Clone, Copy)]
struct ShadowBand {
    start: i32,
    length: i32,
    sample: i32,
    count: i32,
}

impl ShadowBand {
    fn split(start: i32, length: i32, edge: i32, slice: i32) -> [Self; 3] {
        [
            Self { start, length: edge, sample: 0, count: slice },
            Self { start: start + edge, length: length - 2 * edge, sample: slice, count: 2 },
            Self { start: start + length - edge, length: edge, sample: slice + 2, count: slice },
        ]
    }
}

impl ShadowMask {
    fn width(&self) -> i32 { 2 * self.slice + 2 }

    fn bounds(&self, area: RECT, dpi: u32) -> RECT {
        let (w, h) = size(area);
        let pad = scale(self.reach, dpi);
        rect(area.left - pad, area.top - pad + scale(self.offset, dpi), w + 2 * pad, h + 2 * pad)
    }

    fn bands(&self, area: RECT, dpi: u32) -> ([ShadowBand; 3], [ShadowBand; 3]) {
        let bounds = self.bounds(area, dpi);
        let (w, h) = size(bounds);
        let cap = scale(self.slice, dpi);
        (
            ShadowBand::split(bounds.left, w, cap.min(w / 2), self.slice),
            ShadowBand::split(bounds.top, h, cap.min(h / 2), self.slice),
        )
    }
}

fn draw_cached_shadow(dc: HDC, slot: &mut Option<(u32, Surface)>, mask: ShadowMask, area: RECT, dpi: u32,
    ink: u32, round_alpha: bool)
{
    let side = mask.width();
    if slot.is_none() { *slot = Surface::new(side, side).ok().map(|surface| (0, surface)); }
    let Some((cached, texture)) = slot else { return; };
    if *cached != ink {
        let opacity = ink >> 24;
        texture.write_pixels(|pixels| {
            for (pixel, &coverage) in pixels.iter_mut().zip(mask.coverage) {
                *pixel = if round_alpha {
                    tinted(ink, coverage)
                } else {
                    let alpha = opacity * u32::from(coverage) / 255;
                    let channel = |shift: u32| (((ink >> shift) & 255) * alpha / 255) << shift;
                    (alpha << 24) | channel(16) | channel(8) | channel(0)
                };
            }
        });
        *cached = ink;
    }
    let (columns, rows) = mask.bands(area, dpi);
    for row in rows {
        for column in columns {
            texture.blend_region(dc, rect(column.start, row.start, column.length, row.length),
                rect(column.sample, row.sample, column.count, row.count));
        }
    }
}

fn draw_shadow(dc: HDC, area: RECT, kind: Shadow, dpi: u32, theme: Theme, opacity: u8) {
    let (w, h) = size(area);
    if theme.contrast || w <= 0 || h <= 0 { return; }
    let ink = faded_ink(theme.shadow_ink(), opacity);
    SHADOWS.with_borrow_mut(|cache| {
        draw_cached_shadow(dc, &mut cache[5 * usize::from(theme.dark) + kind as usize], kind.mask(), area, dpi, ink, true);
    });
}

pub(super) struct BackdropLayer {
    panel: RECT,
    area: RECT,
    surface: Surface,
}

impl BackdropLayer {
    fn buffer(width: i32, height: i32, previous: Option<Self>) -> Option<Surface> {
        match previous {
            Some(layer) if layer.surface.width == width && layer.surface.height >= height => Some(layer.surface),
            _ => Surface::new(width, height).ok(),
        }
    }

    fn draw_in_view(surface: &mut Surface, height: i32, draw: impl FnOnce(&mut Surface) -> bool) -> bool {
        let allocated = surface.height;
        if allocated == height { return draw(surface); }
        let dc = surface.dc;
        let saved = unsafe { SaveDC(dc) };
        if saved == 0 { return false; }
        let clip = unsafe { IntersectClipRect(dc, 0, 0, surface.width, height) };
        surface.height = height;
        let rendered = clip.0 > NULLREGION.0 && draw(surface);
        surface.height = allocated;
        let restored = unsafe { RestoreDC(dc, saved) }.as_bool();
        rendered && restored
    }

    pub fn new(backdrop: &Surface, panel: RECT, pad: i32, previous: Option<Self>, render: impl FnOnce(&mut Surface, (i32, i32))) -> Option<Self> {
        let (panel_w, panel_h) = size(panel);
        if panel_w <= 0 || panel_h <= 0 { return None; }
        let x = (panel.left - pad).max(0);
        let y = (panel.top - pad).max(0);
        let w = (panel.right + pad).min(backdrop.width) - x;
        let h = (panel.bottom + pad).min(backdrop.height) - y;
        if w <= 0 || h <= 0 { return None; }
        let mut surface = Self::buffer(w, h, previous)?;
        backdrop.copy(surface.dc, rect(0, 0, w, h), x, y).ok()?;
        if !Self::draw_in_view(&mut surface, h, |surface| {
            render(surface, (x, y));
            true
        }) { return None; }
        Some(Self { panel, area: rect(x, y, w, h), surface })
    }

    pub fn painted_copy(&self, previous: Option<Self>, render: impl FnOnce(HDC, (i32, i32)) -> bool) -> Option<Self> {
        let (width, height) = size(self.area);
        let mut surface = Self::buffer(width, height, previous)?;
        self.surface.copy(surface.dc, rect(0, 0, width, height), 0, 0).ok()?;
        Self::draw_in_view(&mut surface, height, |surface| render(surface.dc, (self.area.left, self.area.top)))
            .then_some(Self { panel: self.panel, area: self.area, surface })
    }

    pub fn matches(&self, panel: RECT) -> bool { self.panel == panel }

    pub fn mix_region(&self, to: &Self, dc: HDC, area: RECT, alpha: u8, scratch: &mut Option<Surface>) -> bool {
        if self.area != to.area { return false; }
        let (w, h) = size(area);
        if w <= 0 || h <= 0 { return true; }
        let local = rect(area.left - self.area.left, area.top - self.area.top, w, h);
        let Some(buffer) = Surface::ensure(scratch, w, h) else { return false; };
        buffer.lerp_from(&self.surface, &to.surface, local, alpha) && buffer.copy(dc, area, 0, 0).is_ok()
    }

    pub fn draw(&self, dc: HDC) -> bool { self.surface.copy(dc, self.area, 0, 0).is_ok() }

    pub fn copy_region(&self, dc: HDC, area: RECT) -> bool {
        self.surface.copy(dc, area, area.left - self.area.left, area.top - self.area.top).is_ok()
    }

    fn contains_rect(&self, area: RECT) -> bool {
        area.left >= self.area.left
            && area.top >= self.area.top
            && area.right <= self.area.right
            && area.bottom <= self.area.bottom
    }
}

pub(super) fn group_layer(backdrop: &Surface, panel: RECT, dpi: u32, theme: Theme, previous: Option<BackdropLayer>) -> Option<BackdropLayer> {
    BackdropLayer::new(backdrop, panel, scale(23, dpi), previous, |surface, (x, y)| {
        let (width, height) = size(panel);
        let area = rect(panel.left - x, panel.top - y, width, height);
        draw_list_group(surface.dc, area, dpi, theme, 255);
    })
}

fn draw_list_group(dc: HDC, area: RECT, dpi: u32, theme: Theme, opacity: u8) {
    draw_shadow(dc, area, Shadow::Large, dpi, theme, opacity);
    let theme = Theme { card: faded_ink(theme.card, opacity), border: faded_ink(theme.border, opacity), ..theme };
    if let Some(canvas) = Canvas::new(dc) { canvas.list_panel(area, dpi, theme); }
}

pub(super) fn panel_shadow_bounds(area: RECT, dpi: u32) -> RECT {
    Shadow::Large.mask().bounds(area, dpi)
}

#[derive(Clone, Copy)]
pub(super) struct ListGroup<'a> {
    pub layer: Option<&'a BackdropLayer>,
    pub opacity: u8,
}

impl ListGroup<'_> {
    pub(super) fn repaint_region(&self, surface: &mut Surface, backdrop: &Surface, panel: RECT,
        extra_shadow: Option<RECT>, layout: &super::paint::Layout, theme: Theme,
        overlay: impl FnOnce(&mut Surface, RECT, bool)) -> bool
    {
        let shadow = Shadow::Large.mask().bounds(panel, layout.dpi);
        let list_area = RECT {
            left: shadow.left.max(0),
            top: shadow.top.max(0),
            right: shadow.right.min(surface.width),
            bottom: shadow.bottom.min(surface.height),
        };
        let mut area = list_area;
        let extra_overlap = extra_shadow.filter(|extra| {
            area.left < extra.right + 1 && area.right > extra.left - 1
                && area.top < extra.bottom + 1 && area.bottom > extra.top - 1
        });
        if let Some(extra) = extra_overlap {
            area = RECT {
                left: area.left.min(extra.left).max(0),
                top: area.top.min(extra.top).max(0),
                right: area.right.max(extra.right).min(surface.width),
                bottom: area.bottom.max(extra.bottom).min(surface.height),
            };
        }
        let title = layout.title_text_bounds(layout.title);
        let label_bottom = layout.label.bottom;
        if area.left < super::motion::page_area(layout).left || area.top < label_bottom.max(title.bottom)
            || area.left >= area.right || area.top >= area.bottom
            || (surface.width, surface.height) != (backdrop.width, backdrop.height)
        {
            return false;
        }
        if self.layer.is_some_and(|layer| layer.matches(panel) && layer.contains_rect(list_area)) {
            if extra_overlap.is_some() && backdrop.blit(surface.dc, area).is_err() {
                return false;
            }
            if self.layer.unwrap().copy_region(surface.dc, list_area)
                && (self.opacity == 255 || surface.fade_toward(list_area, backdrop, self.opacity))
            {
                overlay(surface, area, extra_overlap.is_some());
                return true;
            }
        }
        if backdrop.blit(surface.dc, area).is_err() { return false; }
        if self.opacity != 0 {
            draw_list_group(surface.dc, panel, layout.dpi, theme, self.opacity);
        }
        overlay(surface, area, extra_overlap.is_some());
        true
    }

    pub fn draw(&self, dc: HDC, area: Option<RECT>, dpi: u32, theme: Theme) {
        let Some(panel) = area else { return; };
        if self.opacity == 0 { return; }
        if self.opacity == 255 && self.layer.is_some_and(|layer| layer.matches(panel) && layer.draw(dc)) { return; }
        draw_list_group(dc, panel, dpi, theme, self.opacity);
    }
}

const BACKDROP_STEPS: usize = 1024;

const BACKDROP_TEXELS: usize = 256;

fn backdrop_texels<const N: usize>(stops: [u32; N], offsets: [f32; N]) -> [u32; BACKDROP_TEXELS] {
    let mut texels = [0; BACKDROP_TEXELS];
    let offsets = offsets.map(|offset| (offset * BACKDROP_TEXELS as f32) as usize);
    let stops = stops.map(|color| [0, 8, 16, 24].map(|shift| f32::from((color >> shift) as u8) / 255.0));
    for index in 1..N {
        let strip = &mut texels[offsets[index - 1]..offsets[index]];
        let mut channels = stops[index - 1];
        let step: [f32; 4] = std::array::from_fn(|channel| (stops[index][channel] - channels[channel]) / strip.len() as f32);
        for texel in strip {
            let [blue, green, red, alpha] = channels;
            let pack = |channel: f32| (channel * alpha * 255.0) as u32;
            *texel = ((alpha * 255.0) as u32) << 24 | pack(red) << 16 | pack(green) << 8 | pack(blue);
            for (channel, step) in channels.iter_mut().zip(step) { *channel += step; }
        }
    }
    texels
}

fn sample_backdrop(texels: &[u32; BACKDROP_TEXELS], at: f32) -> u32 {
    let position = (at * BACKDROP_TEXELS as f32 - 0.5).clamp(0.0, (BACKDROP_TEXELS - 1) as f32);
    let index = position as usize;
    let from = texels[index];
    let to = texels[(index + 1).min(BACKDROP_TEXELS - 1)];
    if from == to { return from; }
    let mix = position - index as f32;
    let channel = |shift| {
        let start = f32::from((from >> shift) as u8);
        let end = f32::from((to >> shift) as u8);
        ((start + (end - start) * mix).round() as u32) << shift
    };
    channel(24) | channel(16) | channel(8) | channel(0)
}

fn backdrop_stops(theme: Theme) -> [u32; 3] {
    [theme.mix(0xfff5f6f9, 0xff12141b), theme.mix(0xffeceef4, 0xff0c0e14), theme.mix(0xfff1f2f7, 0xff151722)]
}

const GLOW_OFFSETS: [f32; 6] = [0.0, 0.22, 0.42, 0.62, 0.82, 1.0];

fn glow_stops(theme: Theme) -> [[u32; 6]; 3] {
    let ramp = |rgb: u32, alphas: [u32; 6]| alphas.map(|alpha| alpha << 24 | rgb);
    [
        (ramp(0x32ade6, [0x1c, 0x11, 0x08, 0x03, 0x01, 0]), ramp(0x0a84ff, [0x1a, 0x10, 0x07, 0x03, 0x01, 0])),
        (ramp(0x007aff, [0x1a, 0x10, 0x07, 0x03, 0x01, 0]), ramp(0x0055d4, [0x1a, 0x10, 0x07, 0x03, 0x01, 0])),
        (ramp(0x5856d6, [0x16, 0x0d, 0x06, 0x02, 0x01, 0]), ramp(0x5e5ce6, [0x18, 0x0e, 0x06, 0x02, 0x01, 0])),
    ].map(|(light, dark)| std::array::from_fn(|index| theme.mix(light[index], dark[index])))
}

pub(super) const SIDEBAR_WIDTH: i32 = 186;
pub(super) const SHEET_MARGIN: i32 = 10;
pub(super) const SHEET_TOP: i32 = 38;

fn draw_sheet(dc: HDC, width: i32, height: i32, dpi: u32, theme: Theme) {
    let (left, top) = (scale(SIDEBAR_WIDTH, dpi), scale(SHEET_TOP, dpi));
    if left >= width || top >= height { return; }
    let (fill, edge) = if theme.contrast { (theme.card, theme.border) }
        else { (theme.mix(0x82ffffff, 0x0cffffff), theme.mix(0x120f172a, 0x1affffff)) };
    let margin = scale(SHEET_MARGIN, dpi);
    if let Some(canvas) = Canvas::new(dc) { canvas.panel(rect(left, top, width - left - margin, height - top - margin), 18.0, dpi, fill, edge); }
}

fn draw_backdrop(surface: &mut Surface, dpi: u32, theme: Theme, base: Option<&mut Surface>) {
    let (width, height) = (surface.width, surface.height);
    let px = |n| scale(n, dpi);
    let stride = width as usize;
    let acrylic = super::acrylic::painting();
    let over = |tint: &Tint, color| if acrylic { tint.over(color) } else { tint.apply(color) };
    const SUBPIXEL: u64 = 1 << 16;
    let grad_texels = backdrop_texels(backdrop_stops(theme), [0.0, 0.55, 1.0]);
    let grad_lut: [u32; BACKDROP_STEPS + 1] = std::array::from_fn(|i| sample_backdrop(&grad_texels, (i as f32 + 0.5) / BACKDROP_STEPS as f32));
    let acrylic_base = Tint::new(theme.mix(0x55f4f8ff, 0x660a0f1a)).over(0);
    let (dy, dx) = 45.0f64.to_radians().sin_cos();
    let factor = (BACKDROP_STEPS as u64 * SUBPIXEL) as f64 / (dx * f64::from(width) + dy * f64::from(height));
    let (x_step, y_step) = (((dx * factor).round() as u64).max(1), (dy * factor).round() as u64);
    let areas = [
        rect(-px(240), -px(260), px(720), px(720)),
        rect(width - px(480), height - px(440), px(720), px(720)),
        rect(width - px(520), -px(320), px(640), px(640)),
    ];
    let glows: Vec<_> = areas.into_iter().zip(glow_stops(theme)).filter_map(|(area, stops)| {
        let (left, right, top, bottom) = (area.left.max(0), area.right.min(width), area.top.max(0), area.bottom.min(height));
        if left >= right || top >= bottom { return None; }
        let (w, h) = size(area);
        let (cx, cy) = (area.left as f32 + w as f32 * 0.5, area.top as f32 + h as f32 * 0.5);
        let ratio = 4.0 * BACKDROP_STEPS as f32 / (w as f32 * w as f32 + h as f32 * h as f32);
        let dx2: Vec<_> = (left..right).map(|x| (x as f32 + 0.5 - cx).powi(2) * ratio).collect();
        let texels = backdrop_texels(stops, GLOW_OFFSETS);
        let lut: Vec<_> = (0..BACKDROP_STEPS).map(|i| {
            let ink = sample_backdrop(&texels, ((i as f32 + 0.5) / BACKDROP_STEPS as f32).sqrt());
            (ink != 0).then(|| Tint::from_premultiplied(ink))
        }).collect();
        Some((left as usize, right as usize, top as usize, bottom as usize, cy, ratio, dx2, lut))
    }).collect();
    let draw = |pixels: &mut [u32]| {
        for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
            if acrylic { row.fill(acrylic_base); }
            else {
                let mut phase = y as u64 * y_step + (x_step + y_step) / 2;
                for p in row.iter_mut() {
                    *p = grad_lut[(phase >> 16).min(BACKDROP_STEPS as u64) as usize];
                    phase += x_step;
                }
            }
            for &(left, right, top, bottom, cy, ratio, ref dx2, ref lut) in &glows {
                if y < top || y >= bottom { continue; }
                let dy2 = (y as f32 + 0.5 - cy).powi(2) * ratio;
                if dy2 >= BACKDROP_STEPS as f32 { continue; }
                for (p, &d) in row[left..right].iter_mut().zip(dx2) {
                    if let Some(Some(tint)) = lut.get((d + dy2) as usize) { *p = over(tint, *p); }
                }
            }
        }
    };
    surface.write_pixels(draw);
    draw_sheet(surface.dc, width, height, dpi, theme);
    if let Some(base) = base {
        let _ = surface.blit(base.dc, rect(0, 0, width, height));
    }
}

pub(super) fn backdrop(dc: HDC, width: i32, height: i32, dpi: u32, theme: Theme) {
    let flat = if theme.contrast { theme.card } else { backdrop_stops(theme)[0] };
    super::paint::fill(dc, rect(0, 0, width, height), color(flat));
    draw_sheet(dc, width, height, dpi, theme);
}

pub(super) fn repaint_backdrop(surface: &mut Surface, dpi: u32, theme: Theme, base: Option<&mut Surface>) -> bool {
    let (width, height) = (surface.width, surface.height);
    if base.as_ref().is_some_and(|base| (base.width, base.height) != (width, height)) { return false; }
    if theme.contrast {
        backdrop(surface.dc, width, height, dpi, theme);
        return base.is_none_or(|base| surface.blit(base.dc, rect(0, 0, width, height)).is_ok());
    }
    draw_backdrop(surface, dpi, theme, base);
    true
}

pub(super) fn backdrop_surface(width: i32, height: i32, dpi: u32, theme: Theme, base: Option<&mut Surface>) -> Option<Surface> {
    let mut surface = Surface::new(width, height).ok()?;
    repaint_backdrop(&mut surface, dpi, theme, base).then_some(surface)
}

macro_rules! icons {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub(super) enum Icon { $($variant),+ }
        impl Icon {
            pub fn named(name: &str) -> Self {
                match name { $($name => Self::$variant,)+ _ => Self::File }
            }

            fn mask(self) -> &'static [u8; 48 * 48] {
                match self { $(Self::$variant => include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".mask"))),+ }
            }
        }
    };
}

icons! {
    Sparkles => "sparkles", Trash => "trash", Disk => "grid", Programs => "box", Startup => "power",
    Registry => "database", Tools => "wrench", Backups => "archive", Shield => "shield", Warning => "shield-alert",
    Sun => "sun", Moon => "moon", Search => "search", Refresh => "refresh", Close => "x", Check => "check",
    Folder => "folder", Picture => "image", Clock => "clock", File => "file", Alert => "alert", Cpu => "cpu",
    Download => "download", Share => "share", Globe => "globe", Zap => "zap",
}

pub(super) fn loading_state(dc: HDC, bounds: RECT, fonts: &Fonts, theme: Theme, message: &str) {
    draw_text(dc, &fonts.loading, bounds, color(theme.muted), message, DT_CENTER | DT_END_ELLIPSIS | DT_SINGLELINE | DT_VCENTER);
}

pub(super) fn empty_state(dc: HDC, bounds: RECT, fonts: &Fonts, theme: Theme, glyph: Icon, title_text: &str, message: &str) {
    let (width, height) = size(bounds);
    let unit = f64::from(fonts.dpi) / 96.0;
    let title_height = 21.0;
    let message_height = 16.0 * f64::from(fonts.subtitle.line_count(width, message).clamp(1, 3));
    let message_top = 65.5 + title_height + 8.0;
    let group_height = message_top + message_height;
    let top = f64::from(bounds.top) + ((f64::from(height) - group_height * unit) / 2.0).max(0.0);
    let center = f64::from(bounds.left) + f64::from(width) / 2.0;
    let y = |offset: f64| (top + offset * unit).round() as i32;
    let square = |offset, side: f64| {
        let (left, right) = ((center - side * unit / 2.0).round() as i32, (center + side * unit / 2.0).round() as i32);
        rect(left, y(offset), right - left, y(offset + side) - y(offset))
    };
    let chip = square(0.0, 57.5);
    let glyph_rect = square(15.25, 27.0);
    let title = rect(bounds.left, y(65.5), width, y(65.5 + title_height) - y(65.5));
    let msg_rect = rect(bounds.left, y(message_top), width, y(group_height + 4.0) - y(message_top));
    if let Some(canvas) = Canvas::new(dc) {
        if theme.contrast { canvas.rounded(chip, scale(16, fonts.dpi), theme.card, theme.border); }
        else { canvas.panel(chip, 16.0, fonts.dpi, theme.mix(0x16007aff, 0x220a84ff), 0); }
    }
    icon(dc, glyph, glyph_rect.left, glyph_rect.top, size(glyph_rect).0, theme.accent);
    draw_text(dc, &fonts.empty_heading, title, color(theme.text), title_text, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    draw_text(dc, &fonts.subtitle, msg_rect, color(theme.muted), message, DT_CENTER | DT_WORDBREAK | DT_END_ELLIPSIS);
}

#[cfg(test)]
#[test]
fn empty_pages_show_their_whole_message() {
    let words = "Pick a location above and press Scan. Nothing is changed.";
    for dpi in 96..=240 {
        let fonts = Fonts::new(dpi);
        let theme = Theme::new(&Palette::at_night(0.0, false), false);
        let (room, tall) = (scale(340, dpi), scale(150, dpi));
        for rows in 1..=3 {
            let message = vec![words; rows].join("\n");
            let ink = |text: &str| super::paint::inked(room, tall, |dc| empty_state(dc, rect(0, 0, room, tall), &fonts, theme, Icon::Disk, "", text)).iter().sum::<i64>();
            let plain = |text: &str| super::paint::inked(room, tall, |dc| draw_text(dc, &fonts.subtitle, rect(0, 0, room, tall), color(theme.muted), text, DT_CENTER | DT_WORDBREAK)).iter().sum::<i64>();
            let (shown, whole) = ((ink(&message) - ink(&vec![" "; rows].join("\n"))) as f64, plain(&message) as f64);
            assert!((shown / whole - 1.0).abs() < 0.03, "{dpi} dpi, {rows} rows: {shown} of {whole}");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone { Primary, Secondary, Sidebar, Danger }

#[derive(Clone, Copy)]
pub(super) struct ButtonPose { hover: f32, press: f32, en: f32 }

impl ButtonPose {
    pub fn new(enabled: bool, hot: bool, pressed: bool, mut tween: impl FnMut(u32, f32, SpringSpec) -> f32) -> Self {
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let (hot, pressed) = (enabled && hot, enabled && pressed);
        Self {
            hover: tween(0, flag(hot && !pressed), if pressed { SpringSpec::PRESS_IN } else { SpringSpec::INTERACTIVE }),
            press: tween(1, flag(pressed), SpringSpec::press(pressed)),
            en: tween(3, flag(enabled), SpringSpec::SMOOTH),
        }
    }

    pub fn press(self) -> f32 { self.press }
}

#[derive(Clone, Copy)]
pub(super) struct SwitchPose { lit: f32, slide: f32, grow: f32, stretch: f32, en: f32 }

impl SwitchPose {
    pub fn new(on: bool, enabled: bool, hovered: bool, pressed: bool, mut tween: impl FnMut(u32, f32, SpringSpec) -> f32) -> Self {
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let (hovered, pressed) = (enabled && hovered, enabled && pressed);
        Self {
            lit: tween(0, flag(on), SpringSpec::SMOOTH),
            slide: tween(1, flag(on), SpringSpec::SWITCH),
            grow: tween(2, flag(hovered || pressed), SpringSpec::INTERACTIVE),
            stretch: tween(3, flag(pressed), SpringSpec::SWITCH),
            en: tween(4, if enabled { 1.0 } else { 0.4 }, SpringSpec::SMOOTH),
        }
    }
}

pub(super) fn draw_switch(canvas: &Canvas, bounds: RECT, dpi: u32, theme: Theme, pose: SwitchPose) {
    let unit = dpi as f32 / 96.0;
    let (width, height) = (size(bounds).0 as f32, size(bounds).1 as f32);
    let (w, h) = ((40.0 * unit).min(width), (22.0 * unit).min(height));
    if w <= 0.0 || h <= 0.0 { return; }
    let track = RectF { X: bounds.left as f32 + ((width - w) * 0.5).round(), Y: bounds.top as f32 + ((height - h) * 0.5).round(), Width: w, Height: h };
    let (lit, opacity) = (pose.lit.clamp(0.0, 1.0), pose.en.clamp(0.0, 1.0));
    canvas.with_state(|| {
        unsafe { GdipSetPixelOffsetMode(canvas.0, PixelOffsetModeHalf); }
        if theme.contrast {
            if let Some(path) = Path::pill(track, unit * 0.5) { canvas.shape(&path, if lit >= 0.5 { theme.text } else { 0 }, theme.border, unit); }
        } else if let Some(path) = Path::pill(track, 0.0) {
            let off_fill = faded_ink(theme.mix(0x24787880, 0x3c787880), motion::level((1.0 - lit) * opacity));
            if off_fill >> 24 != 0 { canvas.shape(&path, off_fill, 0, unit); }
            let fill = motion::level(lit * opacity);
            if fill > 0 {
                let (from, to) = theme.action_gradient();
                canvas.with_line_brush(&track, faded_ink(from, fill), faded_ink(to, fill), None, |b| unsafe {
                    GdipFillPath(canvas.0, b.cast(), path.0);
                });
            }
        }
        let side = (h - 4.0 * unit + 1.0 * unit * pose.grow).max(4.0 * unit);
        let reach = 3.5 * unit * pose.stretch;
        let (rest_off, rest_on) = (track.X + h * 0.5, track.X + w - h * 0.5);
        let center = rest_off + (rest_on - rest_off) * pose.slide;
        let kx = center - side * 0.5 - reach * pose.slide.clamp(0.0, 1.0);
        let ky = track.Y + (h - side) * 0.5;
        let knob = RectF { X: kx, Y: ky, Width: side + reach, Height: side };
        if !theme.contrast {
            let drop = RectF { Y: ky + unit, ..knob };
            if let Some(path) = Path::pill(drop, 0.0) {
                canvas.shape(&path, faded_ink(theme.mix(0x26000000, 0x38000000), motion::level(opacity)), 0, unit);
            }
        }
        let ink = if theme.contrast { if lit >= 0.5 { theme.card } else { theme.text } }
            else { faded_ink(0xffffffff, motion::level(opacity)) };
        if let Some(path) = Path::pill(knob, 0.0) { canvas.shape(&path, ink, 0, unit); }
        Some(())
    });
}

pub(super) fn draw_check(canvas: &Canvas, bounds: RECT, dpi: u32, theme: Theme, progress: f32, opacity: u8) {
    let unit = dpi as f32 / 96.0;
    let area = rect_f(bounds);
    let side = area.Width.min(area.Height);
    if side <= 0.0 { return; }
    let frame = RectF { X: area.X + (area.Width - side) * 0.5, Y: area.Y + (area.Height - side) * 0.5, Width: side, Height: side };
    let radius = side * 0.28;
    let progress = if theme.contrast { if progress >= 0.5 { 1.0 } else { 0.0 } } else { progress.clamp(0.0, 1.0) };
    let scaled = |level: f32| ((f32::from(opacity) * level.clamp(0.0, 1.0)).round()) as u8;
    let (fill, ink) = ((progress * 2.0).min(1.0), ((progress - 0.3) / 0.7).clamp(0.0, 1.0));
    canvas.with_state(|| {
        unsafe { GdipSetPixelOffsetMode(canvas.0, PixelOffsetModeHalf); }
        if fill < 1.0 {
            let edge = if theme.contrast { theme.text } else { faded_ink(theme.check_border(), scaled(1.0 - fill)) };
            let off = if theme.contrast { 0 } else { faded_ink(theme.mix(0x10787880, 0x18ffffff), scaled(1.0 - fill)) };
            if let Some(path) = Path::squircle(frame, radius, 1.25 * unit) { canvas.shape(&path, off, edge, 1.25 * unit); }
        }
        if fill <= 0.0 { return Some(()); }
        let pop = side * (0.92 + 0.08 * fill);
        let filled = RectF { X: frame.X + (side - pop) * 0.5, Y: frame.Y + (side - pop) * 0.5, Width: pop, Height: pop };
        if let Some(path) = Path::squircle(filled, pop * 0.28, 0.0) {
            if theme.contrast { canvas.shape(&path, theme.text, 0, unit); }
            else {
                let (from, to) = theme.action_gradient();
                canvas.with_line_brush(&filled, faded_ink(from, scaled(fill)), faded_ink(to, scaled(fill)), None, |b| unsafe {
                    GdipFillPath(canvas.0, b.cast(), path.0);
                });
            }
        }
        if ink <= 0.0 { return Some(()); }
        let step = pop * 0.6 / 24.0;
        let (x, y) = (filled.X + pop * 0.2, filled.Y + pop * 0.2);
        let points = [(4.0, 12.0), (9.0, 17.0), (20.0, 6.0)].map(|(u, v)| (x + u * step, y + v * step));
        canvas.mark(&stroke_part(&points, ink), if theme.contrast { theme.card } else { faded_ink(0xffffffff, opacity) }, 1.9 * unit);
        Some(())
    });
}

fn stroke_part(points: &[(f32, f32)], part: f32) -> Vec<(f32, f32)> {
    let length = |(a, b): ((f32, f32), (f32, f32))| (b.0 - a.0).hypot(b.1 - a.1);
    let mut left = points.windows(2).map(|pair| length((pair[0], pair[1]))).sum::<f32>() * part;
    let mut out = points.first().copied().into_iter().collect::<Vec<_>>();
    for pair in points.windows(2) {
        let span = length((pair[0], pair[1]));
        if left >= span {
            out.push(pair[1]);
            left -= span;
            continue;
        }
        if left > 0.0 && span > 0.0 {
            let t = left / span;
            out.push((pair[0].0 + (pair[1].0 - pair[0].0) * t, pair[0].1 + (pair[1].1 - pair[0].1) * t));
        }
        break;
    }
    out
}

fn brand_surface(dpi: u32) -> Option<Surface> {
    let diameter = 34.0 * dpi as f32 / 96.0;
    let side = (diameter + 0.5).ceil() as i32;
    let mut surface = Surface::new(side, side).ok()?;
    surface.write_pixels(|pixels| pixels.fill(0));
    let canvas = Canvas::new(surface.dc)?;
    let stream = unsafe { SHCreateMemStream(Some(include_bytes!("../../assets/app-256.png"))) }?;
    let mut image = null_mut();
    let drawn = unsafe {
        let loaded = GdipLoadImageFromStream(&stream, &mut image).0 == 0 && !image.is_null();
        let rendered = loaded && GdipSetInterpolationMode(canvas.0, InterpolationModeHighQualityBilinear).0 == 0
            && GdipSetPixelOffsetMode(canvas.0, PixelOffsetModeHalf).0 == 0
            && GdipDrawImageRect(canvas.0, image, 0.0, 0.5, diameter, diameter).0 == 0;
        if !image.is_null() { let _ = GdipDisposeImage(image); }
        rendered
    };
    drop(canvas);
    drawn.then_some(surface)
}

pub(super) fn brand_logo(dc: HDC, dpi: u32) -> bool {
    BRAND_LOGO.with_borrow_mut(|cache| {
        if cache.as_ref().is_none_or(|(scale, _)| *scale != dpi) {
            *cache = brand_surface(dpi).map(|surface| (dpi, surface));
        }
        cache.as_ref().is_some_and(|(_, surface)| {
            let area = rect(scale(20, dpi), scale(18, dpi), surface.width, surface.height);
            surface.blend_opacity(dc, area, rect(0, 0, surface.width, surface.height), 255)
        })
    })
}

struct IconRaster {
    coverage: Vec<u8>,
    latest: (u32, Surface),
}

impl IconRaster {
    fn new(glyph: Icon, size: i32, tint: u32) -> Option<Self> {
        let mut surface = Surface::new(size, size).ok()?;
        let side = size as usize;
        let spans: Vec<_> = (0..side).map(|index| {
            let start = index * 48 / side;
            let end = ((index + 1) * 48 / side).max(start + 1);
            (start, end)
        }).collect();
        let mask = glyph.mask();
        let mut coverage = Vec::with_capacity(side * side);
        for &(top, bottom) in &spans {
            for &(left, right) in &spans {
                let total: u32 = (top..bottom).map(|y| {
                    mask[y * 48 + left..y * 48 + right].iter().map(|&alpha| u32::from(alpha)).sum::<u32>()
                }).sum();
                coverage.push((total / ((right - left) * (bottom - top)) as u32) as u8);
            }
        }
        Self::recolor(&mut surface, &coverage, tint);
        Some(Self { coverage, latest: (tint, surface) })
    }

    fn recolor(surface: &mut Surface, coverage: &[u8], tint: u32) {
        let (r, g, b) = ((tint >> 16) & 255, (tint >> 8) & 255, tint & 255);
        surface.write_pixels(|pixels| {
            for (pixel, &alpha) in pixels.iter_mut().zip(coverage) {
                let alpha = u32::from(alpha);
                *pixel = (alpha << 24) | ((r * alpha / 255) << 16) | ((g * alpha / 255) << 8) | (b * alpha / 255);
            }
        });
    }

    fn draw(&mut self, dc: HDC, x: i32, y: i32, color: u32) {
        let tint = color & 0x00ffffff;
        if self.latest.0 != tint {
            Self::recolor(&mut self.latest.1, &self.coverage, tint);
            self.latest.0 = tint;
        }
        self.latest.1.blend(dc, x, y, (color >> 24) as u8);
    }
}

pub(super) fn icon(dc: HDC, glyph: Icon, x: i32, y: i32, size: i32, color: u32) {
    if size <= 0 || color >> 24 == 0 { return; }
    let (x, y, size) = PressScale::active(dc).map_or((x, y, size), |scale| {
        let half = size as f32 * 0.5;
        let (cx, cy) = scale.point((x as f32 + half, y as f32 + half));
        let side = (size as f32 * scale.factor).round().max(1.0);
        ((cx - side * 0.5).round() as i32, (cy - side * 0.5).round() as i32, side as i32)
    });
    ICONS.with_borrow_mut(|icons| {
        let key = (glyph, size);
        if let Some(raster) = icons.get_mut(&key) {
            raster.draw(dc, x, y, color);
            return;
        }
        if let Some(mut raster) = IconRaster::new(glyph, size, color & 0x00ffffff) {
            raster.draw(dc, x, y, color);
            if icons.len() >= 96 { icons.clear(); }
            icons.insert(key, raster);
        }
    });
}

pub(super) fn icon_centered(dc: HDC, glyph: Icon, (cx, cy): (f32, f32), size: i32, color: u32) {
    let half = size as f32 * 0.5;
    icon(dc, glyph, (cx - half).round() as i32, (cy - half).round() as i32, size, color);
}

pub(super) fn icon_rotated(dc: HDC, glyph: Icon, cx: f32, cy: f32, size: f32, angle_deg: f32, color: u32) {
    if size <= 0.5 || color >> 24 == 0 { return; }
    if angle_deg.abs() < 0.1 {
        icon(dc, glyph, (cx - size * 0.5).round() as i32, (cy - size * 0.5).round() as i32, size.round().max(1.0) as i32, color);
        return;
    }
    let a_mul = (color >> 24) & 255;
    let (r_c, g_c, b_c) = ((color >> 16) & 255, (color >> 8) & 255, color & 255);
    let mut pixels = [0u32; 48 * 48];
    for (dst, &cov) in pixels.iter_mut().zip(glyph.mask()) {
        let a = (u32::from(cov) * a_mul + 127) / 255;
        let r = (r_c * a + 127) / 255;
        let g = (g_c * a + 127) / 255;
        let b = (b_c * a + 127) / 255;
        *dst = (a << 24) | (r << 16) | (g << 8) | b;
    }
    let mut bmp = null_mut();
    let status = unsafe {
        GdipCreateBitmapFromScan0(48, 48, 48 * 4, 0x000e_200b, Some(pixels.as_ptr().cast()), &mut bmp)
    };
    if status.0 != 0 || bmp.is_null() { return; }
    if let Some(canvas) = Canvas::new(dc) {
        let mut state = 0;
        if unsafe { GdipSaveGraphics(canvas.0, &mut state) }.0 == 0 {
            unsafe {
                GdipSetInterpolationMode(canvas.0, InterpolationModeHighQualityBilinear);
                GdipSetPixelOffsetMode(canvas.0, PixelOffsetModeHalf);
                GdipTranslateWorldTransform(canvas.0, cx, cy, MatrixOrderPrepend);
                GdipRotateWorldTransform(canvas.0, angle_deg, MatrixOrderPrepend);
                GdipDrawImageRect(canvas.0, bmp.cast(), -size * 0.5, -size * 0.5, size, size);
                GdipRestoreGraphics(canvas.0, state);
            }
        }
    }
    unsafe { GdipDisposeImage(bmp.cast()); }
}
