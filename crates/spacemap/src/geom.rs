//! Minimal geometry shared by the layouts (kept independent from egui so it is trivially testable).

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub const fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }
    pub fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }
    pub fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }
    pub fn area(&self) -> f32 {
        self.width() * self.height()
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
    pub fn shrink(&self, left: f32, top: f32, right: f32, bottom: f32) -> Rect {
        let x0 = self.x0 + left;
        let y0 = self.y0 + top;
        let x1 = (self.x1 - right).max(x0);
        let y1 = (self.y1 - bottom).max(y0);
        Rect { x0, y0, x1, y1 }
    }
    pub fn is_empty(&self) -> bool {
        self.width() <= 0.0 || self.height() <= 0.0
    }
}

/// Squarified treemap (Bruls, Huizing, van Wijk). `weights` must be sorted descending and
/// non-negative; returns one rectangle per weight, in order, exactly tiling `bounds` (up to
/// float rounding) when the weights sum to more than zero.
pub fn squarify(weights: &[f64], bounds: Rect) -> Vec<Rect> {
    let mut out = vec![Rect::default(); weights.len()];
    let total: f64 = weights.iter().sum();
    if total <= 0.0 || bounds.is_empty() {
        return out;
    }
    let scale = (bounds.width() as f64 * bounds.height() as f64) / total;
    let areas: Vec<f64> = weights.iter().map(|w| w * scale).collect();

    let (mut x0, mut y0, x1, y1) = (
        bounds.x0 as f64,
        bounds.y0 as f64,
        bounds.x1 as f64,
        bounds.y1 as f64,
    );
    let mut start = 0usize;
    while start < areas.len() {
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0.0 || h <= 0.0 {
            break;
        }
        let side = w.min(h);
        // Grow the row while the worst aspect ratio improves.
        let mut end = start + 1;
        let mut sum = areas[start];
        let mut best = worst(areas[start], areas[start], sum, side);
        while end < areas.len() {
            let cand_sum = sum + areas[end];
            let cand = worst(areas[start], areas[end], cand_sum, side);
            if cand > best {
                break;
            }
            best = cand;
            sum = cand_sum;
            end += 1;
        }
        let last_row = end == areas.len();
        if w >= h {
            // Row is a column on the left.
            let col_w = if last_row {
                w
            } else if h > 0.0 {
                sum / h
            } else {
                0.0
            };
            let mut y = y0;
            for i in start..end {
                let ih = if sum > 0.0 { h * areas[i] / sum } else { 0.0 };
                let iy1 = if i + 1 == end { y1 } else { y + ih };
                out[i] = Rect::new(x0 as f32, y as f32, (x0 + col_w) as f32, iy1 as f32);
                y = iy1;
            }
            x0 += col_w;
        } else {
            let row_h = if last_row {
                h
            } else if w > 0.0 {
                sum / w
            } else {
                0.0
            };
            let mut x = x0;
            for i in start..end {
                let iw = if sum > 0.0 { w * areas[i] / sum } else { 0.0 };
                let ix1 = if i + 1 == end { x1 } else { x + iw };
                out[i] = Rect::new(x as f32, y0 as f32, ix1 as f32, (y0 + row_h) as f32);
                x = ix1;
            }
            y0 += row_h;
        }
        start = end;
    }
    out
}

fn worst(max_area: f64, min_area: f64, sum: f64, side: f64) -> f64 {
    if sum <= 0.0 || min_area <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = side * side;
    let sum2 = sum * sum;
    (s2 * max_area / sum2).max(sum2 / (s2 * min_area))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_tiles_bounds_exactly() {
        let w = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0];
        let b = Rect::new(0.0, 0.0, 600.0, 400.0);
        let rects = squarify(&w, b);
        let total: f32 = rects.iter().map(Rect::area).sum();
        assert!((total - b.area()).abs() < 1.0, "area {total}");
        let sum: f64 = w.iter().sum();
        for (r, wt) in rects.iter().zip(w) {
            let expect = b.area() as f64 * wt / sum;
            assert!((r.area() as f64 - expect).abs() / expect < 0.01);
            assert!(r.x0 >= 0.0 && r.y0 >= 0.0 && r.x1 <= 600.001 && r.y1 <= 400.001);
        }
        // No overlaps.
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let (a, c) = (rects[i], rects[j]);
                let ox = (a.x1.min(c.x1) - a.x0.max(c.x0)).max(0.0);
                let oy = (a.y1.min(c.y1) - a.y0.max(c.y0)).max(0.0);
                assert!(ox * oy < 0.01, "{i} overlaps {j}");
            }
        }
    }

    #[test]
    fn squarify_aspect_ratios_are_reasonable() {
        let w: Vec<f64> = (1..=20).rev().map(|v| v as f64).collect();
        let rects = squarify(&w, Rect::new(0.0, 0.0, 800.0, 500.0));
        for r in &rects[..10] {
            let ar = (r.width() / r.height()).max(r.height() / r.width());
            assert!(ar < 4.0, "aspect {ar}");
        }
    }

    #[test]
    fn squarify_handles_zero_and_empty() {
        assert!(squarify(&[], Rect::new(0.0, 0.0, 10.0, 10.0)).is_empty());
        let r = squarify(&[0.0, 0.0], Rect::new(0.0, 0.0, 10.0, 10.0));
        assert!(r.iter().all(|r| r.area() == 0.0));
    }
}
