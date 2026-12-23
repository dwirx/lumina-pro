//! Renders a [`MapLayout`] once into an RGBA buffer: dimmed van Wijk cushions, flat headers,
//! one pixel of space between files, hatched small files and faded (non-matching) tiles.

use rayon::prelude::*;

use crate::color::{mix, scale, Rgb, BACKGROUND};
use crate::map::{Header, MapLayout, Tile};

#[derive(Debug, Clone, Copy)]
pub struct CushionStyle {
    /// Ambient light; the rest of the intensity range is diffuse. Higher = softer relief.
    pub ambient: f32,
    pub diffuse: f32,
    pub light: [f32; 3],
    /// How far faded tiles move towards the background.
    pub fade: f32,
}

impl Default for CushionStyle {
    fn default() -> Self {
        // A "dimmed" cushion: high ambient so relief stays soft and hues keep their intensity.
        let l = [-1.0_f32, -2.0, 10.0];
        let n = (l[0] * l[0] + l[1] * l[1] + l[2] * l[2]).sqrt();
        Self {
            ambient: 0.62,
            diffuse: 0.48,
            light: [l[0] / n, l[1] / n, l[2] / n],
            fade: 0.78,
        }
    }
}

pub struct Paint<'a> {
    pub tile_color: &'a dyn Fn(&Tile) -> Rgb,
    pub tile_faded: &'a dyn Fn(&Tile) -> bool,
    pub header_color: &'a dyn Fn(&Header) -> Rgb,
    pub header_faded: &'a dyn Fn(&Header) -> bool,
}

struct PreparedHeader {
    fx0: usize,
    fx1: usize,
    fy0: usize,
    fy1: usize,
    frame_rgb: Rgb,
    sx0: usize,
    sx1: usize,
    sy0: usize,
    sy1: usize,
    strip_rgb: Rgb,
}

struct PreparedTile {
    xa: usize,
    xb: usize,
    ya: usize,
    yb: usize,
    coeffs: [f32; 4],
    base: Rgb,
    hatched: bool,
}

/// Renders into `width x height` pixels; layout coordinates are offset by `origin`.
pub fn render(
    layout: &MapLayout,
    width: usize,
    height: usize,
    origin: (f32, f32),
    style: &CushionStyle,
    paint: &Paint<'_>,
) -> Vec<u8> {
    let mut buf = Vec::new();
    render_into(layout, width, height, origin, style, paint, &mut buf);
    buf
}

