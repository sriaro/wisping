use std::f32::consts::PI;
use std::fs;
use std::io::BufWriter;
use std::path::Path as FsPath;

use skrifa::{FontRef, MetadataProvider, instance::Size, outline::{DrawSettings, OutlinePen, pen::PathStyle}};
use tiny_skia::{BlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, PixmapPaint, Point, Rect, SpreadMode, Transform};

use super::{render, rgba, solid};

const SCALE: f32 = 2.0;
const HEIGHT: f32 = 152.0;
const ICON: f32 = 120.0;
const GAP: f32 = 26.0;
const FONT_SIZE: f32 = 92.0;
const TRACKING: f32 = -0.012;
const MARGIN: f32 = 10.0;
const FPS: u16 = 50;
const STEM: f32 = 5.25;
const CUT: f32 = 0.8;
const BOWL: f32 = 2.8;
const RIBBON: [[(f32, f32); 4]; 2] = [
    [(0.0, 0.4), (0.0, 14.8), (-8.75, 25.8), (-26.75, 25.8)],
    [(-26.75, 25.8), (-58.75, 25.8), (-83.75, 4.8), (-138.75, 16.8)],
];

struct Outline {
    pb: PathBuilder,
    x: f32,
    y: f32,
    s: f32,
}

impl OutlinePen for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(self.x + x * self.s, self.y - y * self.s);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(self.x + x * self.s, self.y - y * self.s);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(self.x + x1 * self.s, self.y - y1 * self.s, self.x + x * self.s, self.y - y * self.s);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(
            self.x + x1 * self.s,
            self.y - y1 * self.s,
            self.x + x2 * self.s,
            self.y - y2 * self.s,
            self.x + x * self.s,
            self.y - y * self.s,
        );
    }
    fn close(&mut self) {
        self.pb.close();
    }
}

struct Wordmark {
    glyphs: Vec<tiny_skia::Path>,
    width: f32,
    cap: f32,
}

fn wordmark(face: &FontRef<'_>, text: &str) -> Wordmark {
    let location = face.axes().location([("wght", 600.0), ("opsz", 36.0)]);
    let size = Size::unscaled();
    let metrics = face.metrics(size, &location);
    let widths = face.glyph_metrics(size, &location);
    let outlines = face.outline_glyphs();
    let chars = face.charmap();
    let s = FONT_SIZE / f32::from(metrics.units_per_em);
    let mut glyphs = Vec::new();
    let mut pen = 0.0;
    for ch in text.chars() {
        let id = chars.map(ch).expect("glyph");
        let mut o = Outline { pb: PathBuilder::new(), x: pen, y: 0.0, s };
        let settings = DrawSettings::unhinted(size, &location).with_path_style(PathStyle::HarfBuzz);
        outlines.get(id).expect("outline").draw(settings, &mut o).expect("draw glyph");
        glyphs.push(o.pb.finish().expect("glyph path"));
        pen += widths.advance_width(id).expect("glyph width") * s + TRACKING * FONT_SIZE;
    }
    let cap = metrics.cap_height.unwrap_or(700.0) * s;
    Wordmark { glyphs, width: pen - TRACKING * FONT_SIZE, cap }
}

fn clamp01(u: f32) -> f32 {
    u.clamp(0.0, 1.0)
}

fn out_cubic(u: f32) -> f32 {
    1.0 - (1.0 - clamp01(u)).powi(3)
}

fn in_out(u: f32) -> f32 {
    0.5 - 0.5 * (PI * clamp01(u)).cos()
}

fn back(u: f32) -> f32 {
    let v = clamp01(u) - 1.0;
    1.0 + 2.70158 * v.powi(3) + 1.70158 * v.powi(2)
}

fn lerp(a: f32, b: f32, u: f32) -> f32 {
    a + (b - a) * u
}

