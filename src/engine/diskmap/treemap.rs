pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

fn worst_stats(sum: f64, max: f64, min: f64, side: f64) -> f64 {
    if sum <= 0.0 || min <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    ((s2 * max) / sum2).max(sum2 / (s2 * min))
}

fn place(row: &[f64], sum: f64, area: &mut Rect, out: &mut Vec<Rect>) {
    if row.is_empty() || sum <= 0.0 || area.w <= 0.0 || area.h <= 0.0 {
        return;
    }
    if area.w >= area.h {
        let w = (sum / area.h).min(area.w);
        let mut y = area.y;
        for a in row {
            let h = if w > 0.0 { a / w } else { 0.0 };
            out.push(Rect { x: area.x, y, w, h });
            y += h;
        }
        area.x += w;
        area.w = (area.w - w).max(0.0);
    } else {
        let h = (sum / area.w).min(area.h);
        let mut x = area.x;
        for a in row {
            let w = if h > 0.0 { a / h } else { 0.0 };
            out.push(Rect { x, y: area.y, w, h });
            x += w;
        }
        area.y += h;
        area.h = (area.h - h).max(0.0);
    }
}

pub fn layout(sizes: &[u64], w: f64, h: f64) -> Vec<Rect> {
    if sizes.is_empty() || w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    let raw_total: f64 = sizes.iter().map(|s| *s as f64).sum();
    if raw_total <= 0.0 {
        return Vec::new();
    }
    let weights: Vec<f64> = sizes.iter().map(|s| (*s as f64).max(1.0)).collect();
    let weight_total: f64 = weights.iter().sum();
    let scale = w * h / weight_total;
    let areas: Vec<f64> = weights.into_iter().map(|v| v * scale).collect();
    let mut area = Rect { x: 0.0, y: 0.0, w, h };
    let mut out = Vec::with_capacity(areas.len());
    let mut row: Vec<f64> = Vec::new();
    let mut row_sum = 0.0f64;
    let mut row_max = 0.0f64;
    let mut row_min = f64::MAX;
    let mut i = 0;
    while i < areas.len() {
        let side = area.w.min(area.h);
        if side <= 0.0 {
            break;
        }
        let a = areas[i];
        let next_sum = row_sum + a;
        let next_max = row_max.max(a);
        let next_min = row_min.min(a);
        if row.is_empty() || worst_stats(next_sum, next_max, next_min, side) <= worst_stats(row_sum, row_max, row_min, side) {
            row.push(a);
            row_sum = next_sum;
            row_max = next_max;
            row_min = next_min;
            i += 1;
        } else {
            place(&row, row_sum, &mut area, &mut out);
            row.clear();
            row_sum = 0.0;
            row_max = 0.0;
            row_min = f64::MAX;
        }
    }
    if !row.is_empty() {
        place(&row, row_sum, &mut area, &mut out);
    }
    out
}
