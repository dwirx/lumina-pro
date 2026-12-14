//! Bands view: one row per level (an icicle chart), built on the same partition as Rings.

pub use crate::rings::{hit, partition, Segment};

/// Rows shown in the Bands view.
pub const BAND_LEVELS: u8 = 8;

/// Level (1-based) and fraction for a point in a Bands view of `width` and row height `row_h`.
pub fn point_to_level_frac(x: f32, y: f32, width: f32, row_h: f32) -> Option<(u8, f64)> {
    if x < 0.0 || y < 0.0 || x >= width || row_h <= 0.0 {
        return None;
    }
    let level = (y / row_h).floor() as u32 + 1;
    (level <= u32::from(u8::MAX)).then(|| (level as u8, f64::from(x / width)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_map_to_levels() {
        assert_eq!(point_to_level_frac(50.0, 5.0, 100.0, 20.0), Some((1, 0.5)));
        assert_eq!(point_to_level_frac(0.0, 45.0, 100.0, 20.0), Some((3, 0.0)));
        assert_eq!(point_to_level_frac(100.0, 5.0, 100.0, 20.0), None);
    }
}
