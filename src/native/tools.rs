
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{BitBlt, DT_END_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    GM_COMPATIBLE, GetClipBox, GetGraphicsMode, HDC, SIMPLEREGION, SRCCOPY};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::engine::tools::{self, ToolInfo};
use crate::i18n;
use super::paint::{Description, Fonts, Layout, PaintCtx, Scratch, Surface, cached_button_width, contains, draw_managed_base, draw_row_description, draw_row_label, draw_text, rect,
    row_text_bounds, scale, size};
use super::rows::{LabelSlot::Title, RowText};
use super::shell::{RightCols, draw_chip_box, draw_row_button, draw_row_shell, layout_rows, owner_list, populate_list, row_chip, selected_index, set_list_font, track_row_switches};
use super::skin::{self, Canvas, Icon, Theme, color};
use super::{invalidate, send, set_text, show_control};

pub(super) const LIST: u16 = 220;
pub(super) const ROW_CLICK: u32 = WM_APP + 9;
const ROW_HEIGHT: i32 = 80;
const ROW_CACHE_PIXELS: i64 = 180_000;

#[derive(Clone, Copy)]
pub(super) enum ToolOperation { Switch(&'static str, bool), Reset(&'static str) }

impl ToolOperation {
    pub fn id(self) -> &'static str {
        match self { Self::Switch(id, _) | Self::Reset(id) => id }
    }
}

pub(super) struct ToolRow {
    pub info: &'static ToolInfo,
    pub on: bool,
    pub locked: bool,
    detail: String,
}

impl PartialEq for ToolRow {
    fn eq(&self, other: &Self) -> bool {
        self.info.id == other.info.id && self.on == other.on && self.locked == other.locked && self.detail == other.detail
    }
}

impl Eq for ToolRow {}

impl ToolRow {
    pub fn load(admin: bool) -> Vec<Self> {
        tools::TOOLS.iter().map(|info| {
            let state = tools::switch_state(info.id);
            let detail = match state {
                Err(_) => "unavailable".into(),
                Ok(s) if s.mixed => "mixed".into(),
                _ => tools::detail(info.id),
            };
            Self { info, locked: state.is_err() || (info.admin && !admin), on: state.is_ok_and(|s| s.on), detail }
        }).collect()
    }

    pub fn switch_notice(rows: &[Self], id: &str, requested: bool) -> String {
        let Some(row) = rows.iter().find(|r| r.info.id == id && r.detail != "unavailable") else {
            return i18n::get("tools.state.unverified");
        };
        if id == "devmeta" && !requested && row.on {
            return i18n::get("tools.devmeta.retained");
        }
        if row.on != requested || row.detail == "mixed" {
            return i18n::get("tools.state.changed");
        }
        i18n::get(&format!("tools.{id}.{}", if requested { "on" } else { "off" }))
    }

    pub fn operation(&self) -> Option<ToolOperation> {
        if self.locked { return None; }
        let id = self.info.id;
        Some(if self.info.toggle { ToolOperation::Switch(id, !self.on) } else { ToolOperation::Reset(id) })
    }

    fn enabled(&self, busy: Option<&str>) -> bool { !self.locked && busy.is_none() }
}

#[derive(Clone, Copy, PartialEq)]
struct RowPaintKey {
    area: RECT,
    dpi: u32,
    dark: bool,
    on: bool,
    enabled: bool,
}

struct RowImage {
    key: RowPaintKey,
    background: Vec<u32>,
    bitmap: Option<Surface>,
}

fn copy_row_pixels(target: HDC, width: i32, height: i32, source: HDC, area: RECT) -> bool {
    unsafe { BitBlt(target, 0, 0, width, height, Some(source), area.left, area.top, SRCCOPY) }.is_ok()
}

struct Label {
    title: String,
    description: String,
    status: String,
    id: &'static str,
    wrapped: Description,
    image: Scratch<RowImage>,
}

