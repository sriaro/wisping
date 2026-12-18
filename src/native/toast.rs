use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use super::motion::Spring;
use super::paint::{Layout, Surface, rect, scale, size};
use super::skin::{self, Canvas, Icon, TextLayout, Theme, icon};

const SLIDE: Duration = Duration::from_millis(380);
const FADE: Duration = Duration::from_millis(220);
const LEAVE_SLIDE: Duration = Duration::from_millis(250);
const LEAVE: Duration = Duration::from_millis(250);
const HIDDEN: f64 = 80.0;
const SHADOW_PADDING: i32 = 38;

#[derive(Default)]
pub(super) struct Wake {
    pub frames: bool,
    pub deadline: Option<Instant>,
}

struct Entry {
    text: String,
    warning: bool,
    id: u64,
    motion: Spring,
    alpha: Spring,
    deadline: Instant,
    leaving: bool,
}

impl Entry {
    fn new(text: String, warning: bool, id: u64, from: (f64, f64), now: Instant) -> Self {
        let extra = text.chars().skip(40).take(80).count() as u64;
        let lifetime = Duration::from_millis(3400 + 45 * extra);
        Self {
            text, warning, id,
            motion: Spring::new(now, from, 0.0, SLIDE).with_bounce(0.15).with_epsilon(0.20),
            alpha: Spring::new(now, (0.0, 0.0), 1.0, FADE).with_epsilon(0.002),
            deadline: now + lifetime, leaving: false,
        }
    }

    fn leave(&mut self, now: Instant) {
        self.alpha = self.alpha.retarget(now, 0.0, FADE, 0.0);
        self.motion = self.motion.retarget(now, HIDDEN, LEAVE_SLIDE, 0.0);
        self.deadline = now + LEAVE;
        self.leaving = true;
    }

    fn pose(&self, now: Instant, animate: bool, dpi: u32) -> (i32, u8) {
        if !animate { return (0, if self.leaving { 0 } else { 255 }); }
        let lift = self.motion.sample_to_rest(now).0;
        let alpha = if lift < 79.0 { (self.alpha.sample_to_rest(now).0.clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
        ((lift * f64::from(dpi) / 96.0).round() as i32, alpha)
    }

    fn moving(&self, now: Instant, dpi: u32) -> bool {
        if self.alpha.active(now).is_some() { return true; }
        if self.leaving { return false; }
        let (lift, velocity) = self.motion.sample_to_rest(now);
        let scale = f64::from(dpi) / 96.0;
        self.motion.active(now).is_some() && (lift.abs() * scale >= 0.25 || velocity.abs() * scale >= 0.35)
    }
}

fn render_card(layout: &Layout, text: &TextLayout, theme: Theme, warning: bool) -> Option<Surface> {
    let px = |n| scale(n, layout.dpi);
    let cap = layout.width - px(300);
    let padding = px(SHADOW_PADDING);
    let (chip_width, left, gap) = (px(26), px(12), px(11));
    let sides = left + chip_width + gap + px(22);
    if cap <= sides || layout.height <= px(66) { return None; }
    let scratch = Surface::new(1, 1).ok()?;
    let canvas = Canvas::new(scratch.dc)?;
    let preferred = text.measure(&canvas, f32::from(u16::MAX))?.0.ceil() as i32;
    let width = preferred.saturating_add(sides).max(px(320)).min(cap);
    let available = width - sides;
    let line_width = available.min(preferred).max(1);
    let text_height = text.measure(&canvas, line_width as f32)?.1.ceil().max(1.0) as i32;
    let vertical = px(22);
    let height = (text_height.max(chip_width) + vertical).max(px(48)).min(layout.height - px(36));
    let text_height = text_height.min(height - vertical);
    let chip_x = padding + left + (available - line_width) / 2;
    let body = rect(padding, padding, width, height);
    let chip = rect(chip_x, padding + (height - chip_width) / 2, chip_width, chip_width);
    let label = rect(chip.right + gap, padding + (height - text_height) / 2, line_width, text_height);
    Surface::translucent(width + 2 * padding, height + 2 * padding, |dc| {
        skin::toast_shadow(dc, body, layout.dpi, theme);
        let canvas = Canvas::new(dc)?;
        let (glyph, tint) = if warning { (Icon::Alert, theme.warn) } else { (Icon::Check, theme.ok) };
        let chip_fill = if theme.contrast { theme.card } else { theme.soft(tint) };
        let fill = if theme.contrast { theme.card } else { theme.mix(0xb8fbfbfd, 0xc41c1e26) };
        canvas.rounded(body, height, fill, theme.border);
        canvas.rounded(chip, chip_width, chip_fill, 0);
        text.draw(&canvas, label, theme.text)?;
        drop(canvas);
        let edge = (size(chip).0 - px(14)) / 2;
        icon(dc, glyph, chip.left + edge, chip.top + edge, px(14), if theme.contrast { theme.text } else { tint });
        Some(())
    })
}

type SpriteKey = (u64, i32, i32, u32, u32, bool, [u32; 4]);

struct Layer {
    hwnd: HWND,
    sprite: Option<(SpriteKey, Surface)>,
    position: Option<POINT>,
    opacity: u8,
}

impl Layer {
    fn new(parent: HWND) -> Option<Self> {
        let hwnd = unsafe {
            CreateWindowExW(WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT, w!("STATIC"), w!(""), WS_CHILD,
                0, 0, 0, 0, Some(parent), None, None, None)
        }.ok()?;
        Some(Self { hwnd, sprite: None, position: None, opacity: 0 })
    }

    fn hide(&mut self) {
        if self.position.take().is_some() {
            unsafe { let _ = ShowWindow(self.hwnd, SW_HIDE); }
        }
    }

    fn show(&mut self, entry: &Entry, layout: &Layout, theme: Theme, lift: i32, opacity: u8) -> Option<()> {
        let key: SpriteKey = (entry.id, layout.width, layout.height, layout.dpi, theme.night.to_bits(),
            theme.contrast, [theme.card, theme.border, theme.text, if entry.warning { theme.warn } else { theme.ok }]);
        if self.sprite.as_ref().is_none_or(|(saved, _)| *saved != key) {
            let text = TextLayout::ui(&entry.text, 13.0 * layout.dpi as f32 / 96.0, 600, false)?;
            self.sprite = Some((key, render_card(layout, &text, theme, entry.warning)?));
            self.opacity = 0;
        }
        let (_, surface) = self.sprite.as_ref()?;
        let pos = POINT {
            x: (layout.width - surface.width + 1) / 2,
            y: scale(18, layout.dpi) - lift - scale(SHADOW_PADDING, layout.dpi),
        };
        if self.opacity != opacity {
            super::shell::update_layered(self.hwnd, surface, (surface.width, surface.height), opacity)?;
            self.opacity = opacity;
        }
        if self.position != Some(pos) {
            unsafe {
                SetWindowPos(self.hwnd, Some(HWND_TOP), pos.x, pos.y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW).ok()?;
            }
            self.position = Some(pos);
        }
        Some(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.hwnd)) }.as_bool() { unsafe { let _ = DestroyWindow(self.hwnd); } }
    }
}

