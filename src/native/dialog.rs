use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT, ScreenToClient};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetCapture, GetFocus, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus,
    VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::i18n;
use super::motion::{self, ModalMotion, ModalPose, Spring, SpringSpec};
use super::paint::{Layout, Surface, contains, fill, rect, scale, scale_half, size};
use super::skin::{self, ButtonPose, Canvas, PRESS_BUTTON, TextLayout, Theme, Tone, color};
use super::{high, invalidate, set_text, with_app};

const SHADE: PCWSTR = w!("WispingModalShade");
const SHADOW_PAD: i32 = 66;
const WHEEL_UNITS: i64 = WHEEL_DELTA as i64;

pub(super) struct Prompt {
    pub title: String,
    pub body: String,
    pub accept: String,
    pub cancel: Option<String>,
    danger: bool,
}

impl Prompt {
    pub fn confirmation(title: String, body: String, accept: &'static str, danger: bool) -> Self {
        Self { title, body, accept: i18n::get(accept), cancel: Some(i18n::get("dialog.cancel")), danger }
    }

    pub fn notice(title: String, body: String) -> Self {
        Self { title, body, accept: i18n::get("dialog.ok"), cancel: None, danger: false }
    }

    pub fn error(body: String) -> Self {
        Self { title: i18n::get("error.title"), body, accept: i18n::get("dialog.ok"), cancel: None, danger: false }
    }
}

pub(super) struct Request<A> {
    pub prompt: Prompt,
    pub action: Option<A>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice { Accept, Cancel }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit { Outside, Panel, Button(Choice) }

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Buttons {
    keyboard_focus: Option<Choice>,
    hover: Option<Choice>,
    down: Option<Hit>,
}

impl Buttons {
    fn point(&mut self, hit: Hit) {
        self.hover = if let Hit::Button(button) = hit { Some(button) } else { None };
    }

    fn press(&mut self, hit: Hit) -> bool {
        self.point(hit);
        self.keyboard_focus = None;
        self.down = (hit != Hit::Panel).then_some(hit);
        self.down.is_some()
    }

    fn release(&mut self, hit: Option<Hit>) -> Option<Choice> {
        let down = self.down.take();
        match hit.filter(|hit| Some(*hit) == down) {
            Some(Hit::Button(button)) => Some(button),
            Some(Hit::Outside) => Some(Choice::Cancel),
            _ => None,
        }
    }

    fn key(&mut self, key: u16, repeat: bool, confirmation: bool) -> Option<Choice> {
        let default = if confirmation { Choice::Cancel } else { Choice::Accept };
        let focus = self.keyboard_focus.unwrap_or(default);
        match key {
            key if key == VK_ESCAPE.0 && !repeat => Some(Choice::Cancel),
            key if (key == VK_RETURN.0 || key == VK_SPACE.0) && !repeat && self.down.is_none() => Some(focus),
            key if key == VK_TAB.0 || key == VK_LEFT.0 || key == VK_RIGHT.0 => {
                let next = if confirmation && !repeat {
                    if focus == Choice::Accept { Choice::Cancel } else { Choice::Accept }
                } else { focus };
                self.keyboard_focus = Some(next);
                None
            }
            _ => None,
        }
    }
}

struct Labels {
    title: TextLayout,
    body: TextLayout,
    accept: TextLayout,
    cancel: Option<TextLayout>,
}

impl Labels {
    fn new(prompt: &Prompt, dpi: u32) -> Option<Self> {
        let px = |n| n * dpi as f32 / 96.0;
        Some(Self {
            title: TextLayout::ui(&prompt.title, px(17.5), 600, true)?,
            body: TextLayout::ui(&prompt.body, px(13.0), 400, false)?,
            accept: TextLayout::ui(&prompt.accept, px(13.0), 600, false)?,
            cancel: match &prompt.cancel {
                Some(label) => Some(TextLayout::ui(label, px(13.0), 600, false)?),
                None => None,
            },
        })
    }
}

#[derive(Clone, Copy)]
struct Button {
    area: RECT,
    label: RECT,
}

impl Button {
    fn draw(self, canvas: &Canvas, text: &TextLayout, theme: Theme, state: Buttons, choice: Choice, danger: bool, dpi: u32, anim: [f32; 3]) -> Option<()> {
        let area = self.area;
        canvas.press_scaled(area, theme, anim[1], PRESS_BUTTON, || self.draw_pressed(canvas, text, theme, state, choice, danger, dpi, anim))
    }

