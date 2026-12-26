use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetClipBox, HDC, IntersectClipRect, NULLREGION, RestoreDC, SaveDC, SetViewportOrgEx,
};
use windows::Win32::UI::Controls::DRAWITEMSTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindowVisible, LB_GETCOUNT, LB_GETTOPINDEX};

use super::motion::{self, Spring};
use super::paint::{Font, Scratch, Surface, marquee_text, rect, size};
use super::shell::item_rect;
use super::{invalidate_area, send};

const ROW_ORDERS: usize = 13;
const ROW_RISE: Duration = Duration::from_millis(380);
type RowProgress = [f32; ROW_ORDERS];

#[derive(Clone, Copy)]
pub(super) struct RowGate {
    open: bool,
    quiet: bool,
}

impl RowGate {
    pub fn new(revealed: bool, quiet: bool) -> Self { Self { open: revealed || quiet, quiet } }
}

#[derive(Clone, Copy)]
struct EntranceRow {
    deadline: Option<Instant>,
    spring: Option<Spring>,
    progress: f32,
}

impl EntranceRow {
    fn state(self, now: Instant) -> (f64, f64) {
        self.spring.map_or((f64::from(self.progress), 0.0), |spring| spring.sample_to_rest(now))
    }

    fn advance(&mut self, now: Instant, quiet: bool) {
        if let Some(deadline) = self.deadline && deadline <= now {
            self.deadline = None;
            let (progress, speed) = self.state(deadline);
            if quiet || progress >= 1.0 {
                self.spring = None;
                self.progress = 1.0;
            } else {
                self.spring = Some(Spring::new(deadline, (progress, speed), 1.0, ROW_RISE).with_epsilon(0.002));
            }
        }
        if let Some(spring) = self.spring {
            let (progress, speed) = spring.sample_to_rest(now);
            self.progress = progress.clamp(0.0, 1.0) as f32;
            if progress == 1.0 && speed == 0.0 { self.spring = None; }
        }
    }

    fn arm(&mut self, now: Instant, order: usize) {
        self.deadline.get_or_insert(now + Duration::from_millis(14 + order as u64 * 24));
    }
}

#[derive(Clone, Copy)]
pub(super) struct RowEntrance {
    rows: [EntranceRow; ROW_ORDERS],
    gate: RowGate,
    frame: Option<Instant>,
}

impl RowEntrance {
    pub fn settled() -> Self {
        Self {
            rows: [EntranceRow { deadline: None, spring: None, progress: 1.0 }; ROW_ORDERS],
            gate: RowGate::new(true, false),
            frame: None,
        }
    }

    pub fn update(&mut self, now: Instant, gate: RowGate) {
        let now = self.frame.map_or(now, |previous| now.max(previous));
        self.frame = Some(now);
        let opening = gate.open && !self.gate.open;
        for (order, row) in self.rows.iter_mut().enumerate() {
            row.advance(now, self.gate.quiet);
            if opening && row.progress < 1.0 { row.arm(now, order); }
        }
        self.gate = gate;
    }

    pub fn reset(&mut self, now: Instant, gate: RowGate) {
        self.update(now, gate);
        let frame = self.frame.unwrap_or(now);
        for (order, row) in self.rows.iter_mut().enumerate() {
            row.spring = None;
            row.progress = 0.0;
            if gate.open { row.arm(frame, order); }
            else { row.deadline = None; }
        }
    }

    fn progress(&self) -> RowProgress { std::array::from_fn(|order| self.rows[order].progress) }
}

#[derive(Clone)]
pub(super) struct RowAnimation {
    entrance: RowEntrance,
    presented: RowProgress,
}

impl RowAnimation {
    pub fn new(entrance: RowEntrance) -> Self {
        Self { entrance, presented: entrance.progress() }
    }

    pub fn appeared(now: Instant, gate: RowGate) -> Option<Self> {
        if gate.quiet { return None; }
        let mut entrance = RowEntrance::settled();
        entrance.reset(now, gate);
        Some(Self::new(entrance))
    }

    pub fn update(&mut self, now: Instant, gate: RowGate) { self.entrance.update(now, gate); }