#[derive(Default)]
pub(super) struct Toast {
    current: Option<Entry>,
    pending: Option<(String, bool)>,
    exit_motion: Option<Spring>,
    serial: u64,
    layer: Option<Layer>,
}

impl Toast {
    fn start(&mut self, text: String, warning: bool, now: Instant) {
        self.serial = self.serial.wrapping_add(1);
        let from = self.exit_motion.take().map_or((HIDDEN, 0.0), |motion| motion.sample(now));
        self.current = Some(Entry::new(text, warning, self.serial, from, now));
    }

    fn advance(&mut self, now: Instant) {
        let Some(current) = &mut self.current else { return; };
        if !current.leaving && now >= current.deadline { current.leave(current.deadline); }
        if now >= current.deadline {
            self.exit_motion = Some(current.motion);
            self.current = None;
            if let Some((text, warning)) = self.pending.take() { self.start(text, warning, now); }
        }
    }

    pub fn push(&mut self, text: String, warning: bool, now: Instant) {
        if text.trim().is_empty() { return; }
        if let Some(current) = &mut self.current {
            if !current.leaving { current.leave(now.min(current.deadline)); }
            self.pending = Some((text, warning));
            self.advance(now);
        } else {
            self.start(text, warning, now);
        }
    }

    pub fn raise(&self) {
        if let Some(layer) = &self.layer && layer.position.is_some() {
            unsafe { let _ = SetWindowPos(layer.hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE); }
        }
    }

    pub fn present(&mut self, parent: HWND, layout: &Layout, theme: Theme, animations: bool, now: Instant) -> Wake {
        self.advance(now);
        let Some(entry) = &self.current else {
            if let Some(layer) = &mut self.layer {
                layer.hide();
                layer.sprite = None;
            }
            return Wake::default();
        };
        let visible = !unsafe { IsIconic(parent) }.as_bool();
        let animate = animations && !theme.contrast && visible;
        let (lift, alpha) = entry.pose(now, animate, layout.dpi);
        if alpha != 0 && visible {
            if self.layer.is_none() { self.layer = Layer::new(parent); }
            if let Some(layer) = &mut self.layer
                && layer.show(entry, layout, theme, lift, alpha).is_none()
            {
                layer.hide();
            }
        } else if let Some(layer) = &mut self.layer {
            layer.hide();
        }
        Wake { frames: animate && entry.moving(now, layout.dpi), deadline: Some(entry.deadline) }
    }
}