fn ribbon(x: f32, y: f32, grown: f32) -> Option<tiny_skia::Path> {
    const STEPS: usize = 180;
    if grown <= 0.0 {
        return None;
    }
    let mut left = Vec::with_capacity(STEPS + 1);
    let mut right = Vec::with_capacity(STEPS + 1);
    for i in 0..=STEPS {
        let along = i as f32 / STEPS as f32;
        let f = along * grown.min(1.0) * RIBBON.len() as f32;
        let part = (f as usize).min(RIBBON.len() - 1);
        let (t, [a, b, c, d]) = (f - part as f32, RIBBON[part]);
        let v = 1.0 - t;
        let at = |a: f32, b: f32, c: f32, d: f32| v * v * v * a + 3.0 * v * v * t * b + 3.0 * v * t * t * c + t * t * t * d;
        let slope = |a: f32, b: f32, c: f32, d: f32| v * v * (b - a) + 2.0 * v * t * (c - b) + t * t * (d - c);
        let (px, py) = (x + at(a.0, b.0, c.0, d.0), y + at(a.1, b.1, c.1, d.1));
        let (dx, dy) = (slope(a.0, b.0, c.0, d.0), slope(a.1, b.1, c.1, d.1));
        let half = lerp(STEM, 0.55, clamp01((along - 0.34) / 0.66).powf(1.25)) / dx.hypot(dy);
        left.push((px - dy * half, py + dx * half));
        right.push((px + dy * half, py - dx * half));
    }
    let mut pb = PathBuilder::new();
    pb.move_to(left[0].0, left[0].1);
    for &(px, py) in left[1..].iter().chain(right.iter().rev()) {
        pb.line_to(px, py);
    }
    pb.close();
    pb.finish()
}

struct Theme {
    ink: Color,
    mid: Color,
}

fn themes() -> [(&'static str, Theme); 2] {
    [
        ("header-light.png", Theme { ink: rgba(0x16, 0x24, 0x3b, 1.0), mid: rgba(0x12, 0x62, 0xee, 1.0) }),
        ("header-dark.png", Theme { ink: rgba(0xeb, 0xf5, 0xff, 1.0), mid: rgba(0x4a, 0xa8, 0xff, 1.0) }),
    ]
}

struct Scene<'a> {
    mark: &'a Wordmark,
    theme: Theme,
    icon: &'a Pixmap,
    width: f32,
}

impl Scene<'_> {
    fn canvas(&self) -> Pixmap {
        Pixmap::new((self.width * SCALE) as u32, (HEIGHT * SCALE) as u32).unwrap()
    }

    fn text_x(&self) -> f32 {
        MARGIN + ICON + GAP
    }

    fn baseline(&self) -> f32 {
        HEIGHT * 0.5 + self.mark.cap * 0.5
    }

    fn stem(&self) -> f32 {
        self.text_x() + self.mark.glyphs.last().unwrap().bounds().right() - STEM
    }

    fn icon_at(&self, pm: &mut Pixmap, scale: f32, alpha: f32) {
        if alpha <= 0.0 || scale <= 0.0 {
            return;
        }
        let half = ICON * SCALE * 0.5;
        let quality = if (scale - 1.0).abs() < 1e-4 { FilterQuality::Nearest } else { FilterQuality::Bicubic };
        let paint = PixmapPaint { opacity: alpha, quality, ..PixmapPaint::default() };
        let at = Transform::from_translate(-half, -half).post_scale(scale, scale).post_translate((MARGIN + ICON * 0.5) * SCALE, HEIGHT * 0.5 * SCALE);
        pm.draw_pixmap(0, 0, self.icon.as_ref(), &paint, at, None);
    }

    fn glyph(&self, pm: &mut Pixmap, i: usize, dy: f32, alpha: f32) {
        let mut ink = self.theme.ink;
        ink.apply_opacity(alpha);
        let at = Transform::from_translate(self.text_x(), self.baseline() + dy).post_scale(SCALE, SCALE);
        pm.fill_path(&self.mark.glyphs[i], &solid(ink), FillRule::Winding, at, None);
    }

    fn tail(&self, pm: &mut Pixmap, dy: f32, grown: f32) {
        let (x, y) = (self.stem(), self.baseline() + dy);
        let screen = Transform::from_scale(SCALE, SCALE);
        let clear = Paint { blend_mode: BlendMode::Clear, anti_alias: true, ..Paint::default() };
        for (left, top) in [(0.0, BOWL), (x - STEM - 2.0, CUT)] {
            pm.fill_rect(Rect::from_ltrb(left, y + top, self.width, HEIGHT * 2.0).unwrap(), &clear, screen, None);
        }
        let Some(path) = ribbon(x, y, grown) else { return };
        let stops = vec![
            GradientStop::new(0.18, self.theme.ink),
            GradientStop::new(0.42, self.theme.mid),
            GradientStop::new(0.72, rgba(0x14, 0xb8, 0xe6, 1.0)),
            GradientStop::new(1.0, rgba(0x3e, 0xe0, 0xcc, 1.0)),
        ];
        let (from, to) = (Point::from_xy(x + 2.25, y + 4.3), Point::from_xy(x - 138.75, y + 14.3));
        let paint = Paint {
            shader: LinearGradient::new(from, to, stops, SpreadMode::Pad, Transform::identity()).unwrap(),
            anti_alias: true,
            ..Paint::default()
        };
        pm.fill_path(&path, &paint, FillRule::Winding, screen, None);
    }
}

