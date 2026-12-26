use std::fs;
use std::path::{Path as FsPath, PathBuf};

mod header;

use resvg::usvg::{Options, Tree};
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};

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

fn solid(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn render(px: u32) -> Pixmap {
    let art: &[u8] = if px <= 24 { include_bytes!("../wisping-small.svg") } else { include_bytes!("../wisping.svg") };
    let tree = Tree::from_data(art, &Options::default()).unwrap();
    let scale = px as f32 / tree.size().width();
    let mut image = Pixmap::new(px, px).unwrap();
    resvg::render(&tree, Transform::from_scale(scale, scale), &mut image.as_mut());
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