    fn draw_pressed(self, canvas: &Canvas, text: &TextLayout, theme: Theme, state: Buttons, choice: Choice, danger: bool, dpi: u32, anim: [f32; 3]) -> Option<()> {
        let primary = choice == Choice::Accept;
        let hover = state.hover == Some(choice);
        let pressed = state.down == Some(Hit::Button(choice)) && hover;
        let area = self.area;
        let radius = (size(area).1 * 29 + 50) / 100;
        if theme.contrast {
            canvas.rounded(area, radius, theme.card, theme.border);
        } else {
            let tone = if !primary { Tone::Secondary } else if danger { Tone::Danger } else { Tone::Primary };
            let pose = ButtonPose::new(true, hover, pressed, |channel, target, _| match channel {
                0 => anim[0],
                1 => anim[1],
                2 => anim[2],
                _ => target,
            });
            canvas.text_button_pose(area, dpi, theme, tone, pose);
        }
        if state.keyboard_focus == Some(choice) {
            let pad = scale(2, dpi);
            canvas.rounded(rect(area.left + pad, area.top + pad, size(area).0 - 2 * pad, size(area).1 - 2 * pad),
                (radius - pad).max(2), 0, if primary && !theme.contrast { 0xe6ffffff } else { theme.focus });
        }
        let press = if theme.contrast { 0.0 } else { anim[1] };
        let (w, h) = size(area);
        let center = (area.left as f32 + w as f32 * 0.5, area.top as f32 + h as f32 * 0.5);
        let ink = if primary && !theme.contrast { motion::mix_color(0xffffffff, theme.accent, 0.27 * press) } else { motion::mix_color(theme.text, theme.muted, 0.45 * press) };
        text.draw_scaled(canvas, self.label, center, 1.0, ink)
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    panel: RECT,
    viewport: RECT,
    title: RECT,
    body: RECT,
    accept: Button,
    cancel: Option<Button>,
    overflow: i32,
    padding: i32,
}

impl Bounds {
    fn measure(layout: &Layout, text: &Labels) -> Option<Self> {
        let dpi = layout.dpi;
        let px = |n| scale(n, dpi);
        let width = px(384).min(layout.width - scale_half(77, dpi));
        let inset = px(24);
        let button_height = px(37);
        let gap = scale_half(19, dpi);
        let after_text = scale_half(57, dpi);
        let bottom = px(21);
        let padding = px(SHADOW_PAD);
        let inner_width = width - 2 * inset;
        let maximum = layout.height - 3 * inset - after_text - bottom - button_height;
        if inner_width < px(90) || maximum < px(20) { return None; }
        let surface = Surface::new(1, 1).ok()?;
        let canvas = Canvas::new(surface.dc)?;
        let text_heights = |width| {
            let height = |line: &TextLayout| Some(line.measure(&canvas, width as f32)?.1.ceil() as i32);
            Some((height(&text.title)?, height(&text.body)?))
        };
        let (mut title, mut body) = text_heights(inner_width)?;
        let mut text_width = inner_width;
        if title.saturating_add(body).saturating_add(gap) > maximum {
            text_width -= px(10);
            (title, body) = text_heights(text_width)?;
        }
        let text_height = title.saturating_add(body).saturating_add(gap);
        let shown_height = text_height.min(maximum);
        let overflow = text_height - shown_height;
        let left = padding + inset;
        let top = padding + inset;
        let button_top = top + shown_height + after_text;
        let height = button_top - padding + button_height + bottom;
        let label = |text: &TextLayout| {
            let (width, height) = text.measure(&canvas, inner_width as f32)?;
            Some((width.ceil() as i32, height.ceil() as i32))
        };
        let accept_label = label(&text.accept)?;
        let cancel_label = text.cancel.as_ref().and_then(label);
        let accept_w = accept_label.0 + px(35);
        let mut cancel_w = cancel_label.map_or(0, |(w, _)| w + px(35));
        let accept_w = if cancel_label.is_some() && accept_w + cancel_w + gap > inner_width {
            cancel_w = cancel_w.min((inner_width - gap) / 2);
            accept_w.min(inner_width - cancel_w - gap)
        } else { accept_w.min(inner_width) };
        let button = |right, width, (lw, lh): (i32, i32)| {
            let (lw, lh) = (lw.min(width), lh.min(button_height));
            let x = right - width;
            Button { area: rect(x, button_top, width, button_height), label: rect(x + (width - lw) / 2, button_top + (button_height - lh) / 2, lw, lh) }
        };
        let accept = button(left + inner_width, accept_w, accept_label);
        let cancel = cancel_label.map(|label| button(accept.area.left - gap, cancel_w, label));
        Some(Self { panel: rect(padding, padding, width, height), viewport: rect(left, top, inner_width, shown_height),
            title: rect(left, top, text_width, title), body: rect(left, top + title + gap, text_width, body), accept, cancel,
            overflow, padding })
    }

