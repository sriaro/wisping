use std::cell::Cell;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{DT_CENTER, DT_END_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, HDC};
use windows::Win32::UI::Controls::DRAWITEMSTRUCT;

use super::motion::{self, SpringSpec};
use super::paint::{Font, draw_text, overlaps, rect, scale, size};
use super::shell::ButtonState;
use super::skin::{Canvas, PRESS_BUTTON, PressScope, Theme, color, faded_ink};
use super::{invalidate, invalidate_area, move_control, show_control};

#[derive(Clone, Copy, Default, PartialEq)]
struct Band {
    area: RECT,
    dpi: u32,
    count: usize,
}

impl Band {
    fn thumb(self, position: f32, shrink: f32) -> Option<RECT> {
        let (w, h) = size(self.area);
        if self.count == 0 || w <= 0 || h <= 0 || self.dpi == 0 { return None; }
        let unit = f64::from(self.dpi) / 96.0;
        let (gap, pad) = (2.0 * unit, 3.0 * unit);
        let cell = ((f64::from(w) - 2.0 * pad - gap * (self.count - 1) as f64) / self.count as f64).max(0.0);
        let x = f64::from(self.area.left) + pad + (cell + gap) * f64::from(position);
        let y = f64::from(self.area.top) + pad;
        let height = 32.0 * unit;
        let (dx, dy) = (cell * f64::from(shrink) * 0.5, height * f64::from(shrink) * 0.5);
        let (left, top) = ((x + dx).round() as i32, (y + dy).round() as i32);
        let (right, bottom) = ((x + cell - dx).round() as i32, (y + height - dy).round() as i32);
        Some(rect(left, top, right - left, bottom - top))
    }

    fn cell(self, index: usize) -> RECT {
        if index >= self.count { return RECT::default(); }
        self.thumb(index as f32, 0.0).unwrap_or_default()
    }

    fn damage(self, area: RECT) -> RECT {
        let pad = scale(12, self.dpi);
        let (w, h) = size(area);
        rect(area.left - pad, area.top - pad, w + 2 * pad, h + 2 * pad)
    }
}

const SLIDE: u32 = 8;
const SQUEEZE: u32 = 9;

pub(super) struct Segments {
    parent: HWND,
    controls: Box<[HWND]>,
    band: Cell<Band>,
    selected: Cell<Option<usize>>,
}

impl Segments {
    pub fn new<const N: usize>(parent: HWND, controls: [HWND; N], selected: Option<usize>) -> Self {
        Self { parent, controls: controls.into(), band: Cell::default(), selected: Cell::new(selected) }
    }

    pub fn controls(&self) -> impl Iterator<Item = HWND> + '_ { self.controls.iter().copied() }

    fn key(&self) -> HWND { self.controls.first().copied().unwrap_or_default() }

    fn repaint(&self) -> (HWND, RECT) {
        let band = self.band.get();
        (self.parent, motion::translated(band.damage(band.area), motion::offset()))
    }

    pub fn layout(&self, area: RECT, dpi: u32, count: usize) {
        let band = Band { area, dpi, count: count.min(self.controls.len()) };
        if self.band.replace(band) == band { return; }
        if let Some(index) = self.selected.get() { motion::tween_area(self.key(), SLIDE, self.repaint(), index as f32, SpringSpec::SNAPPY); }
        for (index, button) in self.controls().enumerate() {
            if !button.is_invalid() { move_control(button, band.cell(index)); }
        }
    }

    pub fn show(&self, visible: bool) {
        for (index, button) in self.controls().enumerate() { show_control(button, visible && index < self.band.get().count); }
    }

    pub fn select(&self, selected: Option<usize>) {
        let selected = selected.filter(|&index| index < self.controls.len());
        let before = self.selected.replace(selected);
        if before == selected { return; }
        if let Some(index) = selected {
            let area = self.repaint();
            if let Some(from) = before {
                motion::seed_area(self.key(), SLIDE, area, from as f32);
                motion::tween_area(self.key(), SLIDE, area, index as f32, SpringSpec::SNAPPY);
            } else {
                motion::tween_area(self.key(), SLIDE, area, index as f32, SpringSpec::INSTANT);
            }
        }
        self.redraw();
    }

    pub fn synchronize(&self, selected: Option<usize>) { self.select(selected); }

