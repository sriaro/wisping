use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_NOCLIP, DT_SINGLELINE, DT_VCENTER, ExcludeClipRect, HDC, IntersectClipRect,
    RestoreDC, SaveDC,
};

use super::motion::{self, SpringSpec};
use super::paint::{Font, PaintCtx, draw_text, size};
use super::skin::color;

const CHANNEL: u32 = 1 << 30;
const SPEC: SpringSpec = SpringSpec::new(440, 0.16);
const STAGGER: f32 = 0.38;

pub(super) const DISK_STATUS: u32 = 1;
pub(super) const CLEAN_STATUS: u32 = 2;
pub(super) const STARTUP_STATUS: u32 = 3;
pub(super) const REGISTRY_STATUS: u32 = 4;
pub(super) const PROGRAMS_STATUS: u32 = 5;
pub(super) const PROGRAMS_DETAIL: u32 = 6;
pub(super) const OVERVIEW_STATUS: u32 = 7;
pub(super) const RING_VALUE: u32 = 8;
pub(super) const RING_UNIT: u32 = 9;
pub(super) const RING_CAPTION: u32 = 10;
pub(super) const DISK_DETAIL: u32 = 11;

struct Entry {
    shown: String,
    previous: String,
    pending: Option<String>,
}

thread_local! {
    static TEXTS: RefCell<HashMap<(isize, u32), Entry>> = RefCell::default();
    static MAIN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

pub(super) fn attach(hwnd: HWND) { MAIN.set(hwnd); }

#[derive(Clone, Copy)]
pub(super) struct Rolling {
    host: HWND,
    slot: u32,
    repaint: (HWND, RECT),
    animate: bool,
}

impl Rolling {
    pub fn page(slot: u32, area: RECT, animate: bool) -> Self {
        let host = MAIN.get();
        Self { host, slot, repaint: (host, motion::translated(area, motion::offset())), animate }
    }

    pub fn child(host: HWND, slot: u32, area: RECT, animate: bool) -> Self {
        Self { host, slot, repaint: (host, area), animate }
    }
}

pub(super) fn line() -> DRAW_TEXT_FORMAT { DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS }

pub(super) fn centered() -> DRAW_TEXT_FORMAT { line() | DT_CENTER }

pub(super) fn text(ctx: PaintCtx<'_>, slot: u32, font: &Font, area: RECT, argb: u32, value: &str, flags: DRAW_TEXT_FORMAT) {
    let roll = Rolling::page(slot, area, !ctx.theme.quiet && !ctx.theme.contrast);
    if !draw(ctx.dc, roll, font, area, argb, value, flags) { draw_text(ctx.dc, font, area, color(argb), value, flags); }
}

pub(super) fn draw(dc: HDC, roll: Rolling, font: &Font, area: RECT, argb: u32, value: &str, flags: DRAW_TEXT_FORMAT) -> bool {
    let Some((from, to, progress)) = advance(roll, value) else { return false; };
    let (width, height) = size(area);
    if width <= 0 || height <= 0 { return true; }
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 { return false; }
    unsafe { IntersectClipRect(dc, area.left, area.top, area.right, area.bottom); }
    let rise = (font.pixel_height() as f32 * 1.1).min(height as f32 * 0.8).max(1.0);
    let scene = Scene { dc, font, area, argb, flags, rise };
    if !scene.roll_digits(&from, &to, progress) { scene.slide(&from, &to, progress); }
    unsafe { let _ = RestoreDC(dc, saved); }
    true
}

fn advance(roll: Rolling, value: &str) -> Option<(String, String, f32)> {
    let Rolling { host, slot, repaint, animate } = roll;
    if host.is_invalid() { return None; }
    let channel = CHANNEL | slot;
    let started = TEXTS.with_borrow_mut(|texts| {
        let entry = texts.entry((host.0 as isize, slot))
            .or_insert_with(|| Entry { shown: value.to_owned(), previous: value.to_owned(), pending: None });
        if !animate {
            if entry.shown != value || entry.pending.is_some() {
                *entry = Entry { shown: value.to_owned(), previous: value.to_owned(), pending: None };
            }
            return false;
        }
        if entry.shown == value {
            entry.pending = None;
        } else if motion::area_settled(host, channel) || motion::peek(host, channel, 1.0) >= 0.97 {
            entry.previous = std::mem::replace(&mut entry.shown, value.to_owned());
            entry.pending = None;
            return true;
        } else if entry.pending.as_deref() != Some(value) {
            entry.pending = Some(value.to_owned());
        }
        false
    });
    if !animate {
        motion::restart_area(host, channel, repaint, 1.0);
        return None;
    }
    if started { motion::restart_area(host, channel, repaint, 0.0); }
    let progress = motion::tween_area(host, channel, repaint, 1.0, SPEC);
    if motion::area_settled(host, channel) { return None; }
    TEXTS.with_borrow(|texts| texts.get(&(host.0 as isize, slot)).map(|entry| (entry.previous.clone(), entry.shown.clone(), progress)))
}

fn faded(argb: u32, level: f32) -> u32 {
    let alpha = ((argb >> 24) as f32 * level.clamp(0.0, 1.0)).round() as u32;
    argb & 0x00ff_ffff | alpha << 24
}

fn leaving(progress: f32) -> f32 { 1.0 - progress * 1.45 }

fn arriving(progress: f32) -> f32 { (progress - 0.12) / 0.88 }

struct Scene<'a> {
    dc: HDC,
    font: &'a Font,
    area: RECT,
    argb: u32,
    flags: DRAW_TEXT_FORMAT,
    rise: f32,
}

