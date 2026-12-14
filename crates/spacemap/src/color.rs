//! Colours: equal-intensity folder hues (OKLCH), the age ramp, change colours, text contrast.

use crate::format::{DAY, YEAR};

pub type Rgb = [u8; 3];

/// OKLCH (lightness 0..1, chroma, hue degrees) to gamma-encoded sRGB, clipped to gamut.
pub fn oklch(l: f32, c: f32, h_deg: f32) -> Rgb {
    let h = h_deg.to_radians();
    oklab(l, c * h.cos(), c * h.sin())
}

pub fn oklab(l: f32, a: f32, b: f32) -> Rgb {
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let (l3, m3, s3) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
    let r = 4.076_741_7 * l3 - 3.307_711_6 * m3 + 0.230_969_94 * s3;
    let g = -1.268_438 * l3 + 2.609_757_4 * m3 - 0.341_319_38 * s3;
    let bl = -0.004_196_086 * l3 - 0.703_418_6 * m3 + 1.707_614_7 * s3;
    [encode(r), encode(g), encode(bl)]
}

fn encode(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.003_130_8 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round() as u8
}

fn decode(v: u8) -> f32 {
    let s = f32::from(v) / 255.0;
    if s <= 0.040_45 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance (0 = black, 1 = white).
pub fn luminance(c: Rgb) -> f32 {
    0.2126 * decode(c[0]) + 0.7152 * decode(c[1]) + 0.0722 * decode(c[2])
}

/// OKLab lightness of an sRGB colour (perceived intensity).
pub fn lightness(c: Rgb) -> f32 {
    let (r, g, b) = (decode(c[0]), decode(c[1]), decode(c[2]));
    let l = 0.412_221_47 * r + 0.536_332_55 * g + 0.051_445_995 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
    let s = 0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b;
    0.210_454_26 * l.cbrt() + 0.793_617_8 * m.cbrt() - 0.004_072_047 * s.cbrt()
}

/// Black or white, whichever contrasts more with the background.
pub fn text_on(bg: Rgb) -> Rgb {
    let l = luminance(bg);
    let vs_black = (l + 0.05) / 0.05;
    let vs_white = 1.05 / (l + 0.05);
    if vs_black >= vs_white {
        [0, 0, 0]
    } else {
        [255, 255, 255]
    }
}

pub const HUE_COUNT: usize = 8;
/// Blue, green, brown, purple, pink, orange, teal, olive.
const HUES: [f32; HUE_COUNT] = [250.0, 150.0, 62.0, 305.0, 355.0, 42.0, 195.0, 108.0];
pub const FOLDER_L: f32 = 0.62;
pub const FOLDER_C: f32 = 0.095;

/// One of eight hues of the same perceived intensity, one per top-level folder.
pub fn folder_hue(index: u16) -> Rgb {
    oklch(FOLDER_L, FOLDER_C, HUES[index as usize % HUE_COUNT])
}

pub fn scale(c: Rgb, k: f32) -> Rgb {
    [
        (f32::from(c[0]) * k).clamp(0.0, 255.0) as u8,
        (f32::from(c[1]) * k).clamp(0.0, 255.0) as u8,
        (f32::from(c[2]) * k).clamp(0.0, 255.0) as u8,
    ]
}

pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2])]
}

pub const BACKGROUND: Rgb = [24, 26, 31];

// ---------------------------------------------------------------- age

pub const AGE_RECENT: u64 = 30 * DAY;
pub const AGE_OLD: u64 = 5 * YEAR;

/// 0 for anything changed in the last 30 days, 1 for five years or more, log-scaled between.
pub fn age_t(age_secs: u64) -> f32 {
    if age_secs <= AGE_RECENT {
        return 0.0;
    }
    if age_secs >= AGE_OLD {
        return 1.0;
    }
    let lo = (AGE_RECENT as f64).ln();
    let hi = (AGE_OLD as f64).ln();
    (((age_secs as f64).ln() - lo) / (hi - lo)) as f32
}

/// Age bucket used by the legend and tests: 0 recent, 1 months, 2 a year+, 3 two years+, 4 five years+.
pub fn age_bucket(age_secs: u64) -> u8 {
    match age_secs {
        s if s >= AGE_OLD => 4,
        s if s >= 2 * YEAR => 3,
        s if s >= YEAR => 2,
        s if s > AGE_RECENT => 1,
        _ => 0,
    }
}

