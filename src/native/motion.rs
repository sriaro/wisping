use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow, RDW_ALLCHILDREN, RDW_INVALIDATE, RectVisible, RedrawWindow,
};
use windows::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateWaitableTimerExW, INFINITE,
    SetWaitableTimer, TIMER_MODIFY_STATE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR};

use super::paint::{Layout, Surface, overlaps, rect, scale, size};
use super::Page;

const LEAVE: Duration = Duration::from_millis(90);
const CHANGE: Duration = Duration::from_millis(125);
const FIRST_PAINT: Duration = Duration::from_millis(150);
const ARRIVE: Duration = Duration::from_millis(360);

#[cfg(test)]
pub(super) static STILL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn enabled() -> bool {
    #[cfg(test)]
    if STILL.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    let mut animation = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&mut animation as *mut BOOL).cast()), Default::default());
    }
    animation.as_bool()
}

#[derive(Clone, Copy)]
pub(super) struct Spring {
    since: Instant,
    from: f64,
    velocity: f64,
    toward: f64,
    duration: Duration,
    damping: f64,
    epsilon: f64,
}

impl Spring {
    pub fn new(since: Instant, from: (f64, f64), toward: f64, duration: Duration) -> Self {
        Self { since, from: from.0, velocity: from.1, toward, duration, damping: 1.0, epsilon: 0.001 }
    }

    pub fn settled(since: Instant, value: f64) -> Self {
        Self { since, from: value, velocity: 0.0, toward: value, duration: Duration::from_millis(1), damping: 1.0, epsilon: 0.001 }
    }

    pub fn with_bounce(mut self, bounce: f64) -> Self {
        self.damping = (1.0 - bounce.clamp(0.0, 0.85)).max(0.15);
        self
    }

    pub fn with_epsilon(mut self, epsilon: f64) -> Self {
        self.epsilon = epsilon.max(1e-5);
        self
    }

    pub fn toward(self) -> f64 { self.toward }

    pub fn retarget(self, now: Instant, toward: f64, duration: Duration, bounce: f64) -> Self {
        let state = self.sample_to_rest(now);
        Self::new(now, state, toward, duration).with_bounce(bounce).with_epsilon(self.epsilon)
    }

    fn sample_secs(self, t: f64) -> (f64, f64) {
        let span = self.duration.as_secs_f64().max(0.001);
        let w = std::f64::consts::TAU / span;
        let d0 = self.from - self.toward;
        if self.damping < 1.0 {
            let decay_rate = self.damping * w;
            let wave = w * (1.0 - self.damping * self.damping).sqrt();
            let sw = (self.velocity + decay_rate * d0) / wave;
            let (s, c) = (wave * t).sin_cos();
            let disp = d0 * c + sw * s;
            let e = (-decay_rate * t).exp();
            return (self.toward + e * disp, e * (wave * (sw * c - d0 * s) - decay_rate * disp));
        }
        let corr = self.velocity + w * d0;
        let e = (-w * t).exp();
        (self.toward + (d0 + corr * t) * e, (self.velocity - w * corr * t) * e)
    }

    pub fn sample(self, now: Instant) -> (f64, f64) {
        self.sample_secs(now.saturating_duration_since(self.since).as_secs_f64())
    }

    fn active_secs(self, t: f64) -> Option<(f64, f64)> {
        let span = self.duration.as_secs_f64().max(0.001);
        if t >= 7.0 * span { return None; }
        let (p, v) = self.sample_secs(t);
        ((p - self.toward).abs() >= self.epsilon || v.abs() >= self.epsilon * 12.0).then_some((p, v))
    }

    pub fn active(self, now: Instant) -> Option<(f64, f64)> {
        self.active_secs(now.saturating_duration_since(self.since).as_secs_f64())
    }

    pub(super) fn sample_to_rest(self, now: Instant) -> (f64, f64) { self.active(now).unwrap_or((self.toward, 0.0)) }
    fn pose(self, now: Instant) -> Pose { Pose(self.sample_to_rest(now).0.clamp(0.0, 1.0)) }
}

#[derive(Clone, Copy)]
enum Phase { Leaving { spring: Spring, requested: Instant }, Covered { spring: Spring, changed: Instant }, Arriving(Spring) }

#[derive(Clone, Copy)]
pub(super) struct Pose(f64);

impl Pose {
    pub fn alpha(self) -> u8 { (self.0 * 255.0).round() as u8 }
    pub fn offset(self, dpi: u32) -> i32 { (self.0 * 14.0 * f64::from(dpi) / 96.0).round() as i32 }
}

pub(super) enum Frame { Fade(Pose), Change(Page, Pose), Done }

pub(super) struct Transition {
    target: Page,
    phase: Phase,
}

impl Transition {
    pub fn new(target: Page, now: Instant) -> Self {
        Self { target, phase: Phase::Leaving { spring: Spring::new(now, (0.0, 0.0), 1.0, LEAVE), requested: now } }
    }

    pub fn target(&self) -> Page { self.target }

    fn spring(&self) -> Spring {
        match self.phase { Phase::Leaving { spring, .. } | Phase::Covered { spring, .. } | Phase::Arriving(spring) => spring }
    }