    fn size(self) -> (i32, i32) {
        let (width, height) = size(self.panel);
        (width + 2 * self.padding, height + 2 * self.padding)
    }

    fn paint(self, canvas: &Canvas, text: &Labels, theme: Theme, dpi: u32, state: Buttons, scroll: i32, danger: bool, anim: [[f32; 3]; 2]) -> Option<()> {
        let scroll = scroll.clamp(0, self.overflow);
        canvas.clip(self.viewport, || {
            text.title.draw(canvas, super::motion::translated(self.title, -scroll), theme.text)?;
            text.body.draw(canvas, super::motion::translated(self.body, -scroll), theme.muted)
        })?;
        if let (Some(cancel), Some(label)) = (self.cancel, &text.cancel) {
            cancel.draw(canvas, label, theme, state, Choice::Cancel, false, dpi, anim[1])?;
        }
        self.accept.draw(canvas, &text.accept, theme, state, Choice::Accept, danger, dpi, anim[0])?;
        if self.overflow > 0 {
            let (_, height) = size(self.viewport);
            let thumb = ((i64::from(height) * i64::from(height)) / i64::from(height + self.overflow)) as i32;
            let thumb = thumb.max(scale(18, dpi)).min(height);
            let y = self.viewport.top + ((i64::from(height - thumb) * i64::from(scroll)) / i64::from(self.overflow)) as i32;
            let width = scale(3, dpi);
            canvas.rounded(rect(self.viewport.right - width, y, width, thumb), width / 2, theme.muted, 0);
        }
        Some(())
    }

    fn hit(self, x: i32, y: i32) -> Hit {
        if contains(self.accept.area, x, y) { Hit::Button(Choice::Accept) }
        else if self.cancel.is_some_and(|button| contains(button.area, x, y)) { Hit::Button(Choice::Cancel) }
        else if contains(self.panel, x, y) { Hit::Panel }
        else { Hit::Outside }
    }
}

#[derive(Clone, Copy)]
struct Placement {
    area: RECT,
    alpha: u8,
}

impl Placement {
    fn new(layout: &Layout, (width, height): (i32, i32), pose: ModalPose) -> Self {
        let left = (layout.width - width) / 2;
        let top = ((f64::from(layout.height - height)) / 2.0 + pose.lift * f64::from(layout.dpi) / 96.0).round() as i32;
        Self { area: rect(left, top, width, height), alpha: (pose.fade * 255.0).round() as u8 }
    }

    fn hit(self, bounds: Bounds, x: i32, y: i32) -> Hit {
        if self.alpha == 0 || !contains(self.area, x, y) { return Hit::Outside; }
        bounds.hit(x - self.area.left, y - self.area.top)
    }
}

type Style = (i32, i32, u32, u32, bool, [u32; 4]);

fn style(layout: &Layout, theme: Theme) -> Style {
    (layout.width, layout.height, layout.dpi, theme.night.to_bits(), theme.contrast,
        [theme.card, theme.text, theme.border, theme.focus])
}

struct Picture {
    style: Style,
    text: Labels,
    bounds: Bounds,
    painted: Option<(Buttons, [[u8; 3]; 2], i32, Surface)>,
}

impl Picture {
    fn new(prompt: &Prompt, style: Style, layout: &Layout) -> Option<Self> {
        let text = Labels::new(prompt, style.2)?;
        let bounds = Bounds::measure(layout, &text)?;
        Some(Self { style, text, bounds, painted: None })
    }

