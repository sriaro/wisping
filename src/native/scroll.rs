use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, LB_GETCOUNT, LB_GETITEMHEIGHT, LB_GETTOPINDEX};

use super::motion::Spring;
use super::paint::{contains, rect, scale, size};
use super::{invalidate, invalidate_area, send};

pub(super) const HIDE_AFTER: Duration = Duration::from_millis(900);
const WHEEL_TIME: Duration = Duration::from_millis(280);
const TOUCH_TIME: Duration = Duration::from_millis(95);
const OPACITY_TIME: Duration = Duration::from_millis(240);
const WIDTH_TIME: Duration = Duration::from_millis(210);
const POS_EPSILON: f64 = 0.45;

pub(super) enum Items {
    Fixed { count: usize, height: i32 },
    Variable(Vec<i64>),
}

impl Items {
    pub fn fixed(count: usize, height: i32) -> Self { Self::Fixed { count, height: height.max(1) } }

    pub fn variable(count: usize, height: impl FnMut(usize) -> i32) -> Self {
        let mut ends = Vec::with_capacity(count.saturating_add(1));
        ends.push(0i64);
        let mut height = height;
        for index in 0..count { ends.push(ends[index].saturating_add(i64::from(height(index).max(1)))); }
        Self::Variable(ends)
    }

    pub fn count(&self) -> usize {
        match self { Self::Fixed { count, .. } => *count, Self::Variable(ends) => ends.len() - 1 }
    }

    pub fn start(&self, index: usize) -> i64 {
        match self {
            Self::Fixed { count, height } => i64::try_from(index.min(*count)).unwrap_or(i64::MAX).saturating_mul(i64::from(*height)),
            Self::Variable(ends) => ends[index.min(ends.len() - 1)],
        }
    }

    pub fn height(&self) -> i64 { self.start(self.count()) }

    pub fn index_at(&self, y: i64) -> Option<usize> {
        if y < 0 || y >= self.height() { return None; }
        match self {
            Self::Fixed { height, .. } => Some((y / i64::from(*height)) as usize),
            Self::Variable(ends) => Some(ends.partition_point(|&end| end <= y) - 1),
        }
    }

    pub fn area(&self, index: usize, scroll: i64, width: i32) -> Option<RECT> {
        if index >= self.count() { return None; }
        let top = i32::try_from(self.start(index) - scroll).ok()?;
        let bottom = i32::try_from(self.start(index + 1) - scroll).ok()?;
        Some(RECT { left: 0, top, right: width, bottom })
    }