fn faded(pm: &Pixmap, into: &mut Pixmap, alpha: f32) {
    let paint = PixmapPaint { opacity: alpha, ..PixmapPaint::default() };
    into.draw_pixmap(0, 0, pm.as_ref(), &paint, Transform::identity(), None);
}

const LOOP: f32 = 6.0;

fn frame(sc: &Scene, t: f32) -> Pixmap {
    let mut pm = sc.canvas();
    let u = t / 0.55;
    sc.icon_at(&mut pm, 0.6 + 0.4 * back(u), clamp01(u / 0.35));
    let last = sc.mark.glyphs.len() - 1;
    for i in 0..=last {
        let u = (t - 0.3 - 0.065 * i as f32) / 0.5;
        if u <= 0.0 {
            continue;
        }
        let (dy, alpha) = (21.0 * (1.0 - out_cubic(u)), clamp01(u * 1.6));
        if i < last {
            sc.glyph(&mut pm, i, dy, alpha);
        } else {
            let mut layer = sc.canvas();
            sc.glyph(&mut layer, i, dy, 1.0);
            sc.tail(&mut layer, dy, out_cubic((t - 0.69) / 1.2));
            faded(&layer, &mut pm, alpha);
        }
    }
    let fade = clamp01((t - (LOOP - 0.45)) / 0.45);
    if fade > 0.0 {
        let mut out = sc.canvas();
        faded(&pm, &mut out, 1.0 - in_out(fade));
        return out;
    }
    pm
}