    fn repaint(&mut self, buttons: Buttons, anim: [[f32; 3]; 2], levels: [[u8; 3]; 2], scroll: i32, theme: Theme, danger: bool) -> Option<bool> {
        if self.painted.as_ref().is_some_and(|(last, last_levels, offset, _)| *last == buttons && *last_levels == levels && *offset == scroll) {
            return Some(false);
        }
        let (width, height) = self.bounds.size();
        let dpi = self.style.2;
        let surface = Surface::translucent_on(width, height, |surface, matte| {
            surface.write_pixels(|pixels| pixels.fill(matte));
            skin::dialog_shadow(surface.dc, self.bounds.panel, dpi, theme);
            let canvas = Canvas::new(surface.dc)?;
            canvas.modal_panel(self.bounds.panel, dpi, theme, false);
            self.bounds.paint(&canvas, &self.text, theme, dpi, buttons, scroll, danger, anim)
        })?;
        self.painted = Some((buttons, levels, scroll, surface));
        Some(true)
    }

    fn surface(&self) -> Option<&Surface> { Some(&self.painted.as_ref()?.3) }
}

struct Layers {
    parent: HWND,
    shade: HWND,
    card: HWND,
    previous_focus: HWND,
    viewport: Option<(i32, i32)>,
    ink: u32,
    dim: u8,
    placed: Option<Placement>,
}

impl Layers {
    fn new(parent: HWND, title: &str) -> Option<Self> {
        let instance = HINSTANCE(unsafe { GetWindowLongPtrW(parent, GWLP_HINSTANCE) } as *mut _);
        let (shade, card) = unsafe {
            let shade = CreateWindowExW(WS_EX_LAYERED, SHADE, w!(""), WS_CHILD | WS_TABSTOP,
                0, 0, 0, 0, Some(parent), None, Some(instance), None).ok()?;
            let card = CreateWindowExW(WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE, w!("STATIC"), w!(""), WS_CHILD,
                0, 0, 0, 0, Some(parent), None, Some(instance), None);
            let Ok(card) = card else {
                let _ = DestroyWindow(shade);
                return None;
            };
            (shade, card)
        };
        set_text(shade, title);
        let previous_focus = unsafe { GetFocus() };
        let capture = unsafe { GetCapture() };
        if capture == parent || unsafe { IsChild(parent, capture) }.as_bool() {
            unsafe { let _ = ReleaseCapture(); }
        }
        Some(Self { parent, shade, card, previous_focus, viewport: None, ink: 0, dim: 0, placed: None })
    }

    fn shade(&mut self, viewport: (i32, i32), ink: u32, alpha: u8) -> Option<bool> {
        if self.ink != ink {
            unsafe { SetWindowLongPtrW(self.shade, GWLP_USERDATA, color(ink).0 as isize); }
            self.ink = ink;
            invalidate(self.shade);
        }
        let dim = (((ink >> 24) * u32::from(alpha) + 127) / 255).max(1) as u8;
        if self.dim != dim {
            unsafe { SetLayeredWindowAttributes(self.shade, COLORREF(0), dim, LWA_ALPHA) }.ok()?;
            self.dim = dim;
        }
        if self.viewport == Some(viewport) { return Some(false); }
        let first = self.viewport.is_none();
        unsafe {
            SetWindowPos(self.shade, Some(HWND_TOP), 0, 0, viewport.0, viewport.1, SWP_NOACTIVATE | SWP_SHOWWINDOW).ok()?;
            if first && GetActiveWindow() == self.parent {
                let _ = SetFocus(Some(self.shade));
            }
        }
        self.viewport = Some(viewport);
        Some(true)
    }

