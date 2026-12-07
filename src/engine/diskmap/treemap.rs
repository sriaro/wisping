use super::{Kind, Tree};

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

pub struct Block {
    pub area: Rect,
    pub node: Option<u32>,
    pub bytes: u64,
    pub others: usize,
    pub nested: bool,
}

pub fn hierarchy(tree: &Tree, node: u32, width: f64, height: f64) -> Vec<Block> {
    let mut blocks = Vec::new();
    fill(tree, node, Rect { x: 0.0, y: 0.0, w: width, h: height }, 0, &mut blocks);
    blocks
}

fn fill(tree: &Tree, node: u32, area: Rect, depth: usize, blocks: &mut Vec<Block>) {
    let limit = if depth == 0 { 90 } else { 20 };
    let (positive, total) = tree.children(node).fold((0usize, 0u128), |(count, bytes), child| {
        let size = tree.nodes[child as usize].size;
        (count + usize::from(size > 0), bytes + u128::from(size))
    });
    let children = tree.largest_children(node, limit.min(positive));
    let mut sizes: Vec<_> = children.iter().map(|&child| tree.nodes[child as usize].size).collect();
    let shown = sizes.iter().map(|&size| u128::from(size)).sum::<u128>();
    let rest = (total - shown).min(u128::from(u64::MAX)) as u64;
    if rest > 0 { sizes.push(rest); }
    for (i, tile) in layout(&sizes, area.w, area.h).into_iter().enumerate() {
        if tile.w < 8.0 || tile.h < 8.0 { continue; }
        let area = Rect { x: area.x + tile.x, y: area.y + tile.y, w: tile.w, h: tile.h };
        let node = children.get(i).copied();
        let slot = blocks.len();
        blocks.push(Block { area, node, bytes: sizes[i], others: if node.is_none() { positive - children.len() } else { 0 }, nested: false });
        if let Some(node) = node
            && depth < 3 && area.w > 120.0 && area.h > 76.0 && blocks.len() < 450
            && tree.nodes[node as usize].kind == Kind::Dir
        {
            let inner = Rect { x: area.x + 4.0, y: area.y + 22.0, w: area.w - 8.0, h: area.h - 26.0 };
            fill(tree, node, inner, depth + 1, blocks);
            blocks[slot].nested = blocks.len() > slot + 1;
        }
    }
}

fn worst_stats(sum: f64, max: f64, min: f64, side: f64) -> f64 {
    if sum <= 0.0 || min <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    ((s2 * max) / sum2).max(sum2 / (s2 * min))
}

fn place(row: &mut [Rect], sum: f64, area: &mut Rect, viewport: (f64, f64)) {
    let vertical = area.w >= area.h;
    let (mut offset, origin, side, limit, end, edge) = if vertical {
        (area.y, area.x, area.h, area.w, viewport.1, viewport.0)
    } else {
        (area.x, area.y, area.w, area.h, viewport.0, viewport.1)
    };
    let band = (sum / side).min(limit);
    let origin = origin.min(edge);
    let thickness = band.min(edge - origin);
    for tile in row {
        let span = if band > 0.0 { tile.w / band } else { 0.0 };
        let start = offset.min(end);
        let visible = span.min(end - start);
        *tile = if vertical { Rect { x: origin, y: start, w: thickness, h: visible } } else { Rect { x: start, y: origin, w: visible, h: thickness } };
        offset += span;
    }
    if vertical {
        area.x += band;
        area.w -= band;
    } else {
        area.y += band;
        area.h -= band;
    }
}

pub fn layout(sizes: &[u64], w: f64, h: f64) -> Vec<Rect> {
    if !(w > 0.0 && h > 0.0) || sizes.iter().all(|&size| size == 0) {
        return Vec::new();
    }
    let surface = w * h;
    let weight = |&size: &u64| size.max(1) as f64;
    let scale = surface / sizes.iter().map(weight).sum::<f64>();
    if !scale.is_finite() || scale <= 0.0 {
        return Vec::new();
    }
    let mut area = Rect { x: 0.0, y: 0.0, w, h };
    let mut out: Vec<_> = sizes.iter().map(|size| Rect { x: 0.0, y: 0.0, w: (weight(size) * scale).min(surface), h: 0.0 }).collect();
    let mut start = 0;
    let mut row_sum = 0.0f64;
    let mut row_max = 0.0f64;
    let mut row_min = f64::MAX;
    let mut row_worst = f64::INFINITY;
    let mut i = 0;
    while i < out.len() {
        let side = area.w.min(area.h);
        if side <= 0.0 {
            break;
        }
        let a = out[i].w;
        let next_sum = row_sum + a;
        let next_max = row_max.max(a);
        let next_min = row_min.min(a);
        let next_worst = worst_stats(next_sum, next_max, next_min, side);
        if start == i || next_worst <= row_worst {
            row_sum = next_sum;
            row_max = next_max;
            row_min = next_min;
            row_worst = next_worst;
            i += 1;
        } else {
            place(&mut out[start..i], row_sum, &mut area, (w, h));
            start = i;
            row_sum = 0.0;
            row_max = 0.0;
            row_min = f64::MAX;
        }
    }
    if start < i {
        place(&mut out[start..i], row_sum, &mut area, (w, h));
    }
    out.truncate(i);
    out
}
