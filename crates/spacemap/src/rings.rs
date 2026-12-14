//! Radial and linear partitions of a subtree, one level per ring (Rings) or row (Bands).
//!
//! Both views share one partition: each segment covers `start..end` as a fraction of the root;
//! Rings map the fraction to an angle, Bands to an x coordinate.

use crate::tree::{NodeId, SizeMode, SpaceTree};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub node: NodeId,
    /// 1 for the root's children.
    pub level: u8,
    pub start: f64,
    pub end: f64,
    pub hue: u16,
}

impl Segment {
    pub fn span(&self) -> f64 {
        self.end - self.start
    }
}

/// Number of rings drawn around the centre.
pub const RING_LEVELS: u8 = 4;

/// Partitions `root` into at most `levels` levels; segments narrower than `min_frac` are dropped.
pub fn partition(
    tree: &SpaceTree,
    root: NodeId,
    mode: SizeMode,
    levels: u8,
    min_frac: f64,
) -> Vec<Segment> {
    let mut out = Vec::new();
    let total = tree.node(root).bytes(mode);
    if total == 0 {
        return out;
    }
    let mut stack: Vec<(NodeId, u8, f64, f64, Option<u16>)> = vec![(root, 0, 0.0, 1.0, None)];
    while let Some((id, level, start, end, hue)) = stack.pop() {
        if level >= levels {
            continue;
        }
        let node_bytes = tree.node(id).bytes(mode);
        if node_bytes == 0 {
            continue;
        }
        let span = end - start;
        let mut pos = start;
        for (i, c) in tree.sorted_children(id, mode).into_iter().enumerate() {
            let b = tree.node(c).bytes(mode);
            if b == 0 {
                continue;
            }
            let w = span * b as f64 / node_bytes as f64;
            if w < min_frac {
                break; // sorted: the rest are smaller
            }
            let h = hue.unwrap_or(i as u16);
            out.push(Segment {
                node: c,
                level: level + 1,
                start: pos,
                end: pos + w,
                hue: h,
            });
            if tree.node(c).is_dir {
                stack.push((c, level + 1, pos, pos + w, Some(h)));
            }
            pos += w;
        }
    }
    out.sort_by(|a, b| a.level.cmp(&b.level).then(a.start.total_cmp(&b.start)));
    out
}

/// Segment at a level and fraction (segments must come from [`partition`]).
pub fn hit(segments: &[Segment], level: u8, frac: f64) -> Option<&Segment> {
    segments
        .iter()
        .find(|s| s.level == level && frac >= s.start && frac < s.end)
}

/// Polar hit test for Rings: `(dx, dy)` from the centre, inner radius `r0`, ring width `w`.
/// Angle 0 is 12 o'clock, growing clockwise.
pub fn polar_to_level_frac(dx: f32, dy: f32, r0: f32, w: f32) -> Option<(u8, f64)> {
    let r = (dx * dx + dy * dy).sqrt();
    if r < r0 || w <= 0.0 {
        return None;
    }
    let level = ((r - r0) / w).floor() as i32 + 1;
    if level < 1 || level > i32::from(u8::MAX) {
        return None;
    }
    let mut a = f64::from(dx).atan2(-f64::from(dy));
    if a < 0.0 {
        a += std::f64::consts::TAU;
    }
    Some((level as u8, a / std::f64::consts::TAU))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;
    use crate::tree::ROOT;

    #[test]
    fn partition_levels_and_fractions() {
        let t = sample();
        let segs = partition(&t, ROOT, SizeMode::Logical, RING_LEVELS, 0.0);
        let level1: f64 = segs
            .iter()
            .filter(|s| s.level == 1)
            .map(Segment::span)
            .sum();
        assert!((level1 - 1.0).abs() < 1e-9);
        let games = t.find_rel("Games").unwrap();
        let g = segs.iter().find(|s| s.node == games).unwrap();
        assert!((g.span() - 960.0 / 1300.0).abs() < 1e-9);
        // Children nest within their parent span and keep its hue.
        let steam = t.find_rel("Games/Steam").unwrap();
        let s = segs.iter().find(|s| s.node == steam).unwrap();
        assert_eq!(s.level, 2);
        assert!(s.start >= g.start && s.end <= g.end);
        assert_eq!(s.hue, g.hue);
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        assert_eq!(segs.iter().find(|s| s.node == big).unwrap().level, 3);
        // Levels are capped.
        assert!(partition(&t, ROOT, SizeMode::Logical, 2, 0.0)
            .iter()
            .all(|s| s.level <= 2));
    }

    #[test]
    fn tiny_segments_are_dropped() {
        let t = sample();
        let segs = partition(&t, ROOT, SizeMode::Logical, 4, 0.05);
        let readme = t.find_rel("Games/readme").unwrap();
        assert!(segs.iter().all(|s| s.node != readme));
    }

    #[test]
    fn polar_hit_testing() {
        let t = sample();
        let segs = partition(&t, ROOT, SizeMode::Logical, 4, 0.0);
        // Straight up, in the first ring -> start of the first (largest) segment: Games.
        let (lvl, frac) = polar_to_level_frac(0.0, -55.0, 50.0, 20.0).unwrap();
        assert_eq!(lvl, 1);
        assert!(frac < 0.01);
        assert_eq!(
            hit(&segs, lvl, frac).unwrap().node,
            t.find_rel("Games").unwrap()
        );
        // Pointing left (9 o'clock) is 75 % around.
        let (_, frac) = polar_to_level_frac(-60.0, 0.0, 50.0, 20.0).unwrap();
        assert!((frac - 0.75).abs() < 1e-6);
        assert!(polar_to_level_frac(1.0, 1.0, 50.0, 20.0).is_none());
    }
}