/// Renders into a reusable RGBA buffer `buf` (resized to `width * height * 4`).
pub fn render_into(
    layout: &MapLayout,
    width: usize,
    height: usize,
    origin: (f32, f32),
    style: &CushionStyle,
    paint: &Paint<'_>,
    buf: &mut Vec<u8>,
) {
    let total_bytes = width.saturating_mul(height).saturating_mul(4);
    buf.resize(total_bytes, 0);
    if total_bytes == 0 {
        return;
    }

    let fade_to = |c: Rgb, faded: bool| {
        if faded {
            mix(c, BACKGROUND, style.fade)
        } else {
            c
        }
    };

    // Pre-evaluate non-Sync paint closures once sequentially.
    let headers: Vec<PreparedHeader> = layout
        .headers
        .iter()
        .map(|h| {
            let base = (paint.header_color)(h);
            let faded = (paint.header_faded)(h);
            let (fx0, fx1) = px_range(h.frame.x0 - origin.0, h.frame.x1 - origin.0, width);
            let (fy0, fy1) = px_range(h.frame.y0 - origin.1, h.frame.y1 - origin.1, height);
            let (sx0, sx1) = px_range(h.strip.x0 - origin.0, h.frame.x1 - origin.0, width);
            let (sy0, sy1) = px_range(h.strip.y0 - origin.1, h.strip.y1 - origin.1, height);
            PreparedHeader {
                fx0,
                fx1,
                fy0,
                fy1,
                frame_rgb: fade_to(scale(base, 0.42), faded),
                sx0,
                sx1,
                sy0,
                sy1,
                strip_rgb: fade_to(scale(base, 0.78), faded),
            }
        })
        .collect();

    let tiles: Vec<PreparedTile> = layout
        .tiles
        .iter()
        .filter_map(|t| {
            let (xa, xb) = px_range(t.rect.x0 - origin.0, t.rect.x1 - origin.0, width);
            let (ya, yb) = px_range(t.rect.y0 - origin.1, t.rect.y1 - origin.1, height);
            if xa >= xb || ya >= yb {
                return None;
            }
            let base = fade_to((paint.tile_color)(t), (paint.tile_faded)(t));
            Some(PreparedTile {
                xa,
                xb,
                ya,
                yb,
                coeffs: t.coeffs,
                base,
                hatched: t.hatched,
            })
        })
        .collect();

    let row_bytes = width * 4;
    if width * height >= 64_000 {
        let band_rows = 32usize;
        let band_bytes = band_rows * row_bytes;
        buf.par_chunks_mut(band_bytes)
            .enumerate()
            .for_each(|(band_idx, band)| {
                let y_start = band_idx * band_rows;
                let y_end = y_start + band.len() / row_bytes;
                render_band(band, width, y_start, y_end, origin, style, &headers, &tiles);
            });
    } else {
        render_band(buf, width, 0, height, origin, style, &headers, &tiles);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_band(
    band: &mut [u8],
    width: usize,
    y_start: usize,
    y_end: usize,
    origin: (f32, f32),
    style: &CushionStyle,
    headers: &[PreparedHeader],
    tiles: &[PreparedTile],
) {
    let bg_px = [BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255];
    for px in band.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&bg_px);
    }

    let row_bytes = width * 4;
    for h in headers {
        if h.fy1 > y_start && h.fy0 < y_end && h.fx0 < h.fx1 {
            let ya = h.fy0.max(y_start);
            let yb = h.fy1.min(y_end);
            let c = [h.frame_rgb[0], h.frame_rgb[1], h.frame_rgb[2], 255];
            for y in ya..yb {
                let row = (y - y_start) * row_bytes;
                let slice = &mut band[row + h.fx0 * 4..row + h.fx1 * 4];
                for px in slice.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&c);
                }
            }
        }
        if h.sy1 > y_start && h.sy0 < y_end && h.sx0 < h.sx1 {
            let ya = h.sy0.max(y_start);
            let yb = h.sy1.min(y_end);
            let c = [h.strip_rgb[0], h.strip_rgb[1], h.strip_rgb[2], 255];
            for y in ya..yb {
                let row = (y - y_start) * row_bytes;
                let slice = &mut band[row + h.sx0 * 4..row + h.sx1 * 4];
                for px in slice.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&c);
                }
            }
        }
    }

    let lx = style.light[0];
    let ly = style.light[1];
    let lz = style.light[2];
    let ambient = style.ambient;
    let diffuse = style.diffuse;

    for t in tiles {
        if t.yb <= y_start || t.ya >= y_end {
            continue;
        }
        let ya = t.ya.max(y_start);
        let yb = t.yb.min(y_end);
        let c = t.coeffs;
        let nx_start = -(2.0 * c[1] * (t.xa as f32 + 0.5 + origin.0) + c[0]);
        let nx_step = -2.0 * c[1];
        let br = f32::from(t.base[0]);
        let bg = f32::from(t.base[1]);
        let bb = f32::from(t.base[2]);

        if !t.hatched {
            for y in ya..yb {
                let fy = y as f32 + 0.5 + origin.1;
                let ny = -(2.0 * c[3] * fy + c[2]);
                let ny_dot = ny * ly + lz;
                let ny2_1 = ny * ny + 1.0;
                let row = (y - y_start) * row_bytes;
                let slice = &mut band[row + t.xa * 4..row + t.xb * 4];
                let mut nx = nx_start;
                for px in slice.as_chunks_mut::<4>().0 {
                    let dot = nx * lx + ny_dot;
                    let k = if dot > 0.0 {
                        ambient + diffuse * (dot / (nx * nx + ny2_1).sqrt())
                    } else {
                        ambient
                    };
                    px[0] = (br * k).clamp(0.0, 255.0) as u8;
                    px[1] = (bg * k).clamp(0.0, 255.0) as u8;
                    px[2] = (bb * k).clamp(0.0, 255.0) as u8;
                    nx += nx_step;
                }
            }
        } else {
            for y in ya..yb {
                let fy = y as f32 + 0.5 + origin.1;
                let ny = -(2.0 * c[3] * fy + c[2]);
                let ny_dot = ny * ly + lz;
                let ny2_1 = ny * ny + 1.0;
                let row = (y - y_start) * row_bytes;
                let slice = &mut band[row + t.xa * 4..row + t.xb * 4];
                let mut nx = nx_start;
                for (dx, px) in slice.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let dot = nx * lx + ny_dot;
                    let mut k = if dot > 0.0 {
                        ambient + diffuse * (dot / (nx * nx + ny2_1).sqrt())
                    } else {
                        ambient
                    };
                    if (t.xa + dx + y).is_multiple_of(4) {
                        k *= 0.62;
                    }
                    px[0] = (br * k).clamp(0.0, 255.0) as u8;
                    px[1] = (bg * k).clamp(0.0, 255.0) as u8;
                    px[2] = (bb * k).clamp(0.0, 255.0) as u8;
                    nx += nx_step;
                }
            }
        }
    }
}