impl Scene<'_> {
    fn fits(&self, value: &str) -> bool { self.font.text_width(value) <= size(self.area).0 }

    fn origin(&self, value: &str) -> f32 {
        if self.flags.0 & DT_CENTER.0 == 0 { return 0.0; }
        (size(self.area).0 - self.font.text_width(value)) as f32 * 0.5
    }

    fn column(&self, value: &str, end: usize, glyph: &str) -> (f32, f32) {
        let width = self.font.text_width(glyph) as f32;
        (self.origin(value) + self.font.text_width(&value[..end]) as f32 - width, width)
    }

    fn glyph(&self, value: &str, x: f32, dy: f32, argb: u32) {
        let bounds = RECT { right: self.area.left + 1, ..self.area };
        self.font.draw_shifted(self.dc, bounds, (x, dy), argb, value, DT_SINGLELINE | DT_VCENTER | DT_NOCLIP);
    }

    fn roll_digits(&self, from: &str, to: &str, progress: f32) -> bool {
        if from.chars().count() != to.chars().count() || !self.fits(from) || !self.fits(to) { return false; }
        let mut columns = Vec::new();
        for ((_, old), (index, new)) in from.char_indices().zip(to.char_indices()) {
            if old == new { continue; }
            if !old.is_ascii_digit() || !new.is_ascii_digit() { return false; }
            columns.push((index, old, new));
        }
        if columns.is_empty() { return false; }
        let digits = |value: &str| value.chars().filter(char::is_ascii_digit).collect::<String>();
        let upward = digits(to) >= digits(from);
        let placed: Vec<_> = columns.iter().map(|&(index, old, new)| {
            let (x, width) = self.column(to, index + new.len_utf8(), &to[index..index + new.len_utf8()]);
            (x, width, old, new)
        }).collect();
        let saved = unsafe { SaveDC(self.dc) };
        if saved != 0 {
            for &(x, width, _, _) in &placed {
                let left = self.area.left + x.floor() as i32;
                unsafe { ExcludeClipRect(self.dc, left, self.area.top, left + (x.fract() + width).ceil() as i32, self.area.bottom); }
            }
            self.font.draw_shifted(self.dc, self.area, (0.0, 0.0), self.argb, to, self.flags);
            unsafe { let _ = RestoreDC(self.dc, saved); }
        }
        let count = placed.len();
        for (order, &(x, _, old, new)) in placed.iter().rev().enumerate() {
            let delay = if count > 1 { STAGGER * order as f32 / (count - 1) as f32 } else { 0.0 };
            let local = ((progress - delay) / (1.0 - delay)).max(0.0);
            let sign = if upward { 1.0 } else { -1.0 };
            let mut buffer = [0u8; 4];
            self.glyph(old.encode_utf8(&mut buffer), x, -sign * self.rise * local, faded(self.argb, leaving(local)));
            self.glyph(new.encode_utf8(&mut buffer), x, sign * self.rise * (1.0 - local), faded(self.argb, arriving(local)));
        }
        true
    }

    fn slide(&self, from: &str, to: &str, progress: f32) {
        let split = if self.flags.0 & DT_CENTER.0 == 0 && self.fits(from) && self.fits(to) { shared_prefix(from, to) } else { 0 };
        let head = self.font.text_width(&to[..split]);
        let tail = RECT { left: self.area.left + head, ..self.area };
        if split > 0 {
            let saved = unsafe { SaveDC(self.dc) };
            if saved != 0 {
                unsafe { IntersectClipRect(self.dc, self.area.left, self.area.top, tail.left, self.area.bottom); }
                self.font.draw_shifted(self.dc, self.area, (0.0, 0.0), self.argb, to, self.flags);
                unsafe { let _ = RestoreDC(self.dc, saved); }
            }
        }
        self.font.draw_shifted(self.dc, tail, (0.0, -self.rise * progress), faded(self.argb, leaving(progress)), &from[split..], self.flags);
        self.font.draw_shifted(self.dc, tail, (0.0, self.rise * (1.0 - progress)), faded(self.argb, arriving(progress)), &to[split..], self.flags);
    }
}

fn shared_prefix(from: &str, to: &str) -> usize {
    let mut end = from.char_indices().zip(to.chars()).find(|&((_, a), b)| a != b).map_or(from.len().min(to.len()), |((index, _), _)| index);
    while !to.is_char_boundary(end) { end -= 1; }
    let before = |end: usize| to[..end].chars().next_back();
    while before(end).is_some_and(|c| c.is_ascii_digit() || c == ',' || c == '.') { end -= before(end).map_or(1, char::len_utf8); }
    while before(end).is_some_and(char::is_whitespace) { end -= before(end).map_or(1, char::len_utf8); }
    end
}