pub const AGE_GREY: Rgb = [70, 72, 77];
pub fn age_amber() -> Rgb {
    oklch(0.80, 0.165, 72.0)
}

/// Grey for recent, bright amber past five years.
pub fn age_color(age_secs: u64) -> Rgb {
    let t = age_t(age_secs);
    // Interpolate in OKLab so the ramp brightens evenly.
    let (l0, l1) = (0.42_f32, 0.80_f32);
    let c = 0.165 * t * t.sqrt();
    oklch(l0 + (l1 - l0) * t, c, 72.0 - 10.0 * (1.0 - t))
}

// ---------------------------------------------------------------- change

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    New,
    Grew,
    Shrank,
    Same,
}

pub const CHANGE_SAME: Rgb = [62, 64, 70];
pub fn change_shrank() -> Rgb {
    oklch(0.62, 0.13, 245.0)
}
pub fn change_grew() -> Rgb {
    oklch(0.66, 0.15, 350.0)
}
pub fn change_new() -> Rgb {
    oklch(0.60, 0.19, 305.0)
}

/// `ratio` is |delta| / max(before, after) in 0..1; small changes stay close to grey.
pub fn change_color(kind: Change, ratio: f32) -> Rgb {
    let t = 0.35 + 0.65 * ratio.clamp(0.0, 1.0).sqrt();
    match kind {
        Change::Same => CHANGE_SAME,
        Change::New => change_new(),
        Change::Grew => mix(CHANGE_SAME, change_grew(), t),
        Change::Shrank => mix(CHANGE_SAME, change_shrank(), t),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_hues_share_one_intensity() {
        let ls: Vec<f32> = (0..8).map(|i| lightness(folder_hue(i))).collect();
        for l in &ls {
            assert!((l - FOLDER_L).abs() < 0.015, "{ls:?}");
        }
        // All distinct.
        for i in 0..8 {
            for j in i + 1..8 {
                assert_ne!(folder_hue(i), folder_hue(j));
            }
        }
        assert_eq!(folder_hue(9), folder_hue(1));
    }

    #[test]
    fn text_contrast_picks_black_or_white() {
        assert_eq!(text_on([250, 220, 120]), [0, 0, 0]);
        assert_eq!(text_on([30, 30, 60]), [255, 255, 255]);
        assert_eq!(text_on(age_amber()), [0, 0, 0]);
        assert_eq!(text_on(AGE_GREY), [255, 255, 255]);
    }

    #[test]
    fn age_ramp_is_monotonic_and_bucketed() {
        assert_eq!(age_t(0), 0.0);
        assert_eq!(age_t(AGE_RECENT), 0.0);
        assert_eq!(age_t(6 * YEAR), 1.0);
        let mut prev = -1.0;
        for days in [31, 90, 365, 730, 1500, 1826] {
            let t = age_t(days * DAY);
            assert!(t > prev);
            prev = t;
        }
        assert_eq!(age_bucket(DAY), 0);
        assert_eq!(age_bucket(100 * DAY), 1);
        assert_eq!(age_bucket(400 * DAY), 2);
        assert_eq!(age_bucket(3 * YEAR), 3);
        assert_eq!(age_bucket(5 * YEAR), 4);
        assert!(lightness(age_color(6 * YEAR)) > lightness(age_color(DAY)) + 0.3);
    }

    #[test]
    fn change_colours_differ() {
        let same = change_color(Change::Same, 1.0);
        assert_ne!(change_color(Change::Grew, 1.0), same);
        assert_ne!(change_color(Change::Shrank, 1.0), same);
        assert_ne!(change_color(Change::New, 0.0), same);
        // A tiny growth is closer to grey than a doubling.
        let small = change_color(Change::Grew, 0.01);
        let big = change_color(Change::Grew, 1.0);
        let dist = |a: Rgb, b: Rgb| {
            (0..3)
                .map(|i| (i32::from(a[i]) - i32::from(b[i])).abs())
                .sum::<i32>()
        };
        assert!(dist(small, same) < dist(big, same));
    }
}