fn px_range(a: f32, b: f32, max: usize) -> (usize, usize) {
    let lo = a.round().max(0.0) as usize;
    let hi = (b.round().max(0.0) as usize).min(max);
    (lo.min(hi), hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::Rect;
    use crate::map::{layout, MapOptions};
    use crate::tree::tests::sample;
    use crate::tree::ROOT;

    #[test]
    fn renders_relief_gaps_and_fading() {
        let t = sample();
        let l = layout(
            &t,
            ROOT,
            Rect::new(0.0, 0.0, 320.0, 200.0),
            &MapOptions::default(),
        );
        let red: Rgb = [200, 60, 60];
        let paint = Paint {
            tile_color: &|_| red,
            tile_faded: &|_| false,
            header_color: &|_| [90, 90, 200],
            header_faded: &|_| false,
        };
        let buf = render(&l, 320, 200, (0.0, 0.0), &CushionStyle::default(), &paint);
        assert_eq!(buf.len(), 320 * 200 * 4);
        let px = |x: usize, y: usize| {
            [
                buf[(y * 320 + x) * 4],
                buf[(y * 320 + x) * 4 + 1],
                buf[(y * 320 + x) * 4 + 2],
            ]
        };
        // Relief: the centre of the biggest file tile is brighter than its corner.
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        let r = l.tiles.iter().find(|x| x.node == big).unwrap().rect;
        let centre = px(
            ((r.x0 + r.x1) / 2.0) as usize,
            ((r.y0 + r.y1) / 2.0) as usize,
        );
        let corner = px(r.x1 as usize - 2, r.y1 as usize - 2);
        assert!(centre[0] > corner[0], "{centre:?} {corner:?}");
        // The pixel just right of the tile (gap) is not tile colour.
        let gap = px(r.x1 as usize, ((r.y0 + r.y1) / 2.0) as usize);
        assert_ne!(gap, centre);

        let faded = Paint {
            tile_faded: &|_| true,
            ..paint
        };
        let buf2 = render(&l, 320, 200, (0.0, 0.0), &CushionStyle::default(), &faded);
        let i = (((r.y0 + r.y1) / 2.0) as usize * 320 + ((r.x0 + r.x1) / 2.0) as usize) * 4;
        assert!(buf2[i] < buf[i]);
    }

    #[test]
    fn parallel_and_reusable_buffer_render_cleanly_at_hd() {
        let t = sample();
        let l = layout(
            &t,
            ROOT,
            Rect::new(0.0, 0.0, 1280.0, 720.0),
            &MapOptions::default(),
        );
        let paint = Paint {
            tile_color: &|tile| crate::color::folder_hue(tile.hue),
            tile_faded: &|_| false,
            header_color: &|h| crate::color::folder_hue(h.hue),
            header_faded: &|_| false,
        };
        let a = render(&l, 1280, 720, (0.0, 0.0), &CushionStyle::default(), &paint);
        let mut reused = vec![123u8; 64];
        render_into(
            &l,
            1280,
            720,
            (0.0, 0.0),
            &CushionStyle::default(),
            &paint,
            &mut reused,
        );
        assert_eq!(a.len(), 1280 * 720 * 4);
        assert_eq!(a, reused, "render_into must match render pixel-for-pixel");
    }
}