    pub fn reveal(&self, index: usize, offset: i64, page: i32) -> i64 {
        let top = self.start(index);
        let bottom = self.start(index + 1);
        let page = i64::from(page.max(0));
        if top < offset || bottom - top >= page { top } else { offset.max(bottom - page) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Viewport {
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub total: i64,
}

impl Viewport {
    pub fn max(self) -> i64 { (self.total - i64::from(self.height.max(0))).max(0) }
    pub fn scrollable(self) -> bool { self.max() > 0 && self.width > 0 && self.height > 0 }

    pub fn has_thumb(self) -> bool { self.scrollable() && self.max() > i64::from(self.dpi) / 96 }

    pub fn track(self) -> RECT {
        let width = scale(12, self.dpi).min(self.width);
        rect(self.width - width, 0, width, self.height)
    }

    fn thumb(self, position: f64) -> Thumb {
        let h = f64::from(self.height.max(1));
        let padding = f64::from(scale(6, self.dpi)).min(h / 3.0);
        let minimum = f64::from(scale(36, self.dpi)).min((h - 2.0 * padding).max(1.0));
        let height = (h * h / self.total.max(1) as f64).clamp(minimum, (h - 2.0 * padding).max(minimum));
        let travel = (h - 2.0 * padding - height).max(1.0);
        let top = padding + (position / self.max().max(1) as f64).clamp(0.0, 1.0) * travel;
        Thumb { top, height, travel, padding }
    }
}

#[derive(Clone, Copy)]
struct Thumb {
    top: f64,
    height: f64,
    travel: f64,
    padding: f64,
}

impl Thumb {
    fn position(self, y: i32, grab: f64, maximum: i64) -> f64 {
        ((f64::from(y) - self.padding - grab) / self.travel).clamp(0.0, 1.0) * maximum as f64
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct ThumbFrame {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
    pub opacity: u8,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Frame {
    pub offset: i64,
    pub thumb: Option<ThumbFrame>,
}

#[derive(Default)]
struct SpringChannel {
    spring: Option<Spring>,
    target: f64,
}

impl SpringChannel {
    fn value(&self, now: Instant) -> f64 {
        self.spring.map_or(self.target, |spring| spring.sample_to_rest(now).0)
    }

    fn set(&mut self, target: f64, duration: Duration, bounce: f64, epsilon: f64, now: Instant, animate: bool) {
        if !animate {
            self.target = target;
            self.spring = None;
            return;
        }
        if (self.target - target).abs() > 1e-4 {
            let state = self.spring.map_or((self.target, 0.0), |spring| spring.sample_to_rest(now));
            self.target = target;
            self.spring = ((state.0 - target).abs() >= epsilon || state.1.abs() >= epsilon * 12.0)
                .then(|| Spring::new(now, state, target, duration).with_bounce(bounce).with_epsilon(epsilon));
        }
    }

    fn impulse(&mut self, target: f64, duration: Duration, epsilon: f64, now: Instant, animate: bool) {
        if !animate {
            self.target = target;
            self.spring = None;
            return;
        }
        if (self.target - target).abs() > 1e-4 {
            let (pos, cur_vel) = self.spring.map_or((self.target, 0.0), |spring| spring.sample_to_rest(now));
            self.target = target;
            let step = target - pos;
            if step.abs() < epsilon && cur_vel.abs() < epsilon * 12.0 {
                self.spring = None;
                return;
            }
            let w = std::f64::consts::TAU / duration.as_secs_f64().max(0.001);
            let limit = w * step.abs();
            let boost = 0.78 * w * step;
            let vel = if cur_vel * step > 0.0 {
                (cur_vel + 0.55 * boost).clamp(-limit, limit)
            } else {
                boost.clamp(-limit, limit)
            };
            self.spring = Some(Spring::new(now, (pos, vel), target, duration).with_bounce(0.0).with_epsilon(epsilon));
        }
    }

    fn moving(&self, now: Instant) -> bool {
        self.spring.is_some_and(|spring| spring.active(now).is_some())
    }
}

#[derive(Default)]
pub(super) struct Scroller {
    position: SpringChannel,
    opacity: SpringChannel,
    width: SpringChannel,
    grab: Option<f64>,
    hovered: bool,
    scrolling: bool,
}

impl Scroller {
    pub fn dragging(&self) -> bool { self.grab.is_some() }

    pub fn position(&self, now: Instant) -> i64 { self.position.value(now).round() as i64 }

    pub fn jump(&mut self, position: i64, viewport: Viewport, now: Instant) {
        self.position.set(position.clamp(0, viewport.max()) as f64, WHEEL_TIME, 0.0, POS_EPSILON, now, false);
    }

    pub fn resize(&mut self, viewport: Viewport, now: Instant) {
        let maximum = viewport.max() as f64;
        if self.position.target > maximum {
            self.jump(maximum as i64, viewport, now);
        }
        if !viewport.scrollable() {
            self.reset_pointer(now);
        }
    }

    pub fn wheel(&mut self, delta: i16, viewport: Viewport, now: Instant, animate: bool) {
        let delta = f64::from(delta) / 2.0;
        let tiny = delta.abs() < 4.0;
        let touch = delta.abs() < 16.0;
        let pixels = delta * f64::from(viewport.dpi) / 96.0 * if touch { 1.0 } else { 1.15 };
        let position = (self.position.target - pixels).clamp(0.0, viewport.max() as f64);
        let duration = if touch { TOUCH_TIME } else { WHEEL_TIME };
        self.position.impulse(position, duration, POS_EPSILON, now, animate && !tiny && !self.dragging());
        self.scrolling = true;
        self.appearance(now, animate);
    }

    pub fn hover(&mut self, hovered: bool, now: Instant, animate: bool) {
        if self.hovered != hovered {
            self.hovered = hovered;
            self.appearance(now, animate);
        }
    }

    pub fn press(&mut self, viewport: Viewport, x: i32, y: i32, now: Instant, animate: bool) -> bool {
        if !viewport.has_thumb() || !contains(viewport.track(), x, y) { return false; }
        let position = self.position.value(now).clamp(0.0, viewport.max() as f64);
        let thumb = viewport.thumb(position);
        let offset = f64::from(y) - thumb.top;
        let (grab, position) = if (0.0..=thumb.height).contains(&offset) {
            (offset, position)
        } else {
            let grab = thumb.height / 2.0;
            (grab, thumb.position(y, grab, viewport.max()))
        };
        self.position.set(position, WHEEL_TIME, 0.0, POS_EPSILON, now, false);
        self.grab = Some(grab);
        self.hovered = true;
        self.scrolling = true;
        self.appearance(now, animate);
        true
    }

    pub fn drag(&mut self, viewport: Viewport, y: i32, now: Instant) {
        if let Some(grab) = self.grab {
            let target = viewport.thumb(0.0).position(y, grab, viewport.max());
            self.position.set(target, WHEEL_TIME, 0.0, POS_EPSILON, now, false);
        }
    }

    pub fn release(&mut self, over_track: bool, now: Instant, animate: bool) -> bool {
        if self.grab.take().is_none() { return false; }
        self.hovered = over_track;
        self.appearance(now, animate);
        true
    }

    pub fn idle(&mut self, now: Instant, animate: bool) {
        self.scrolling = false;
        self.appearance(now, animate);
    }

    pub fn reset_pointer(&mut self, now: Instant) {
        self.grab = None;
        self.hovered = false;
        self.idle(now, false);
    }

    pub fn settle(&mut self, now: Instant) {
        self.position.set(self.position.target, WHEEL_TIME, 0.0, POS_EPSILON, now, false);
        self.appearance(now, false);
    }

    fn appearance(&mut self, now: Instant, animate: bool) {
        let opacity = if self.dragging() { 1.0 } else if self.hovered { 0.92 } else if self.scrolling { 0.8 } else { 0.0 };
        self.opacity.set(opacity, OPACITY_TIME, 0.0, 0.004, now, animate);
        let width = if self.hovered || self.dragging() { 1.0 } else { 0.0 };
        self.width.set(width, WIDTH_TIME, 0.14, 0.004, now, animate);
    }

    pub fn frame(&self, viewport: Viewport, now: Instant) -> Frame {
        let position = self.position.value(now).clamp(0.0, viewport.max() as f64);
        let offset = position.round() as i64;
        let opacity = (self.opacity.value(now).clamp(0.0, 1.0) * 255.0).round() as u8;
        let thumb = (opacity != 0 && viewport.has_thumb()).then(|| {
            let thumb = viewport.thumb(position);
            let q = |v: f64| ((v * 8.0).round() * 0.125) as f32;
            let width = ((3.0 + 3.5 * self.width.value(now).max(0.0)) * f64::from(viewport.dpi) / 96.0).max(1.0);
            let right = f64::from(viewport.width - scale(3, viewport.dpi));
            ThumbFrame { left: q(right - width), top: q(thumb.top), width: q(width), height: q(thumb.height.max(1.0)), opacity }
        });
        Frame { offset, thumb }
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.position.moving(now) || self.opacity.moving(now) || self.width.moving(now)
    }
}

#[derive(Default)]
pub(super) struct ListScroll {
    pub items: Option<Items>,
    viewport: Option<Viewport>,
    pub scroller: Scroller,
    pub frame: Frame,
    pub anchor: Option<usize>,
    pub synced: Option<usize>,
    in_row: Option<(usize, f64)>,
    resized: bool,
}

impl ListScroll {
    pub fn measure(&mut self, hwnd: HWND, variable: bool, dpi: u32, now: Instant) -> bool {
        if !self.resized && self.items.is_some() && self.anchor.is_none() && self.viewport.is_some_and(|view| view.dpi == dpi) {
            return self.view().is_some();
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_err() { return false; }
        let (width, height) = size(client);
        self.resized = false;
        let mut anchor = self.anchor.take();
        let row_position = self.in_row.take();
        let rebuilt = self.items.is_none();
        if rebuilt {
            let count = usize::try_from(send(hwnd, LB_GETCOUNT, 0, 0)).unwrap_or(0);
            let row_height = |index| i32::try_from(send(hwnd, LB_GETITEMHEIGHT, index, 0)).unwrap_or(1).max(1);
            let items = if variable { Items::variable(count, row_height) } else { Items::fixed(count, row_height(0)) };
            if row_position.is_none() {
                anchor = anchor.or_else(|| usize::try_from(send(hwnd, LB_GETTOPINDEX, 0, 0)).ok());
            }
            self.items = Some(items);
        }
        let items = self.items.as_ref().unwrap();
        let view = Viewport { width, height, dpi, total: items.height() };
        if !rebuilt && self.viewport == Some(view) && anchor.is_none() { return view.scrollable(); }
        if let Some(anchor) = anchor {
            self.scroller.jump(items.start(anchor), view, now);
        } else if let Some((row, fraction)) = row_position && row < items.count() {
            let offset = items.start(row);
            let span = items.start(row + 1) - offset;
            self.scroller.jump(offset + (span as f64 * fraction).round() as i64, view, now);
        } else if let Some(old) = self.viewport && old.dpi != dpi {
            let position = self.scroller.position(now);
            let offset = (position as f64 * f64::from(dpi) / f64::from(old.dpi)).round() as i64;
            self.scroller.jump(offset, view, now);
        }
        self.scroller.resize(view, now);
        self.viewport = Some(view);
        self.frame = self.scroller.frame(view, now);
        view.scrollable()
    }

    pub fn view(&self) -> Option<Viewport> {
        self.items.as_ref()?;
        self.viewport.filter(|view| view.scrollable())
    }

    pub fn top(&self) -> Option<usize> { self.items.as_ref()?.index_at(self.frame.offset) }

    pub fn rows_nearby(&self) -> Option<std::ops::RangeInclusive<usize>> {
        let (items, view) = (self.items.as_ref()?, self.view()?);
        let row = |y: i64| items.index_at(y.clamp(0, items.height() - 1));
        let height = i64::from(view.height);
        Some(row(self.frame.offset - height)?..=row(self.frame.offset + 2 * height)?)
    }

    pub fn has_surface(&self) -> bool {
        self.items.is_some() && self.viewport.is_some_and(|view| view.width > 0 && view.height > 0)
    }

    pub fn area(&self, index: usize) -> Option<RECT> {
        self.items.as_ref()?.area(index, self.frame.offset, self.view()?.width)
    }

    pub fn paint_area(&self, index: usize) -> Option<RECT> {
        let view = self.viewport.filter(|view| view.width > 0 && view.height > 0)?;
        let offset = if view.scrollable() { self.frame.offset } else { 0 };
        self.items.as_ref()?.area(index, offset, view.width)
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<(usize, RECT)> {
        let viewport = self.view()?;
        if x < 0 || y < 0 || x >= viewport.width || y >= viewport.height || viewport.has_thumb() && contains(viewport.track(), x, y) { return None; }
        let index = self.items.as_ref()?.index_at(self.frame.offset.saturating_add(i64::from(y)))?;
        Some((index, self.area(index)?))
    }

    pub fn reveal(&mut self, index: usize, now: Instant) {
        let Some(view) = self.view() else { return; };
        let Some(items) = &self.items else { return; };
        if index < items.count() {
            let destination = items.reveal(index, self.frame.offset, view.height);
            self.scroller.jump(destination, view, now);
        }
    }

    pub fn resized_view(&mut self) { self.resized = true; }

    pub fn resized_items(&mut self, now: Instant) {
        if let Some(items) = &self.items && let Some(index) = items.index_at(self.frame.offset) {
            let start = items.start(index);
            let span = items.start(index + 1) - start;
            self.in_row = Some((index, (self.frame.offset - start) as f64 / span as f64));
        }
        self.invalidate_items(false, now);
    }

    pub fn invalidate_items(&mut self, reset: bool, now: Instant) {
        self.items = None;
        self.synced = None;
        if reset {
            self.in_row = None;
            self.anchor = Some(0);
            self.scroller.reset_pointer(now);
        }
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.view().is_some_and(|view| self.scroller.moving(now) || self.scroller.frame(view, now) != self.frame)
    }

    pub fn advance(&mut self, hwnd: HWND, now: Instant) -> bool {
        let Some(view) = self.view() else { return false; };
        let next = self.scroller.frame(view, now);
        let old = std::mem::replace(&mut self.frame, next);
        if old.offset != next.offset {
            invalidate(hwnd);
            return true;
        }
        if old.thumb != next.thumb { invalidate_area(hwnd, view.track()); }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_nearby_are_those_within_one_view_of_the_visible_rows() {
        let mut random = 7u64;
        let mut below = |limit: u64| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (random >> 33) % limit
        };
        for _ in 0..2000 {
            let heights: Vec<_> = (0..1 + below(80)).map(|_| 1 + below(120) as i32).collect();
            let items = Items::variable(heights.len(), |index| heights[index]);
            let view = Viewport { width: 100, height: 1 + below(600) as i32, dpi: 96, total: items.height() };
            let offset = below(view.max() as u64 + 1) as i64;
            let (from, to) = (offset - i64::from(view.height), offset + 2 * i64::from(view.height));
            let nearby: Vec<_> = (0..items.count()).filter(|&index| items.start(index + 1) > from && items.start(index) <= to).collect();
            let list = ListScroll { items: Some(items), viewport: Some(view), frame: Frame { offset, thumb: None }, ..Default::default() };
            assert_eq!(list.rows_nearby().map(|rows| rows.collect()), view.scrollable().then_some(nearby));
        }
    }

    #[test]
    fn a_scrolled_list_comes_to_rest() {
        let start = Instant::now();
        let view = Viewport { width: 100, height: 300, dpi: 96, total: 5000 };
        let mut scroller = Scroller::default();
        let rest = |scroller: &Scroller, since: Instant| {
            let frames = (0..200).take_while(|&frame| scroller.moving(since + Duration::from_millis(16) * frame)).count();
            assert!((2..200).contains(&frames), "{frames}");
        };
        for delta in [-120, -120, 30, -5] { scroller.wheel(delta, view, start, true); }
        rest(&scroller, start);
        let still = start + HIDE_AFTER * 5;
        scroller.idle(still, true);
        rest(&scroller, still);
        assert!(scroller.frame(view, still + HIDE_AFTER * 5).thumb.is_none() && scroller.position(still) > 0);
    }
}