    pub fn advance(&mut self, now: Instant, gate: RowGate) -> RowProgress {
        self.update(now, gate);
        std::mem::replace(&mut self.presented, self.entrance.progress())
    }

    pub fn progress(&self, order: usize) -> f32 { self.presented[order.min(ROW_ORDERS - 1)] }

    pub fn first_opacity(&self) -> u8 { (self.progress(0) * 255.0).round() as u8 }

    pub fn pose(&self, order: usize, dpi: u32) -> RowPose {
        RowPose::from_progress(self.progress(order), dpi)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RowPose {
    alpha: u8,
    lift: i32,
}

impl RowPose {
    fn from_progress(progress: f32, dpi: u32) -> Self {
        let visible = f64::from(progress);
        Self {
            alpha: (visible * 255.0).round() as u8,
            lift: ((1.0 - visible) * 10.0 * f64::from(dpi) / 96.0).round() as i32,
        }
    }

    pub(super) fn settled(self) -> bool { self.alpha == 255 && self.lift == 0 }

    pub(super) fn hidden(self) -> bool { self.alpha == 0 }

    pub(super) fn alpha(self) -> u8 { self.alpha }

    pub(super) fn lift(self) -> i32 { self.lift }

    pub fn input_y(self, y: i32) -> Option<i32> { (!self.hidden()).then_some(y - self.lift) }
}

pub(super) struct RowsIntro {
    list: HWND,
    first: usize,
    animation: RowAnimation,
}

impl RowsIntro {
    pub fn new(list: HWND, animation: RowAnimation) -> Option<Self> {
        if !unsafe { IsWindowVisible(list) }.as_bool() || send(list, LB_GETCOUNT, 0, 0) <= 0 { return None; }
        let first = usize::try_from(send(list, LB_GETTOPINDEX, 0, 0)).ok()?;
        Some(Self { list, first, animation })
    }

    pub fn list(&self) -> HWND { self.list }

    pub(super) fn any_active(&self, dpi: u32) -> bool {
        (0..ROW_ORDERS).any(|order| !self.animation.pose(order, dpi).settled())
    }

    pub fn update(&mut self, now: Instant, gate: RowGate) { self.animation.update(now, gate); }

    fn at(&self, list: HWND, index: usize, dpi: u32) -> Option<RowPose> {
        if list != self.list { return None; }
        let order = index.checked_sub(self.first)?;
        let pose = self.animation.pose(order, dpi);
        (!pose.settled()).then_some(pose)
    }

    pub fn pose(&self, item: &DRAWITEMSTRUCT, dpi: u32) -> Option<RowPose> {
        if item.itemID == u32::MAX { return None; }
        self.at(item.hwndItem, item.itemID as usize, dpi)
    }

    pub fn input_y(&self, list: HWND, index: usize, y: i32, dpi: u32) -> Option<i32> {
        self.at(list, index, dpi).map_or(Some(y), |pose| pose.input_y(y))
    }

    pub fn advance(&mut self, now: Instant, dpi: u32, gate: RowGate) -> bool {
        if !unsafe { IsWindowVisible(self.list) }.as_bool() { return false; }
        let Ok(first) = usize::try_from(send(self.list, LB_GETTOPINDEX, 0, 0)) else { return false; };
        if first != self.first { return false; }
        self.first = first;
        let mut client = RECT::default();
        if unsafe { GetClientRect(self.list, &mut client) }.is_err() { return false; }
        let count = send(self.list, LB_GETCOUNT, 0, 0).max(0) as usize;
        let previous = self.animation.advance(now, gate);
        let mut active = false;
        let mut damage = None;
        for index in self.first..count {
            let Some(area) = item_rect(self.list, index) else { break; };
            if area.top >= client.bottom { break; }
            if area.bottom <= client.top { continue; }
            let order = (index - self.first).min(ROW_ORDERS - 1);
            let progress = self.animation.progress(order);
            active |= progress < 1.0;
            let changed = RowPose::from_progress(progress, dpi) != RowPose::from_progress(previous[order], dpi);
            if changed {
                damage = Some(damage.map_or(area, |previous| RECT { bottom: area.bottom, ..previous }));
            }
        }
        if let Some(area) = damage { invalidate_area(self.list, area); }
        active
    }
}

#[derive(Clone, Copy)]
pub(super) enum LabelSlot { Title, Secondary }

struct MovingLabel {
    width: i32,
    motion: Option<motion::Marquee>,
    offset: Option<f32>,
}

fn offset_changed(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => (x - y).abs() >= 0.04,
        (None, None) => false,
        _ => true,
    }
}

struct MovingRow {
    index: usize,
    labels: [Option<MovingLabel>; 2],
}

#[derive(Default)]
pub(super) struct RowMarquees {
    hovered: Option<(usize, Instant)>,
    frame: Option<Instant>,
    rows: Vec<MovingRow>,
}

impl RowMarquees {
    pub fn hover(&mut self, index: Option<usize>, now: Instant) -> bool {
        let previous = self.hovered.map(|(index, _)| index);
        if previous == index { return false; }
        for row in &mut self.rows {
            if Some(row.index) == previous {
                for label in row.labels.iter_mut().flatten() {
                    label.motion = label.motion.and_then(|motion| motion.leave(now));
                    label.offset = label.motion.and_then(|motion| motion.offset(now));
                }
            } else if Some(row.index) == index {
                for label in &mut row.labels {
                    if let Some(previous) = label && let Some(motion) = previous.motion {
                        let motion = motion.resume(now);
                        previous.motion = Some(motion);
                        previous.offset = motion.offset(now);
                    } else {
                        *label = None;
                    }
                }
            }
        }
        self.hovered = index.map(|index| (index, now));
        self.frame = Some(now);
        self.retain();
        true
    }

