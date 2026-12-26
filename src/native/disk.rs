use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{CreatePolygonRgn, DT_CENTER, DT_END_ELLIPSIS, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, HDC, HGDIOBJ, IntersectClipRect, NULLREGION, RectVisible, RestoreDC, SaveDC, SetWindowRgn, WINDING};
use windows::Win32::Graphics::GdiPlus::RectF;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};

use std::cell::RefCell;
use std::sync::{Arc, Weak};
use std::time::Instant;

use super::rows::{LabelSlot::{Secondary, Title}, RowMarquees, RowText};

use crate::{engine::diskmap::{CATS, Tree}, i18n};
use super::model::{Model, View};
use super::motion::{self, Spring, SpringSpec};
use super::paint::{self, Font, Fonts, Layout, PaintCtx, PlacedTile, Surface, alpha, draw_text, from_end, overlaps, rect, scale, scale_half, size, text};
use super::shell::{ButtonState, draw_progress_track, footer_buttons, footer_metrics, footer_status};
use super::skin::{self, Canvas, Icon, PRESS_BUTTON, PRESS_ICON, PressScope, Theme, color, faded_ink, icon};
use super::textmotion;
use super::{BROWSE, DISK_ACTIONS, DISK_FOLDERS, DISK_LOCATIONS, DiskExtras, ROWS, SCAN, TABS, UP};

pub(super) const QUICK_LOCATION: u16 = 121;
pub(super) const OPEN: u16 = 125;
pub(super) const REVEAL: u16 = 126;
pub(super) const OWNER: u16 = 127;
pub(super) const COPIES: u16 = 128;
pub(super) const BACK: u16 = 129;
pub(super) const CRUMB_FIRST: u16 = 130;
pub(super) const CRUMB_LAST: u16 = 133;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bounds {
    title: RECT,
    pub path: RECT,
    pub path_frame: RECT,
    pub browse: RECT,
    pub scan: RECT,
    toolbar: RECT,
    toolbar_sep: RECT,
    pub up: RECT,
    pub folder: RECT,
    pub crumb: RECT,
    pub ancestors: [RECT; 4],
    crumb_seps: [RECT; 4],
    pub quick_band: RECT,
    pub location: RECT,
    pub details: RECT,
    pub detail_labels: [RECT; 2],
    detail_meta: RECT,
    detail_kind: RECT,
    pub open: RECT,
    pub reveal: RECT,
    pub owner: RECT,
    pub copies: RECT,
    pub actions: RECT,
    pub tab_band: RECT,
    pub back: RECT,
    rows_panel: RECT,
    pub rows: RECT,
    pub map_panel: RECT,
    pub map: RECT,
    pub empty: RECT,
    pub legend: RECT,
    legend_items: [RECT; CATS],
    pub footer: RECT,
    pub status: RECT,
    pub progress: RECT,
}

impl Bounds {
    pub fn details_width(layout: &Layout, narrow_details: bool) -> i32 {
        let width = size(layout.title).0;
        if width >= scale(720, layout.dpi) { scale(318, layout.dpi) }
        else if narrow_details { width } else { 0 }
    }

