//! Renders a [`MapLayout`] once into an RGBA buffer: dimmed van Wijk cushions, flat headers,
//! one pixel of space between files, hatched small files and faded (non-matching) tiles.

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

/// Renders into `width x height` pixels; layout coordinates are offset by `origin`.
pub fn render(
    layout: &MapLayout,
    width: usize,
    height: usize,
    origin: (f32, f32),
    style: &CushionStyle,
    paint: &Paint<'_>,
) -> Vec<u8> {
    let mut buf = vec![0u8; width * height * 4];
    for px in buf.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 255]);
    }
    let fill = |buf: &mut [u8], x0: f32, y0: f32, x1: f32, y1: f32, c: Rgb| {
        let (xa, xb) = px_range(x0 - origin.0, x1 - origin.0, width);
        let (ya, yb) = px_range(y0 - origin.1, y1 - origin.1, height);
        for y in ya..yb {
            let row = y * width * 4;
            for x in xa..xb {
                let i = row + x * 4;
                buf[i..i + 3].copy_from_slice(&c);
            }
        }
    };
    let fade_to = |c: Rgb, faded: bool| {
        if faded {
            mix(c, BACKGROUND, style.fade)
        } else {
            c
        }
    };

    for h in &layout.headers {
        let base = (paint.header_color)(h);
        let faded = (paint.header_faded)(h);
        let f = h.frame;
        fill(
            &mut buf,
            f.x0,
            f.y0,
            f.x1,
            f.y1,
            fade_to(scale(base, 0.42), faded),
        );
        let s = h.strip;
        fill(
            &mut buf,
            s.x0,
            s.y0,
            f.x1,
            s.y1,
            fade_to(scale(base, 0.78), faded),
        );
    }

    for t in &layout.tiles {
        let base = (paint.tile_color)(t);
        let faded = (paint.tile_faded)(t);
        let base = fade_to(base, faded);
        let (xa, xb) = px_range(t.rect.x0 - origin.0, t.rect.x1 - origin.0, width);
        let (ya, yb) = px_range(t.rect.y0 - origin.1, t.rect.y1 - origin.1, height);
        let c = t.coeffs;
        for y in ya..yb {
            let fy = y as f32 + 0.5 + origin.1;
            let ny = -(2.0 * c[3] * fy + c[2]);
            let row = y * width * 4;
            for x in xa..xb {
                let fx = x as f32 + 0.5 + origin.0;
                let nx = -(2.0 * c[1] * fx + c[0]);
                let cos = (nx * style.light[0] + ny * style.light[1] + style.light[2])
                    / (nx * nx + ny * ny + 1.0).sqrt();
                let mut k = style.ambient + style.diffuse * cos.max(0.0);
                if t.hatched && (x + y) % 4 == 0 {
                    k *= 0.62;
                }
                let px = scale(base, k);
                let i = row + x * 4;
                buf[i..i + 3].copy_from_slice(&px);
            }
        }
    }
    buf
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
}