    fn card(&mut self, picture: &mut Picture, placement: Placement, new_pixels: bool, raised: bool) -> Option<bool> {
        if placement.alpha == 0 { return Some(raised); }
        let old = self.placed;
        let (width, height) = size(placement.area);
        if new_pixels || old.is_none_or(|last| last.alpha != placement.alpha || size(last.area) != (width, height)) {
            let surface = picture.surface()?;
            super::shell::update_layered(self.card, surface, (width, height), placement.alpha)?;
        }
        let top = raised || old.is_none();
        if top || old.is_none_or(|last| last.area != placement.area) {
            let order = if top { Default::default() } else { SWP_NOZORDER };
            unsafe {
                SetWindowPos(self.card, Some(HWND_TOP), placement.area.left, placement.area.top, 0, 0,
                    order | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW).ok()?;
            }
        }
        self.placed = Some(placement);
        Some(top)
    }

    fn hide(&mut self) {
        if self.placed.take().is_some() { unsafe { let _ = ShowWindow(self.card, SW_HIDE); } }
        if self.viewport.take().is_some() { unsafe { let _ = ShowWindow(self.shade, SW_HIDE); } }
    }
}

impl Drop for Layers {
    fn drop(&mut self) {
        unsafe {
            let restore = GetActiveWindow() == self.parent && GetFocus() == self.shade;
            let _ = DestroyWindow(self.card);
            let _ = DestroyWindow(self.shade);
            if restore && IsChild(self.parent, self.previous_focus).as_bool() && IsWindowVisible(self.previous_focus).as_bool()
                && IsWindowEnabled(self.previous_focus).as_bool()
            {
                let _ = SetFocus(Some(self.previous_focus));
            }
        }
    }
}

fn sync_pair(springs: &mut [Spring; 2], targets: [f64; 2], specs: [SpringSpec; 2], now: Instant, animate: bool) {
    for i in 0..2 {
        if !animate || specs[i].ms == 0 {
            if (springs[i].toward() - targets[i]).abs() > 1e-4 || springs[i].active(now).is_some() {
                springs[i] = Spring::settled(now, targets[i]);
            }
        } else if (springs[i].toward() - targets[i]).abs() > 1e-4 {
            springs[i] = springs[i].retarget(now, targets[i], Duration::from_millis(u64::from(specs[i].ms)), f64::from(specs[i].bounce));
        }
    }
}

struct Open<A> {
    request: Request<A>,
    windows: Layers,
    reveal: ModalMotion,
    buttons: Buttons,
    hover_springs: [Spring; 2],
    press_springs: [Spring; 2],
    squeeze_springs: [Spring; 2],
    picture: Option<Picture>,
    scroll: i64,
    tracking: bool,
}

impl<A> Open<A> {
    fn sync_buttons(&mut self, now: Instant, animate: bool) {
        let choices = [Choice::Accept, Choice::Cancel];
        let down = [0, 1].map(|i| self.buttons.down == Some(Hit::Button(choices[i])) && self.buttons.hover == Some(choices[i]));
        let hover = [0, 1].map(|i| if !down[i] && self.buttons.hover == Some(choices[i]) { 1.0 } else { 0.0 });
        let press = [0, 1].map(|i| if down[i] { 1.0 } else { 0.0 });
        let hover_specs = [0, 1].map(|i| if down[i] { SpringSpec::PRESS_IN } else { SpringSpec::INTERACTIVE });
        let press_specs = down.map(SpringSpec::press);
        sync_pair(&mut self.hover_springs, hover, hover_specs, now, animate);
        sync_pair(&mut self.press_springs, press, press_specs, now, animate);
        sync_pair(&mut self.squeeze_springs, press, press_specs, now, animate);
    }

    fn button_anim(&self, now: Instant) -> ([[f32; 3]; 2], [[u8; 3]; 2]) {
        let values = [0, 1].map(|i| [
            self.hover_springs[i].sample_to_rest(now).0.clamp(0.0, 1.0) as f32,
            self.press_springs[i].sample_to_rest(now).0.clamp(0.0, 1.0) as f32,
            self.squeeze_springs[i].sample_to_rest(now).0.clamp(-0.35, 1.0) as f32,
        ]);
        let levels = values.map(|row| [
            motion::level(row[0]),
            motion::level(row[1]),
            motion::level((row[2] + 0.35) / 1.35),
        ]);
        (values, levels)
    }