    pub fn active(&self) -> bool {
        self.rows.iter().flat_map(|row| row.labels.iter().flatten()).any(|label| label.motion.is_some())
    }

    pub fn active_row(&self, index: usize) -> bool {
        self.rows.iter().any(|row| row.index == index && row.labels.iter().flatten().any(|label| label.motion.is_some()))
    }

    pub fn advance(&mut self, now: Instant, mut redraw: impl FnMut(usize)) {
        self.frame = Some(now);
        for row in &mut self.rows {
            let mut changed = false;
            for label in row.labels.iter_mut().flatten() {
                let next = label.motion.and_then(|motion| motion.offset(now));
                changed |= offset_changed(label.offset, next);
                label.offset = next;
                if label.motion.is_some_and(|motion| motion.finished(now)) { label.motion = None; }
            }
            if changed { redraw(row.index); }
        }
        self.retain();
    }

    fn retain(&mut self) {
        self.rows.retain(|row| self.hovered.is_some_and(|(index, _)| index == row.index)
            || row.labels.iter().flatten().any(|label| label.motion.is_some()));
    }

    fn offset(&mut self, index: usize, slot: LabelSlot, dpi: u32, width: i32, measure: impl FnOnce() -> i32) -> Option<f32> {
        let since = self.hovered.filter(|&(hovered, _)| hovered == index).map(|(_, since)| since);
        let row = match self.rows.iter().position(|row| row.index == index) {
            Some(found) => &mut self.rows[found],
            None if since.is_some() => {
                self.rows.push(MovingRow { index, labels: [None, None] });
                self.rows.last_mut()?
            }
            None => return None,
        };
        let label = &mut row.labels[slot as usize];
        if label.as_ref().is_none_or(|label| label.width != width) {
            let since = since?;
            let motion = motion::Marquee::new(since, measure(), width, dpi);
            let offset = motion.and_then(|motion| motion.offset(self.frame.unwrap_or(since)));
            *label = Some(MovingLabel { width, motion, offset });
        }
        label.as_ref()?.offset
    }
}

#[cfg(test)]
#[test]
fn a_long_row_label_rests_under_a_resting_pointer() {
    let start = Instant::now();
    let mut rows = RowMarquees::default();
    rows.hover(Some(3), start);
    let label = |rows: &mut RowMarquees| rows.offset(3, LabelSlot::Title, 96, 100, || 400);
    assert!(label(&mut rows).is_none() && rows.active());
    let mut painted = 0;
    for frame in 0..60 * 120 {
        rows.advance(start + Duration::from_millis(16) * frame, |_| painted += 1);
        label(&mut rows);
    }
    assert!(painted > 100 && !rows.active() && label(&mut rows).is_none());
    rows.hover(None, start);
    assert!(!rows.active() && rows.rows.is_empty());
}

pub(super) fn fade_hover(list: HWND, index: usize, target: f32) -> f32 {
    motion::tween_row(list, index, 8, target, motion::SpringSpec::INTERACTIVE)
}

pub(super) struct RowText<'a> {
    list: HWND,
    index: usize,
    hovered: bool,
    dpi: u32,
    motion: Option<&'a RefCell<RowMarquees>>,
    switches: Option<super::shell::RowSwitchPaint>,
}