    pub fn new(layout: &Layout, model: &Model, ancestors: usize, editing_path: bool, narrow_details: bool,
        metrics: DetailMetrics) -> Self
    {
        let px = |n| scale(n, layout.dpi);
        let left = layout.title.left;
        let width = size(layout.title).0;
        let right = left + width;
        let title = rect(left, layout.title.top, width, size(layout.title).1);
        let half = |n| scale_half(n, layout.dpi);
        let location_y = layout.title.top + half(89);
        let location = rect(right - px(112), location_y, px(112), px(38));
        let quick_band = rect(left, location_y, location.left - left - px(8), px(38));
        let path_y = quick_band.bottom + px(9);
        let edit_height = if editing_path { px(32) } else { 0 };
        let edit_offset = if editing_path { px(41) } else { 0 };
        let browse = rect(right - px(96), path_y, px(96), edit_height);
        let path_frame = rect(left, path_y, browse.left - left - px(8), edit_height);
        let path = rect(left + px(10), path_y + (edit_height - px(18)) / 2, size(path_frame).0 - px(20), if editing_path { px(18) } else { 0 });
        let crumb_y = layout.title.top + half(184) + edit_offset;
        let toolbar = rect(left, crumb_y, width, px(34));
        let btn_y = toolbar.top + px(4);
        let btn_h = px(26);
        let up = rect(toolbar.left + px(4), btn_y, px(28), btn_h);
        let folder_w = metrics.folder_width.max(px(74));
        let folder = rect(up.right + px(2), btn_y, folder_w, btn_h);
        let toolbar_sep = rect(folder.right + px(6), toolbar.top + px(9), px(1).max(1), px(16));
        let actions = rect(toolbar.right - px(34), btn_y, px(30), btn_h);
        let trail_left = toolbar_sep.right + px(7);
        let trail_right = actions.left - px(8);
        let trail_w = (trail_right - trail_left).max(0);
        let shown = ancestors.min(4);
        let sep_w = px(12);
        let desired_ancestors: i32 = (0..shown).map(|i| metrics.crumb_widths[i].max(px(40))).sum();
        let max_ancestors = (trail_w - px(96) - sep_w * shown as i32).max(0);
        let mut cursor = trail_left;
        let mut ancestor_rects = [RECT::default(); 4];
        let mut crumb_seps = [RECT::default(); 4];
        for i in 0..shown {
            let natural = metrics.crumb_widths[i].max(px(40));
            let w = if desired_ancestors <= max_ancestors {
                natural
            } else {
                ((i64::from(natural) * i64::from(max_ancestors)) / i64::from(desired_ancestors.max(1))) as i32
            }.max(px(32)).min((trail_right - cursor - sep_w).max(0));
            ancestor_rects[i] = rect(cursor, btn_y, w, btn_h);
            cursor += w;
            let sw = sep_w.min((trail_right - cursor).max(0));
            crumb_seps[i] = rect(cursor, btn_y, sw, btn_h);
            cursor += sw;
        }
        let ancestors = ancestor_rects;
        let crumb = rect(cursor, btn_y, (trail_right - cursor).max(0), btn_h);
        let footer_top = from_end(layout.floor(), 74.5, layout.dpi);
        let footer = rect(left, footer_top, width, from_end(layout.floor(), 22.5, layout.dpi) - footer_top);
        let ([scan], scan_inset) = footer_buttons(layout, footer, [metrics.scan_width]);
        let (status, progress) = footer_metrics(layout, footer, scan_inset, 18, 44);
        let body_y = toolbar.bottom + px(11);
        let body_bottom = from_end(layout.floor(), 85.5, layout.dpi);
        let panel_w = Self::details_width(layout, narrow_details);
        let map_w = if panel_w == width { 0 } else { width - panel_w - if panel_w == 0 { 0 } else { px(12) } };
        let panel_x = right - panel_w;
        let map_panel = rect(left, body_y, map_w, if map_w > 0 { from_end(layout.floor(), 114.5, layout.dpi) - body_y } else { 0 });
        let map = rect(left + px(6), body_y + px(6), (map_w - px(12)).max(0), (size(map_panel).1 - px(12)).max(0));
        let empty_height = px(144).min(size(map_panel).1);
        let empty = rect(map_panel.left, map_panel.top + (size(map_panel).1 - empty_height) / 2, map_w, empty_height);
        let legend = rect(left, from_end(layout.floor(), 106.5, layout.dpi), map_w, px(21));
        let mut offset = 0;
        let legend_items = metrics.legend_widths.map(|item_w| {
            let x = legend.left + offset;
            let end = x + item_w;
            offset += item_w + px(6);
            if item_w > 0 && end <= legend.right { rect(x, legend.top, item_w, size(legend).1) }
            else { RECT::default() }
        });
        let selected = model.selection_info.as_ref();
        let details = rect(panel_x, body_y, panel_w, if selected.is_some() { px(158) } else { 0 });
        let inner = panel_x + px(14);
        let width = (panel_w - px(28)).max(0);
        let detail_labels = [rect(inner, body_y + px(14), width, px(20)), rect(inner, body_y + px(39), width, px(17))];
        let detail_meta = rect(inner, body_y + px(61), width, px(17));
        let [detail_kind, owner, copies] = position_badges(inner, body_y + px(84), width, layout.dpi, metrics.badges);
        let actions_y = body_y + px(114);
        let directory = selected.is_some_and(|info| info.directory);
        let pair_width = (width - px(8)).max(0);
        let open_width = if directory { ((pair_width + metrics.action_width_delta + 1) / 2).clamp(0, pair_width) } else { 0 };
        let open = rect(inner, actions_y, open_width, px(30));
        let reveal_x = if directory { open.right + px(8) } else { inner };
        let reveal = rect(reveal_x, actions_y, inner + width - reveal_x, px(30));
        let tab_top = if selected.is_some() { details.bottom + px(10) } else { body_y };
        let tab_band = rect(panel_x, tab_top, panel_w, px(38));
        let back = rect(panel_x, tab_band.bottom + px(10), panel_w, px(26));
        let list_y = if model.list_back().is_some() { back.bottom + px(10) } else { tab_band.bottom + px(10) };
        let room = (body_bottom - list_y).max(0);
        let border = px(2);
        let count = i32::try_from(model.rows.len()).unwrap_or(i32::MAX);
        let panel_height = if panel_w == 0 || count == 0 { 0 } else { room.min(px(52).saturating_mul(count).saturating_add(border)) };
        let rows_panel = rect(panel_x, list_y, panel_w, panel_height);
        let rows_height = if count == 0 { room } else { panel_height };
        let edge = px(1);
        let rows = rect(panel_x + edge, list_y + edge, panel_w - border, rows_height - border);
        Self { title, path, path_frame, browse, scan, toolbar, toolbar_sep, up, folder, crumb, ancestors, crumb_seps, quick_band, location,
            details, detail_labels, detail_meta, detail_kind, open, reveal, owner, copies, actions, tab_band, back, rows_panel, rows, map_panel, map, empty,
            legend, legend_items, footer, status, progress }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct DetailMetrics {
    badges: [i32; 3],
    action_width_delta: i32,
    scan_width: i32,
    folder_width: i32,
    crumb_widths: [i32; 4],
    legend_widths: [i32; CATS],
}

impl DetailMetrics {
    pub fn measure(width: i32, model: &Model, crumbs: &[(u32, String)], fonts: &Fonts, busy: bool) -> Self {
        let px = |n| scale(n, fonts.dpi);
        let action = Font::new(104, 600);
        let padding = if busy { 35 } else { 56 };
        let scan_width = padding + action.logical_width(scan_label(model, busy));
        let folder_width = (px(10) + px(13) + px(6) + fonts.caption.text_width(i18n::get_ref("native.disk.folders")) + px(22)).clamp(px(74), px(148));
        let crumb_widths = std::array::from_fn(|index| {
            crumbs.get(index).map_or(0, |(_, label)| fonts.subtitle.text_width(label) + px(14))
        });
        let mut metrics = Self { scan_width, folder_width, crumb_widths, ..Self::default() };
        for ((_, label), slot) in model.legend.iter().zip(&mut metrics.legend_widths) {
            *slot = fonts.small.text_width(label) + px(28);
        }
        if width == 0 { return metrics; }
        if let Some(selected) = &model.selection_info {
            let labels = [selected.kind.as_str(), &selected.owner, &selected.copies];
            Self {
                badges: std::array::from_fn(|index| {
                    let label = labels[index];
                    if label.is_empty() { 0 } else { fonts.badge.text_width(label) + px(if index == 0 { 16 } else { 20 }) }
                }),
                action_width_delta: if selected.directory { fonts.caption.text_width(i18n::get_ref("disk.open"))
                    - fonts.caption.text_width(i18n::get_ref("disk.reveal")) } else { 0 },
                ..metrics
            }
        } else {
            metrics
        }
    }
}

fn position_badges(left: i32, top: i32, width: i32, dpi: u32, natural: [i32; 3]) -> [RECT; 3] {
    let px = |n| scale(n, dpi);
    let count = natural.iter().filter(|&&width| width > 0).count() as i32;
    let available = (width - px(6) * (count - 1).max(0)).max(0);
    let desired = natural.iter().sum::<i32>();
    let minimum = natural.map(|width| width.min(px(54)));
    let floor = minimum.iter().sum::<i32>();
    let mut spent = 0_i32;
    let mut cursor = left;
    let mut through = 0_i32;
    std::array::from_fn(|index| {
        let size = natural[index];
        if size == 0 { return rect(cursor, top, 0, 0); }
        let width = if desired <= available { size } else {
            let room = (available - floor).max(0);
            let (weight, weight_sum) = if floor > available { (minimum[index], floor) }
                else { (size - minimum[index], desired - floor) };
            through += weight;
            let total = i64::from(through) * i64::from(if floor > available { available } else { room }) / i64::from(weight_sum.max(1));
            let width = total as i32 - spent;
            spent = total as i32;
            width + if floor <= available { minimum[index] } else { 0 }
        };
        let badge = rect(cursor, top, width, px(20));
        cursor += width + px(6);
        badge
    })
}

fn scan_label(model: &Model, busy: bool) -> &'static str {
    i18n::get_ref(if busy { "dialog.cancel" } else if model.tree().is_some() { "disk.rescan" } else { "disk.scan" })
}

pub(super) fn clip_rows(hwnd: HWND, area: RECT, dpi: u32) {
    let (width, height) = size(area);
    let region = (width > 0 && height > 0)
        .then(|| unsafe { CreatePolygonRgn(&skin::g2_outline(width, height, scale(15, dpi) as f32), WINDING) })
        .filter(|r| !r.is_invalid());
    unsafe {
        if let Some(region) = region {
            if SetWindowRgn(hwnd, Some(region), false) != 0 { return; }
            let _ = DeleteObject(HGDIOBJ(region.0));
        }
        let _ = SetWindowRgn(hwnd, None, false);
    }
}

#[derive(Default)]
pub(super) struct TilePress {
    down: Option<(usize, bool)>,
    previous: Option<usize>,
}

impl TilePress {
    pub fn begin(&mut self, tile: Option<usize>, double: bool) -> bool {
        self.down = tile.map(|index| (index, double && self.previous == Some(index)));
        if tile.is_none() { self.previous = None; }
        self.down.is_some()
    }