    pub fn request(&mut self, target: Page, current: Page, now: Instant) {
        if self.target == target { return; }
        self.target = target;
        if target == current || matches!(self.phase, Phase::Leaving { .. }) { return; }
        let spring = self.spring();
        let spring = if self.awaiting_paint() { spring } else { Spring::new(now, spring.sample_to_rest(now), 1.0, LEAVE) };
        self.phase = Phase::Leaving { spring, requested: now };
    }

    pub fn revealing(&self) -> bool { matches!(self.phase, Phase::Arriving(_)) }
    pub fn awaiting_paint(&self) -> bool { matches!(self.phase, Phase::Covered { .. }) }

    pub fn presented(&mut self, now: Instant) -> bool {
        if !self.awaiting_paint() { return false; }
        self.phase = Phase::Arriving(Spring::new(now, self.spring().sample_to_rest(now), 0.0, ARRIVE));
        true
    }

    pub fn next(&mut self, now: Instant) -> Frame {
        let spring = self.spring();
        match self.phase {
            Phase::Leaving { requested, .. } if now.saturating_duration_since(requested) >= CHANGE => {
                self.phase = Phase::Covered { spring, changed: now };
                Frame::Change(self.target, spring.pose(now))
            }
            Phase::Covered { changed, .. } if now.saturating_duration_since(changed) >= FIRST_PAINT => {
                self.presented(now);
                Frame::Fade(spring.pose(now))
            }
            Phase::Arriving(_) => {
                let (position, speed) = spring.sample_to_rest(now);
                if position == 0.0 && speed == 0.0 { Frame::Done } else { Frame::Fade(Pose(position.clamp(0.0, 1.0))) }
            }
            _ => Frame::Fade(spring.pose(now)),
        }
    }
}

const MARQUEE_RAMP_S: f64 = 0.36;
const MARQUEE_SETTLE_S: f64 = 0.65;
const MARQUEE_DELAY_S: f64 = 0.34;
const MARQUEE_HOLD_END_S: f64 = 1.05;
const MARQUEE_HOLD_START_S: f64 = 0.95;
const MARQUEE_ROUNDS: f64 = 3.0;

#[derive(Clone, Copy)]
pub(super) struct Marquee {
    since: Instant,
    travel: f64,
    fwd_speed: f64,
    rev_speed: f64,
    home_s: f64,
    phase: i8,
    from: f64,
    velocity: f64,
}

impl Marquee {
    pub fn new(now: Instant, text_width: i32, width: i32, dpi: u32) -> Option<Self> {
        let overflow = text_width - width;
        if dpi == 0 || width <= 0 || i64::from(overflow) * 96 <= i64::from(dpi) { return None; }
        let unit = f64::from(dpi) / 96.0;
        let travel = f64::from(overflow + scale(10, dpi));
        let logical = travel / unit;
        Some(Self {
            since: now,
            travel,
            fwd_speed: 46.0 * unit,
            rev_speed: 64.0 * unit,
            home_s: (logical / 260.0).clamp(0.24, 0.38),
            phase: 0,
            from: 0.0,
            velocity: 0.0,
        })
    }

    fn elapsed(self, now: Instant) -> f64 { now.saturating_duration_since(self.since).as_secs_f64() }

    fn ramp_unit(t: f64, w: f64) -> (f64, f64) {
        if t <= 0.0 { return (0.0, 0.0); }
        let wt = w * t;
        let e = (-wt).exp();
        let inv = 2.0 / w;
        (t - inv + (t + inv) * e, 1.0 - (1.0 + wt) * e)
    }

    fn carriage_leg(start: f64, vel0: f64, to: f64, cruise_s: f64, t: f64) -> (f64, f64) {
        let w = std::f64::consts::TAU / MARQUEE_RAMP_S;
        let cruise_s = cruise_s.max(0.18);
        let v = (to - start) / cruise_s;
        let (p1, v1) = Self::ramp_unit(t, w);
        let (p2, v2) = Self::ramp_unit(t - cruise_s, w);
        let (hp, hv) = if vel0 == 0.0 {
            (0.0, 0.0)
        } else {
            let wt = w * t;
            let e = (-wt).exp();
            (vel0 * t * e, vel0 * (1.0 - wt) * e)
        };
        (start + v * (p1 - p2) + hp, v * (v1 - v2) + hv)
    }

    fn cycle(self, fwd_cruise: f64, fwd_leg: f64, rev_cruise: f64, rev_leg: f64, s: f64) -> (f64, f64) {
        if s < fwd_leg {
            Self::carriage_leg(0.0, 0.0, self.travel, fwd_cruise, s)
        } else if s < fwd_leg + MARQUEE_HOLD_END_S {
            (self.travel, 0.0)
        } else if s < fwd_leg + MARQUEE_HOLD_END_S + rev_leg {
            Self::carriage_leg(self.travel, 0.0, 0.0, rev_cruise, s - fwd_leg - MARQUEE_HOLD_END_S)
        } else {
            (0.0, 0.0)
        }
    }