    fn redraw(&self) {
        let (parent, area) = self.repaint();
        for button in self.controls() {
            if !button.is_invalid() { invalidate(button); }
        }
        if !parent.is_invalid() { invalidate_area(parent, area); }
    }

    fn pose(&self) -> Option<(f32, f32)> {
        let index = self.selected.get()?;
        Some((motion::peek(self.key(), SLIDE, index as f32), motion::peek(self.key(), SQUEEZE, 0.0)))
    }

    pub fn draw(&self, dc: HDC, damage: RECT, theme: Theme) {
        let band = self.band.get();
        if let Some((position, press)) = self.pose() && let Some(area) = band.thumb(position, 0.065 * press.clamp(0.0, 1.0)) {
            draw_thumb(dc, band, area, damage, theme, press);
        }
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, index: usize, font: &Font, label: &str, theme: Theme) {
        let band = self.band.get();
        let selected = self.selected.get() == Some(index);
        let state = ButtonState::read(item);
        let area = item.rcItem;
        let hwnd = item.hwndItem;
        let on = |flag: bool| if flag { 1.0 } else { 0.0 };
        let (hot, pressed) = (!state.disabled && state.hot, !state.disabled && state.pressed);
        if selected {
            motion::tween_area(self.key(), SQUEEZE, self.repaint(), on(pressed), SpringSpec::press(pressed));
        }
        if let Some((position, press)) = self.pose() && let Some(thumb) = band.thumb(position, 0.0) {
            let cell = band.cell(index);
            let (dx, dy) = (area.left - cell.left, area.top - cell.top);
            let local = RECT { left: thumb.left + dx, right: thumb.right + dx, top: thumb.top + dy, bottom: thumb.bottom + dy };
            draw_thumb(item.hDC, band, local, area, theme, press);
        }
        let press = motion::tween(hwnd, 1, on(pressed && !selected), SpringSpec::press(pressed && !selected));
        let hover = motion::tween(hwnd, 0, on(hot && !pressed && !selected), if pressed { SpringSpec::PRESS_IN } else { SpringSpec::INTERACTIVE });
        let lit = motion::tween(hwnd, 2, on(selected || hot), SpringSpec::SMOOTH);
        let radius = (size(area).1 * 24 + 50) / 100;
        let label_press = if selected { self.pose().map_or(0.0, |(_, p)| p) } else { press };
        let _press = PressScope::new(item.hDC, area, theme, label_press, PRESS_BUTTON);
        if let Some(canvas) = Canvas::new(item.hDC) {
            for (ink, level) in [(theme.hover, hover), (theme.pressed, press)] {
                if level > 0.001 { canvas.rounded(area, radius, faded_ink(ink, motion::level(level)), 0); }
            }
            state.focus(&canvas, area, radius, theme);
        }
        let ink = if state.disabled { theme.muted } else { motion::mix_color(theme.muted, theme.text, lit) };
        let ink = if theme.contrast { ink } else { motion::mix_color(ink, theme.muted, 0.45 * label_press.clamp(0.0, 1.0)) };
        draw_text(item.hDC, font, area, color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
}

fn draw_thumb(dc: HDC, band: Band, area: RECT, damage: RECT, theme: Theme, press: f32) {
    let (w, h) = size(area);
    if w <= 0 || h <= 0 || !overlaps(damage, band.damage(area)) { return; }
    if let Some(canvas) = Canvas::new(dc) {
        canvas.press_scaled(area, theme, press, PRESS_BUTTON, || { canvas.segment_thumb(area, band.dpi, theme, press); Some(()) });
    }
}

#[cfg(test)]
#[test]
fn a_moving_slider_is_drawn_where_the_tabs_are_now() {
    let windows: [_; 4] = std::array::from_fn(|_| super::idle_tests::hidden_window());
    let tabs = Segments::new(windows[0].0, [windows[1].0, windows[2].0, windows[3].0], Some(0));
    tabs.select(Some(2));
    assert!(!motion::area_settled(tabs.key(), SLIDE));
    for (width, dpi) in [(300, 96), (500, 96), (500, 120), (0, 96)] {
        tabs.layout(rect(10, 20, width, 38), dpi, 3);
        assert_eq!(motion::repaint_area(tabs.key(), SLIDE), Some(tabs.repaint()), "{width} {dpi}");
        assert!(!motion::area_settled(tabs.key(), SLIDE));
    }
}
