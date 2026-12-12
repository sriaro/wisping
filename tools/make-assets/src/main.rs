use std::fs;
use std::path::{Path as FsPath, PathBuf};

mod header;

use tiny_skia::{Color, FillRule, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point, SpreadMode, Transform};

const SIZES: [u32; 15] = [256, 128, 96, 80, 72, 64, 56, 48, 40, 36, 32, 28, 24, 20, 16];

fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba8(r, g, b, (a * 255.0).round() as u8)
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let k = r * 0.5523;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish().unwrap()
}

fn sparkle(fold: bool) -> Path {
    let mut pb = PathBuilder::new();
    pb.move_to(-0.26, 0.45);
    pb.cubic_to(-0.4, 0.24, -0.57, 0.18, -0.92, 0.08);
    pb.cubic_to(-1.02, 0.05, -1.02, -0.05, -0.92, -0.08);
    pb.cubic_to(-0.36, -0.24, -0.24, -0.36, -0.08, -0.92);
    pb.cubic_to(-0.05, -1.02, 0.05, -1.02, 0.08, -0.92);
    pb.cubic_to(0.14, -0.71, 0.18, -0.57, 0.26, -0.45);
    if fold {
        pb.cubic_to(0.43, 0.04, -0.43, -0.04, -0.26, 0.45);
    } else {
        pb.cubic_to(0.4, -0.24, 0.57, -0.18, 0.92, -0.08);
        pb.cubic_to(1.02, -0.05, 1.02, 0.05, 0.92, 0.08);
        pb.cubic_to(0.36, 0.24, 0.24, 0.36, 0.08, 0.92);
        pb.cubic_to(0.05, 1.02, -0.05, 1.02, -0.08, 0.92);
        pb.cubic_to(-0.14, 0.71, -0.18, 0.57, -0.26, 0.45);
    }
    pb.close();
    pb.finish().unwrap()
}

fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn gradient(a: (f32, f32), b: (f32, f32), stops: &[(f32, Color)]) -> Paint<'static> {
    let stops: Vec<GradientStop> = stops.iter().map(|(p, c)| GradientStop::new(*p, *c)).collect();
    Paint {
        shader: LinearGradient::new(Point::from_xy(a.0, a.1), Point::from_xy(b.0, b.1), stops, SpreadMode::Pad, Transform::identity()).unwrap(),
        anti_alias: true,
        ..Paint::default()
    }
}

fn render(px: u32) -> Pixmap {
    const LEFT: u32 = 92;
    const TOP: u32 = 94;
    const SIDE: u32 = 1092;
    const AREA: u32 = SIDE * SIDE;
    static ART: std::sync::OnceLock<Pixmap> = std::sync::OnceLock::new();
    let source = ART.get_or_init(|| Pixmap::decode_png(include_bytes!("../wisping.png")).unwrap());
    assert!(LEFT + SIDE <= source.width() && TOP + SIDE <= source.height());
    let span = |i: u32| {
        let start = i * SIDE;
        let end = start + SIDE;
        (start / px..end.div_ceil(px)).map(move |p| {
            let overlap = end.min((p + 1) * px) - start.max(p * px);
            (p, overlap)
        })
    };
    let mut image = Pixmap::new(px, px).unwrap();
    for (row, line) in image.data_mut().chunks_exact_mut(4 * px as usize).enumerate() {
        for (col, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let mut sums = [0u32; 4];
            for (y, wy) in span(row as u32) {
                for (x, wx) in span(col as u32) {
                    let p = source.pixel(LEFT + x, TOP + y).unwrap();
                    if p.alpha() <= 4 { continue; }
                    for (sum, channel) in sums.iter_mut().zip([p.red(), p.green(), p.blue(), p.alpha()]) {
                        *sum += wx * wy * u32::from(channel);
                    }
                }
            }
            *pixel = sums.map(|sum| ((sum + AREA / 2) / AREA) as u8);
        }
    }
    image
}

struct ShadowSpec {
    name: &'static str,
    corner: f32,
    blur: f32,
}

const SHADOWS: [ShadowSpec; 7] = [
    ShadowSpec { name: "shadow-0.png", corner: 17.5, blur: 14.0 },
    ShadowSpec { name: "shadow-1.png", corner: 24.0, blur: 14.0 },
    ShadowSpec { name: "shadow-2.png", corner: 20.0, blur: 14.0 },
    ShadowSpec { name: "shadow-3.png", corner: 24.0, blur: 40.0 },
    ShadowSpec { name: "shadow-4.png", corner: 24.0, blur: 24.0 },
    ShadowSpec { name: "shadow-5.png", corner: 16.0, blur: 8.0 },
    ShadowSpec { name: "shadow-6.png", corner: 16.0, blur: 16.0 },
];