    fn state(self, now: Instant) -> Option<(f64, f64)> {
        let t = self.elapsed(now);
        if self.phase == 2 {
            let spring = Spring::new(self.since, (self.from, self.velocity), 0.0, Duration::from_secs_f64(self.home_s))
                .with_epsilon(0.04);
            return spring.active_secs(t).map(|(p, v)| (p.max(0.0), v));
        }
        let fwd_cruise = (self.travel / self.fwd_speed).max(0.28);
        let fwd_leg = fwd_cruise + MARQUEE_SETTLE_S;
        let rev_cruise = (self.travel / self.rev_speed).max(0.24);
        let rev_leg = rev_cruise + MARQUEE_SETTLE_S;
        let period = fwd_leg + MARQUEE_HOLD_END_S + rev_leg + MARQUEE_HOLD_START_S;
        if self.phase == 0 {
            if t < MARQUEE_DELAY_S || t - MARQUEE_DELAY_S >= period * MARQUEE_ROUNDS { return None; }
            return Some(self.cycle(fwd_cruise, fwd_leg, rev_cruise, rev_leg, (t - MARQUEE_DELAY_S) % period));
        }
        let first_cruise = ((self.travel - self.from).max(0.0) / self.fwd_speed).max(0.18);
        let first_leg = first_cruise + MARQUEE_SETTLE_S;
        let tail = first_leg + MARQUEE_HOLD_END_S + rev_leg + MARQUEE_HOLD_START_S;
        if t < first_leg {
            let (pos, vel) = Self::carriage_leg(self.from, self.velocity, self.travel, first_cruise, t);
            return Some((pos.clamp(0.0, self.travel), vel));
        }
        if t < first_leg + MARQUEE_HOLD_END_S {
            return Some((self.travel, 0.0));
        }
        if t < first_leg + MARQUEE_HOLD_END_S + rev_leg {
            return Some(Self::carriage_leg(self.travel, 0.0, 0.0, rev_cruise, t - first_leg - MARQUEE_HOLD_END_S));
        }
        if t < tail {
            return Some((0.0, 0.0));
        }
        if t - tail >= period * (MARQUEE_ROUNDS - 1.0) { return None; }
        Some(self.cycle(fwd_cruise, fwd_leg, rev_cruise, rev_leg, (t - tail) % period))
    }

    pub fn offset(self, now: Instant) -> Option<f32> {
        self.state(now).map(|(pos, _)| pos as f32)
    }

    pub fn leave(self, now: Instant) -> Option<Self> {
        let (from, velocity) = self.state(now)?;
        if from <= 0.02 && velocity.abs() <= 0.1 { return None; }
        Some(Self { since: now, phase: 2, from, velocity, ..self })
    }

    pub fn resume(self, now: Instant) -> Self {
        let state = self.state(now);
        let (from, velocity) = state.unwrap_or((0.0, 0.0));
        Self { since: now, phase: i8::from(state.is_some()), from, velocity, ..self }
    }

    pub fn finished(self, now: Instant) -> bool {
        (self.phase != 0 || self.elapsed(now) >= MARQUEE_DELAY_S) && self.offset(now).is_none()
    }
}

#[cfg(test)]
#[test]
fn long_labels_stop_scrolling_under_a_resting_pointer() {
    let start = Instant::now();
    let at = |seconds: f64| start + Duration::from_secs_f64(seconds);
    for (text, width) in [(140, 100), (2000, 100)] {
        let motion = Marquee::new(start, text, width, 96).unwrap();
        assert!(!motion.finished(start) && !motion.finished(at(1.0)) && motion.offset(at(1.0)).is_some());
        let resumed = motion.resume(at(1.0));
        let end = |motion: Marquee| (0..4000).map(|tenth| f64::from(tenth) / 10.0).find(|&seconds| motion.finished(at(seconds)));
        for motion in [motion, resumed] {
            let stop = end(motion).unwrap();
            assert!(stop > 3.0 && motion.offset(at(stop - 0.2)).is_some_and(|offset| offset.abs() < 0.5) && motion.finished(at(stop + 1e6)));
        }
    }
}

pub(super) struct FrameClock {
    timer: Option<OwnedHandle>,
    refresh: Option<(HMONITOR, u32, Instant)>,
    interval: Duration,
    deadline: Option<Instant>,
    armed: bool,
}