impl Label {
    fn new(row: &ToolRow, previous: Option<Self>) -> Self {
        let id = row.info.id;
        let title = i18n::get(&format!("tools.{id}.title"));
        let description = i18n::get(&format!("tools.{id}.desc"));
        let status = if row.detail == "unavailable" {
            i18n::get("count.unavailable")
        } else if row.detail == "mixed" {
            i18n::get("tools.state.mixed")
        } else if row.locked {
            i18n::get("tools.needadmin")
        } else {
            match id {
                "notify" => i18n::fmt("tools.state.apps", &[&row.detail]),
                "tray" => i18n::fmt("tools.state.icons", &[&row.detail]),
                "telemetry" if row.detail == "limited" => i18n::get("tools.telemetry.limited"),
                _ => String::new(),
            }
        };
        let wrapped = previous.filter(|label| label.id == id && label.description == description)
            .map(|label| label.wrapped.kept()).unwrap_or_default();
        Self { title, description, status, id, wrapped, image: Scratch::default() }
    }

    fn caption(&self, row: &ToolRow) -> String {
        let action = if row.detail == "unavailable" { "count.unavailable" }
            else if row.info.toggle { if row.on { "native.start.on" } else { "native.start.off" } } else { "tools.btn" };
        format!("{}\n{}\n{}\n{}", self.title, self.description, self.status, i18n::get_ref(action))
    }
}

#[test]
fn mixed_and_unavailable_settings_do_not_claim_the_policy_was_removed() {
    let mut row = ToolRow { info: &tools::TOOLS[1], on: true, locked: false, detail: "mixed".into() };
    assert!(matches!(row.operation(), Some(ToolOperation::Switch("devmeta", false))));
    assert_eq!(Label::new(&row, None).status, i18n::get("tools.state.mixed"));
    assert_eq!(ToolRow::switch_notice(std::slice::from_ref(&row), "devmeta", false), i18n::get("tools.devmeta.retained"));
    row.on = false;
    assert_eq!(ToolRow::switch_notice(std::slice::from_ref(&row), "devmeta", false), i18n::get("tools.state.changed"));
    row.detail = "unavailable".into();
    row.locked = true;
    assert!(row.operation().is_none());
    assert_eq!(ToolRow::switch_notice(&[row], "devmeta", false), i18n::get("tools.state.unverified"));
}

#[test]
fn every_tool_has_its_own_text() {
    for info in &tools::TOOLS {
        let mut parts = vec!["title", "desc"];
        if info.toggle { parts.extend(["on", "off"]); }
        for part in parts {
            let key = format!("tools.{}.{part}", info.id);
            assert_ne!(i18n::get(&key), key);
        }
    }
}

fn list_bounds(layout: &Layout) -> RECT {
    super::shell::PageFrame::new(layout, false, false).list
}

fn action_size(toggle: bool) -> (i32, i32) {
    if toggle { (44, 26) } else { (cached_button_width("tools.btn", 32), 32) }
}

fn action_bounds(area: RECT, dpi: u32, toggle: bool) -> RECT {
    let (width, height) = action_size(toggle);
    RightCols::new(area, dpi, 16).centered(width, 0, height)
}

struct RowBounds {
    chip: RECT,
    title: RECT,
    description: RECT,
    status: RECT,
    action: RECT,
}

impl RowBounds {
    fn new(area: RECT, fonts: &Fonts, row: &ToolRow, label: &Label, canvas: Option<&Canvas>) -> Self {
        let dpi = fonts.dpi;
        let px = |n| scale(n, dpi);
        let factor = f64::from(dpi) / 96.0;
        let height = size(area).1;
        let chip = row_chip(area, dpi);
        let action = action_bounds(area, dpi, row.info.toggle);
        let has_status = !label.status.is_empty();
        let state_width = if has_status { px(96) } else { 0 };
        let status = rect(action.left - px(13) - state_width, area.top, state_width, height);
        let left = area.left + px(66);
        let width = ((if has_status { status.left - px(13) } else { status.left }) - left).max(0);
        let occupied = 66 + 16 + 13 + action_size(row.info.toggle).0 + if has_status { 96 + 13 } else { 0 };
        let group_width = f64::from(size(area).0 + px(2));
        let wrap_width = (group_width - f64::from(occupied + 2) * factor).max(0.0) as f32;
        let lines = label.wrapped.lines(fonts, &label.description, width, wrap_width, canvas);
        let (title, description) = row_text_bounds(area, dpi, left, width, lines, 34);
        Self { chip, title, description, status, action }
    }
}