fn straight(pm: &Pixmap) -> Vec<u8> {
    let mut out = Vec::with_capacity(pm.data().len());
    for p in pm.pixels() {
        let c = p.demultiply();
        out.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    out
}

struct Shot {
    rect: (u32, u32, u32, u32),
    data: Vec<u8>,
    delay: u16,
}

fn changed(a: &[u8], b: &[u8], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            if a[i..i + 4] != b[i..i + 4] {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    (x1 > x0).then(|| (x0, y0, x1 - x0, y1 - y0))
}

fn crop(data: &[u8], w: u32, (x, y, cw, ch): (u32, u32, u32, u32)) -> Vec<u8> {
    let mut out = Vec::with_capacity((cw * ch * 4) as usize);
    for row in y..y + ch {
        let i = ((row * w + x) * 4) as usize;
        out.extend_from_slice(&data[i..i + (cw * 4) as usize]);
    }
    out
}

fn write_apng(path: &FsPath, still: &Pixmap, frames: &[Pixmap]) {
    let (w, h) = (frames[0].width(), frames[0].height());
    let raw: Vec<Vec<u8>> = frames.iter().map(straight).collect();
    let mut shots = vec![Shot { rect: (0, 0, w, h), data: raw[0].clone(), delay: 1 }];
    for i in 1..raw.len() {
        match changed(&raw[i - 1], &raw[i], w, h) {
            Some(rect) => shots.push(Shot { rect, data: crop(&raw[i], w, rect), delay: 1 }),
            None => shots.last_mut().unwrap().delay += 1,
        }
    }
    let file = BufWriter::new(fs::File::create(path).unwrap());
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    enc.set_animated(shots.len() as u32, 0).unwrap();
    enc.set_sep_def_img(true).unwrap();
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&straight(still)).unwrap();
    for shot in &shots {
        let (x, y, cw, ch) = shot.rect;
        writer.set_frame_position(0, 0).unwrap();
        writer.set_frame_dimension(cw, ch).unwrap();
        writer.set_frame_position(x, y).unwrap();
        writer.set_blend_op(png::BlendOp::Source).unwrap();
        writer.set_dispose_op(png::DisposeOp::None).unwrap();
        writer.set_frame_delay(shot.delay, FPS).unwrap();
        writer.write_image_data(&shot.data).unwrap();
    }
    writer.finish().unwrap();
}

fn load_wordmark() -> std::io::Result<Wordmark> {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:/Windows".into());
    let data = fs::read(FsPath::new(&windir).join("Fonts").join("SegUIVar.ttf"))?;
    let face = FontRef::new(&data).expect("font");
    Ok(wordmark(&face, "Wisping"))
}

#[cfg(test)]
fn check_header(mark: Wordmark) {
    assert_eq!(mark.glyphs.len(), 7);
    let baseline = (HEIGHT + mark.cap) * 0.5;
    let mut last = 0.0;
    for glyph in &mark.glyphs {
        let rect = glyph.bounds();
        assert!(rect.left() >= last && rect.right() <= mark.width);
        assert!(baseline + rect.top() >= 0.0 && baseline + rect.bottom() <= HEIGHT);
        last = rect.right();
    }
}

#[cfg(test)]
fn check_ribbon(mark: Wordmark) {
    let icon = Pixmap::new(1, 1).unwrap();
    let width = header_width(&mark);
    for (_, theme) in themes() {
        let sc = Scene { mark: &mark, theme, icon: &icon, width };
        for step in 1..=20 {
            let bounds = ribbon(sc.stem(), sc.baseline(), step as f32 / 20.0).unwrap().bounds();
            assert!(bounds.left() > sc.text_x() && bounds.right() < width && bounds.bottom() < HEIGHT - 4.0);
        }
        let (mut others, mut tail) = (sc.canvas(), sc.canvas());
        for i in 0..mark.glyphs.len() - 1 {
            sc.glyph(&mut others, i, 0.0, 1.0);
        }
        sc.glyph(&mut tail, mark.glyphs.len() - 1, 0.0, 1.0);
        sc.tail(&mut tail, 0.0, 1.0);
        assert!(others.pixels().iter().zip(tail.pixels()).all(|(a, b)| a.alpha() == 0 || b.alpha() == 0));
        let x = (sc.stem() * SCALE) as u32;
        let cut = ((sc.baseline() + CUT) * SCALE) as u32;
        assert!((cut - 6..cut + 12).all(|y| tail.pixel(x, y).unwrap().alpha() == 255));
        let solid_width = |y| (0..tail.width()).skip(x as usize - 14).take(28).filter(|&x| tail.pixel(x, y).unwrap().alpha() > 127).count();
        assert!(solid_width(cut - 6).abs_diff(solid_width(cut + 3)) <= 1);
    }
}

#[test]
fn ribbon_starts_empty() {
    assert!(ribbon(0.0, 0.0, 0.0).is_none());
}

#[test]
fn wordmark_fits_header() {
    let face = FontRef::new(include_bytes!("geometry-test.ttf")).unwrap();
    let mark = wordmark(&face, "Wisping");
    assert!((mark.width - 317.676).abs() < 0.001);
    assert!((mark.cap - 64.4).abs() < 0.001);
    check_header(mark);
}

#[cfg(windows)]
#[test]
fn segoe_variable_fits_header_when_installed() -> std::io::Result<()> {
    let mark = match load_wordmark() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    assert!((mark.width - 332.72).abs() < 0.25);
    assert!((mark.cap - 64.42).abs() < 0.25);
    check_ribbon(load_wordmark()?);
    check_header(mark);
    Ok(())
}

fn header_width(mark: &Wordmark) -> f32 {
    (MARGIN + ICON + GAP + mark.width + MARGIN).ceil()
}

pub fn write(dir: &FsPath) {
    let mark = load_wordmark().expect("Segoe UI Variable");
    let width = header_width(&mark);
    let icon = render((ICON * SCALE) as u32);
    fs::create_dir_all(dir).unwrap();
    for (name, theme) in themes() {
        let sc = Scene { mark: &mark, theme, icon: &icon, width };
        let count = (LOOP * FPS as f32).round() as u32;
        let frames: Vec<Pixmap> = (0..count).map(|i| frame(&sc, i as f32 / FPS as f32)).collect();
        write_apng(&dir.join(name), &frame(&sc, LOOP - 1.0), &frames);
    }
}