impl FrameClock {
    pub fn new() -> Self {
        let access = TIMER_MODIFY_STATE.0 | SYNCHRONIZE.0;
        let timer = unsafe {
            CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, access)
                .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, access))
                .ok().map(|handle| OwnedHandle::from_raw_handle(handle.0))
        };
        Self { timer, refresh: None, interval: Duration::ZERO, deadline: None, armed: false }
    }

    pub fn prepare(&mut self, hwnd: HWND, active: bool, now: Instant) -> (Option<HANDLE>, u32) {
        if !active { return self.schedule(None, now); }
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if self.refresh.is_none_or(|(last, _, checked)| last != monitor || now.saturating_duration_since(checked) >= Duration::from_secs(1)) {
            self.refresh = Some((monitor, refresh_rate(monitor), now));
        }
        self.schedule(self.refresh.map(|(_, hz, _)| hz), now)
    }

    #[expect(clippy::disallowed_methods)]
    fn schedule(&mut self, refresh_hz: Option<u32>, now: Instant) -> (Option<HANDLE>, u32) {
        let handle = self.timer.as_ref().map(|timer| HANDLE(timer.as_raw_handle()));
        let Some(hz) = refresh_hz else {
            if self.armed && let Some(handle) = handle { unsafe { let _ = CancelWaitableTimer(handle); } }
            self.armed = false;
            self.deadline = None;
            self.refresh = None;
            return (None, INFINITE);
        };
        let interval = Duration::from_nanos((1_000_000_000 / u64::from(hz.max(1))).max(1));
        if self.deadline.is_none() || interval != self.interval {
            self.interval = interval;
            self.deadline = Some(now + interval);
            self.armed = false;
        }
        if self.armed { return (handle, INFINITE); }
        let remaining = self.deadline.unwrap().saturating_duration_since(now);
        if let Some(handle) = handle {
            let due = -(remaining.as_nanos().div_ceil(100).max(1) as i64);
            if unsafe { SetWaitableTimer(handle, &due, 0, None, None, false) }.is_ok() {
                self.armed = true;
                return (Some(handle), INFINITE);
            }
        }
        (None, remaining.as_nanos().div_ceil(1_000_000) as u32)
    }

    pub fn fired(&mut self, now: Instant) {
        let Some(deadline) = self.deadline else { return; };
        let next = deadline + self.interval;
        self.deadline = Some(if next > now { next } else { now + self.interval });
        self.armed = false;
    }
}

#[cfg(test)]
#[expect(clippy::disallowed_methods)]
#[test]
fn the_frame_clock_stops_when_nothing_moves() {
    use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::WaitForSingleObject;
    let mut clock = FrameClock::new();
    for _ in 0..3 {
        let mut now = Instant::now();
        assert_eq!(clock.prepare(HWND::default(), false, now), (None, INFINITE));
        for _ in 0..2 {
            let (timer, wait) = clock.prepare(HWND::default(), true, now);
            assert_eq!((unsafe { WaitForSingleObject(timer.unwrap(), 5000) }, wait), (WAIT_OBJECT_0, INFINITE));
            now = Instant::now();
            clock.fired(now);
        }
        let timer = clock.prepare(HWND::default(), true, now).0.unwrap();
        assert_eq!(clock.prepare(HWND::default(), false, now), (None, INFINITE));
        unsafe { WaitForSingleObject(timer, 0); }
        assert_eq!(unsafe { WaitForSingleObject(timer, 100) }, WAIT_TIMEOUT);
    }
}

fn refresh_rate(monitor: HMONITOR) -> u32 {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    unsafe {
        if GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool()
            && EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
            && mode.dmDisplayFrequency > 1
        {
            return mode.dmDisplayFrequency;
        }
    }
    60
}

const THEME_SPRING: Duration = Duration::from_millis(520);

#[derive(Clone, Copy)]
pub(super) struct ThemeFade {
    spring: Spring,
}

impl ThemeFade {
    pub fn new(from: (f64, f64), dark: bool, started: Instant) -> Self {
        Self { spring: Spring::new(started, from, f64::from(u8::from(dark)), THEME_SPRING) }
    }

    pub fn state(self, now: Instant) -> (f64, f64) { self.spring.sample_to_rest(now) }

    pub fn quiet(self, now: Instant) -> bool { self.spring.active(now).is_some() }

    pub fn sample(self, now: Instant) -> f32 { self.spring.sample_to_rest(now).0.clamp(0.0, 1.0) as f32 }
}

pub(super) fn mix_color(from: u32, to: u32, t: f32) -> u32 {
    if from == to || t <= 0.0 { return from; }
    if t >= 1.0 { return to; }
    let c = |color: u32, shift: u32| ((color >> shift) & 255) as f32 / 255.0;
    let d = c(to, 24) - c(from, 24);
    let n = 2.0 * t - 1.0;
    let w = (if n * d == -1.0 { n } else { (n + d) / (1.0 + n * d) } + 1.0) * 0.5;
    let ch = |shift: u32, weight: f32| ((c(to, shift) * weight + c(from, shift) * (1.0 - weight)) * 255.0).round() as u32;
    ch(24, t) << 24 | ch(16, w) << 16 | ch(8, w) << 8 | ch(0, w)
}

#[derive(Clone, Copy)]
pub(super) struct SpringSpec {
    pub ms: u16,
    pub bounce: f32,
    pub land: bool,
}

impl SpringSpec {
    pub const INSTANT: Self = Self::new(0, 0.0);
    pub const PRESS_IN: Self = Self::new(100, 0.0);
    pub const PRESS_OUT: Self = Self { land: true, ..Self::new(280, 0.0) };
    pub const INTERACTIVE: Self = Self::new(220, 0.14);
    pub const SNAPPY: Self = Self::new(265, 0.10);
    pub const SWITCH: Self = Self::new(300, 0.22);
    pub const SMOOTH: Self = Self::new(300, 0.0);
    pub const GENTLE: Self = Self::new(580, 0.06);

    pub const fn new(ms: u16, bounce: f32) -> Self { Self { ms, bounce, land: false } }