fn hit(index: usize, area: RECT, dpi: u32, x: i32, y: i32) -> u8 {
    u8::from(tools::TOOLS.get(index).is_some_and(|info| contains(action_bounds(area, dpi, info.toggle), x, y)))
}

pub(super) struct ToolsPage {
    pub list: HWND,
    labels: Vec<Label>,
    input: Scratch,
}

impl ToolsPage {
    pub fn new(parent: HWND) -> Result<Self> {
        let list = owner_list(parent, LIST, ROW_CLICK, |_, index, area, dpi, x, y| hit(index, area, dpi, x, y))?;
        track_row_switches(list, 1);
        Ok(Self { list, labels: Vec::new(), input: Scratch::default() })
    }

    pub fn font(&self, fonts: &Fonts) {
        self.clear_row_images();
        set_list_font([self.list], self.list, fonts, ROW_HEIGHT);
    }

    pub fn layout(&self, layout: &Layout) {
        layout_rows(self.list, list_bounds(layout), ROW_HEIGHT, self.labels.len(), layout.dpi);
    }

    pub fn show(&self, active: bool) {
        if !active { self.clear_row_images(); }
        show_control(self.list, active && !self.labels.is_empty());
    }

    pub fn clear_row_images(&self) {
        for label in &self.labels { *label.image.borrow_mut() = None; }
        *self.input.borrow_mut() = None;
    }

    pub fn is_empty(&self) -> bool { self.labels.is_empty() }

    pub fn row_at(&self, index: usize) -> Option<usize> { self.labels.get(index).map(|_| index) }

    pub fn selected(&self) -> Option<usize> { self.row_at(selected_index(self.list)?) }

    pub fn populate(&mut self, rows: &[ToolRow]) {
        let selected = self.selected();
        let offset = super::shell::row_scroll_offset(self.list);
        let top = send(self.list, LB_GETTOPINDEX, 0, 0).max(0) as usize;
        let same_rows = self.labels.len() == rows.len();
        let mut previous = std::mem::take(&mut self.labels).into_iter();
        self.labels = super::motion::preserving_row_motion(same_rows, || populate_list(self.list,
            rows.iter().map(|row| { let l = Label::new(row, previous.next()); let c = l.caption(row); (l, c, None) }),
            |_| selected, |_, _| offset.is_none().then_some(top), false));
        if let Some(offset) = offset { super::shell::set_row_scroll_offset(self.list, offset); }
        set_text(self.list, i18n::get_ref("tools.title"));
    }

    pub fn group_area(&self, layout: &Layout) -> Option<RECT> {
        super::shell::group_bounds(list_bounds(layout), ROW_HEIGHT, self.labels.len(), layout.dpi)
    }

    pub fn draw(&self, ctx: PaintCtx<'_>, group: skin::ListGroup<'_>) {
        group.draw(ctx.dc, self.group_area(ctx.layout), ctx.dpi(), ctx.theme);
        draw_managed_base(ctx, i18n::get_ref("tools.title"), i18n::get_ref("tools.sub"));
    }