    fn buttons_moving(&self, now: Instant) -> bool {
        self.hover_springs.iter().chain(&self.press_springs).chain(&self.squeeze_springs)
            .any(|spring| spring.active(now).is_some())
    }

    fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        let (width, height) = self.windows.viewport?;
        if x < 0 || y < 0 || x >= width || y >= height { return None; }
        Some(self.windows.placed.zip(self.picture.as_ref()).map_or(Hit::Panel, |(placed, picture)| placed.hit(picture.bounds, x, y)))
    }

    fn limit(&self) -> i64 {
        self.picture.as_ref().map_or(0, |picture| i64::from(picture.bounds.overflow) * WHEEL_UNITS)
    }

    fn scroll(&mut self, delta: i64) { self.scroll = (self.scroll + delta).clamp(0, self.limit()); }

    fn paint(&mut self, layout: &Layout, theme: Theme, pose: ModalPose, now: Instant, frame: bool) -> Option<bool> {
        let style = style(layout, theme);
        let fresh = self.picture.as_ref().is_none_or(|picture| picture.style != style);
        if fresh { self.picture = Some(Picture::new(&self.request.prompt, style, layout)?); }
        self.scroll = self.scroll.min(self.limit());
        let scroll = (self.scroll / WHEEL_UNITS) as i32;
        let (anim, levels) = self.button_anim(now);
        let picture = self.picture.as_mut()?;
        let changed = picture.repaint(self.buttons, anim, levels, scroll, theme, self.request.prompt.danger)?;
        if !(frame || fresh || changed || self.windows.viewport.is_none()) { return Some(false); }
        let placing = Placement::new(layout, picture.bounds.size(), pose);
        let raised = self.windows.shade((layout.width, layout.height), theme.scrim_ink(), placing.alpha)?;
        self.windows.card(picture, placing, changed, raised)
    }
}

#[derive(Default)]
pub(super) struct Updated {
    pub frames: bool,
    pub raised: bool,
}

pub(super) struct Dialog<A> {
    open: Option<Open<A>>,
}

impl<A> Default for Dialog<A> {
    fn default() -> Self { Self { open: None } }
}

impl<A> Dialog<A> {
    pub fn active(&self) -> bool { self.open.is_some() }

    pub fn start(&mut self, parent: HWND, request: Request<A>, now: Instant) -> Result<(), Request<A>> {
        let Some(windows) = Layers::new(parent, &request.prompt.title) else { return Err(request); };
        let zero = [Spring::settled(now, 0.0); 2];
        self.open = Some(Open { request, windows, reveal: ModalMotion::new(now, 16.0), buttons: Buttons::default(),
            hover_springs: zero, press_springs: zero, squeeze_springs: zero, picture: None, scroll: 0, tracking: false });
        Ok(())
    }

    pub fn present(&mut self, layout: &Layout, theme: Theme, animations: bool, now: Instant, frame: bool) -> Result<Updated, Request<A>> {
        let Some(open) = &mut self.open else { return Ok(Updated::default()); };
        let animate = animations && !theme.contrast;
        let pose = open.reveal.pose(now, animate);
        if open.reveal.closing() && pose.fade <= 0.01 {
            self.open = None;
            return Ok(Updated::default());
        }
        if unsafe { IsIconic(open.windows.parent) }.as_bool() {
            open.windows.hide();
            return Ok(Updated::default());
        }
        open.sync_buttons(now, animate);
        let frames = animate && (open.reveal.moving(now, pose) || open.buttons_moving(now));
        if let Some(raised) = open.paint(layout, theme, pose, now, frame || !frames) {
            Ok(Updated { frames, raised })
        } else {
            let open = self.open.take().unwrap();
            if open.reveal.closing() { Ok(Updated::default()) } else { Err(open.request) }
        }
    }