    pub const fn press(down: bool) -> Self {
        if down { Self::PRESS_IN } else { Self::PRESS_OUT }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Repaint { Window, Area(HWND, RECT), Row(usize) }

const ROW: u32 = 1 << 31;

#[derive(Clone, Copy)]
struct Tween { hwnd: HWND, channel: u32, spring: Spring, settled: bool, repaint: Repaint, queued: Option<(f32, SpringSpec)> }

impl Tween {
    fn sample(&self, now: Instant) -> Option<f32> {
        if self.settled { return None; }
        self.spring.active(now).map(|(value, _)| value as f32)
    }

    fn value(&self, now: Instant) -> f32 { self.sample(now).unwrap_or(self.spring.toward() as f32) }

    fn retarget(&mut self, now: Instant, target: f32, spec: SpringSpec) {
        self.spring = self.spring.retarget(now, f64::from(target), Duration::from_millis(u64::from(spec.ms)), f64::from(spec.bounce));
        self.settled = self.spring.active(now).is_none();
        self.queued = None;
    }

    fn landing(&self, now: Instant, target: f32) -> bool {
        let toward = self.spring.toward() as f32;
        target < toward && self.value(now) < toward - 0.03
    }

    fn land(&mut self, now: Instant) {
        if let Some((target, spec)) = self.queued && !self.landing(now, target) { self.retarget(now, target, spec); }
    }
}

thread_local! {
    static TWEENS: RefCell<Vec<Tween>> = const { RefCell::new(Vec::new()) };
    static CALM: Cell<bool> = const { Cell::new(false) };
    static PRESERVE_MOTION: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn calm(calm: bool) { CALM.set(calm); }
pub(super) fn is_calm() -> bool { CALM.get() }

pub(super) fn preserving_row_motion<R>(keep: bool, f: impl FnOnce() -> R) -> R {
    struct Guard(bool);
    impl Drop for Guard { fn drop(&mut self) { PRESERVE_MOTION.set(self.0); } }
    let _guard = Guard(PRESERVE_MOTION.replace(PRESERVE_MOTION.get() || keep));
    f()
}

pub(super) fn level(value: f32) -> u8 { (value.clamp(0.0, 1.0) * 255.0).round() as u8 }

pub(super) fn tween(hwnd: HWND, channel: u32, target: f32, spec: SpringSpec) -> f32 {
    tween_with(hwnd, channel, Repaint::Window, target, spec)
}

pub(super) fn tween_area(hwnd: HWND, channel: u32, (parent, area): (HWND, RECT), target: f32, spec: SpringSpec) -> f32 {
    tween_with(hwnd, channel, Repaint::Area(parent, area), target, spec)
}

pub(super) fn seed_area(hwnd: HWND, channel: u32, (parent, area): (HWND, RECT), value: f32) {
    if hwnd.is_invalid() { return; }
    let now = Instant::now();
    TWEENS.with_borrow_mut(|tweens| {
        if !tweens.iter().any(|tween| tween.hwnd == hwnd && tween.channel == channel) {
            tweens.push(Tween { hwnd, channel, spring: Spring::settled(now, f64::from(value)), settled: true, repaint: Repaint::Area(parent, area), queued: None });
        }
    });
}

pub(super) fn tween_row(list: HWND, index: usize, channel: u32, target: f32, spec: SpringSpec) -> f32 {
    tween_with(list, row_channel(index, channel), Repaint::Row(index), target, spec)
}

fn row_channel(index: usize, channel: u32) -> u32 { ROW | (index as u32) << 4 | channel }

fn tween_with(hwnd: HWND, channel: u32, repaint: Repaint, target: f32, spec: SpringSpec) -> f32 {
    if hwnd.is_invalid() { return target; }
    let now = Instant::now();
    let instant = CALM.get() || spec.ms == 0;
    TWEENS.with_borrow_mut(|tweens| {
        let Some(tween) = tweens.iter_mut().find(|tween| tween.hwnd == hwnd && tween.channel == channel) else {
            tweens.push(Tween { hwnd, channel, spring: Spring::settled(now, f64::from(target)), settled: true, repaint, queued: None });
            return target;
        };
        tween.repaint = repaint;
        if tween.queued.is_some_and(|(queued, _)| (queued - target).abs() > 1e-5) { tween.queued = None; }
        if (tween.spring.toward() - f64::from(target)).abs() > 1e-5 {
            if instant {
                tween.spring = Spring::settled(now, f64::from(target));
                tween.settled = true;
                tween.queued = None;
            } else if spec.land && tween.landing(now, target) {
                tween.queued = Some((target, spec));
            } else {
                tween.retarget(now, target, spec);
            }
        }
        tween.land(now);
        tween.value(now)
    })
}

pub(super) fn restart_area(hwnd: HWND, channel: u32, (parent, area): (HWND, RECT), value: f32) {
    if hwnd.is_invalid() { return; }
    let seed = Tween { hwnd, channel, spring: Spring::settled(Instant::now(), f64::from(value)), settled: true, repaint: Repaint::Area(parent, area), queued: None };
    TWEENS.with_borrow_mut(|tweens| match tweens.iter_mut().find(|tween| tween.hwnd == hwnd && tween.channel == channel) {
        Some(tween) => *tween = seed,
        None => tweens.push(seed),
    });
}

#[cfg(test)]
pub(super) fn repaint_area(hwnd: HWND, channel: u32) -> Option<(HWND, RECT)> {
    TWEENS.with_borrow(|tweens| match tweens.iter().find(|tween| tween.hwnd == hwnd && tween.channel == channel)?.repaint {
        Repaint::Area(parent, area) => Some((parent, area)),
        _ => None,
    })
}

pub(super) fn area_settled(hwnd: HWND, channel: u32) -> bool {
    TWEENS.with_borrow(|tweens| tweens.iter().find(|tween| tween.hwnd == hwnd && tween.channel == channel).is_none_or(|tween| tween.settled))
}

pub(super) fn seed_rows(list: HWND, channel: u32, count: usize, value: f32) {
    if list.is_invalid() || CALM.get() { return; }
    let now = Instant::now();
    TWEENS.with_borrow_mut(|tweens| for index in 0..count {
        let channel = row_channel(index, channel);
        let seed = Tween { hwnd: list, channel, spring: Spring::settled(now, f64::from(value)), settled: true, repaint: Repaint::Row(index), queued: None };
        match tweens.iter_mut().find(|tween| tween.hwnd == list && tween.channel == channel) {
            Some(tween) => *tween = seed,
            None => tweens.push(seed),
        }
    });
}

pub(super) fn forget(hwnd: HWND) {
    if PRESERVE_MOTION.get() { return; }
    TWEENS.with_borrow_mut(|tweens| tweens.retain(|tween| tween.hwnd != hwnd));
}

pub(super) fn row_tweening(list: HWND, index: usize) -> bool {
    TWEENS.with_borrow(|tweens| tweens.iter().any(|tween| !tween.settled && tween.hwnd == list
        && tween.channel & ROW != 0 && (tween.channel & !ROW) >> 4 == index as u32))
}

pub(super) fn peek(hwnd: HWND, channel: u32, fallback: f32) -> f32 {
    let now = Instant::now();
    TWEENS.with_borrow(|tweens| tweens.iter().find(|tween| tween.hwnd == hwnd && tween.channel == channel)
        .map_or(fallback, |tween| tween.value(now)))
}

pub(super) fn tweening() -> bool { TWEENS.with_borrow(|tweens| tweens.iter().any(|tween| !tween.settled || tween.queued.is_some())) }

pub(super) fn advance_tweens(now: Instant) {
    let mut dirty = Vec::new();
    TWEENS.with_borrow_mut(|tweens| {
        tweens.retain(|tween| unsafe { IsWindow(Some(tween.hwnd)) }.as_bool());
        for tween in tweens.iter_mut().filter(|tween| !tween.settled || tween.queued.is_some()) {
            tween.land(now);
            if tween.sample(now).is_none() { tween.settled = true; }
            let target = (tween.hwnd, tween.repaint);
            if !dirty.contains(&target) { dirty.push(target); }
        }
    });
    for (hwnd, repaint) in dirty {
        match repaint {
            Repaint::Window => unsafe { let _ = InvalidateRect(Some(hwnd), None, false); },
            Repaint::Area(parent, area) => unsafe { let _ = RedrawWindow(Some(parent), Some(&area), None, RDW_INVALIDATE | RDW_ALLCHILDREN); },
            Repaint::Row(index) => super::shell::invalidate_row(hwnd, index),
        }
    }
}

#[cfg(test)]
#[test]
fn every_animation_comes_to_rest() {
    let start = Instant::now();
    let ends = |name: &str, mut moving: Box<dyn FnMut(Instant) -> bool>| {
        let frames = (0..600).take_while(|&frame| moving(start + Duration::from_millis(16) * frame)).count();
        assert!((2..600).contains(&frames), "{name}: {frames}");
    };
    let mut transition = Transition::new(Page::Clean, start);
    ends("page", Box::new(move |now| !matches!(transition.next(now), Frame::Done)));
    let fade = ThemeFade::new((0.0, 0.0), true, start);
    ends("colours", Box::new(move |now| fade.quiet(now)));
    let mut modal = ModalMotion::new(start, 16.0);
    ends("dialog", Box::new(move |now| modal.moving(now, modal.pose(now, true))));
    modal = ModalMotion::settled(start, 16.0);
    modal.close(start);
    ends("closed dialog", Box::new(move |now| modal.moving(now, modal.pose(now, true))));
    let window = super::idle_tests::hidden_window();
    for spec in [SpringSpec::INTERACTIVE, SpringSpec::SNAPPY, SpringSpec::SWITCH, SpringSpec::SMOOTH, SpringSpec::GENTLE, SpringSpec::PRESS_IN] {
        let mut tween = Tween { hwnd: window.0, channel: 1, spring: Spring::settled(start, 0.0), settled: true, repaint: Repaint::Window, queued: None };
        tween.retarget(start, 1.0, spec);
        tween.queued = Some((0.0, SpringSpec::PRESS_OUT));
        TWEENS.set(vec![tween]);
        ends("control", Box::new(|now| {
            advance_tweens(now);
            tweening()
        }));
        assert_eq!(TWEENS.take()[0].spring.toward(), 0.0);
    }
}

const MODAL_FADE: Duration = Duration::from_millis(220);
const MODAL_LIFT: Duration = Duration::from_millis(340);
const MODAL_CLOSE: Duration = Duration::from_millis(230);

#[derive(Clone, Copy)]
pub(super) struct ModalPose { pub fade: f64, pub lift: f64 }

pub(super) struct ModalMotion {
    closed_lift: f64,
    fade: Spring,
    lift: Spring,
    closing: bool,
}

impl ModalMotion {
    fn build(now: Instant, closed_lift: f64, fade: f64, lift: f64) -> Self {
        Self {
            closed_lift,
            fade: Spring::new(now, (fade, 0.0), 1.0, MODAL_FADE).with_epsilon(0.002),
            lift: Spring::new(now, (lift, 0.0), 0.0, MODAL_LIFT).with_bounce(0.08).with_epsilon(0.20),
            closing: false,
        }
    }

    pub fn new(now: Instant, closed_lift: f64) -> Self { Self::build(now, closed_lift, 0.0, closed_lift) }
    pub fn settled(now: Instant, closed_lift: f64) -> Self { Self::build(now, closed_lift, 1.0, 0.0) }

    pub fn close(&mut self, now: Instant) {
        self.fade = self.fade.retarget(now, 0.0, MODAL_CLOSE, 0.0);
        self.lift = self.lift.retarget(now, self.closed_lift, MODAL_CLOSE, 0.0);
        self.closing = true;
    }

    pub fn pose(&self, now: Instant, animate: bool) -> ModalPose {
        if !animate { return ModalPose { fade: if self.closing { 0.0 } else { 1.0 }, lift: 0.0 }; }
        ModalPose { fade: self.fade.sample_to_rest(now).0.clamp(0.0, 1.0), lift: self.lift.sample_to_rest(now).0 }
    }

    pub fn closing(&self) -> bool { self.closing }

    pub fn moving(&self, now: Instant, pose: ModalPose) -> bool {
        if self.closing { pose.fade > 0.01 } else { self.fade.active(now).is_some() || self.lift.active(now).is_some() }
    }
}

#[derive(Clone, Copy)]
struct PositionedControl { hwnd: HWND, bounds: RECT, visible: bool, offset: i32 }

#[derive(Default)]
struct Slide { offset: i32, controls: Vec<PositionedControl> }

impl Slide {
    fn layout(&mut self, hwnd: HWND, bounds: RECT) -> RECT {
        let Some(c) = self.controls.iter_mut().find(|c| c.hwnd == hwnd) else { return bounds; };
        (c.bounds, c.offset) = (bounds, self.offset);
        translated(bounds, self.offset)
    }

    fn show(&mut self, hwnd: HWND, visible: bool) -> Option<(RECT, RECT)> {
        let c = self.controls.iter_mut().find(|c| c.hwnd == hwnd)?;
        c.visible = visible;
        (visible && c.offset != self.offset).then(|| {
            let old = translated(c.bounds, c.offset);
            c.offset = self.offset;
            (old, translated(c.bounds, self.offset))
        })
    }

    fn moves(&mut self, offset: i32) -> Vec<(HWND, RECT, RECT)> {
        self.offset = offset;
        self.controls.iter_mut().filter_map(|c| (c.visible && c.offset != offset).then(|| {
            let old = translated(c.bounds, c.offset);
            c.offset = offset;
            (c.hwnd, old, translated(c.bounds, offset))
        })).collect()
    }
}

thread_local! { static SLIDE: RefCell<Slide> = const { RefCell::new(Slide { offset: 0, controls: Vec::new() }) }; }

pub(super) fn clear_controls() { SLIDE.with_borrow_mut(|slide| *slide = Slide::default()); }
pub(super) fn track_control(hwnd: HWND, id: u16) {
    if id != 0 && !(super::shell::PAGE_FIRST..=super::shell::CLOSE).contains(&id) {
        SLIDE.with_borrow_mut(|slide| slide.controls.push(PositionedControl { hwnd, bounds: RECT::default(), visible: true, offset: 0 }));
    }
}
pub(super) fn place_control(hwnd: HWND, bounds: RECT) -> RECT { SLIDE.with_borrow_mut(|slide| slide.layout(hwnd, bounds)) }
pub(super) fn show_control(hwnd: HWND, visible: bool) {
    if let Some((old, bounds)) = SLIDE.with_borrow_mut(|slide| slide.show(hwnd, visible)) {
        let _ = move_control(hwnd, bounds);
        if let Ok(parent) = unsafe { GetParent(hwnd) } { super::invalidate_area(parent, old); }
        if visible { super::invalidate(hwnd); }
    }
}
pub(super) fn offset() -> i32 { SLIDE.with_borrow(|slide| slide.offset) }
pub(super) fn is_page_control(hwnd: HWND) -> bool { !hwnd.is_invalid() && SLIDE.with_borrow(|slide| slide.controls.iter().any(|c| c.hwnd == hwnd)) }
pub(super) fn invalidate_page_controls() {
    SLIDE.with_borrow(|slide| for c in &slide.controls { if c.visible { super::invalidate(c.hwnd); } });
}
pub(super) fn control_offset(hwnd: HWND) -> i32 {
    if offset() == 0 { 0 } else { SLIDE.with_borrow(|slide| slide.controls.iter().find(|c| c.hwnd == hwnd).map_or(0, |c| c.offset)) }
}

pub(super) fn set_offset(parent: HWND, offset: i32) -> bool {
    let moves = SLIDE.with_borrow_mut(|slide| slide.moves(offset));
    if moves.is_empty() { return true; }
    let ok = move_together(&moves).is_ok()
        || moves.iter().fold(true, |ok, &(hwnd, _, bounds)| move_control(hwnd, bounds).is_ok() && ok);
    for &(_, old, _) in &moves { super::invalidate_area(parent, old); }
    ok
}

const MOVE_FLAGS: SET_WINDOW_POS_FLAGS = SET_WINDOW_POS_FLAGS(SWP_NOSIZE.0 | SWP_NOZORDER.0 | SWP_NOACTIVATE.0 | SWP_NOREDRAW.0);

const _: () = assert!(MOVE_FLAGS.0 & SWP_NOSENDCHANGING.0 == 0);

#[cfg(test)]
#[test]
fn page_controls_move_together_and_a_refused_move_leaves_nothing_behind() {
    use windows::Win32::System::Threading::{GR_USEROBJECTS, GetCurrentProcess, GetGuiResources};
    let window = super::idle_tests::hidden_window();
    let controls = [400, 401, 402].map(|id| super::child(window.0, id, windows::core::w!("STATIC"), PCWSTR::null(), 0, false).unwrap());
    let moves = |place: i32| controls.map(|control| (control, RECT::default(), rect(place, 2 * place, 0, 0))).to_vec();
    let place = |control: HWND| {
        let mut bounds = RECT::default();
        unsafe { GetWindowRect(control, &mut bounds) }.unwrap();
        (bounds.left, bounds.top)
    };
    let origin = place(controls[0]);
    let used = || unsafe { GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS) };
    for refused in [false, true] {
        if refused { unsafe { DestroyWindow(controls[2]) }.unwrap(); }
        let before = used();
        for round in 1..=500 { assert_eq!(move_together(&moves(round)).is_err(), refused); }
        assert!(used() < before + 100, "{before} {}", used());
        if !refused { assert_eq!(controls.map(place), [(origin.0 + 500, origin.1 + 1000); 3]); }
    }
}

fn move_together(moves: &[(HWND, RECT, RECT)]) -> windows::core::Result<()> {
    unsafe {
        let mut batch = BeginDeferWindowPos(moves.len() as i32)?;
        for &(hwnd, _, bounds) in moves {
            match DeferWindowPos(batch, hwnd, None, bounds.left, bounds.top, 0, 0, MOVE_FLAGS) {
                Ok(next) => batch = next,
                Err(error) => {
                    let _ = EndDeferWindowPos(batch);
                    return Err(error);
                }
            }
        }
        EndDeferWindowPos(batch)
    }
}

fn move_control(hwnd: HWND, bounds: RECT) -> windows::core::Result<()> {
    unsafe { SetWindowPos(hwnd, None, bounds.left, bounds.top, 0, 0, MOVE_FLAGS) }
}

pub(super) fn translated(area: RECT, offset: i32) -> RECT { RECT { top: area.top + offset, bottom: area.bottom + offset, ..area } }

pub(super) fn page_area(layout: &Layout) -> RECT {
    let (left, top) = (scale(super::skin::SIDEBAR_WIDTH + 14, layout.dpi), scale(super::skin::SHEET_TOP + 14, layout.dpi));
    let right_inset = scale(super::skin::SHEET_MARGIN + 14, layout.dpi);
    let bottom_inset = scale(super::skin::SHEET_MARGIN + 5, layout.dpi);
    rect(left, top, (layout.width - right_inset - left).max(0), (layout.height - bottom_inset - top).max(0))
}

pub(super) fn page_painted(dc: HDC, layout: &Layout, damage: RECT) -> bool {
    let content = RECT { bottom: layout.height - scale(20, layout.dpi), ..layout.title };
    let ((width, height), (pw, ph)) = (size(content), size(damage));
    width > 0 && height > 0 && pw > 0 && ph > 0 && overlaps(content, damage) && unsafe { RectVisible(dc, &content) }.as_bool()
}

pub(super) fn blit_page(surface: &Surface, backdrop: &Surface, dc: HDC, damage: RECT, page: RECT, offset: i32) -> windows::core::Result<()> {
    let part = |l, t: i32, r, b| rect(l, t, r - l, b - t);
    let visible = |area: RECT| size(area).0 > 0 && size(area).1 > 0;
    let (x0, x1) = (damage.left.max(page.left), damage.right.min(page.right));
    for area in [part(damage.left, damage.top, damage.right.min(page.left), damage.bottom),
        part(damage.left.max(page.right), damage.top, damage.right, damage.bottom),
        part(x0, damage.top, x1, damage.bottom.min(page.top)),
        part(x0, damage.top.max(page.bottom), x1, damage.bottom)]
    {
        if visible(area) { surface.blit(dc, area)?; }
    }
    let (top, bottom) = (damage.top.max(page.top), damage.bottom.min(page.bottom));
    let (from, to) = ((page.top + offset).max(page.top), (page.bottom + offset).min(page.bottom));
    let moving = part(x0, top.max(from), x1, bottom.min(to));
    for area in [part(x0, top, x1, bottom.min(from)), part(x0, top.max(to), x1, bottom)] {
        if visible(area) { backdrop.blit(dc, area)?; }
    }
    if visible(moving) { surface.copy(dc, moving, moving.left, moving.top - offset)?; }
    Ok(())
}