    pub fn held_at(&self, tile: Option<usize>) -> Option<usize> {
        self.down.map(|(index, _)| index).filter(|&index| tile == Some(index))
    }

    pub fn finish(&mut self, tile: Option<usize>) -> (bool, Option<(usize, bool)>) {
        let Some(down) = self.down.take() else { return (false, None); };
        let click = (tile == Some(down.0)).then_some(down);
        self.previous = click.map(|(index, _)| index);
        (true, click)
    }

    pub fn cancel(&mut self) -> bool {
        if self.down.take().is_none() { return false; }
        self.previous = None;
        true
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TileFocus {
    pub hot: Option<usize>,
    pub pressed: Option<usize>,
    pub selected: Option<usize>,
}

impl TileFocus {
    fn indices(self) -> [Option<usize>; 3] { [self.hot, self.pressed, self.selected] }
}

#[derive(Clone, Copy)]
struct TilePose {
    inset: f32,
    opacity: f32,
    stroke: f32,
    hot: f32,
    selected: f32,
}

impl TilePose {
    fn normal(tile: &PlacedTile) -> Self {
        let opacity = if tile.nested || tile.node.is_none() { 0.14 } else if tile.aggregate { 0.28 } else { 0.86 };
        Self { opacity, inset: 1.5, stroke: if tile.nested { 1.0 } else { 0.0 }, hot: 0.0, selected: 0.0 }
    }

    fn focused(tile: &PlacedTile, (hot, press, selected): (f32, f32, f32), dpi: u32) -> Self {
        let mut pose = Self::normal(tile);
        let h = hot.clamp(0.0, 1.0);
        let p = press.clamp(0.0, 1.0);
        let s = selected.clamp(0.0, 1.0);
        if tile.nested || tile.node.is_none() {
            pose.opacity = 0.14 + 0.07 * h + 0.09 * s + 0.06 * p;
        } else if !tile.aggregate {
            pose.opacity = (0.86 + 0.09 * h.max(s) + 0.05 * p).min(1.0);
        }
        let (w, h_px) = size(tile.cell);
        let base = 1.5 - 0.9 * s - 0.35 * h * (1.0 - s);
        let press_depth = (w.min(h_px) as f32 * 0.06 * 96.0 / dpi as f32).clamp(2.5, 5.5);
        pose.inset = base + (press_depth - base) * p;
        let rest_stroke: f32 = if tile.nested { 1.0 } else { 0.0 };
        pose.stroke = rest_stroke + (1.25 - rest_stroke).max(0.0) * h + (2.5 - rest_stroke) * s;
        pose.hot = h;
        pose.selected = s;
        pose
    }
}

#[derive(Clone, Copy)]
struct TileAnim {
    index: usize,
    hot: Spring,
    press: Spring,
    selected: Spring,
    was_active: bool,
}

impl TileAnim {
    fn any_active(&self, now: Instant) -> bool {
        self.hot.active(now).is_some() || self.press.active(now).is_some() || self.selected.active(now).is_some()
    }
}

#[derive(Clone, Default)]
pub(super) struct TileFeedback {
    focus: TileFocus,
    anims: Vec<TileAnim>,
    moving: bool,
}

impl TileFeedback {
    pub fn focus(&self) -> TileFocus { self.focus }
    pub fn active(&self) -> bool { self.moving }

    pub fn settle(&mut self) {
        let now = Instant::now();
        for anim in &mut self.anims {
            for spring in [&mut anim.hot, &mut anim.press, &mut anim.selected] { *spring = Spring::settled(now, spring.toward()); }
            anim.was_active = false;
        }
        self.moving = false;
    }

    pub fn set(&mut self, focus: TileFocus, tiles: &[PlacedTile], dpi: u32, animate: bool, mut redraw: impl FnMut(RECT)) {
        if focus == self.focus { return; }
        let old = self.focus;
        self.focus = focus;
        let now = Instant::now();
        let mut touched = Vec::with_capacity(8);
        let mut push_unique = |index: usize| { if !touched.contains(&index) { touched.push(index); } };
        for index in old.indices().into_iter().chain(focus.indices()).flatten() { push_unique(index); }
        for anim in &self.anims { push_unique(anim.index); }
        let mut damaged = Vec::new();
        for index in touched {
            let is_hot = focus.hot == Some(index);
            let is_pressed = focus.pressed == Some(index);
            let is_selected = focus.selected == Some(index);
            let (th, tp, ts) = (f64::from(is_hot), f64::from(is_pressed), f64::from(is_selected));
            let retarget = |spring: &mut Spring, target: f64, spec: SpringSpec| -> bool {
                if (spring.toward() - target).abs() < 0.001 { return false; }
                *spring = if animate && spec.ms > 0 {
                    spring.retarget(now, target, std::time::Duration::from_millis(u64::from(spec.ms)), f64::from(spec.bounce))
                } else {
                    Spring::settled(now, target)
                };
                true
            };
            if let Some(anim) = self.anims.iter_mut().find(|a| a.index == index) {
                let mut changed = false;
                changed |= retarget(&mut anim.hot, th, SpringSpec::INTERACTIVE);
                changed |= retarget(&mut anim.press, tp, SpringSpec::press(is_pressed));
                changed |= retarget(&mut anim.selected, ts, SpringSpec::SNAPPY);
                if changed {
                    anim.was_active = anim.any_active(now);
                    damaged.push(index);
                }
            } else if is_hot || is_pressed || is_selected {
                let start = |target: f64, spec: SpringSpec| {
                    if animate && target > 0.001 && spec.ms > 0 {
                        Spring::new(now, (0.0, 0.0), target, std::time::Duration::from_millis(u64::from(spec.ms)))
                            .with_bounce(f64::from(spec.bounce))
                    } else {
                        Spring::settled(now, target)
                    }
                };
                let mut anim = TileAnim {
                    index,
                    hot: start(th, SpringSpec::INTERACTIVE),
                    press: start(tp, SpringSpec::press(is_pressed)),
                    selected: start(ts, SpringSpec::SNAPPY),
                    was_active: false,
                };
                anim.was_active = anim.any_active(now);
                self.anims.push(anim);
                damaged.push(index);
            }
        }
        self.anims.retain(|anim| anim.was_active || anim.hot.toward() > 0.001 || anim.press.toward() > 0.001 || anim.selected.toward() > 0.001);
        self.moving = self.anims.iter().any(|anim| anim.was_active);
        for index in damaged {
            if let Some(tile) = tiles.get(index) {
                tile_damage(tile, dpi, &mut redraw);
            }
        }
    }

    pub fn advance(&mut self, now: Instant, tiles: &[PlacedTile], dpi: u32, mut redraw: impl FnMut(RECT)) -> bool {
        let mut moving = false;
        for anim in &mut self.anims {
            let now_active = anim.any_active(now);
            if now_active || anim.was_active {
                if let Some(tile) = tiles.get(anim.index) {
                    tile_damage(tile, dpi, &mut redraw);
                }
                anim.was_active = now_active;
            }
            moving |= now_active;
        }
        self.anims.retain(|anim| anim.was_active || anim.hot.toward() > 0.001 || anim.press.toward() > 0.001 || anim.selected.toward() > 0.001);
        self.moving = moving;
        moving
    }

    fn sample(&self, index: usize, now: Instant) -> (f32, f32, f32) {
        self.anims.iter().find(|a| a.index == index).map_or_else(
            || (f32::from(self.focus.hot == Some(index)), f32::from(self.focus.pressed == Some(index)), f32::from(self.focus.selected == Some(index))),
            |a| (a.hot.sample_to_rest(now).0 as f32, a.press.sample_to_rest(now).0 as f32, a.selected.sample_to_rest(now).0 as f32),
        )
    }
}

fn tile_damage(tile: &PlacedTile, dpi: u32, mut redraw: impl FnMut(RECT)) {
    if tile.nested {
        for area in paint::outline(tile.cell, scale(26, dpi)) {
            let (width, height) = size(area);
            if width > 0 && height > 0 { redraw(area); }
        }
    } else {
        redraw(tile.cell);
    }
}

struct MapLayoutKey {
    tree: Option<Weak<Tree>>,
    current: u32,
    map: RECT,
    panel: RECT,
    dpi: u32,
}

impl MapLayoutKey {
    fn same_surface(&self, other: &Self) -> bool {
        self.map == other.map && self.panel == other.panel && self.dpi == other.dpi
    }

    fn same_directory(&self, other: &Self) -> bool {
        self.current == other.current && match (&self.tree, &other.tree) {
            (Some(a), Some(b)) => a.ptr_eq(b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl PartialEq for MapLayoutKey {
    fn eq(&self, other: &Self) -> bool { self.same_directory(other) && self.same_surface(other) }
}

#[derive(Default)]
pub(super) struct MapCache {
    layout: Option<MapLayoutKey>,
    layout_dirty: bool,
    layer: Option<MapLayer>,
    dirty: bool,
}

impl MapCache {
    pub fn reflow(&mut self, model: &Model, map: RECT, panel: RECT, dpi: u32, tiles: &mut Vec<PlacedTile>) -> bool {
        let layout = MapLayoutKey {
            tree: model.tree().map(Arc::downgrade), current: model.current(), map, panel, dpi,
        };
        let layout_dirty = std::mem::take(&mut self.layout_dirty);
        if !layout_dirty && self.layout.as_ref() == Some(&layout) { return false; }
        let fresh = layout.tree.is_some() && self.layout.as_ref().is_none_or(|before| !before.same_directory(&layout));
        let placed = paint::place(model, map, dpi);
        let same_tiles = !layout_dirty
            && self.layout.as_ref().is_some_and(|before| before.same_surface(&layout))
            && tiles.len() == placed.len()
            && tiles.iter().zip(&placed).all(|(a, b)| {
                a.name == b.name && a.amount == b.amount && a.nested == b.nested
                    && a.cell == b.cell && a.bounds == b.bounds && a.color == b.color && a.aggregate == b.aggregate
            });
        if !same_tiles { self.invalidate(); }
        *tiles = placed;
        self.layout = Some(layout);
        fresh
    }

    pub fn tile_at(&self, tiles: &[PlacedTile], x: i32, y: i32) -> Option<usize> {
        tiles.iter().rposition(|tile| tile.node.is_some() && paint::contains(tile.cell, x, y))
    }

    pub fn overlay<'a>(&'a self, feedback: &'a TileFeedback) -> Option<(&'a MapLayer, &'a TileFeedback)> {
        Some((self.layer()?, feedback))
    }

    pub fn invalidate_layout(&mut self) {
        self.layout_dirty = true;
        self.invalidate();
    }

    pub fn invalidate(&mut self) { self.dirty = true; }

    pub fn release(&mut self) {
        self.layer = None;
        self.invalidate();
    }

    pub fn prepare(&mut self, bounds: &Bounds, backdrop: &Surface, fonts: &Fonts, tiles: &[PlacedTile], theme: Theme) -> bool {
        if !std::mem::take(&mut self.dirty) && self.layer.is_some() { return false; }
        self.layer = map_layer(bounds, backdrop, fonts, tiles, theme, self.layer.take());
        self.layer.is_some()
    }

    pub fn layer(&self) -> Option<&MapLayer> {
        if self.dirty { None } else { self.layer.as_ref() }
    }
}

pub(super) struct MapLayer {
    panel: skin::BackdropLayer,
    tiles: Option<skin::BackdropLayer>,
}

fn map_layer(bounds: &Bounds, backdrop: &Surface, fonts: &Fonts, tiles: &[PlacedTile],
    theme: Theme, previous: Option<MapLayer>) -> Option<MapLayer>
{
    let (previous_panel, previous_tiles) = previous.map_or((None, None), |map| (Some(map.panel), map.tiles));
    let panel = skin::BackdropLayer::new(backdrop, bounds.map_panel, 0, previous_panel, |surface, origin| {
        draw_map_panel(surface.dc, fonts, bounds.map_panel, theme, origin);
    })?;
    let drawn = if tiles.is_empty() { None } else {
        Some(panel.painted_copy(previous_tiles, |dc, origin| {
            draw_tiles(dc, fonts, bounds.map, tiles, theme, Some(origin), bounds.map, None)
        })?)
    };
    Some(MapLayer { panel, tiles: drawn })
}

fn map_damage(a: RECT, b: RECT) -> RECT {
    RECT { left: a.left.max(b.left), top: a.top.max(b.top), right: a.right.min(b.right), bottom: a.bottom.min(b.bottom) }
}

impl MapLayer {
    fn draw(&self, dc: HDC) -> bool { self.tiles.as_ref().unwrap_or(&self.panel).draw(dc) }

    fn draw_reveal(&self, dc: HDC, area: RECT, alpha: u8, scratch: &mut Option<Surface>) -> bool {
        let Some(tiles) = &self.tiles else { return false; };
        self.panel.mix_region(tiles, dc, area, alpha, scratch)
    }

    fn draw_feedback(&self, dc: HDC, fonts: &Fonts, map: RECT, tiles: &[PlacedTile], damage: RECT, theme: Theme, feedback: &TileFeedback) {
        let mut indices = Vec::with_capacity(feedback.anims.len() + 3);
        for index in feedback.anims.iter().map(|anim| anim.index).chain(feedback.focus.indices().into_iter().flatten()) {
            if !indices.contains(&index) { indices.push(index); }
        }
        let mut areas = Vec::new();
        for index in indices {
            if let Some(tile) = tiles.get(index) && overlaps(tile.cell, damage) {
                tile_damage(tile, fonts.dpi, |region| {
                    if overlaps(region, damage) { areas.push(map_damage(region, damage)); }
                });
            }
        }
        let fallback = if self.tiles.is_none() && !tiles.is_empty() && overlaps(map, damage) {
            self.panel.painted_copy(None, |dc, origin| {
                draw_tiles(dc, fonts, map, tiles, theme, Some(origin), map, None)
            })
        } else { None };
        if let Some(layer) = &fallback { layer.copy_region(dc, map_damage(map, damage)); }
        let stable = self.tiles.as_ref().or(fallback.as_ref());
        let now = Instant::now();
        let draw = |area| {
            self.panel.copy_region(dc, area) && draw_tiles(dc, fonts, map, tiles, theme, None, area, Some((feedback, now)))
                || stable.is_some_and(|layer| layer.copy_region(dc, area))
        };
        for area in areas {
            let saved = unsafe { SaveDC(dc) };
            if saved == 0 { continue; }
            if unsafe { IntersectClipRect(dc, area.left, area.top, area.right, area.bottom) }.0 > NULLREGION.0 { draw(area); }
            unsafe { let _ = RestoreDC(dc, saved); }
        }
    }
}

fn draw_map_panel(dc: HDC, fonts: &Fonts, panel: RECT, theme: Theme, origin: (i32, i32)) {
    let panel = rect(panel.left - origin.0, panel.top - origin.1, size(panel).0, size(panel).1);
    if let Some(canvas) = Canvas::new(dc) {
        let _ = canvas.clip(panel, || {
            if theme.contrast { canvas.rounded(panel, scale(16, fonts.dpi), theme.card, theme.border); }
            else { canvas.panel(panel, 16.0, fonts.dpi, theme.card, theme.border); }
            Some(())
        });
    }
}

fn draw_tiles(dc: HDC, fonts: &Fonts, map: RECT, tiles: &[PlacedTile], theme: Theme, layer_origin: Option<(i32, i32)>,
    damage: RECT, effect: Option<(&TileFeedback, Instant)>) -> bool
{
    let origin = layer_origin.unwrap_or_default();
    let factor = fonts.dpi as f32 / 96.0;
    let px = |n| scale(n, fonts.dpi);
    let area_for = |index, tile: &PlacedTile| {
        let pose = effect.map_or_else(
            || TilePose::normal(tile),
            |(effect, now)| TilePose::focused(tile, effect.sample(index, now), fonts.dpi),
        );
        let inset = pose.inset * factor;
        let (w,h) = size(tile.cell);
        let area = RectF { X: (tile.cell.left-origin.0) as f32 + inset, Y: (tile.cell.top-origin.1) as f32 + inset,
            Width: (w as f32 - 2.0 * inset).max(1.0), Height: (h as f32 - 2.0 * inset).max(1.0) };
        (area, pose)
    };
    let visible = || tiles.iter().enumerate().filter(|(_, tile)| overlaps(tile.cell, damage));
    let canvas = Canvas::new(dc);
    let mut painted = canvas.is_some();
    if let Some(canvas) = canvas {
        for (index, tile) in visible() {
            let (bounds, pose) = area_for(index, tile);
            let side = bounds.Width.min(bounds.Height);
            let corner = (tile.cell.left <= map.left + 1 || tile.cell.right >= map.right - 1)
                && (tile.cell.top <= map.top + 1 || tile.cell.bottom >= map.bottom - 1);
            let radius = if corner && side >= 56.0 * factor { 13.0 * factor } else { (8.0 * factor).min(side * 0.25) };
            let tint = theme.tint(tile.color);
            let ink = (pose.opacity * 255.0).round() as u32;
            let (from, to) = if theme.contrast { (theme.card, theme.card) }
                else { (alpha(lighter(tint), ink), alpha(tint, ink)) };
            let rest_edge = if tile.nested { alpha(tint, 95) } else { 0 };
            let hot_edge = if tile.nested { alpha(tint, 155) } else { alpha(0xffffffff, 150) };
            let hover_edge = motion::mix_color(rest_edge, hot_edge, pose.hot);
            let edge = if theme.contrast { theme.text } else { motion::mix_color(hover_edge, theme.text, pose.selected) };
            let stroke = if theme.contrast { pose.stroke.max(1.0) } else { pose.stroke };
            painted &= canvas.tile(bounds, radius, from, to, edge, stroke * factor);
        }
    }
    let label_visible = |area: RECT| effect.is_none() || unsafe { RectVisible(dc, &area) }.as_bool();
    for (index, tile) in visible() {
        let (bounds, _) = area_for(index, tile);
        let h = bounds.Height;
        if bounds.Width > 66.0 * factor && h > if tile.nested { 20.0 * factor } else { 32.0 * factor } {
            let label = rect(bounds.X.round() as i32 + px(8), bounds.Y.round() as i32 + px(if tile.nested {4} else {8}),
                bounds.Width.floor() as i32 - px(16), px(16));
            let ink = if tile.nested || theme.contrast { theme.text } else if tile.aggregate { theme.muted } else { theme.tile_ink(tile.color) };
            if tile.nested {
                if label_visible(label) {
                    let used = fonts.caption.text_width(&tile.name) + px(8);
                    text(dc, &fonts.caption, label, color(ink), &tile.name);
                    let amount = rect(label.left + used, label.top, size(label).0 - used, size(label).1);
                    if fonts.subtitle.text_width(&tile.amount) <= size(amount).0 { text(dc, &fonts.subtitle, amount, color(ink), &tile.amount); }
                }
            } else {
                if label_visible(label) { text(dc, &fonts.caption, label, color(ink), &tile.name); }
                let amount = rect(label.left, label.bottom, size(label).0, px(15));
                if h > 52.0 * factor && label_visible(amount) {
                    text(dc, &fonts.subtitle, amount, color(ink), &tile.amount);
                }
            }
        }
    }
    painted
}

pub(super) fn draw_base(ctx: PaintCtx<'_>, b: &Bounds, model: &Model, tiles: &[PlacedTile], cached: Option<&MapLayer>) {
    let (dc, fonts, layout, theme) = (ctx.dc, ctx.fonts, ctx.layout, ctx.theme);
    let px = |n| scale(n, layout.dpi);
    let unit = layout.dpi as f32 / 96.0;
    if size(b.map_panel).0 > 0 && cached.is_none_or(|cache| !cache.draw(dc)) {
        draw_map_panel(dc, fonts, b.map_panel, theme, (0, 0));
        draw_tiles(dc, fonts, b.map, tiles, theme, None, b.map, None);
    }
    let has_details = size(b.details).0 > 0 && size(b.details).1 > 0;
    for (area, radius) in [(b.footer, 15), (b.rows_panel, 15)] { skin::shadow(dc, area, radius, layout.dpi, theme); }
    if has_details { skin::shadow(dc, b.details, 15, layout.dpi, theme); }
    if let Some(canvas) = Canvas::new(dc) {
        canvas.glass(b.footer, 15, layout.dpi, theme, theme.strong, false);
        if has_details { canvas.glass(b.details, 15, layout.dpi, theme, theme.strong, false); }
        if size(b.rows_panel).0 > 0 && size(b.rows_panel).1 > 0 { canvas.list_panel(b.rows_panel, layout.dpi, theme); }
        if model.tree().is_some() {
            if theme.contrast {
                canvas.rounded(b.toolbar, px(11), theme.card, theme.border);
            } else {
                canvas.panel(b.toolbar, 11.0, layout.dpi, theme.mix(0xb2ffffff, 0x18ffffff), theme.border);
            }
            canvas.fill(b.toolbar_sep, theme.separator);
            let reach = 2.6 * unit;
            let sep_ink = if theme.contrast { theme.text } else { alpha(theme.muted, 175) };
            for sep in b.crumb_seps {
                if size(sep).0 <= 0 { continue; }
                let (cx, cy) = ((sep.left + size(sep).0 / 2) as f32, (sep.top + size(sep).1 / 2) as f32);
                canvas.mark(&[(cx - reach * 0.45, cy - reach), (cx + reach * 0.55, cy), (cx - reach * 0.45, cy + reach)], sep_ink, 1.3 * unit);
            }
        }
        for (area, (tint, _)) in b.legend_items.into_iter().zip(&model.legend) {
            let (lw, lh) = size(area);
            if lw == 0 { continue; }
            let c = theme.tint(*tint);
            if theme.contrast {
                canvas.rounded(area, lh / 2, theme.card, theme.border);
            } else {
                let bg_alpha = if theme.dark { 34 } else { 22 };
                canvas.rounded(area, lh / 2, alpha(c, bg_alpha), alpha(c, 38));
            }
            let dot = px(7);
            canvas.rounded(rect(area.left + px(8), area.top + (lh - dot) / 2, dot, dot), dot / 2, c, 0);
        }
        canvas.segment_track(b.quick_band, theme);
        if size(b.path_frame).1 > 0 {
            canvas.rounded(b.path_frame, px(10), theme.chip, theme.border);
        }
        canvas.segment_track(b.tab_band, theme);
    }
    text(dc, &fonts.heading, layout.title_text_bounds(b.title), color(theme.text), i18n::get_ref("disk.title"));
    if !model.location.is_empty() && size(b.crumb).0 > px(12) {
        text(dc, &fonts.subtitle, b.crumb, color(theme.text), &model.current_name);
    }
    for (area, (_, label)) in b.legend_items.into_iter().zip(&model.legend) {
        let (lw, lh) = size(area);
        if lw == 0 { continue; }
        let label_area = rect(area.left + px(19), area.top, (lw - px(25)).max(0), lh);
        let ink = if theme.contrast { theme.text } else { motion::mix_color(theme.text, theme.muted, 0.25) };
        text(dc, &fonts.small, label_area, color(ink), label);
    }
    let detail = b.details;
    if size(detail).0 == 0 || size(detail).1 == 0 { return; }
    if let Some(selected) = &model.selection_info {
        text(dc, &fonts.subtitle, b.detail_meta, color(theme.text), &selected.meta);
        let tint = theme.tint(selected.tint);
        if let Some(canvas) = Canvas::new(dc) {
            canvas.rounded(b.detail_kind, px(10), alpha(tint, 31), alpha(tint, 56));
        }
        draw_text(dc, &fonts.badge, rect(b.detail_kind.left + px(4), b.detail_kind.top, size(b.detail_kind).0 - px(8), size(b.detail_kind).1),
            color(theme.tint_text(selected.tint)), &selected.kind, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }
}

pub(super) fn draw_overlay(ctx: PaintCtx<'_>, b: &Bounds, model: &Model, tiles: &[PlacedTile],
    damage: RECT, busy: bool, milliseconds: Option<u64>, details_motion: Option<&RefCell<RowMarquees>>,
    map_feedback: Option<(&MapLayer, &TileFeedback)>, intro_alpha: u8, intro_scratch: &RefCell<Option<Surface>>)
{
    let (dc, fonts, layout, theme) = (ctx.dc, ctx.fonts, ctx.layout, ctx.theme);
    if let Some((layer, feedback)) = map_feedback {
        if intro_alpha < 255 && overlaps(b.map_panel, damage) {
            let mut scratch = intro_scratch.borrow_mut();
            let _ = layer.draw_reveal(dc, map_damage(b.map_panel, damage), intro_alpha, &mut scratch);
        } else {
            layer.draw_feedback(dc, fonts, b.map, tiles, damage, theme, feedback);
        }
    }
    let px = |n| scale(n, layout.dpi);
    if let Some(selected) = &model.selection_info {
        let fields = [(&fonts.bold, selected.title.as_str(), theme.text), (&fonts.small, selected.path.as_str(), theme.muted)];
        for (index, (font, value, ink)) in fields.into_iter().enumerate() {
            let area = b.detail_labels[index];
            if overlaps(damage, area) {
                let roll = textmotion::Rolling::page(textmotion::DISK_DETAIL + index as u32, area, details_motion.is_some() && !theme.quiet && !theme.contrast);
                if !textmotion::draw(dc, roll, font, area, ink, value, textmotion::line()) {
                    RowText::new(index, false, fonts.dpi, details_motion).draw(Title, dc, font, area, color(ink), value);
                }
            }
        }
    }
    let status_area = footer_status(b.footer, b.status, busy);
    if overlaps(damage, status_area) {
        let status = if busy { model.status.as_str().into() } else { model.status_text() };
        textmotion::text(ctx, textmotion::DISK_STATUS, &fonts.button, status_area, theme.text, &status, textmotion::line());
    }
    if busy && overlaps(damage, b.progress) {
        draw_progress_track(dc, b.progress, layout.dpi, theme, None, milliseconds);
    }
    if tiles.is_empty() && size(b.empty).0 > 0 && overlaps(damage, b.empty) {
        let (title, message): (&'static str, &str) = if busy { (i18n::get_ref("disk.scanning"), &model.status) }
            else if model.tree().is_some() { (i18n::get_ref("disk.title"), i18n::get_ref("native.disk.map.empty")) }
            else { (i18n::get_ref("disk.empty"), i18n::get_ref("disk.empty.sub")) };
        skin::empty_state(dc, b.map_panel, fonts, theme, Icon::Disk, title, message);
    }
    if model.rows.is_empty() && size(b.rows).0 > 0 && overlaps(damage, b.rows) {
        text(dc, &fonts.subtitle, rect(b.rows.left + px(9), b.rows.top + px(7), size(b.rows).0 - px(18), px(27)), color(theme.muted), model.empty_text());
    }
    if map_feedback.is_none() && let Some(node) = model.selected
        && let Some(tile) = tiles.iter().find(|tile| tile.node == Some(node))
        && overlaps(damage, tile.bounds)
        && let Some(canvas) = Canvas::new(dc)
    {
        let area = RectF { X: tile.bounds.left as f32, Y: tile.bounds.top as f32,
            Width: size(tile.bounds).0 as f32, Height: size(tile.bounds).1 as f32 };
        canvas.outline(area, 9.0 * layout.dpi as f32 / 96.0, theme.text, px(2).max(1) as f32);
    }
}

struct RowContent {
    dot: RECT,
    title: RECT,
    subtitle: RECT,
    amount: RECT,
    bar: RECT,
    divider: RECT,
}

impl RowContent {
    fn new(area: RECT, fonts: &Fonts, dc: HDC, amount: &str) -> Self {
        let px = |n| scale(n, fonts.dpi);
        let (_, height) = size(area);
        let left = area.left + px(30);
        let right = area.right - px(13);
        let amount_width = fonts.disk_amount.text_width_in(dc, amount).min((right - left - px(9)).max(0));
        let title_height = 17;
        let subtitle_top = title_height + 1;
        let bar_top = subtitle_top + 14 + 5;
        let bar_h = scale_half(7, fonts.dpi).max(px(3));
        let unit = f64::from(fonts.dpi) / 96.0;
        let top = f64::from(area.top) + (f64::from(height) - (f64::from(bar_top) * unit + f64::from(bar_h))) / 2.0;
        let y = |offset: i32| (top + f64::from(offset) * unit).round() as i32;
        let label_width = (right - amount_width - px(9) - left).max(0);
        let title = rect(left, y(0), label_width, y(title_height) - y(0));
        let subtitle = rect(left, y(subtitle_top), label_width, y(subtitle_top + 14) - y(subtitle_top));
        let amount = rect(right - amount_width, title.top, amount_width, subtitle.bottom - title.top);
        let bar = rect(left, y(bar_top), (right - left).max(0), bar_h);
        let dot = rect(area.left + px(13), (title.top + subtitle.bottom - px(8)) / 2, px(8), px(8));
        let divider = rect(left, area.bottom - px(1), (right - left).max(0), px(1));
        Self { dot, title, subtitle, amount, bar, divider }
    }
}

fn draw_row(item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, model: &Model, labels: RowText<'_>) {
    let area = item.rcItem;
    let dc = item.hDC;
    let px = |n| scale(n, fonts.dpi);
    let (width, height) = size(area);
    let Some(row) = model.rows.get(item.itemID as usize) else { return; };
    let content = RowContent::new(area, fonts, dc, &row.size);
    let tint = theme.tint(row.tint);
    let selected = item.itemState.0 & ODS_SELECTED.0 != 0;
    let focused = item.itemState.0 & ODS_FOCUS.0 != 0;
    if let Some(canvas) = Canvas::new(dc) {
        if item.itemID as usize + 1 < model.rows.len() { canvas.fill(content.divider, theme.separator); }
        let pill = rect(area.left + px(4), area.top + px(2), (width - px(8)).max(0), (height - px(4)).max(0));
        if selected {
            let fill = if theme.contrast { theme.hover } else { alpha(tint, if theme.dark { 34 } else { 22 }) };
            let edge = if focused { theme.focus } else if theme.contrast { theme.text } else { alpha(tint, if theme.dark { 72 } else { 52 }) };
            canvas.rounded(pill, px(9), fill, edge);
        } else if focused {
            canvas.rounded(pill, px(9), theme.hover, theme.focus);
        } else {
            let hover = labels.hover();
            if hover > 0.004 { canvas.rounded(pill, px(9), faded_ink(theme.hover, motion::level(hover)), 0); }
        }
        let (bar_w, bar_h) = size(content.bar);
        if bar_w > 0 && bar_h > 0 {
            let track = if theme.contrast { theme.card } else { theme.track };
            canvas.pill_f(content.bar.left as f32, content.bar.top as f32, bar_w as f32, bar_h as f32, track);
            if theme.contrast {
                canvas.rounded(content.bar, bar_h / 2, 0, theme.text);
            }
            let target = row.fraction.clamp(0.0, 1.0);
            let grown = motion::tween_row(item.hwndItem, item.itemID as usize, 6, target, SpringSpec::GENTLE).clamp(0.0, 1.0);
            if target > 0.0 && grown > 0.002 {
                let fill_w = (bar_w as f32 * grown).max(bar_h as f32).min(bar_w as f32);
                let fill_ink = if theme.contrast { theme.text } else { alpha(tint, if theme.dark { 225 } else { 210 }) };
                canvas.pill_f(content.bar.left as f32, content.bar.top as f32, fill_w, bar_h as f32, fill_ink);
            }
        }
        canvas.rounded(content.dot, px(4), tint, 0);
    }
    labels.draw(Title, dc, &fonts.disk_row_title, content.title, color(theme.text), &row.title);
    labels.draw(Secondary, dc, &fonts.small, content.subtitle, color(theme.muted), &row.sub);
    draw_text(dc, &fonts.disk_amount, content.amount, color(theme.text), &row.size,
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

pub(super) fn draw_item(item: &DRAWITEMSTRUCT, fonts: &Fonts, theme: Theme, model: &Model, busy: bool, extra: &DiskExtras, labels: RowText<'_>) {
    let id = item.CtlID as u16;
    if let Some(index) = id.checked_sub(TABS).map(usize::from)
        && let Some(view) = View::ALL.get(index)
    {
        extra.views.draw_item(item, index, &fonts.tab, i18n::get_ref(view.label()), theme);
        return;
    }
    if (QUICK_LOCATION..QUICK_LOCATION + 4).contains(&id) {
        let index = usize::from(id - QUICK_LOCATION);
        if let Some((name, _)) = extra.places.get(index) {
            extra.locations.draw_item(item, index, &fonts.tab, name, theme);
        }
        return;
    }
    if id == ROWS {
        draw_row(item, fonts, theme, model, labels);
        return;
    }
    let area = item.rcItem;
    let dc = item.hDC;
    let px = |n| scale(n, fonts.dpi);
    let unit = fonts.dpi as f32 / 96.0;
    let (width, height) = size(area);
    let state = ButtonState::read(item);
    let primary = id == SCAN && !busy;
    let (ink, glyph_ink, _press) = if matches!(id, BROWSE | SCAN | OPEN | REVEAL | DISK_LOCATIONS) {
        state.draw_text_button(dc, area, fonts.dpi, theme, primary)
    } else {
        let (hot, down) = (!state.disabled && state.hot, !state.disabled && state.pressed);
        let flag = |value: bool| if value { 1.0 } else { 0.0 };
        let hover = motion::tween(item.hwndItem, 4, flag(hot), SpringSpec::INTERACTIVE);
        let press = motion::tween(item.hwndItem, 5, flag(down), SpringSpec::press(down));
        let radius = if matches!(id, UP | DISK_FOLDERS | BACK | DISK_ACTIONS | CRUMB_FIRST..=CRUMB_LAST) { px(8) } else { height / 2 };
        let scope = PressScope::new(dc, area, theme, press, if matches!(id, UP | DISK_ACTIONS) { PRESS_ICON } else { PRESS_BUTTON });
        if let Some(canvas) = Canvas::new(dc) {
            let body = area;
            let fill = if matches!(id, OWNER | COPIES) {
                let light = if id == OWNER { 22.0 } else { 26.0 };
                let opacity = (light + (34.0 - light) * theme.night).round() as u32;
                alpha(if id == OWNER { theme.accent } else { theme.warn }, opacity)
            } else { 0 };
            if fill >> 24 != 0 {
                canvas.rounded(body, radius, fill, 0);
            }
            if theme.contrast {
                canvas.rounded(area, radius, state.fill(theme), 0);
            } else {
                let over = motion::mix_color(faded_ink(theme.hover, motion::level(hover)), theme.pressed, press);
                if over >> 24 != 0 {
                    canvas.rounded(body, radius, over, 0);
                }
            }
            state.focus(&canvas, area, radius, theme);
        }
        let ink = if state.disabled { if theme.contrast { theme.muted } else { alpha(theme.muted, 96) } }
            else if matches!(id, OWNER | BACK) { theme.tint_text(0) }
            else if (CRUMB_FIRST..=CRUMB_LAST).contains(&id) {
                let base = motion::mix_color(theme.muted, theme.text, hover);
                if theme.contrast { theme.text } else { motion::mix_color(base, theme.accent, press) }
            }
            else if id == COPIES { theme.warn } else { theme.text };
        let ink = if theme.contrast || state.disabled { ink } else { motion::mix_color(ink, theme.muted, 0.45 * press.clamp(0.0, 1.0)) };
        (ink, ink, scope)
    };
    let center = (area.left as f32 + width as f32 * 0.5, area.top as f32 + height as f32 * 0.5);
    let selection = model.selection_info.as_ref();
    let label = if (CRUMB_FIRST..=CRUMB_LAST).contains(&id) {
            extra.crumbs.get(usize::from(id - CRUMB_FIRST)).map_or("", |(_, label)| label.as_str())
        } else { match id {
            SCAN => scan_label(model, busy),
            BROWSE => i18n::get_ref("native.disk.browse"),
            DISK_LOCATIONS => i18n::get_ref("native.disk.locations"),
            DISK_FOLDERS => i18n::get_ref("native.disk.folders"),
            OPEN => i18n::get_ref("disk.open"),
            REVEAL => i18n::get_ref("disk.reveal"),
            OWNER => selection.map_or("", |s| &s.owner),
            COPIES => selection.map_or("", |s| &s.copies),
            BACK => model.list_back().unwrap_or_default(),
            _ => "",
        } };
    if id == UP {
        if let Some(canvas) = Canvas::new(dc) {
            let (cx, cy) = center;
            let reach = 3.5 * unit;
            canvas.mark(&[(cx + reach * 0.45, cy - reach), (cx - reach * 0.55, cy), (cx + reach * 0.45, cy + reach)], ink, 1.6 * unit);
        }
        return;
    }
    if id == DISK_ACTIONS {
        if let Some(canvas) = Canvas::new(dc) {
            let d = (3.0 * unit).round().max(2.0);
            let step = (5.5 * unit).round();
            let cx = center.0 - d * 0.5;
            let cy = center.1 - d * 0.5;
            for n in [-1.0_f32, 0.0, 1.0] {
                canvas.pill_f(cx + n * step, cy, d, d, ink);
            }
        }
        return;
    }
    if id == BACK {
        let label_area = rect(area.left + px(22), area.top, (width - px(28)).max(0), height);
        if let Some(canvas) = Canvas::new(dc) {
            let cx = (area.left + px(11)) as f32;
            let reach = 3.2 * unit;
            canvas.mark(&[(cx + reach * 0.45, center.1 - reach), (cx - reach * 0.55, center.1), (cx + reach * 0.45, center.1 + reach)], ink, 1.5 * unit);
        }
        text(dc, &fonts.caption, label_area, color(ink), label);
        return;
    }
    if id == DISK_FOLDERS {
        let glyph = px(13);
        icon(dc, Icon::Folder, area.left + px(9), area.top + (height - glyph) / 2, glyph, glyph_ink);
        if let Some(canvas) = Canvas::new(dc) {
            let cx = (area.right - px(12)) as f32;
            let cy = center.1 + 0.5 * unit;
            let reach = 3.0 * unit;
            canvas.mark(&[(cx - reach, cy - reach * 0.5), (cx, cy + reach * 0.5), (cx + reach, cy - reach * 0.5)], ink, 1.45 * unit);
        }
        let x = area.left + px(27);
        let text_w = (area.right - px(22) - x).max(0);
        draw_text(dc, &fonts.caption, rect(x, area.top, text_w, height), color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        return;
    }
    let font = if matches!(id, OWNER | COPIES) { &fonts.badge } else if id == SCAN { &fonts.button }
        else if (CRUMB_FIRST..=CRUMB_LAST).contains(&id) { &fonts.subtitle } else { &fonts.caption };
    if id == SCAN && !busy {
        let base = scale_half(29, fonts.dpi);
        let pad = px(10);
        let gap = px(6);
        let max_text = (width - 2 * pad - base - gap).max(0);
        let label_w = font.text_width_in(dc, label).min(max_text);
        let start_x = area.left + (width - (base + gap + label_w)) / 2;
        let text_x = start_x + base + gap;
        icon(dc, Icon::Refresh, start_x, (center.1 - base as f32 * 0.5).round() as i32, base, glyph_ink);
        text(dc, font, rect(text_x, area.top, (area.right - pad - text_x).max(0), height), color(ink), label);
        return;
    }
    if id == DISK_LOCATIONS {
        let pad = px(8);
        let gap = px(6);
        let chev_w = (6.4 * unit).round() as i32;
        let max_text = (width - 2 * pad - gap - chev_w).max(0);
        let label_w = font.text_width_in(dc, label).min(max_text);
        let start_x = area.left + (width - (label_w + gap + chev_w)) / 2;
        if let Some(canvas) = Canvas::new(dc) {
            let reach = 3.2 * unit;
            let cx = (start_x + label_w + gap) as f32 + 3.2 * unit;
            let cy = center.1 + 0.5 * unit;
            canvas.mark(&[(cx - reach, cy - reach * 0.5), (cx, cy + reach * 0.5), (cx + reach, cy - reach * 0.5)], ink, 1.5 * unit);
        }
        text(dc, font, rect(start_x, area.top, label_w, height), color(ink), label);
        return;
    }
    draw_text(dc, font, rect(area.left + px(4), area.top, (width - px(8)).max(0), height), color(ink), label, DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
}

fn lighter(c: u32) -> u32 {
    let channel = |shift: u32| {
        let v = (c >> shift) & 255;
        ((v * 114 + 50) / 100).min(255) << shift
    };
    channel(16) | channel(8) | channel(0)
}

#[cfg(test)]
#[test]
fn changing_labels_hold_a_whole_line() {
    for dpi in [96, 100, 113, 120, 144, 157, 168, 192, 216, 240] {
        let fonts = Fonts::new(dpi);
        let layout = Layout::new(scale(1080, dpi), scale(740, dpi), dpi);
        let mut model = Model::default();
        model.selection_info = Some(Default::default());
        let bounds = Bounds::new(&layout, &model, 0, false, false, DetailMetrics::default());
        let labels = [(bounds.detail_labels[0], &fonts.bold), (bounds.detail_labels[1], &fonts.small), (bounds.status, &fonts.button)];
        for (area, font) in labels {
            let (width, height) = (font.text_width("Agjpqy|") + 8, size(area).1);
            let ink = super::paint::inked(width, height * 2, |dc| {
                super::paint::text(dc, font, rect(4, height / 2, width - 8, height), color(0xff00_0000), "Agjpqy|");
            });
            let outside: i64 = ink.iter().enumerate().filter(|(at, _)| {
                let row = *at as i32 / width - height / 2;
                row < 0 || row >= height
            }).map(|(_, &ink)| ink).sum();
            assert_eq!(outside, 0, "{dpi} dpi, {} px text in {height} px", font.pixel_height());
        }
    }
}

#[cfg(test)]
#[test]
fn a_tile_keeps_its_state_when_animations_end() {
    let mut feedback = TileFeedback::default();
    feedback.set(TileFocus { hot: Some(0), selected: Some(1), ..Default::default() }, &[], 96, true, |_| {});
    assert!(feedback.active());
    feedback.settle();
    assert!(!feedback.active());
    assert_eq!([0, 1, 2].map(|index| feedback.sample(index, Instant::now())), [(1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, 0.0, 0.0)]);
}
