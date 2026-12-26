use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ops::Deref;
use std::rc::{Rc, Weak};

use windows::Win32::Foundation::{COLORREF, E_INVALIDARG, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::RectF;
use windows::Win32::UI::Accessibility::{HIGHCONTRASTW, HCF_HIGHCONTRASTON};
use windows::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
use windows::core::Result;

use crate::engine::data::format_size;
use crate::engine::diskmap::treemap;
use crate::i18n;
use super::acrylic;
use super::model::{Model, display_name};
use super::skin::{Canvas, TextLayout, Theme};

pub const APP_MIN_WIDTH: i32 = 864;
pub const APP_MIN_HEIGHT: i32 = 600;
const PAGE_INSET: i32 = 32;

pub fn scale(value: i32, dpi: u32) -> i32 {
    let product = i64::from(value) * i64::from(dpi);
    ((product + if product < 0 { -48 } else { 48 }) / 96) as i32
}

pub(super) fn scale_half(value: i32, dpi: u32) -> i32 {
    let product = i64::from(value) * i64::from(dpi);
    ((product + if product < 0 { -96 } else { 96 }) / 192) as i32
}

pub(super) fn from_end(edge: i32, inset: f64, dpi: u32) -> i32 {
    (f64::from(edge) - inset * f64::from(dpi) / 96.0).round() as i32
}

pub(super) fn center_y(area: RECT, offset: f64, dpi: u32) -> i32 {
    (f64::from(area.top) + f64::from(size(area).1) * 0.5 + offset * f64::from(dpi) / 96.0).round() as i32
}

pub(super) fn alpha(ink: u32, opacity: u32) -> u32 {
    ink & 0x00ff_ffff | opacity << 24
}

pub fn size(rect: RECT) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

pub fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w.max(0), bottom: y + h.max(0) }
}

fn inset(rectangle: RECT, pad: i32) -> RECT {
    let (w, h) = size(rectangle);
    rect(rectangle.left + pad, rectangle.top + pad, w - 2 * pad, h - 2 * pad)
}

pub fn contains(bounds: RECT, x: i32, y: i32) -> bool {
    x >= bounds.left && x < bounds.right && y >= bounds.top && y < bounds.bottom
}

pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub title: RECT,
    header_lines: i32,
    pub label: RECT,
}

impl Layout {
    pub(super) fn title_text_bounds(&self, bounds: RECT) -> RECT {
        let pad = scale(10, self.dpi);
        RECT { top: bounds.top - pad, bottom: bounds.bottom + pad, ..bounds }
    }

    pub(super) fn floor(&self) -> i32 { self.height - scale(super::skin::SHEET_MARGIN, self.dpi) }

    pub(super) fn measure_header(&mut self, fonts: &Fonts, subtitle: &str) {
        self.header_lines = fonts.lead.line_count(size(self.label).0, subtitle);
        self.label.bottom = scale(super::skin::SHEET_TOP + 62 + 20 * self.header_lines, self.dpi);
    }

    pub(super) fn section_y(&self, extra_half_pixels: i32) -> i32 {
        self.title.top + scale_half(146 + 40 * (self.header_lines - 1) + extra_half_pixels, self.dpi)
    }

    pub fn new(width: i32, height: i32, dpi: u32) -> Self {
        let px = |n| scale(n, dpi);
        let left = px(super::skin::SIDEBAR_WIDTH + PAGE_INSET);
        let content = (width - left - px(PAGE_INSET + super::skin::SHEET_MARGIN)).max(0);
        let top = super::skin::SHEET_TOP + 24;
        Self { width, height, dpi, title: rect(left, px(top), content, px(34)), header_lines: 1, label: rect(left, px(top + 38), content, px(20)) }
    }
}

pub struct PlacedTile {
    pub node: Option<u32>,
    pub bounds: RECT,
    pub(super) cell: RECT,
    pub(super) name: String,
    pub(super) amount: String,
    pub(super) color: usize,
    pub(super) nested: bool,
    pub(super) aggregate: bool,
}

pub fn place(model: &Model, map: RECT, dpi: u32) -> Vec<PlacedTile> {
    let Some(tree) = model.tree() else { return Vec::new() };
    let (w, h) = size(map);
    if w <= 0 || h <= 0 { return Vec::new(); }
    let factor = f64::from(dpi) / 96.0;
    let pixel = |value: f64| (value * factor).round() as i32;
    let pad = scale(1, dpi).max(1);
    treemap::hierarchy(tree, model.current(), f64::from(w) / factor, f64::from(h) / factor).into_iter().filter_map(|tile| {
        let x0 = pixel(tile.area.x);
        let y0 = pixel(tile.area.y);
        let x1 = pixel(tile.area.x + tile.area.w);
        let y1 = pixel(tile.area.y + tile.area.h);
        let cell = rect(map.left + x0, map.top + y0, x1 - x0, y1 - y0);
        let bounds = inset(cell, pad);
        let (width, height) = size(bounds);
        (width > 0 && height > 0).then(|| {
            let name = tile.node.map_or_else(|| i18n::fmt("disk.other", &[&tile.others.to_string()]), |node| display_name(tree, node).into_owned());
            let color = tile.node.map_or(7, |node| tree.dominant(node));
            let aggregate = tile.node.is_none_or(|node| tree.nodes[node as usize].kind == crate::engine::diskmap::Kind::Small);
            PlacedTile { node: tile.node, bounds, cell, name, amount: format_size(tile.bytes), color, nested: tile.nested, aggregate }
        })
    }).collect()
}



pub struct Surface {
    pub dc: HDC,
    pub width: i32,
    pub height: i32,
    bitmap: HBITMAP,
    bits: *mut u32,
    previous: HGDIOBJ,
}

pub(super) struct ValidatedAlpha {
    bitmap: HBITMAP,
    area: RECT,
}

pub(super) struct Tint {
    inverse: u32,
    rb: u32,
    green: u32,
}

impl Tint {
    pub(super) fn new(ink: u32) -> Self {
        let alpha = ink >> 24;
        Self { inverse: 255 - alpha, rb: (ink & 0x00ff00ff) * alpha + 0x00800080,
            green: ((ink >> 8) & 255) * alpha + 128 }
    }

    pub(super) fn from_premultiplied(ink: u32) -> Self {
        Self { inverse: 255 - (ink >> 24), rb: (ink & 0x00ff00ff) * 255 + 0x00800080,
            green: ((ink >> 8) & 255) * 255 + 128 }
    }

    pub(super) fn apply(&self, pixel: u32) -> u32 {
        let rb = (pixel & 0x00ff00ff) * self.inverse + self.rb;
        let rb = ((rb + ((rb >> 8) & 0x00ff00ff)) >> 8) & 0x00ff00ff;
        let green = ((pixel >> 8) & 255) * self.inverse + self.green;
        let green = ((green + (green >> 8)) >> 8) << 8;
        (pixel & 0xff000000) | rb | green
    }

    pub(super) fn over(&self, pixel: u32) -> u32 {
        let inverse = self.inverse;
        let alpha = 255 - inverse + (((pixel >> 24) * inverse + 127) / 255);
        (self.apply(pixel) & 0x00ffffff) | alpha << 24
    }

    fn copy(&self, target: &mut [u32], source: &[u32]) {
        if acrylic::painting() {
            for (dest, &pixel) in target.iter_mut().zip(source) { *dest = self.over(pixel); }
        } else {
            for (dest, &pixel) in target.iter_mut().zip(source) { *dest = self.apply(pixel); }
        }
    }
}