    pub fn draw_item(&self, item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, rows: &[ToolRow], busy: Option<&str>, labels: RowText<'_>) {
        let index = item.itemID as usize;
        let Some((label, row)) = self.labels.get(index).zip(rows.get(index)) else { return; };
        let focus = item.itemState.0 & ODS_FOCUS.0 != 0;
        let enabled = row.enabled(busy);
        let key = RowPaintKey { area: item.rcItem, dpi: fonts.dpi, dark: theme.dark, on: row.on, enabled };
        let feedback = labels.hovered() || labels.action_feedback() != (false, false) || super::motion::row_tweening(self.list, index);
        let draw = || draw_row(item.hDC, item.rcItem, fonts, theme, label, row, enabled, focus, labels, index + 1 == self.labels.len());
        let (width, height) = size(key.area);
        let stationary = || !super::shell::row_motion_active(self.list);
        if focus || feedback || !super::acrylic::alpha_valid() || theme.contrast || theme.quiet || !stationary() {
            *label.image.borrow_mut() = None;
            draw();
            return;
        }
        if width <= 0 || height <= 0 || i64::from(width) * i64::from(height) > ROW_CACHE_PIXELS
            || unsafe { GetGraphicsMode(item.hDC) } != GM_COMPATIBLE.0
        {
            draw();
            return;
        }
        let mut clip = RECT::default();
        if unsafe { GetClipBox(item.hDC, &mut clip) } != SIMPLEREGION
            || clip.left > key.area.left || clip.top > key.area.top || clip.right < key.area.right || clip.bottom < key.area.bottom
        {
            draw();
            return;
        }
        let mut entry = label.image.borrow_mut();
        if entry.as_ref().is_none_or(|row| row.key != key) {
            *entry = Some(RowImage { key, background: Vec::new(), bitmap: None });
            draw();
            return;
        }
        let previous = entry.as_mut().unwrap();
        let mut input = self.input.borrow_mut();
        if input.as_ref().is_none_or(|buffer| (buffer.width, buffer.height) != (width, height)) {
            *input = Surface::new(width, height).ok();
        }
        let Some(input) = input.as_mut().filter(|buffer| copy_row_pixels(buffer.dc, width, height, item.hDC, key.area))
        else {
            draw();
            return;
        };
        if let Some(bitmap) = &previous.bitmap {
            let mut matches = false;
            input.write_pixels(|pixels| { matches = pixels == previous.background; });
            if matches {
                if bitmap.copy(item.hDC, key.area, 0, 0).is_ok() { return; }
                if input.copy(item.hDC, key.area, 0, 0).is_err() {
                    super::acrylic::fail();
                    return;
                }
            }
        }
        draw();
        if !super::acrylic::alpha_valid() || !stationary() {
            *entry = None;
            return;
        }
        if previous.bitmap.is_none() { previous.bitmap = Surface::new(width, height).ok(); }
        if previous.bitmap.as_ref().is_some_and(|bitmap| copy_row_pixels(bitmap.dc, width, height, item.hDC, key.area)) {
            input.write_pixels(|pixels| {
                previous.background.clear();
                previous.background.extend_from_slice(pixels);
            });
        } else {
            previous.bitmap = None;
        }
    }

    pub fn repaint(&self) { invalidate(self.list); }
}

fn draw_row(dc: HDC, area: RECT, fonts: &Fonts, theme: Theme, label: &Label, row: &ToolRow,
    enabled: bool, focus: bool, labels: RowText<'_>, last: bool)
{
    let px = |n| scale(n, fonts.dpi);
    let canvas = Canvas::new(dc);
    let b = RowBounds::new(area, fonts, row, label, canvas.as_ref());
    let tint = theme.tint(row.info.tint as usize);
    let description_drawn = if let Some(canvas) = canvas {
        draw_row_shell(&canvas, area, fonts.dpi, theme, focus, labels.hover(), area.left + px(68), last);
        if row.info.toggle {
            skin::draw_switch(&canvas, b.action, fonts.dpi, theme, labels.switch_pose(row.on, enabled));
        }
        draw_chip_box(Some(&canvas), dc, b.chip, fonts.dpi, theme, Icon::named(row.info.icon), tint);
        label.wrapped.draw(dc, canvas, b.description, theme.muted)
    } else {
        draw_chip_box(None, dc, b.chip, fonts.dpi, theme, Icon::named(row.info.icon), tint);
        false
    };
    draw_row_label(dc, b.title, |dc, bounds| labels.draw(Title, dc, &fonts.row_heading, bounds, color(theme.text), &label.title));
    if !description_drawn { draw_row_description(dc, fonts, b.description, color(theme.muted), &label.description); }
    if !label.status.is_empty() {
        draw_text(dc, &fonts.row_status, b.status, color(theme.muted), &label.status, DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
    if !row.info.toggle {
        draw_row_button(dc, b.action, &fonts.button, fonts.dpi, theme, &labels, enabled, i18n::get_ref("tools.btn"));
    }
}