fn blur_axis(src: &[f32], n: usize, kernel: &[f32], horizontal: bool) -> Vec<f32> {
    let r = (kernel.len() / 2) as isize;
    let mut out = vec![0.0f32; n * n];
    for y in 0..n {
        for x in 0..n {
            let mut acc = 0.0;
            for (k, w) in kernel.iter().enumerate() {
                let d = k as isize - r;
                let (sx, sy) = if horizontal { (x as isize + d, y as isize) } else { (x as isize, y as isize + d) };
                if sx >= 0 && sy >= 0 && (sx as usize) < n && (sy as usize) < n {
                    acc += src[sy as usize * n + sx as usize] * w;
                }
            }
            out[y * n + x] = acc;
        }
    }
    out
}

fn shadow_pixmap(spec: &ShadowSpec) -> (Pixmap, u32, u32) {
    let sigma = spec.blur * 0.4;
    let reach = (spec.blur * 1.25).ceil() as u32;
    let slice = reach + spec.corner.ceil().max((2.0 * sigma).ceil()) as u32;
    let size = 2 * slice + 2;
    let pad = (3.0 * sigma).ceil() as u32 + 4;
    let big = (size + 2 * pad) as usize;
    let mut mask = Pixmap::new(big as u32, big as u32).unwrap();
    let side = (size - 2 * reach + 2 * pad) as f32;
    let path = rounded_rect(reach as f32, reach as f32, side, side, spec.corner);
    mask.fill_path(&path, &solid(rgba(0, 0, 0, 1.0)), FillRule::Winding, Transform::identity(), None);
    let alpha: Vec<f32> = mask.data().chunks(4).map(|p| p[3] as f32 / 255.0).collect();
    let radius = (3.0 * sigma).ceil() as usize;
    let mut kernel: Vec<f32> = (0..=2 * radius).map(|i| (-((i as f32 - radius as f32).powi(2)) / (2.0 * sigma * sigma)).exp()).collect();
    let total: f32 = kernel.iter().sum();
    kernel.iter_mut().for_each(|w| *w /= total);
    let blurred = blur_axis(&blur_axis(&alpha, big, &kernel, true), big, &kernel, false);
    let map = |i: u32| -> usize {
        if i < slice {
            i as usize
        } else if i >= size - slice {
            (i + 2 * pad) as usize
        } else {
            (slice + pad) as usize
        }
    };
    let mut out = Pixmap::new(size, size).unwrap();
    let mut seed: u32 = 0x2545_f491;
    let mut noise = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / 16777216.0
    };
    let data = out.data_mut();
    for y in 0..size {
        for x in 0..size {
            let v = blurred[map(y) * big + map(x)];
            let level = if v > 0.002 { v * 255.0 + noise() - noise() } else { 0.0 };
            let px = level.round().clamp(0.0, 255.0) as u8;
            let i = ((y * size + x) * 4) as usize;
            data[i..i + 4].copy_from_slice(&[px, px, px, px]);
        }
    }
    (out, slice, reach)
}

fn write_shadows(dir: &FsPath) {
    for spec in &SHADOWS {
        let (pm, slice, reach) = shadow_pixmap(spec);
        println!("{} slice {} reach {}", spec.name, slice, reach);
        fs::write(dir.join(spec.name), pm.encode_png().unwrap()).unwrap();
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("header") {
        let dir: PathBuf = std::env::args().nth(2).map(PathBuf::from).expect("usage: make-assets header <docs dir>");
        header::write(&dir);
        return;
    }
    let out: PathBuf = std::env::args().nth(1).map(PathBuf::from).expect("usage: make-icon <assets dir> <art dir>");
    let art: PathBuf = std::env::args().nth(2).map(PathBuf::from).expect("usage: make-icon <assets dir> <art dir>");
    fs::create_dir_all(&art).unwrap();
    write_shadows(&art);
    fs::create_dir_all(&out).unwrap();
    let mut images: Vec<(u32, Vec<u8>)> = Vec::new();
    for px in SIZES {
        let png = render(px).encode_png().unwrap();
        if px == 256 {
            fs::write(out.join("app-256.png"), &png).unwrap();
        }
        images.push((px, png));
    }
    let mut ico: Vec<u8> = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len() as u32;
    for (px, png) in &images {
        let dim = if *px >= 256 { 0u8 } else { *px as u8 };
        ico.push(dim);
        ico.push(dim);
        ico.push(0);
        ico.push(0);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in &images {
        ico.extend_from_slice(png);
    }
    fs::write(out.join("app.ico"), ico).unwrap();
}