fn scale_channels(pixel: u32, opacity: u32) -> u32 {
    let mask = 0x00ff00ff;
    let rb = (pixel & mask) * opacity + 0x00800080;
    let ga = ((pixel >> 8) & mask) * opacity + 0x00800080;
    let rb = ((rb + ((rb >> 8) & mask)) >> 8) & mask;
    let ga = ((ga + ((ga >> 8) & mask)) >> 8) & mask;
    rb | (ga << 8)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fade_span_avx2<const CHECK_ALPHA: bool>(dest: &mut [u32], base: &[u32], opacity: u32, blend_alpha: bool) -> bool {
    use std::arch::x86_64::*;

    if CHECK_ALPHA && opacity == 0 && blend_alpha {
        let mut invalid = _mm256_setzero_si256();
        for (dest, base) in dest.as_chunks_mut::<8>().0.iter_mut().zip(base.as_chunks::<8>().0) {
            unsafe {
                let front = _mm256_loadu_si256(dest.as_ptr().cast());
                let back = _mm256_loadu_si256(base.as_ptr().cast());
                invalid = _mm256_or_si256(invalid, _mm256_or_si256(invalid_alpha_mask(front), invalid_alpha_mask(back)));
                _mm256_storeu_si256(dest.as_mut_ptr().cast(), back);
            }
        }
        return _mm256_testz_si256(invalid, invalid) != 0;
    }

    let front_weight = _mm256_set1_epi16(opacity as i16);
    let back_weight = _mm256_set1_epi16((255 - opacity) as i16);
    let rounding = _mm256_set1_epi16(128);
    let reciprocal = _mm256_set1_epi16(257);
    let zero = _mm256_setzero_si256();
    let mask = _mm256_set1_epi32(if blend_alpha { -1 } else { 0x00ff_ffff });
    let blend = |front, back| {
        let front = _mm256_mullo_epi16(front, front_weight);
        let back = _mm256_mullo_epi16(back, back_weight);
        let sum = _mm256_add_epi16(front, back);
        _mm256_mulhi_epu16(_mm256_add_epi16(sum, rounding), reciprocal)
    };
    let mut invalid = _mm256_setzero_si256();
    for (dest, base) in dest.as_chunks_mut::<8>().0.iter_mut().zip(base.as_chunks::<8>().0) {
        unsafe {
            let front = _mm256_loadu_si256(dest.as_ptr().cast());
            let back = _mm256_loadu_si256(base.as_ptr().cast());
            let low = blend(_mm256_unpacklo_epi8(front, zero), _mm256_unpacklo_epi8(back, zero));
            let high = blend(_mm256_unpackhi_epi8(front, zero), _mm256_unpackhi_epi8(back, zero));
            let pixel = _mm256_and_si256(_mm256_packus_epi16(low, high), mask);
            if CHECK_ALPHA {
                let checked = _mm256_or_si256(invalid_alpha_mask(front), invalid_alpha_mask(pixel));
                invalid = _mm256_or_si256(invalid, checked);
            }
            _mm256_storeu_si256(dest.as_mut_ptr().cast(), pixel);
        }
    }
    !CHECK_ALPHA || _mm256_testz_si256(invalid, invalid) != 0
}

fn pixel_spans(area: RECT, stride: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    let left = area.left as usize;
    let right = area.right as usize;
    (area.top as usize..area.bottom as usize).map(move |row| row * stride + left..row * stride + right)
}

impl Surface {
    pub(super) fn translucent(width: i32, height: i32, draw: impl Fn(HDC) -> Option<()>) -> Option<Self> {
        Self::translucent_on(width, height, |surface, matte| {
            surface.write_pixels(|pixels| pixels.fill(matte));
            draw(surface.dc)
        })
    }

    pub(super) fn translucent_on(width: i32, height: i32, mut draw: impl FnMut(&mut Self, u32) -> Option<()>) -> Option<Self> {
        let mut black = Self::new(width, height).ok()?;
        let mut white = Self::new(width, height).ok()?;
        acrylic::clear_paint_mode(|| {
            draw(&mut black, 0)?;
            draw(&mut white, 0x00ffffff)
        })?;
        black.recover_alpha(&mut white);
        Some(black)
    }

    fn recover_alpha(&mut self, white: &mut Self) {
        white.write_pixels(|light| self.write_pixels(|dark| recover_matte_pixels(dark, None, light)));
    }

    pub(super) fn ensure(slot: &mut Option<Self>, w: i32, h: i32) -> Option<&mut Self> {
        if slot.as_ref().is_none_or(|b| b.width < w || b.height < h) {
            let (wide, high) = slot.as_ref().map_or((w, h), |b| (w.max(b.width), h.max(b.height)));
            *slot = Self::new(wide, high).ok();
        }
        slot.as_mut()
    }

    pub fn new(width: i32, height: i32) -> Result<Self> {
        if width <= 0 || height <= 0 {
            return Err(windows::core::Error::from_hresult(E_INVALIDARG));
        }
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut::<c_void>();
        let bitmap = match unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) } {
            Ok(bitmap) => bitmap,
            Err(error) => {
                unsafe { let _ = DeleteDC(dc); }
                return Err(error);
            }
        };
        let previous = unsafe { SelectObject(dc, HGDIOBJ(bitmap.0)) };
        if previous.is_invalid() || bits.is_null() {
            unsafe {
                if !previous.is_invalid() { SelectObject(dc, previous); }
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
            }
            return Err(windows::core::Error::from_thread());
        }
        #[cfg(test)]
        PICTURE_BYTES.fetch_add(width as usize * height as usize * 4, std::sync::atomic::Ordering::Relaxed);
        Ok(Self { dc, width, height, bitmap, bits: bits.cast(), previous })
    }

    pub fn blit(&self, target: HDC, area: RECT) -> Result<()> {
        self.copy(target, area, area.left, area.top)
    }

    pub fn copy(&self, target: HDC, area: RECT, source_x: i32, source_y: i32) -> Result<()> {
        let (w, h) = size(area);
        unsafe { BitBlt(target, area.left, area.top, w, h, Some(self.dc), source_x, source_y, SRCCOPY) }
    }

    pub(super) fn write_pixels(&mut self, modify: impl FnOnce(&mut [u32])) {
        let length = self.width as usize * self.height as usize;
        unsafe {
            let _ = GdiFlush();
            modify(std::slice::from_raw_parts_mut(self.bits, length));
        }
    }

    fn valid_area(&self, area: RECT) -> bool {
        area.left >= 0 && area.top >= 0 && area.right <= self.width && area.bottom <= self.height
            && area.right > area.left && area.bottom > area.top
    }

    pub(super) fn valid_alpha(&self, area: RECT) -> bool {
        self.valid_alpha_outside(area, None)
    }

    pub(super) fn valid_alpha_outside(&self, area: RECT, checked: Option<ValidatedAlpha>) -> bool {
        if !self.valid_area(area) { return false; }
        let (w, _) = size(area);
        let checked = checked.filter(|check| check.bitmap == self.bitmap).map(|check| check.area).filter(|inside|
            inside.left >= area.left && inside.top >= area.top && inside.right <= area.right && inside.bottom <= area.bottom);
        if checked == Some(area) { return true; }
        let stride = self.width as usize;
        let pixels = unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, stride * self.height as usize)
        };
        let valid = |rect| pixel_spans(rect, stride).all(|row| valid_alpha_span(&pixels[row]));
        let Some(inside) = checked else { return valid(area); };
        let (middle, lower) = (inside.bottom - inside.top, area.bottom - inside.bottom);
        [
            rect(area.left, area.top, w, inside.top - area.top),
            rect(area.left, inside.top, inside.left - area.left, middle),
            rect(inside.right, inside.top, area.right - inside.right, middle),
            rect(area.left, inside.bottom, w, lower),
        ].into_iter().all(valid)
    }

    pub(super) fn tint(&mut self, ink: u32) {
        let tint = Tint::new(ink);
        let alpha = acrylic::painting();
        unsafe {
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts_mut(self.bits, self.width as usize * self.height as usize);
            if alpha {
                for pixel in pixels { *pixel = tint.over(*pixel); }
            } else {
                for pixel in pixels { *pixel = tint.apply(*pixel); }
            }
        }
    }

    fn valid_damage(&self, background: &Self, area: RECT) -> bool {
        self.width == background.width && self.height == background.height && self.valid_area(area)
    }

    pub(super) fn tint_from(&mut self, background: &Self, area: RECT, ink: u32) -> bool {
        if !self.valid_damage(background, area) { return false; }
        let tint = Tint::new(ink);
        let stride = self.width as usize;
        let count = stride * self.height as usize;
        let start_y = area.top as usize * stride;
        let end_y = area.bottom as usize * stride;
        unsafe {
            let _ = GdiFlush();
            let source = &std::slice::from_raw_parts(background.bits, count)[start_y..end_y];
            let target = &mut std::slice::from_raw_parts_mut(self.bits, count)[start_y..end_y];
            if area.left == 0 && area.right == self.width {
                tint.copy(target, source);
            } else {
                let range = area.left as usize..area.right as usize;
                for (dest, src) in target.chunks_exact_mut(stride).zip(source.chunks_exact(stride)) {
                    tint.copy(&mut dest[range.clone()], &src[range.clone()]);
                }
            }
        }
        true
    }

    pub(super) fn fade_against(&mut self, background: &Self, source: RECT, alpha: u8) -> bool {
        let (width, height) = size(source);
        self.fade_region::<false>(rect(0, 0, width, height), background,
            POINT { x: source.left, y: source.top }, alpha, acrylic::painting(), true)
    }

    pub(super) fn fade_region_checked_mode(&mut self, area: RECT, background: &Self, source: POINT, alpha: u8, flush: bool) -> Option<ValidatedAlpha> {
        self.fade_region::<true>(area, background, source, alpha, true, flush)
            .then_some(ValidatedAlpha { bitmap: self.bitmap, area })
    }

    pub(super) fn fade_toward(&mut self, area: RECT, background: &Self, alpha: u8) -> bool {
        self.fade_region::<false>(area, background, POINT { x: area.left, y: area.top }, alpha, true, true)
    }

    pub(super) fn fade_region_opaque(&mut self, area: RECT, background: &Self, source: POINT, alpha: u8, flush: bool) -> bool {
        self.fade_region::<false>(area, background, source, alpha, false, flush)
    }

    fn fade_region<const CHECK_ALPHA: bool>(&mut self, area: RECT, background: &Self, source: POINT, alpha: u8, blend_alpha: bool, flush: bool) -> bool {
        if !self.valid_area(area) { return false; }
        let (width, height) = size(area);
        if source.x < 0 || source.y < 0 || source.x > background.width - width || source.y > background.height - height {
            return false;
        }
        let (width, height) = (width as usize, height as usize);
        let (left, top) = (source.x as usize, source.y as usize);
        let (target_left, target_top) = (area.left as usize, area.top as usize);
        let (pitch, background_pitch) = (self.width as usize, background.width as usize);
        let opacity = u32::from(alpha);
        let inverse = 255 - opacity;
        let rb_mask = 0x00ff00ff;
        #[cfg(target_arch = "x86_64")]
        let vector = width >= 32 && std::arch::is_x86_feature_detected!("avx2");
        unsafe {
            if flush { let _ = GdiFlush(); }
            let under = std::slice::from_raw_parts(background.bits, background_pitch * background.height as usize);
            let buffer = std::slice::from_raw_parts_mut(self.bits, pitch * self.height as usize);
            for (y, row) in buffer.chunks_exact_mut(pitch).skip(target_top).take(height).enumerate() {
                let offset = (top + y) * background_pitch + left;
                let row = &mut row[target_left..target_left + width];
                let base = &under[offset..offset + width];
                #[cfg(target_arch = "x86_64")]
                let (row, base) = if vector && (CHECK_ALPHA || alpha != 0 || !blend_alpha) {
                    let blocks = width / 8 * 8;
                    if !fade_span_avx2::<CHECK_ALPHA>(&mut row[..blocks], &base[..blocks], opacity, blend_alpha) { return false; }
                    (&mut row[blocks..], &base[blocks..])
                } else { (row, base) };
                if alpha == 0 && blend_alpha {
                    if CHECK_ALPHA && (!valid_alpha_span(row) || !valid_alpha_span(base)) { return false; }
                    row.copy_from_slice(base);
                    continue;
                }
                for (pixel, &base) in row.iter_mut().zip(base) {
                    if CHECK_ALPHA && !valid_alpha_pixel(*pixel) { return false; }
                    let rb = (*pixel & rb_mask) * opacity + (base & rb_mask) * inverse + 0x00800080;
                    let rb = ((rb + ((rb >> 8) & rb_mask)) >> 8) & rb_mask;
                    let green = ((*pixel >> 8) & 255) * opacity + ((base >> 8) & 255) * inverse + 128;
                    let alpha = if blend_alpha { (((*pixel >> 24) * opacity + (base >> 24) * inverse + 127) / 255) << 24 }
                        else { 0 };
                    let mixed = alpha | rb | (((green + (green >> 8)) >> 8) << 8);
                    if CHECK_ALPHA && !valid_alpha_pixel(mixed) { return false; }
                    *pixel = mixed;
                }
            }
        }
        true
    }

    pub(super) fn blend(&self, target: HDC, x: i32, y: i32, opacity: u8) {
        self.blend_opacity(target, rect(x, y, self.width, self.height), rect(0, 0, self.width, self.height), opacity);
    }

    pub(super) fn blend_region(&self, target: HDC, area: RECT, source: RECT) {
        self.blend_opacity(target, area, source, 255);
    }

    pub(super) fn blend_opacity(&self, target: HDC, area: RECT, source: RECT, alpha: u8) -> bool {
        let (w, h) = size(area);
        let (sw, sh) = size(source);
        if w <= 0 || h <= 0 || sw <= 0 || sh <= 0 || alpha == 0 { return true; }
        unsafe {
            AlphaBlend(target, area.left, area.top, w, h, self.dc, source.left, source.top, sw, sh, BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8,
            }).as_bool()
        }
    }

    pub(super) fn raw_target(&mut self) -> (HDC, *mut u32, i32, i32) {
        (self.dc, self.bits, self.width, self.height)
    }

    pub(super) fn flush_gdi() {
        unsafe { let _ = GdiFlush(); }
    }

    pub(super) fn copy_from(&mut self, other: &Self) -> bool {
        if self.width != other.width || self.height != other.height || self.bits.is_null() || other.bits.is_null() {
            return false;
        }
        Self::flush_gdi();
        let length = self.width as usize * self.height as usize;
        unsafe {
            let src = std::slice::from_raw_parts(other.bits, length);
            let dst = std::slice::from_raw_parts_mut(self.bits, length);
            dst.copy_from_slice(src);
        }
        true
    }

    pub(super) fn lerp_from(&mut self, from: &Self, to: &Self, area: RECT, alpha: u8) -> bool {
        if from.width != to.width || from.height != to.height || !from.valid_area(area) { return false; }
        let (w, h) = size(area);
        if w > self.width || h > self.height || self.bits.is_null() || from.bits.is_null() || to.bits.is_null() {
            return false;
        }
        Self::flush_gdi();
        let src_stride = from.width as usize;
        let dst_stride = self.width as usize;
        let a_weight = i32::from(alpha);
        unsafe {
            let a_slice = std::slice::from_raw_parts(from.bits, src_stride * from.height as usize);
            let b_slice = std::slice::from_raw_parts(to.bits, src_stride * to.height as usize);
            let dst_slice = std::slice::from_raw_parts_mut(self.bits, dst_stride * self.height as usize);
            for row in 0..h as usize {
                let s0 = (area.top as usize + row) * src_stride + area.left as usize;
                let d0 = row * dst_stride;
                for col in 0..w as usize {
                    let av = a_slice[s0 + col];
                    let bv = b_slice[s0 + col];
                    let [ab, ag, ar, aa] = av.to_le_bytes();
                    let [bb, bg, br, ba] = bv.to_le_bytes();
                    let mix = |u: u8, v: u8| -> u8 {
                        ((i32::from(u) * (255 - a_weight) + i32::from(v) * a_weight + 127) / 255) as u8
                    };
                    dst_slice[d0 + col] = u32::from_le_bytes([mix(ab, bb), mix(ag, bg), mix(ar, br), mix(aa, ba)]);
                }
            }
        }
        true
    }

    pub(super) fn valid_premultiplied(&self) -> bool {
        if self.width <= 0 || self.height <= 0 || self.bits.is_null() { return false; }
        let total = self.width as usize * self.height as usize;
        let pixels = unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, total)
        };
        pixels.iter().all(|&pixel| {
            let [b, g, r, a] = pixel.to_le_bytes();
            b.max(g).max(r) <= a
        })
    }
}