impl<'a> RowText<'a> {
    pub fn new(index: usize, hovered: bool, dpi: u32, motion: Option<&'a RefCell<RowMarquees>>) -> Self {
        Self { list: HWND::default(), index, hovered, dpi, motion, switches: None }
    }

    pub fn in_list(mut self, list: HWND) -> Self {
        self.list = list;
        self
    }

    pub fn check(&self, checked: bool) -> f32 {
        motion::tween_row(self.list, self.index, 5, if checked { 1.0 } else { 0.0 }, motion::SpringSpec::SNAPPY)
    }

    pub fn plain(dpi: u32) -> Self { Self::new(0, false, dpi, None) }

    pub fn hovered(&self) -> bool { self.hovered }

    pub fn hover(&self) -> f32 { self.hover_if(true) }

    pub fn hover_if(&self, allowed: bool) -> f32 {
        fade_hover(self.list, self.index, if self.hovered && allowed { 1.0 } else { 0.0 }).clamp(0.0, 1.0)
    }

    pub fn action_feedback(&self) -> (bool, bool) {
        self.switches.as_ref().map_or((false, false), super::shell::RowSwitchPaint::feedback)
    }

    pub fn switch_pose(&self, on: bool, enabled: bool) -> super::skin::SwitchPose {
        let (hot, pressed) = self.action_feedback();
        let list = self.switches.as_ref().map(super::shell::RowSwitchPaint::list).unwrap_or_default();
        super::skin::SwitchPose::new(on, enabled, hot, pressed,
            |channel, target, spec| motion::tween_row(list, self.index, channel, target, spec))
    }

    pub fn button_pose(&self, enabled: bool) -> super::skin::ButtonPose {
        let (hot, pressed) = self.action_feedback();
        let list = self.switches.as_ref().map(super::shell::RowSwitchPaint::list).unwrap_or_default();
        super::skin::ButtonPose::new(enabled, hot, pressed,
            |channel, target, spec| motion::tween_row(list, self.index, channel, target, spec))
    }

    pub fn icon_pose(&self, action: u8, enabled: bool) -> (f32, f32) {
        let (hot, held) = self.action_feedback_for(action);
        let (hot, pressed) = (enabled && hot, enabled && held);
        let list = self.switches.as_ref().map(super::shell::RowSwitchPaint::list).unwrap_or_default();
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let hover = motion::tween_row(list, self.index, 6, flag(hot), motion::SpringSpec::INTERACTIVE);
        let press = motion::tween_row(list, self.index, 7, flag(pressed), motion::SpringSpec::press(pressed));
        (hover, press)
    }

    pub fn action_feedback_for(&self, action: u8) -> (bool, bool) {
        self.switches.as_ref().map_or((false, false), |row| row.feedback_for(action))
    }
    pub fn with_switches(mut self, switches: Option<super::shell::RowSwitchPaint>) -> Self {
        self.switches = switches;
        self
    }