    pub fn finish(&mut self, choice: Choice, now: Instant) -> Option<A> {
        let open = self.open.as_mut().filter(|open| !open.reveal.closing())?;
        open.buttons.down = None;
        open.reveal.close(now);
        if unsafe { GetCapture() } == open.windows.shade { unsafe { let _ = ReleaseCapture(); } }
        open.request.action.take().filter(|_| choice == Choice::Accept)
    }

    pub fn key(&mut self, key: u16, repeat: bool, dpi: u32) -> Option<Choice> {
        let open = self.open.as_mut().filter(|open| !open.reveal.closing())?;
        let line = scale(24, dpi);
        let page = open.picture.as_ref().map_or(line, |picture| (size(picture.bounds.viewport).1 - line).max(line));
        if let Some((_, d)) = [(VK_DOWN.0, line), (VK_UP.0, -line), (VK_NEXT.0, page), (VK_PRIOR.0, -page)]
            .into_iter().find(|&(code, _)| code == key)
        {
            open.scroll(i64::from(d) * WHEEL_UNITS);
            return None;
        }
        match key {
            key if key == VK_HOME.0 => open.scroll = 0,
            key if key == VK_END.0 => open.scroll = open.limit(),
            _ => return open.buttons.key(key, repeat, open.request.prompt.cancel.is_some()),
        }
        None
    }

    pub fn wheel(&mut self, delta: i16, dpi: u32) {
        if let Some(open) = self.open.as_mut().filter(|open| !open.reveal.closing()) {
            open.scroll(-i64::from(delta) * i64::from(scale(48, dpi)));
        }
    }

    pub fn pointer(&mut self, message: u32, x: i32, y: i32) -> Option<Choice> {
        let open = self.open.as_mut().filter(|open| !open.reveal.closing())?;
        let hit = open.hit(x, y);
        let shade = open.windows.shade;
        match message {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                if hit.is_some_and(|hit| open.buttons.press(hit)) {
                    unsafe { SetCapture(shade); }
                    if unsafe { GetCapture() } != shade { open.buttons.down = None; }
                }
            }
            WM_LBUTTONUP => {
                let choice = open.buttons.release(hit);
                if unsafe { GetCapture() } == shade { unsafe { let _ = ReleaseCapture(); } }
                return choice;
            }
            WM_MOUSEMOVE => {
                open.buttons.point(hit.unwrap_or(Hit::Panel));
                if !open.tracking { open.tracking = super::shell::track_leave(shade); }
            }
            WM_MOUSELEAVE => {
                open.tracking = false;
                open.buttons.hover = None;
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => open.buttons.down = None,
            _ => {}
        }
        None
    }
}

pub(super) fn register(instance: HINSTANCE) {
    let class = WNDCLASSW { lpfnWndProc: Some(shade_proc), hInstance: instance, lpszClassName: SHADE,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(), ..Default::default() };
    unsafe { RegisterClassW(&class); }
}

unsafe extern "system" fn shade_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    super::guard_window(message, || shade_message(hwnd, message, wp, lp))
}

fn shade_message(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut paint) };
            if !dc.is_invalid() {
                fill(dc, paint.rcPaint, COLORREF(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u32));
            }
            unsafe { let _ = EndPaint(hwnd, &paint); }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MOUSEMOVE | WM_MOUSELEAVE | WM_CAPTURECHANGED | WM_CANCELMODE => {
            let (x, y) = super::lp_xy(lp);
            with_app(|app| {
                if let Some(choice) = app.dialog.pointer(message, x, y) { app.finish_dialog(choice); }
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            with_app(|app| app.dialog.wheel(high(wp.0) as i16, app.layout.dpi));
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_ok() && unsafe { ScreenToClient(hwnd, &mut point) }.as_bool()
                && with_app(|app| app.dialog.open.as_ref().filter(|o| !o.reveal.closing())
                    .and_then(|o| o.hit(point.x, point.y)).is_some_and(|h| matches!(h, Hit::Button(_)))) == Some(true)
                && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) }
            {
                unsafe { SetCursor(Some(cursor)); }
                LRESULT(1)
            } else { unsafe { DefWindowProcW(hwnd, message, wp, lp) } }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wp, lp) },
    }
}