pub(super) unsafe fn copy_rect_raw(
    dst_bits: *mut u32, dst_w: i32, dst_h: i32, clip: RECT, dx: i32, dy: i32, src: &Surface, origin: POINT,
) -> bool {
    if dst_bits.is_null() || src.bits.is_null() { return false; }
    let left = clip.left.max(0).max(dx);
    let top = clip.top.max(0).max(dy);
    let right = clip.right.min(dst_w);
    let bottom = clip.bottom.min(dst_h);
    if left >= right || top >= bottom { return true; }
    let sx0 = i64::from(origin.x) + i64::from(left) - i64::from(dx);
    let sy0 = i64::from(origin.y) + i64::from(top) - i64::from(dy);
    if sx0 < 0 || sy0 < 0 || sx0 + i64::from(right - left) > i64::from(src.width) || sy0 + i64::from(bottom - top) > i64::from(src.height) {
        return false;
    }
    let copy_w = (right - left) as usize;
    let dst_stride = dst_w as usize;
    let src_stride = src.width as usize;
    unsafe {
        let dst_slice = std::slice::from_raw_parts_mut(dst_bits, dst_stride * dst_h as usize);
        let src_slice = std::slice::from_raw_parts(src.bits, src_stride * src.height as usize);
        for row in 0..(bottom - top) as usize {
            let d0 = (top as usize + row) * dst_stride + left as usize;
            let s0 = (sy0 as usize + row) * src_stride + sx0 as usize;
            dst_slice[d0..d0 + copy_w].copy_from_slice(&src_slice[s0..s0 + copy_w]);
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn composite_over_span_avx2(dst: &mut [u32], src: &[u32], opacity: u32) {
    use std::arch::x86_64::*;

    let opacity_lanes = _mm256_set1_epi16(opacity as i16);
    let full_alpha = _mm256_set1_epi16(255);
    let rounding = _mm256_set1_epi16(128);
    let zero = _mm256_setzero_si256();
    let divide = |value| _mm256_srli_epi16::<8>(_mm256_add_epi16(value, _mm256_srli_epi16::<8>(value)));
    let blend = |front, back| {
        let front = if opacity == 255 {
            front
        } else {
            divide(_mm256_add_epi16(_mm256_mullo_epi16(front, opacity_lanes), rounding))
        };
        let alpha = _mm256_shufflehi_epi16::<255>(_mm256_shufflelo_epi16::<255>(front));
        let inv = _mm256_sub_epi16(full_alpha, alpha);
        _mm256_add_epi16(front, divide(_mm256_add_epi16(_mm256_mullo_epi16(back, inv), rounding)))
    };

    for (dst_chunk, src_chunk) in dst.as_chunks_mut::<8>().0.iter_mut().zip(src.as_chunks::<8>().0) {
        unsafe {
            let front_px = _mm256_loadu_si256(src_chunk.as_ptr().cast());
            if _mm256_testz_si256(front_px, front_px) != 0 { continue; }
            let back_px = _mm256_loadu_si256(dst_chunk.as_ptr().cast());
            let low = blend(_mm256_unpacklo_epi8(front_px, zero), _mm256_unpacklo_epi8(back_px, zero));
            let high = blend(_mm256_unpackhi_epi8(front_px, zero), _mm256_unpackhi_epi8(back_px, zero));
            _mm256_storeu_si256(dst_chunk.as_mut_ptr().cast(), _mm256_packus_epi16(low, high));
        }
    }
}

pub(super) unsafe fn composite_over_raw(
    dst_bits: *mut u32, dst_w: i32, dst_h: i32, clip: RECT, dx: i32, dy: i32, src: &Surface, opacity: u8,
) {
    if opacity == 0 || dst_bits.is_null() || src.bits.is_null() { return; }
    let left = clip.left.max(0).max(dx);
    let top = clip.top.max(0).max(dy);
    let right = clip.right.min(dst_w).min(dx.saturating_add(src.width));
    let bottom = clip.bottom.min(dst_h).min(dy.saturating_add(src.height));
    if left >= right || top >= bottom { return; }
    let copy_w = (right - left) as usize;
    let sx0 = (left - dx) as usize;
    let sy0 = (top - dy) as usize;
    let src_w = src.width as usize;
    let dst_stride = dst_w as usize;
    let opacity = u32::from(opacity);
    #[cfg(target_arch = "x86_64")]
    let vector = copy_w >= 8 && std::arch::is_x86_feature_detected!("avx2");
    unsafe {
        let dst_slice = std::slice::from_raw_parts_mut(dst_bits, dst_stride * dst_h as usize);
        let src_slice = std::slice::from_raw_parts(src.bits, src_w * src.height as usize);
        for row in 0..(bottom - top) as usize {
            let dst_off = (top as usize + row) * dst_stride + left as usize;
            let src_off = (sy0 + row) * src_w + sx0;
            let dst_row = &mut dst_slice[dst_off..dst_off + copy_w];
            let src_row = &src_slice[src_off..src_off + copy_w];
            #[cfg(target_arch = "x86_64")]
            let (dst_tail, src_tail) = if vector {
                let blocks = copy_w / 8 * 8;
                composite_over_span_avx2(&mut dst_row[..blocks], &src_row[..blocks], opacity);
                (&mut dst_row[blocks..], &src_row[blocks..])
            } else {
                (dst_row, src_row)
            };
            #[cfg(not(target_arch = "x86_64"))]
            let (dst_tail, src_tail) = (dst_row, src_row);
            for (dst, &source) in dst_tail.iter_mut().zip(src_tail) {
                if source == 0 { continue; }
                let front = if opacity == 255 { source } else { scale_channels(source, opacity) };
                *dst = front + scale_channels(*dst, 255 - (front >> 24));
            }
        }
    }
}

fn valid_alpha_span(row: &[u32]) -> bool {
    #[cfg(target_arch = "x86_64")]
    let row = if row.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        let (blocks, remainder) = row.split_at(row.len() / 8 * 8);
        if !unsafe { valid_alpha_blocks(blocks) } { return false; }
        remainder
    } else { row };
    row.iter().copied().all(valid_alpha_pixel)
}

fn valid_alpha_pixel(pixel: u32) -> bool {
    let alpha = (pixel >> 24) as u8;
    alpha != 0 && (pixel as u8).max((pixel >> 8) as u8).max((pixel >> 16) as u8) <= alpha
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn invalid_alpha_mask(pixel: std::arch::x86_64::__m256i) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    let select_alpha = _mm256_set_epi32(0x0f0f0f0f, 0x0b0b0b0b, 0x07070707, 0x03030303,
        0x0f0f0f0f, 0x0b0b0b0b, 0x07070707, 0x03030303);
    let alpha = _mm256_shuffle_epi8(pixel, select_alpha);
    let missing = _mm256_cmpeq_epi32(alpha, _mm256_setzero_si256());
    _mm256_or_si256(missing, _mm256_subs_epu8(pixel, alpha))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn valid_alpha_blocks(row: &[u32]) -> bool {
    use std::arch::x86_64::*;
    for block in row.as_chunks::<8>().0 {
        let pixel = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
        let invalid = unsafe { invalid_alpha_mask(pixel) };
        if _mm256_testz_si256(invalid, invalid) == 0 { return false; }
    }
    true
}

#[cfg(test)]
pub(super) static PICTURE_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for Surface {
    fn drop(&mut self) {
        #[cfg(test)]
        PICTURE_BYTES.fetch_sub(self.width as usize * self.height as usize * 4, std::sync::atomic::Ordering::Relaxed);
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

trait Release {
    fn release(&self);
}

impl<T> Release for RefCell<Option<T>> {
    fn release(&self) { if let Ok(mut slot) = self.try_borrow_mut() { *slot = None; } }
}

pub(super) struct Scratch<T = Surface>(Rc<RefCell<Option<T>>>);

impl<T> Clone for Scratch<T> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<T: 'static> Default for Scratch<T> {
    fn default() -> Self {
        let slot = Rc::new(RefCell::new(None));
        let weak = Rc::downgrade(&slot);
        SCRATCH.with_borrow_mut(|slots| {
            if slots.len() == slots.capacity() { slots.retain(|slot| slot.strong_count() > 0); }
            slots.push(weak);
        });
        Self(slot)
    }
}

impl<T> Deref for Scratch<T> {
    type Target = RefCell<Option<T>>;
    fn deref(&self) -> &Self::Target { &self.0 }
}

pub(super) fn release_scratch() {
    let _ = SCRATCH.try_with(|slots| slots.borrow().iter().filter_map(Weak::upgrade).for_each(|slot| slot.release()));
}

fn recover_matte_pixels(target: &mut [u32], black: Option<&[u32]>, white: &[u32]) {
    let span = target.len().min(white.len()).min(black.map_or(target.len(), <[u32]>::len));
    let target = &mut target[..span];
    let white = &white[..span];
    if let Some(black) = black {
        for ((pixel, &dark), &light) in target.iter_mut().zip(&black[..span]).zip(white) {
            *pixel = premultiply(dark, light);
        }
    } else {
        for (pixel, &light) in target.iter_mut().zip(white) {
            *pixel = premultiply(*pixel, light);
        }
    }
}

fn premultiply(black: u32, white: u32) -> u32 {
    let channel = |value: u32, shift: u32| (value >> shift) & 255;
    let remaining = [0, 8, 16].into_iter()
        .map(|shift| channel(white, shift).saturating_sub(channel(black, shift))).min().unwrap_or(255);
    let alpha = 255 - remaining;
    let byte = |shift| channel(black, shift).min(alpha) << shift;
    alpha << 24 | byte(0) | byte(8) | byte(16)
}

pub(super) struct Font {
    gdi: HFONT,
    gp: OnceCell<Option<super::skin::GpFontHandle>>,
    cap: RefCell<Vec<(i32, f32)>>,
    face: &'static str,
    height: i32,
    bold: bool,
}

fn has_family(face: &'static str) -> bool { Font::matching_family(16, 400, face).is_some() }

fn sf_pro() -> (bool, bool) {
    thread_local! { static READY: OnceCell<(bool, bool)> = const { OnceCell::new() }; }
    READY.with(|ready| *ready.get_or_init(|| (has_family("SF Pro Display"), has_family("SF Pro Text"))))
}

fn variable_fonts() -> bool {
    thread_local! { static READY: OnceCell<bool> = const { OnceCell::new() }; }
    READY.with(|ready| *ready.get_or_init(|| has_family("Segoe UI Variable Text")))
}

fn mono_face() -> &'static str {
    thread_local! { static FACE: OnceCell<&'static str> = const { OnceCell::new() }; }
    FACE.with(|face| *face.get_or_init(|| {
        ["SF Mono", "Cascadia Mono"].into_iter().find(|&f| has_family(f)).unwrap_or("Consolas")
    }))
}

fn strength(weight: i32) -> usize { if weight >= 650 { 2 } else if weight >= 550 { 1 } else { 0 } }

pub(super) fn ui_face(weight: i32, display: bool) -> (&'static str, bool) {
    let (sf_disp, sf_text) = sf_pro();
    if display && sf_disp { return ("SF Pro Display", weight >= 600); }
    if !display && sf_text { return ("SF Pro Text", weight >= 600); }
    latin_face(weight, display)
}

pub(super) fn latin_face(weight: i32, display: bool) -> (&'static str, bool) {
    let strength = strength(weight);
    if !variable_fonts() {
        return (["Segoe UI", "Segoe UI Semibold", "Segoe UI"][strength], strength == 2);
    }
    match (display, strength) {
        (true, 0) => ("Segoe UI Variable Display", false),
        (true, 1) => ("Segoe UI Variable Display Semib", false),
        (true, _) => ("Segoe UI Variable Display", true),
        (false, 0) => ("Segoe UI Variable Text", false),
        (false, 1) => ("Segoe UI Variable Text Semibold", false),
        (false, _) => ("Segoe UI Variable Text", true),
    }
}

fn create_hfont(height: i32, weight: i32, face: &str) -> HFONT {
    let mut font = LOGFONTW {
        lfHeight: -height,
        lfWeight: weight,
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    for (letter, value) in face.encode_utf16().take(31).zip(&mut font.lfFaceName) {
        *value = letter;
    }
    unsafe { CreateFontIndirectW(&font) }
}

impl Font {
    pub(super) fn new(height: i32, weight: i32) -> Self { Self::sized(height, weight, false) }

    pub(super) fn display(height: i32, weight: i32) -> Self { Self::sized(height, weight, true) }

    fn sized(height: i32, weight: i32, display: bool) -> Self {
        let (face, bold) = ui_face(weight, display);
        let gdi_weight = if face.ends_with("Semibold") || face.ends_with("Semib") {
            400
        } else if bold {
            700
        } else {
            weight.min(400)
        };
        Self::create(height, gdi_weight, face, bold)
    }

    pub(super) fn with_family(height: i32, weight: i32, face: &'static str) -> Self {
        Self::create(height, weight, face, weight >= 650)
    }

    fn create(height: i32, gdi_weight: i32, face: &'static str, bold: bool) -> Self {
        Self {
            gdi: create_hfont(height, gdi_weight, face),
            gp: OnceCell::new(),
            cap: RefCell::default(),
            face,
            height,
            bold,
        }
    }

    fn gp(&self) -> Option<&super::skin::GpFontHandle> {
        self.gp.get_or_init(|| super::skin::create_gp_font(self.face, self.height.max(1) as f32, self.bold)).as_ref()
    }

    fn with_dc<R>(&self, f: impl FnOnce(HDC) -> R) -> Option<R> {
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() { return None; }
        let out = unsafe {
            let previous = SelectObject(dc, self.handle());
            let out = f(dc);
            SelectObject(dc, previous);
            let _ = DeleteDC(dc);
            out
        };
        Some(out)
    }

    pub(super) fn matching_family(height: i32, weight: i32, face: &'static str) -> Option<Self> {
        let font = Self::with_family(height, weight, face);
        if font.gdi.is_invalid() { return None; }
        let mut name = [0u16; 32];
        let len = font.with_dc(|dc| unsafe { GetTextFaceW(dc, Some(&mut name)) }).unwrap_or(0);
        (len > 0 && name.into_iter().take_while(|&letter| letter != 0).eq(face.encode_utf16())).then_some(font)
    }

    pub(super) fn text_width(&self, value: &str) -> i32 {
        if value.is_empty() { return 0; }
        if let Some(gp) = self.gp() {
            let wide: Vec<u16> = value.encode_utf16().collect();
            if let Some((width, _, _)) = super::skin::measure_gp_text(gp, &wide, None) {
                return width.ceil() as i32;
            }
        }
        self.with_dc(|dc| self.text_width_in(dc, value)).unwrap_or(0)
    }

    pub(super) fn logical_width(&self, value: &str) -> i32 { (self.text_width(value) + 7) / 8 + 1 }

    pub(super) fn logical_width_in(&self, dc: HDC, value: &str) -> i32 { (self.text_width_in(dc, value) + 7) / 8 + 1 }

    pub(super) fn text_width_in(&self, dc: HDC, value: &str) -> i32 {
        if value.is_empty() { return 0; }
        let wide: Vec<u16> = value.encode_utf16().collect();
        if let Some(gp) = self.gp()
            && let Some((width, _, _)) = super::skin::measure_gp_text(gp, &wide, None)
        {
            return width.ceil() as i32;
        }
        unsafe {
            let previous = SelectObject(dc, self.handle());
            let mut extent = windows::Win32::Foundation::SIZE::default();
            let measured = GetTextExtentPoint32W(dc, &wide, &mut extent).as_bool();
            SelectObject(dc, previous);
            if measured { extent.cx } else { 0 }
        }
    }

    pub(super) fn line_count(&self, width: i32, value: &str) -> i32 {
        if width <= 0 || value.is_empty() { return 1; }
        let mut wide: Vec<u16> = value.encode_utf16().collect();
        if let Some(gp) = self.gp()
            && let Some((_, _, lines)) = super::skin::measure_gp_text(gp, &wide, Some(width as f32))
        {
            return lines.max(1);
        }
        self.with_dc(|dc| unsafe {
            let mut metric = TEXTMETRICW::default();
            let mut bounds = rect(0, 0, width, 0);
            let height = if GetTextMetricsW(dc, &mut metric).as_bool() {
                DrawTextW(dc, &mut wide, &mut bounds, DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT)
            } else { 0 };
            (height / metric.tmHeight.max(1)).max(1)
        }).unwrap_or(1)
    }

    pub(super) fn draw_alpha(&self, dc: HDC, area: RectF, argb: u32, value: &str, flags: u32) {
        if value.is_empty() || argb >> 24 == 0 { return; }
        let wide: Vec<u16> = value.encode_utf16().collect();
        if let Some(gp) = self.gp() {
            let _ = super::skin::draw_gp_text_f(dc, gp, area, argb, &wide, flags, true);
        }
    }

    pub(super) fn pixel_height(&self) -> i32 { self.height }

    pub(super) fn cap_top(&self, center: f32, box_height: i32) -> i32 {
        (center - box_height as f32 * 0.5 - self.cap_offset(box_height)).round() as i32
    }

    pub(super) fn cap_offset(&self, box_height: i32) -> f32 {
        if let Some(&(_, offset)) = self.cap.borrow().iter().find(|(height, _)| *height == box_height) { return offset; }
        let offset = self.measure_cap(box_height).unwrap_or(0.0);
        let mut cache = self.cap.borrow_mut();
        if cache.len() >= 8 { cache.remove(0); }
        cache.push((box_height, offset));
        offset
    }

    fn measure_cap(&self, box_height: i32) -> Option<f32> {
        if box_height <= 0 { return None; }
        let width = self.text_width("H").max(1) + 8;
        let mut surface = Surface::new(width, box_height).ok()?;
        surface.write_pixels(|pixels| pixels.fill(0xffff_ffff));
        draw_text(surface.dc, self, rect(4, 0, width - 8, box_height), COLORREF(0), "H", DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        let mut weighted = (0.0_f64, 0.0_f64);
        surface.write_pixels(|pixels| {
            for (row, line) in pixels.chunks(width as usize).enumerate() {
                let ink: u32 = line.iter().map(|&pixel| 255 - (pixel & 0xff).min((pixel >> 8) & 0xff).min((pixel >> 16) & 0xff)).sum();
                weighted.0 += f64::from(ink);
                weighted.1 += f64::from(ink) * (row as f64 + 0.5);
            }
        });
        (weighted.0 > 0.0).then(|| (weighted.1 / weighted.0 - f64::from(box_height) * 0.5) as f32)
    }

    pub(super) fn draw_shifted(&self, dc: HDC, bounds: RECT, shift: (f32, f32), argb: u32, value: &str, flags: DRAW_TEXT_FORMAT) {
        if value.is_empty() || argb >> 24 == 0 { return; }
        let wide: Vec<u16> = value.encode_utf16().collect();
        if let Some(gp) = self.gp() {
            let _ = super::skin::draw_gp_text_shifted(dc, gp, bounds, shift, argb, &wide, flags.0);
        }
    }

    fn handle(&self) -> HGDIOBJ {
        if self.gdi.is_invalid() { unsafe { GetStockObject(DEFAULT_GUI_FONT) } } else { HGDIOBJ(self.gdi.0) }
    }
}

#[cfg(test)]
#[test]
fn strong_labels_stand_out_in_every_script() {
    let ink = |font: &Font, value: &str| {
        let (w, h) = (font.text_width(value) + 40, font.pixel_height() * 2);
        let mut surface = Surface::new(w, h).unwrap();
        surface.write_pixels(|pixels| pixels.fill(0xffff_ffff));
        draw_text(surface.dc, font, rect(20, 0, w - 40, h), COLORREF(0), value, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        let mut total = 0;
        surface.write_pixels(|pixels| total = pixels.iter().map(|&pixel| u64::from(255 - (pixel & 0xff))).sum::<u64>());
        total as f64
    };
    for dpi in [96, 120, 144, 192] {
        for (size, display) in [(13, false), (19, true)] {
            let font = |weight| Font::sized(scale(size, dpi), weight, display);
            let (regular, strong) = (font(400), font(600));
            for value in ["Notion", "\u{5fae}\u{4fe1}\u{6587}\u{4ef6}", "\u{30c9}\u{30ad}\u{30e5}", "\u{5fae}\u{4fe1} WeChat"] {
                let gain = ink(&strong, value) / ink(&regular, value);
                assert!(gain > 1.12, "{dpi} {size} {value} {gain}");
            }
        }
    }
}

#[cfg(test)]
pub(super) fn inked(width: i32, height: i32, draw: impl FnOnce(HDC)) -> Vec<i64> {
    let mut surface = Surface::new(width, height).unwrap();
    surface.write_pixels(|pixels| pixels.fill(0xffff_ffff));
    draw(surface.dc);
    let mut ink = Vec::new();
    surface.write_pixels(|pixels| ink.extend(pixels.iter().map(|&pixel| 255 - i64::from(pixel & 0xff))));
    ink
}

#[cfg(test)]
#[test]
fn text_rests_on_whole_pixels() {
    let sharpness = |ink: &[i64], width: usize| (width..ink.len()).map(|at| (ink[at] - ink[at - width]).pow(2)).sum::<i64>();
    let line = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
    for dpi in [96, 120, 144, 168, 192] {
        let fonts = Fonts::new(dpi);
        for font in [&fonts.button, &fonts.row_heading, &fonts.row_body, &fonts.subtitle, &fonts.small, &fonts.lead, &fonts.hero_title, &fonts.registry_path] {
            let (width, room) = (font.text_width("Hill time") + 8, font.pixel_height() * 2);
            for spare in 0..4 {
                let shifted = |dy: f32| sharpness(&inked(width, room + spare, |dc| {
                    font.draw_shifted(dc, rect(4, 0, width - 8, room + spare), (0.0, dy), 0xff00_0000, "Hill time", line);
                }), width as usize);
                let drawn = sharpness(&inked(width, room + spare, |dc| {
                    text(dc, font, rect(4, 0, width - 8, room + spare), COLORREF(0), "Hill time");
                }), width as usize);
                assert_eq!(drawn, shifted(0.0));
                for dy in [-0.5, -0.35, 0.35, 0.5] {
                    assert!(drawn as f64 > shifted(dy) as f64 * 1.02, "{dpi} dpi, {} px, box +{spare}, {dy}", font.pixel_height());
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn every_text_path_is_equally_sharp() {
    let sharpness = |width: i32, height: i32, draw: &dyn Fn(HDC)| {
        let (ink, width) = (inked(width, height, draw), width as usize);
        (width..ink.len()).map(|at| (ink[at] - ink[at - width]).pow(2)).sum::<i64>() as f64
    };
    for dpi in [96, 120, 144, 168, 192] {
        let fonts = Fonts::new(dpi);
        for font in [&fonts.lead, &fonts.row_body, &fonts.subtitle, &fonts.hero_title] {
            let (width, line) = (font.text_width("Hill time") + 12, font.pixel_height() * 2);
            let single = sharpness(width, line, &|dc| text(dc, font, rect(4, 0, width - 8, line), COLORREF(0), "Hill time"));
            for spare in 0..3 {
                let menu = sharpness(width, line + spare, &|dc| font.draw_alpha(dc,
                    RectF { X: 4.0, Y: 0.0, Width: (width - 8) as f32, Height: (line + spare) as f32 }, 0xff00_0000, "Hill time",
                    (DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS).0));
                assert!((menu / single - 1.0).abs() < 0.12, "{dpi} dpi, {} px alone: {menu} against {single}", font.pixel_height());
            }
            let rows = sharpness(width, line * 3, &|dc| draw_text(dc, font, rect(4, 0, width - 8, line * 3), COLORREF(0), "Hill time Hill time Hill time", DT_WORDBREAK));
            assert!((rows / single / 3.0 - 1.0).abs() < 0.02, "{dpi} dpi, {} px wrapped: {rows} against {single}", font.pixel_height());
            let layout = TextLayout::ui("Hill time Hill time Hill time", font.pixel_height() as f32, if font.face.contains("Semib") { 600 } else { 400 }, font.face.contains("Display")).unwrap();
            let rows = sharpness(width, line * 3, &|dc| { let _ = layout.draw(&Canvas::new(dc).unwrap(), rect(4, 0, width - 8, line * 3), 0xff00_0000); });
            assert!((rows / single / 3.0 - 1.0).abs() < 0.02, "{dpi} dpi, {} px layout: {rows} against {single}", font.pixel_height());
        }
    }
}

#[cfg(test)]
#[test]
fn broken_paths_show_every_character() {
    let path = r"C:\Users\TeVoloSta\AppData\Local\Programs\MiMiVoWa\FamanWa\unins000.exe";
    let layout = TextLayout::ui(path, 19.5, 400, false).unwrap();
    let font = Font::new(20, 400);
    let total = |width: i32, draw: &dyn Fn(HDC)| {
        let ink = inked(width + 40, 200, draw);
        let outside: i64 = ink.chunks((width + 40) as usize).map(|row| row[..18].iter().chain(&row[width as usize + 22..]).sum::<i64>()).sum();
        assert_eq!(outside, 0, "outside a {width} px box");
        ink.iter().sum::<i64>() as f64
    };
    let whole = total(1000, &|dc| { let _ = layout.draw(&Canvas::new(dc).unwrap(), rect(20, 0, 1000, 190), 0xff00_0000); });
    let whole_text = total(1000, &|dc| draw_text(dc, &font, rect(20, 0, 1000, 190), COLORREF(0), path, DT_WORDBREAK));
    for width in 360..520 {
        let shown = total(width, &|dc| { let _ = layout.draw(&Canvas::new(dc).unwrap(), rect(20, 0, width, 190), 0xff00_0000); });
        assert!((shown / whole - 1.0).abs() < 0.01, "layout at {width} px: {shown} of {whole}");
        for flags in [DT_WORDBREAK, DT_WORDBREAK | DT_CENTER | DT_END_ELLIPSIS] {
            let shown = total(width, &|dc| draw_text(dc, &font, rect(20, 0, width, 190), COLORREF(0), path, flags));
            assert!((shown / whole_text - 1.0).abs() < 0.01, "text at {width} px: {shown} of {whole_text}");
        }
    }
}

#[cfg(test)]
#[test]
fn line_breaks_stay_inside_their_row() {
    let font = Font::new(20, 600);
    let ink = inked(200, 80, |dc| text(dc, &font, rect(4, 0, 192, 27), COLORREF(0), "First\nSecond"));
    assert_eq!(ink[200 * 41..].iter().sum::<i64>(), 0);
}

#[cfg(test)]
#[test]
fn tight_rows_keep_descenders() {
    for dpi in [96, 120, 144, 168, 192, 240] {
        let fonts = Fonts::new(dpi);
        for font in [&fonts.disk_row_title, &fonts.small, &fonts.row_heading, &fonts.row_body, &fonts.subtitle, &fonts.button] {
            let (width, tight, roomy) = (font.text_width("Agjpqy") + 20, font.pixel_height() * 7 / 6, font.pixel_height() * 3);
            for offset in [None, Some(0.0)] {
                let total = |height: i32| inked(width, roomy + height, |dc| {
                    marquee_text(dc, font, rect(4, roomy / 2, width - 8, height), COLORREF(0), "Agjpqy", offset);
                }).iter().sum::<i64>() as f64;
                let (kept, whole) = (total(tight), total(tight + roomy / 2 * 2));
                assert!((kept / whole - 1.0).abs() < 0.01, "{dpi} dpi, {} px: {kept} of {whole}", font.pixel_height());
            }
        }
    }
}

#[cfg(test)]
#[test]
fn accented_capitals_keep_their_marks() {
    for dpi in [96, 120, 144, 168, 192, 240] {
        let fonts = Fonts::new(dpi);
        for font in [&fonts.registry_path, &fonts.row_heading, &fonts.row_body] {
            let (width, height, room) = (font.text_width("\u{c5}\u{dc}\u{1ed4}") + 8, scale(17, dpi), font.pixel_height());
            let ink = |flags: DRAW_TEXT_FORMAT| inked(width, height + room * 2, |dc| {
                draw_text(dc, font, rect(4, room, width - 8, height), COLORREF(0), "\u{c5}\u{dc}\u{1ed4}", flags);
            }).iter().sum::<i64>();
            let line = DT_SINGLELINE | DT_VCENTER;
            assert_eq!(ink(line | DT_END_ELLIPSIS), ink(line | DT_NOCLIP), "{dpi} dpi, {} px", font.pixel_height());
        }
    }
}

#[cfg(test)]
#[test]
fn matching_labels_share_one_strength() {
    for dpi in [96, 120, 144, 192] {
        let fonts = Fonts::new(dpi);
        let look = |font: &Font| (font.face, font.bold, font.height);
        assert_eq!(look(&fonts.startup_tag), look(&fonts.row_body));
        assert_eq!(look(&fonts.disk_amount), look(&fonts.disk_row_title));
        assert_eq!(look(&fonts.registry_status), look(&fonts.button));
        assert_eq!(look(&fonts.amount), look(&fonts.row_heading));
        assert!(fonts.amount.text_width("1023.9 MB") <= scale(72, dpi), "{dpi}");
    }
}

#[cfg(test)]
#[test]
fn mixed_scripts_measure_and_align_like_one_label() {
    let font = Font::new(20, 600);
    let extent = |flags: DRAW_TEXT_FORMAT, value: &str| {
        let mut surface = Surface::new(400, 40).unwrap();
        surface.write_pixels(|pixels| pixels.fill(0xffff_ffff));
        draw_text(surface.dc, &font, rect(50, 0, 300, 40), COLORREF(0), value, flags | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        let (mut left, mut right) = (i32::MAX, 0);
        surface.write_pixels(|pixels| for (at, _) in pixels.iter().enumerate().filter(|(_, pixel)| **pixel & 0xff < 200) {
            let x = at as i32 % 400;
            (left, right) = (left.min(x), right.max(x));
        });
        (left, right)
    };
    let value = "\u{5fae}\u{4fe1} WeChat \u{6587}\u{4ef6}";
    let width = font.text_width(value);
    assert!((font.text_width("\u{5fae}\u{4fe1}") + font.text_width(" WeChat ") + font.text_width("\u{6587}\u{4ef6}") - width).abs() <= 3);
    for (flags, left) in [(DT_LEFT, 50), (DT_CENTER, 50 + (300 - width) / 2), (DT_RIGHT, 350 - width)] {
        let (from, to) = extent(flags, value);
        assert!((from - left).abs() <= 4 && (to - left - width).abs() <= 4, "{left} {width} {from} {to}");
    }
    let (from, to) = extent(DT_LEFT, &value.repeat(6));
    assert!(from >= 49 && (320..=350).contains(&to), "{from} {to}");
}

impl Drop for Font {
    fn drop(&mut self) {
        if !self.gdi.is_invalid() {
            unsafe { let _ = DeleteObject(HGDIOBJ(self.gdi.0)); }
        }
    }
}

pub struct Fonts {
    pub dpi: u32,
    body: Font,
    search: Font,
    pub(super) bold: Font,
    pub(super) small: Font,
    pub(super) badge: Font,
    pub(super) heading: Font,
    pub(super) hero_title: Font,
    pub(super) stat: Font,
    pub(super) panel_title: Font,
    pub(super) subtitle: Font,
    pub(super) caption: Font,
    pub(super) empty_heading: Font,
    pub(super) loading: Font,
    pub(super) startup_tag: Font,
    pub(super) disk_row_title: Font,
    pub(super) disk_amount: Font,
    pub(super) registry_path: Font,
    pub(super) row_body: Font,
    pub(super) row_heading: Font,
    pub(super) row_status: Font,
    pub(super) registry_status: Font,
    pub(super) detail_title: Font,
    pub(super) detail_total: Font,
    pub(super) ring: Font,
    pub(super) ring_compact: Font,
    pub(super) ring_sub: Font,
    pub(super) lead: Font,
    pub(super) strong: Font,
    pub(super) drive: Font,
    pub(super) button: Font,
    pub(super) pill: Font,
    pub(super) group: Font,
    pub(super) amount: Font,
    pub(super) tab: Font,
    pub(super) date: Font,
}

impl Fonts {
    pub fn new(dpi: u32) -> Self {
        let semi = 600;
        let f = |n: i32, w| if n >= 19 { Font::display(scale(n, dpi), w) } else { Font::new(scale(n, dpi), w) };
        let fh = |n: i32, w| if n >= 38 { Font::display(scale_half(n, dpi), w) } else { Font::new(scale_half(n, dpi), w) };
        Self {
            dpi, body: f(13, 400), search: f(13, 400), bold: fh(27, 600), small: fh(23, 400),
            badge: fh(21, semi),
            heading: Font::display(scale(26, dpi), 600),
            hero_title: f(19, 600), stat: Font::display(scale(26, dpi), 600), panel_title: f(14, semi),
            subtitle: f(12, 400), caption: f(12, semi), empty_heading: f(16, 600), loading: f(13, 400),
            startup_tag: fh(23, 400), disk_row_title: f(13, semi),
            disk_amount: f(13, semi),
            registry_path: Font::with_family(scale(12, dpi), 400, mono_face()),
            row_body: fh(23, 400), row_heading: fh(27, semi), row_status: f(12, 400),
            registry_status: f(13, semi), detail_title: f(17, 600), detail_total: f(21, 600),
            ring: Font::display(scale(20, dpi), 600), ring_compact: Font::display(scale(16, dpi), 600),
            ring_sub: Font::new(scale_half(22, dpi), 400),
            lead: f(13, 400), strong: f(13, semi), drive: f(12, semi),
            button: f(13, semi), pill: f(11, semi), group: f(11, semi), amount: fh(27, semi), tab: f(13, semi), date: f(12, 400),
        }
    }

    pub fn body_handle(&self) -> HGDIOBJ { self.body.handle() }

    pub(super) fn search_handle(&self) -> HGDIOBJ { self.search.handle() }
}

pub(super) const fn rgb(color: u32) -> COLORREF {
    COLORREF(((color >> 16) & 0xff) | (color & 0xff00) | ((color & 0xff) << 16))
}

#[derive(PartialEq)]
pub struct Palette {
    pub(super) high_contrast: bool,
    pub(super) base: COLORREF,
    paper: COLORREF,
    pub(super) text: COLORREF,
    pub(super) secondary: COLORREF,
}

impl Palette {
    pub(super) fn at_night(night: f32, high_contrast: bool) -> Self {
        if high_contrast {
            let (base, text) = unsafe { (COLORREF(GetSysColor(COLOR_WINDOW)), COLORREF(GetSysColor(COLOR_WINDOWTEXT))) };
            return Self { high_contrast: true, base, paper: base, text, secondary: text };
        }
        let mix = |light: u32, dark: u32| {
            COLORREF(super::motion::mix_color(light | 0xff000000, dark | 0xff000000, night) & 0x00ffffff)
        };
        Self {
            high_contrast: false,
            base: mix(0xf3f4f8, 0x101218), paper: mix(0xffffff, 0x181b24),
            text: mix(0x1d1d1f, 0xf5f5f7), secondary: mix(0x48484d, 0xa8aab3),
        }
    }

    pub fn current(dark: bool) -> Self {
        let mut mode = HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
        let high_contrast = unsafe {
            SystemParametersInfoW(SPI_GETHIGHCONTRAST, mode.cbSize, Some((&mut mode as *mut HIGHCONTRASTW).cast()), Default::default())
        }.is_ok() && mode.dwFlags.contains(HCF_HIGHCONTRASTON);
        Self::at_night(f32::from(dark), high_contrast)
    }
}

pub struct ControlBrushes { base: HBRUSH, paper: HBRUSH }

impl ControlBrushes {
    pub fn new(palette: &Palette) -> Self {
        unsafe { Self { base: CreateSolidBrush(palette.base), paper: CreateSolidBrush(palette.paper) } }
    }

    pub fn color(&self, dc: HDC, palette: &Palette, paper: bool, enabled: bool) -> Option<HBRUSH> {
        let (brush, background) = if paper { (self.paper, palette.paper) } else { (self.base, palette.base) };
        if brush.is_invalid() { return None; }
        unsafe {
            SetTextColor(dc, if enabled { palette.text } else { palette.secondary });
            SetBkColor(dc, background);
        }
        Some(brush)
    }
}

impl Drop for ControlBrushes {
    fn drop(&mut self) {
        for brush in [self.base, self.paper] {
            if !brush.is_invalid() { unsafe { let _ = DeleteObject(HGDIOBJ(brush.0)); } }
        }
    }
}

pub(super) fn fill(dc: HDC, bounds: RECT, color: COLORREF) {
    let (w, h) = size(bounds);
    if w > 0 && h > 0 {
        if acrylic::painting() {
            let ink = 0xff000000 | (color.0.swap_bytes() >> 8);
            if !super::skin::Canvas::solid_rect(dc, bounds, ink) { acrylic::fail(); }
            return;
        }
        unsafe {
            SetDCBrushColor(dc, color);
            FillRect(dc, &bounds, HBRUSH(GetStockObject(DC_BRUSH).0));
        }
    }
}

pub(super) fn text(dc: HDC, font: &Font, bounds: RECT, color: COLORREF, value: &str) {
    draw_text(dc, font, bounds, color, value, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

pub(super) fn draw_row_label(dc: HDC, bounds: RECT, draw: impl FnOnce(HDC, RECT)) {
    let (width, height) = size(bounds);
    if width <= 0 || height <= 0 { return; }
    if !acrylic::painting() {
        let saved = unsafe { SaveDC(dc) };
        if saved == 0 { return; }
        let region = unsafe { IntersectClipRect(dc, bounds.left, bounds.top, bounds.right, bounds.bottom) };
        if region.0 > NULLREGION.0 { draw(dc, bounds); }
        unsafe { let _ = RestoreDC(dc, saved); }
        return;
    }
    if !draw_row_label_buffered(dc, bounds, width, height, draw) { acrylic::fail(); }
}

fn draw_row_label_buffered(dc: HDC, bounds: RECT, width: i32, height: i32, draw: impl FnOnce(HDC, RECT)) -> bool {
    let mut clip = RECT::default();
    let region = unsafe { GetClipBox(dc, &mut clip) };
    if region.0 == 0 { return false; }
    if region == NULLREGION { return true; }
    let visible = RECT { left: clip.left.max(bounds.left), top: clip.top.max(bounds.top),
        right: clip.right.min(bounds.right), bottom: clip.bottom.min(bounds.bottom) };
    let (wide, high) = size(visible);
    if wide == 0 || high == 0 { return true; }
    BAND.with(|band| {
        let Ok(mut band) = band.try_borrow_mut() else { return false; };
        let Some(surface) = Surface::ensure(&mut band, width, height) else { return false; };
        let x = visible.left - bounds.left;
        let y = visible.top - bounds.top;
        if unsafe { BitBlt(surface.dc, x, y, wide, high, Some(dc), visible.left, visible.top, SRCCOPY) }.is_err() {
            return false;
        }
        draw(surface.dc, rect(0, 0, width, height));
        if !acrylic::alpha_valid() {
            *band = None;
            return false;
        }
        surface.copy(dc, visible, x, y).is_ok()
    })
}

pub(super) fn marquee_text(dc: HDC, font: &Font, bounds: RECT, color: COLORREF, value: &str, offset: Option<f32>) {
    let Some(offset) = offset else { text(dc, font, bounds, color, value); return; };
    if size(bounds).0 == 0 || value.is_empty() { return; }
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 { text(dc, font, bounds, color, value); return; }
    let room = font.pixel_height() / 4;
    unsafe { IntersectClipRect(dc, bounds.left, bounds.top - room, bounds.right, bounds.bottom + room); }
    let argb = 0xff00_0000 | ((color.0 & 0xff) << 16) | (color.0 & 0xff00) | ((color.0 >> 16) & 0xff);
    let wide: Vec<u16> = value.encode_utf16().collect();
    let area = RectF {
        X: bounds.left as f32 - offset,
        Y: bounds.top as f32,
        Width: f32::from(u16::MAX),
        Height: size(bounds).1 as f32,
    };
    let flags = DT_SINGLELINE | DT_VCENTER | DT_NOCLIP;
    let drawn = font.gp().is_some_and(|gp| super::skin::draw_gp_text_f(dc, gp, area, argb, &wide, flags.0, offset > 0.01));
    if !drawn {
        draw_text(dc, font, RECT { left: bounds.left - offset.round() as i32, ..bounds }, color, value, flags);
    }
    unsafe { let _ = RestoreDC(dc, saved); }
}

pub(super) fn draw_text(dc: HDC, font: &Font, mut bounds: RECT, color: COLORREF, value: &str, flags: DRAW_TEXT_FORMAT) {
    let (w, h) = size(bounds);
    if w <= 0 || h <= 0 || value.is_empty() {
        return;
    }
    let mut wide: Vec<u16> = value.encode_utf16().collect();
    let argb = 0xff00_0000 | ((color.0 & 0xff) << 16) | (color.0 & 0xff00) | ((color.0 >> 16) & 0xff);
    if let Some(gp) = font.gp()
        && super::skin::draw_gp_text(dc, gp, bounds, argb, &wide, flags.0)
    {
        return;
    }
    unsafe {
        let previous = SelectObject(dc, font.handle());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, color);
        if acrylic::painting() {
            if previous.is_invalid() { acrylic::fail(); }
            else { acrylic::draw_text(dc, bounds, color, &wide, flags | DT_NOPREFIX); }
        } else {
            DrawTextW(dc, &mut wide, &mut bounds, flags | DT_NOPREFIX);
        }
        if !previous.is_invalid() { SelectObject(dc, previous); }
    }
}

const DESCRIPTION_SCALE: u32 = 4;
const DESCRIPTION_PITCH: f64 = 18.0;

fn description_layout(fonts: &Fonts, value: &str) -> Option<TextLayout> {
    let unit = fonts.dpi as f32 / 96.0;
    Some(TextLayout::ui(value, 11.5 * unit, 400, false)?.spaced(DESCRIPTION_PITCH as f32 * unit))
}

struct Wrapped {
    dpi: u32,
    width: i32,
    wrap_width: f32,
    lines: i32,
    text: Option<TextLayout>,
}

#[derive(Default)]
pub(super) struct Description(RefCell<Option<Wrapped>>);

impl Description {
    pub fn kept(self) -> Self { Self(RefCell::new(self.0.into_inner().filter(|wrapped| wrapped.text.is_some()))) }

    pub fn lines(&self, fonts: &Fonts, value: &str, width: i32, wrap_width: f32, canvas: Option<&Canvas>) -> i32 {
        if value.is_empty() || width <= 0 { return 0; }
        let canvas = canvas.filter(|_| wrap_width > 0.0);
        let wrap_width = if canvas.is_some() { wrap_width } else { 0.0 };
        let mut wrapped = self.0.borrow_mut();
        if let Some(current) = wrapped.as_ref()
            && current.dpi == fonts.dpi && current.width == width && current.wrap_width == wrap_width
        {
            return current.lines;
        }
        let existing = wrapped.take().filter(|current| current.dpi == fonts.dpi).and_then(|current| current.text);
        let measured = canvas.and_then(|canvas| {
            let text = existing.or_else(|| description_layout(fonts, value))?;
            let lines = text.lines(canvas, wrap_width)?;
            (lines > 0).then_some((text, lines))
        });
        let (text, lines) = measured.map_or_else(
            || (None, row_description_lines(fonts, width, value)),
            |(text, lines)| (Some(text), lines),
        );
        *wrapped = Some(Wrapped { dpi: fonts.dpi, width, wrap_width, lines, text });
        lines
    }

    pub fn draw(&self, dc: HDC, canvas: Canvas, bounds: RECT, ink: u32) -> bool {
        self.0.borrow().as_ref().is_some_and(|wrapped| {
            wrapped.text.as_ref().is_some_and(|text| text.draw_cached_wrapped(dc, Some(canvas), bounds, wrapped.wrap_width, ink).is_some())
        })
    }
}

thread_local! {
    static SCRATCH: RefCell<Vec<Weak<dyn Release>>> = const { RefCell::new(Vec::new()) };
    static BAND: Scratch = Scratch::default();
    static DESCRIPTION_FONT: RefCell<Option<Font>> = const { RefCell::new(None) };
}

fn english_description_font<T>(read: impl FnOnce(&Font) -> T) -> T {
    DESCRIPTION_FONT.with_borrow_mut(|slot| read(slot.get_or_insert_with(|| Font::new(23 * DESCRIPTION_SCALE as i32 / 2, 400))))
}

pub(super) fn clear_caches() {
    let _ = DESCRIPTION_FONT.try_with(|slot| slot.try_borrow_mut().map(|mut v| *v = None));
    release_scratch();
}

fn description_units(pixels: i32, dpi: u32) -> i32 {
    ((i64::from(pixels) * 96 * i64::from(DESCRIPTION_SCALE) + i64::from(dpi) / 2) / i64::from(dpi)) as i32
}

pub(super) fn draw_row_description(dc: HDC, fonts: &Fonts, bounds: RECT, ink: COLORREF, value: &str) {
    if value.is_empty() { return; }
    draw_row_label(dc, bounds, |dc, bounds| draw_row_description_at(dc, fonts, bounds, ink, value));
}

fn draw_row_description_at(dc: HDC, fonts: &Fonts, bounds: RECT, ink: COLORREF, value: &str) {
    let (width, height) = size(bounds);
    let flags = DT_WORDBREAK | DT_END_ELLIPSIS;
    if !acrylic::painting() {
        let saved = unsafe { SaveDC(dc) };
        if saved != 0 {
            let factor = fonts.dpi as f32 / (96 * DESCRIPTION_SCALE) as f32;
            let transform = XFORM { eM11: factor, eM22: factor, eDx: bounds.left as f32, eDy: bounds.top as f32,
                ..Default::default() };
            let scaled = unsafe {
                IntersectClipRect(dc, bounds.left, bounds.top, bounds.right, bounds.bottom).0 != 0
                    && SetGraphicsMode(dc, GM_ADVANCED) != 0 && SetWorldTransform(dc, &transform).as_bool()
            };
            if scaled {
                let area = rect(0, 0, description_units(width, fonts.dpi), description_units(height, fonts.dpi));
                english_description_font(|font| draw_text(dc, font, area, ink, value, flags));
            }
            if !unsafe { RestoreDC(dc, saved) }.as_bool() {
                acrylic::fail();
                return;
            }
            if scaled { return; }
        }
    }
    draw_text(dc, &fonts.row_body, bounds, ink, value, flags);
}

fn row_description_lines(fonts: &Fonts, width: i32, value: &str) -> i32 {
    if width <= 0 || value.is_empty() { return 0; }
    english_description_font(|font| font.line_count(description_units(width, fonts.dpi), value))
}

pub(super) fn row_text_bounds(area: RECT, dpi: u32, left: i32, width: i32, lines: i32,
    description_limit: i32) -> (RECT, RECT)
{
    let dpi = dpi.max(1);
    let height = f64::from(size(area).1) * 96.0 / f64::from(dpi);
    let heading = 18.5_f64.min(height);
    let line_height = 15.2;
    let available = (height - heading - 3.0).max(0.0);
    let body = if width > 0 && lines > 0 {
        (line_height + f64::from(lines - 1) * DESCRIPTION_PITCH).min(f64::from(description_limit.max(0))).min(available)
    } else { 0.0 };
    let gap = if body > 0.0 { 3.0 } else { 0.0 };
    let start = -(heading + body + gap) * 0.5;
    let y = |offset| center_y(area, offset, dpi);
    let top = y(start + heading + gap);
    (rect(left, y(start), width, y(start + heading) - y(start)),
        rect(left, top, width, (body * f64::from(dpi) / 96.0).ceil() as i32))
}

#[derive(Clone, Copy)]
pub(super) struct PaintCtx<'a> {
    pub dc: HDC,
    pub fonts: &'a Fonts,
    pub palette: &'a Palette,
    pub layout: &'a Layout,
    pub theme: Theme,
}

impl<'a> PaintCtx<'a> {
    pub fn dpi(self) -> u32 { self.layout.dpi }

    pub fn px(self, n: i32) -> i32 { scale(n, self.layout.dpi) }

    pub fn with_dc(self, dc: HDC) -> Self { Self { dc, ..self } }
}

pub(super) fn cached_button_width(key: &'static str, pad: i32) -> i32 {
    thread_local! {
        static CACHE: RefCell<HashMap<&'static str, i32>> = RefCell::default();
    }
    pad + CACHE.with_borrow_mut(|cache| {
        *cache.entry(key).or_insert_with(|| {
            Font::new(104, 600).logical_width(i18n::get_ref(key))
        })
    })
}

pub fn draw_managed_base(ctx: PaintCtx<'_>, title: &str, subtitle: &str) {
    let (dc, fonts, palette, layout) = (ctx.dc, ctx.fonts, ctx.palette, ctx.layout);
    unsafe { SetBkMode(dc, TRANSPARENT); }
    text(dc, &fonts.heading, layout.title_text_bounds(layout.title), palette.text, title);
    draw_text(dc, &fonts.lead, layout.label, palette.secondary, subtitle, DT_WORDBREAK | DT_END_ELLIPSIS);
}

pub(super) fn overlaps(a: RECT, b: RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

pub(super) fn outline(bounds: RECT, stroke: i32) -> [RECT; 4] {
    let (w, h) = size(bounds);
    let stroke = stroke.min(w).min(h);
    [
        rect(bounds.left, bounds.top, w, stroke),
        rect(bounds.left, bounds.bottom - stroke, w, stroke),
        rect(bounds.left, bounds.top + stroke, stroke, h - 2 * stroke),
        rect(bounds.right - stroke, bounds.top + stroke, stroke, h - 2 * stroke),
    ]
}

