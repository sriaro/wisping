use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::HDC;

use crate::i18n;
use super::motion::ModalPose;
use super::paint::{Font, Fonts, Layout, Surface, alpha, contains, rect, scale, size, text};
use super::skin::{self, Canvas, Icon, Theme, color, icon};

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Bounds {
    pub panel: RECT,
    pub list: RECT,
    pub close: RECT,
    divider: RECT,
    chip: RECT,
    title: RECT,
    subtitle: RECT,
    total: RECT,
}

impl Bounds {
    fn new(layout: &Layout, title: i32, subtitle: i32, total: i32, close: i32) -> Self {
        let px = |n| scale(n, layout.dpi);
        let width = (layout.width - px(48)).clamp(0, px(680));
        let height = (layout.height - px(100)).clamp(0, px(560));
        let x = (layout.width - width + 1) / 2;
        let y = (layout.height - height + 1) / 2;
        let panel = rect(x, y, width, height);
        let left = x + px(24);
        let right = panel.right - px(24);
        let top = y + px(24);
        let head = px(48);
        let chip = rect(left, top, head, head);
        let total = total.min((right - chip.right - px(35)).max(0));
        let text_right = right - total - if total > 0 { px(14) } else { 0 };
        let title_x = chip.right + px(14);
        let text_width = (text_right - title_x).max(1);
        let separator = px(3);
        let subtitle = subtitle.min((head - separator - px(13)).max(0));
        let title = title.min((head - separator - subtitle).max(0));
        let text_y = top + (head - title - subtitle - separator) / 2;
        let divider = rect(left, top + head + px(18), (right - left).max(0), px(1));
        let list_top = divider.bottom + px(14);
        let button_y = panel.bottom - px(57);
        Self {
            panel, chip, divider, list: rect(left, list_top, (right - left).max(0), (button_y - px(14) - list_top).max(0)),
            close: rect(right - close, button_y, close, px(37)),
            title: rect(title_x, text_y, text_width, title),
            subtitle: rect(title_x, text_y + title + separator, text_width, subtitle),
            total: rect(right - total, top, total, head),
        }
    }

    pub fn relative(self, padding: i32) -> Self {
        let (x, y) = (padding - self.panel.left, padding - self.panel.top);
        let offset = |r: RECT| rect(r.left + x, r.top + y, size(r).0, size(r).1);
        Self { panel: offset(self.panel), list: offset(self.list), close: offset(self.close), divider: offset(self.divider),
            chip: offset(self.chip), title: offset(self.title), subtitle: offset(self.subtitle), total: offset(self.total) }
    }
}

pub(super) struct Card {
    pub bounds: Bounds,
}

impl Card {
    pub fn new(layout: &Layout, fonts: &Fonts, total: &str) -> Self {
        let px = |n| scale(n, layout.dpi);
        let total = fonts.detail_total.text_width(total);
        let close = fonts.button.text_width(i18n::get_ref("details.close")) + px(35);
        Self { bounds: Bounds::new(layout, px(26), px(16), total, close) }
    }

    pub fn snapshot(&self, padding: i32, draw: impl Fn(HDC, Bounds) -> Option<()>) -> Option<Surface> {
        let bounds = self.bounds.relative(padding);
        let (width, height) = size(bounds.panel);
        Surface::translucent(width + 2 * padding, height + 2 * padding, |dc| draw(dc, bounds))
    }

    pub fn paint(&self, dc: HDC, fonts: &Fonts, theme: Theme, bounds: Bounds, glyph: Icon, category: usize, header: [&str; 3]) {
        let tint = theme.tint(category);
        skin::dialog_shadow(dc, bounds.panel, fonts.dpi, theme);
        if let Some(canvas) = Canvas::new(dc) {
            canvas.modal_panel(bounds.panel, fonts.dpi, theme, true);
            canvas.fill(bounds.divider, theme.separator);
            canvas.panel(bounds.chip, 11.5, fonts.dpi, alpha(tint, 34), alpha(tint, 44));
        }
        let glyph_size = size(bounds.chip).0 / 2;
        icon(dc, glyph, bounds.chip.left + glyph_size / 2, bounds.chip.top + glyph_size / 2, glyph_size, tint);
        text(dc, &fonts.detail_title, bounds.title, color(theme.text), header[0]);
        text(dc, &fonts.subtitle, bounds.subtitle, color(theme.muted), header[1]);
        text(dc, &fonts.detail_total, bounds.total, color(theme.tint_text(category)), header[2]);
    }
}