    pub fn draw(&self, slot: LabelSlot, dc: HDC, font: &Font, bounds: RECT, ink: COLORREF, value: &str) {
        let width = size(bounds).0;
        let offset = self.motion.and_then(|motion| motion.try_borrow_mut().ok())
            .and_then(|mut motion| motion.offset(self.index, slot, self.dpi, width, || font.text_width(value)));
        marquee_text(dc, font, bounds, ink, value, offset);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct RowSpriteKey {
    pub app: usize,
    pub page: u8,
    pub ctl_id: u32,
    pub item_id: u32,
    pub item_state: u32,
    pub w: i32,
    pub h: i32,
    pub dpi: u32,
    pub dark: bool,
    pub night_bits: u32,
    pub busy: bool,
}

#[derive(Default)]
pub(super) struct RowBuffer {
    surface: Scratch,
    sprites: RefCell<HashMap<RowSpriteKey, Surface>>,
}

fn drop_moving_sprite(sprites: &mut HashMap<RowSpriteKey, Surface>, key: RowSpriteKey, item: &DRAWITEMSTRUCT) {
    if super::motion::row_tweening(item.hwndItem, item.itemID as usize) { sprites.remove(&key); }
}

fn ensure_sprite(sprites: &mut HashMap<RowSpriteKey, Surface>, key: RowSpriteKey, item: &DRAWITEMSTRUCT,
    check_alpha: bool, build: impl FnOnce(&DRAWITEMSTRUCT)) -> bool
{
    if sprites.contains_key(&key) { return true; }
    let (w, h) = size(item.rcItem);
    let Ok(mut sprite) = Surface::new(w, h) else { return false; };
    sprite.write_pixels(|pixels| pixels.fill(0));
    let draw_item = DRAWITEMSTRUCT { hDC: sprite.dc, rcItem: rect(0, 0, w, h), ..*item };
    let alpha_ok = if check_alpha { super::acrylic::draw_alpha(|| build(&draw_item)).1 } else { build(&draw_item); true };
    if !alpha_ok || !sprite.valid_premultiplied() { return false; }
    if sprites.len() >= 256 { sprites.clear(); }
    sprites.insert(key, sprite);
    true
}

impl RowBuffer {
    pub fn draw(&self, background: &Surface, origin: POINT, item: &DRAWITEMSTRUCT, pose: RowPose,
        draw: impl FnOnce(&DRAWITEMSTRUCT)) -> bool
    {
        let mut clip = RECT::default();
        let region = unsafe { GetClipBox(item.hDC, &mut clip) };
        if region == NULLREGION { return true; }
        if region.0 == 0 { return false; }
        let full = item.rcItem;
        let left = clip.left.max(full.left);
        let top = clip.top.max(full.top);
        let area = rect(left, top, clip.right.min(full.right) - left, clip.bottom.min(full.bottom) - top);
        let origin = POINT { x: origin.x + area.left - full.left, y: origin.y + area.top - full.top };
        self.draw_area(background, origin, item, area, pose, false, draw)
    }

    pub(super) fn clear_sprites(&self) {
        if let Ok(mut sprites) = self.sprites.try_borrow_mut() {
            sprites.clear();
        }
    }

    pub(super) fn keep_sprites(&self, list: u32, rows: &std::ops::RangeInclusive<usize>) {
        if let Ok(mut sprites) = self.sprites.try_borrow_mut() {
            sprites.retain(|key, _| key.ctl_id != list || rows.contains(&(key.item_id as usize)));
        }
    }

    pub(super) fn composite_sprite(&self, key: RowSpriteKey, item: &DRAWITEMSTRUCT,
        dst_bits: *mut u32, dst_w: i32, dst_h: i32, clip: RECT, dx: i32, dy: i32, opacity: u8,
        prepare_target: impl FnOnce(), build: impl FnOnce(&DRAWITEMSTRUCT)) -> bool
    {
        let (w, h) = size(item.rcItem);
        if w <= 0 || h <= 0 { return true; }
        let Ok(mut sprites) = self.sprites.try_borrow_mut() else { return false; };
        if !ensure_sprite(&mut sprites, key, item, false, build) { return false; }
        let Some(sprite) = sprites.get(&key) else { return false; };
        prepare_target();
        unsafe { super::paint::composite_over_raw(dst_bits, dst_w, dst_h, clip, dx, dy, sprite, opacity); }
        drop_moving_sprite(&mut sprites, key, item);
        true
    }

    pub(super) fn present_alpha_sprite(&self, background: &Surface, origin: POINT, item: &DRAWITEMSTRUCT,
        pose: RowPose, key: Option<RowSpriteKey>, draw: &impl Fn(&DRAWITEMSTRUCT)) -> bool
    {
        let Some(key) = key else {
            return self.present_alpha(background, origin, item, pose, draw);
        };
        let (w, h) = size(item.rcItem);
        if w == 0 || h == 0 { return true; }
        if !pose.hidden() {
            let cached = self.sprites.try_borrow_mut().is_ok_and(|mut sprites| {
                ensure_sprite(&mut sprites, key, item, true, |d| draw(d))
            });
            if !cached {
                return self.present_alpha(background, origin, item, pose, draw);
            }
        }
        let shown = super::acrylic::draw_alpha(|| {
            let area = item.rcItem;
            let source = rect(origin.x, origin.y, w, h);
            if pose.hidden() {
                return background.valid_alpha(source) && background.copy(item.hDC, area, origin.x, origin.y).is_ok();
            }
            let Ok(sprites) = self.sprites.try_borrow() else { return false; };
            let Some(sprite) = sprites.get(&key) else { return false; };
            let Ok(mut buffer) = self.surface.try_borrow_mut() else { return false; };
            let Some(surface) = Surface::ensure(&mut buffer, w, h) else { return false; };
            if background.copy(surface.dc, rect(0, 0, w, h), origin.x, origin.y).is_err() { return false; }
            let (_, dst_bits, dst_w, dst_h) = surface.raw_target();
            Surface::flush_gdi();
            unsafe {
                super::paint::composite_over_raw(dst_bits, dst_w, dst_h, rect(0, 0, w, h), 0, pose.lift, sprite, pose.alpha);
            }
            super::acrylic::alpha_valid()
                && surface.valid_alpha(rect(0, 0, w, h))
                && surface.copy(item.hDC, area, 0, 0).is_ok()
        }).0;
        if let Ok(mut sprites) = self.sprites.try_borrow_mut() { drop_moving_sprite(&mut sprites, key, item); }
        shown
    }

    fn present_alpha(&self, background: &Surface, origin: POINT, item: &DRAWITEMSTRUCT, pose: RowPose,
        draw: impl FnOnce(&DRAWITEMSTRUCT)) -> bool
    {
        super::acrylic::draw_alpha(|| self.draw_area(background, origin, item, item.rcItem, pose, true, draw)).0
    }

    fn draw_area(&self, background: &Surface, origin: POINT, item: &DRAWITEMSTRUCT, area: RECT, pose: RowPose,
        validate: bool, draw: impl FnOnce(&DRAWITEMSTRUCT)) -> bool
    {
        let (w, h) = size(area);
        if w == 0 || h == 0 { return true; }
        let source = rect(origin.x, origin.y, w, h);
        if pose.hidden() {
            return (!validate || background.valid_alpha(source))
                && background.copy(item.hDC, area, origin.x, origin.y).is_ok();
        }
        let Ok(mut buffer) = self.surface.try_borrow_mut() else { return false; };
        let Some(surface) = Surface::ensure(&mut buffer, w, h) else { return false; };
        if background.copy(surface.dc, rect(0, 0, w, h), origin.x, origin.y).is_err() { return false; }
        let state = unsafe { SaveDC(surface.dc) };
        if state == 0 { return false; }
        let shifted = unsafe {
            IntersectClipRect(surface.dc, 0, 0, w, h).0 != 0
                && SetViewportOrgEx(surface.dc, -area.left, pose.lift - area.top, None).as_bool()
        };
        if shifted { draw(&DRAWITEMSTRUCT { hDC: surface.dc, ..*item }); }
        if !unsafe { RestoreDC(surface.dc, state) }.as_bool() {
            *buffer = None;
            return false;
        }
        shifted && surface.fade_against(background, source, pose.alpha)
            && (!validate || super::acrylic::alpha_valid() && surface.valid_alpha(rect(0, 0, w, h)))
            && surface.copy(item.hDC, area, 0, 0).is_ok()
    }
}