pub(super) struct RowFonts {
    dpi: u32,
    pub name: Font,
    pub place: Font,
    pub amount: Font,
    pub percent: Font,
}

impl RowFonts {
    pub fn new(dpi: u32) -> Self {
        let semi = 600;
        Self { dpi, name: Font::new(scale(13, dpi), semi), place: Font::new(scale(11, dpi), 400),
            amount: Font::new(scale(13, dpi), semi), percent: Font::new(scale(11, dpi), 400) }
    }

    pub fn update(&mut self, dpi: u32) {
        if self.dpi != dpi { *self = Self::new(dpi); }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RowBounds {
    pub chip: RECT,
    pub labels: RECT,
    pub amount: RECT,
    pub percent: Option<RECT>,
    pub action: RECT,
}

impl RowBounds {
    pub fn new(area: RECT, dpi: u32, percent: bool) -> Self {
        let px = |n| scale(n, dpi);
        let item_height = size(area).1;
        let square = |x, n| rect(x, area.top + (item_height - px(n)) / 2, px(n), px(n));
        let gap = 13;
        let chip = square(area.left + px(12), 36);
        let action_start = 16 + 32;
        let amount_end = action_start + gap;
        let amount_start = amount_end + 80;
        let percent_end = amount_start + gap;
        let percent_start = percent_end + 34;
        let from_right = |start, end| rect(area.right - px(start), area.top, px(start) - px(end), item_height);
        let action = square(area.right - px(action_start), 32);
        let amount = from_right(amount_start, amount_end);
        let reserved_right = if percent { percent_start } else { amount_start };
        let percent = percent.then(|| from_right(percent_start, percent_end));
        let reserved_left = 12 + 36 + gap;
        let width = (size(area).0 - px(reserved_left + reserved_right + gap)).max(0);
        Self { chip, labels: rect(area.left + px(reserved_left), area.top, width, item_height), amount, percent, action }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hit { Outside, Close, Content }

#[derive(Clone, Copy)]
pub(super) struct Placement {
    pub area: RECT,
    pub opacity: u8,
}

impl Placement {
    pub fn new(bounds: Bounds, dpi: u32, padding: i32, pose: ModalPose) -> Self {
        let (w, h) = size(bounds.panel);
        let y = bounds.panel.top - padding + (pose.lift * f64::from(dpi) / 96.0).round() as i32;
        Self { area: rect(bounds.panel.left - padding, y, w + 2 * padding, h + 2 * padding), opacity: (pose.fade * 255.0).round() as u8 }
    }

    pub fn hit(self, bounds: Bounds, padding: i32, x: i32, y: i32) -> Hit {
        if !contains(self.area, x, y) { return Hit::Outside; }
        hit(bounds.relative(padding), x - self.area.left, y - self.area.top)
    }
}

pub(super) fn hit(bounds: Bounds, x: i32, y: i32) -> Hit {
    if contains(bounds.close, x, y) { Hit::Close }
    else if contains(bounds.panel, x, y) { Hit::Content }
    else { Hit::Outside }
}

#[cfg(test)]
#[test]
fn the_details_card_shows_its_subtitle_at_every_scale() {
    let words = "1.2 GB in 300 files. The biggest are first.";
    let theme = Theme::new(&super::paint::Palette::at_night(0.0, false), false);
    for dpi in [96, 106, 113, 120, 132, 144, 157, 159, 168, 192, 240] {
        let fonts = Fonts::new(dpi);
        let layout = Layout::new(scale(620, dpi), scale(360, dpi), dpi);
        let card = Card::new(&layout, &fonts, "1.2 GB");
        let ink = |subtitle: &str| super::paint::inked(layout.width, layout.height, |dc| card.paint(dc, &fonts, theme, card.bounds, Icon::Disk, 3, ["", subtitle, ""])).iter().sum::<i64>();
        let whole = super::paint::inked(layout.width, layout.height, |dc| text(dc, &fonts.subtitle, rect(0, 0, layout.width, scale(40, dpi)), color(theme.muted), words)).iter().sum::<i64>();
        let shown = (ink(words) - ink("")) as f64 / whole as f64;
        assert!((shown - 1.0).abs() < 0.05, "{dpi} dpi: {shown}");
    }
}
