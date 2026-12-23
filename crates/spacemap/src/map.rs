//! Nested squarified treemap with merged headers and van Wijk cushion coefficients.

use crate::geom::{squarify, Rect};
use crate::tree::{NodeId, SizeMode, SpaceTree};

/// A folder weighing this share of its parent or more joins the parent's header.
pub const MERGE_RATIO: f64 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapOptions {
    pub mode: SizeMode,
    /// Height of a folder header strip, in pixels.
    pub header_h: f32,
    /// Padding between a folder frame and its content.
    pub pad: f32,
    /// Items smaller than this many square pixels are gathered into one hatched "rest" tile.
    pub min_area: f32,
    /// Tiles with a side smaller than this are hatched.
    pub hatch_side: f32,
    pub max_depth: u16,
    /// Cushion ridge height at depth 0 and its decay per level.
    pub cushion_h: f32,
    pub cushion_f: f32,
}

impl Default for MapOptions {
    fn default() -> Self {
        Self {
            mode: SizeMode::Logical,
            header_h: 17.0,
            pad: 2.0,
            min_area: 30.0,
            hatch_side: 7.0,
            max_depth: 24,
            cushion_h: 0.5,
            cushion_f: 0.75,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileKind {
    File,
    /// A folder too small to open up.
    Folder,
    /// Many small items of one folder gathered together.
    Rest {
        count: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub node: NodeId,
    pub rect: Rect,
    pub kind: TileKind,
    /// Index of the top-level item this tile belongs to (0..8 cycles the palette).
    pub hue: u16,
    pub depth: u16,
    /// Accumulated cushion surface coefficients `[s1x, s2x, s1y, s2y]`.
    pub coeffs: [f32; 4],
    pub hatched: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Header {
    /// First is the folder that owns the frame; the rest are merged descendants (each >= 90 %).
    pub chain: Vec<NodeId>,
    pub strip: Rect,
    pub frame: Rect,
    pub hue: u16,
    pub depth: u16,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MapLayout {
    pub root: NodeId,
    pub bounds: Rect,
    pub tiles: Vec<Tile>,
    pub headers: Vec<Header>,
}

impl MapLayout {
    pub fn hit_tile(&self, x: f32, y: f32) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.rect.contains(x, y))
    }

    /// Innermost header whose strip contains the point.
    pub fn hit_header(&self, x: f32, y: f32) -> Option<&Header> {
        self.headers.iter().rev().find(|h| h.strip.contains(x, y))
    }

    /// Innermost header frame containing the point (the branch under the cursor).
    pub fn branch_at(&self, x: f32, y: f32) -> Option<&Header> {
        self.headers
            .iter()
            .filter(|h| h.frame.contains(x, y))
            .max_by_key(|h| h.depth)
    }
}

/// Folders that join `dir`'s header: each next one weighs >= [`MERGE_RATIO`] of the previous.
pub fn merge_chain(tree: &SpaceTree, dir: NodeId, mode: SizeMode) -> Vec<NodeId> {
    let mut chain = vec![dir];
    let mut cur = dir;
    loop {
        let node = tree.node(cur);
        let total = node.bytes(mode);
        if total == 0 {
            break;
        }
        let biggest = tree
            .children(cur)
            .iter()
            .copied()
            .max_by_key(|c| tree.node(*c).bytes(mode));
        match biggest {
            Some(c)
                if tree.node(c).is_dir
                    && tree.node(c).bytes(mode) as f64 >= total as f64 * MERGE_RATIO =>
            {
                chain.push(c);
                cur = c;
            }
            _ => break,
        }
    }
    chain
}

/// Items displayed in the body of a merged header: the last folder's children plus the
/// small siblings left behind at each merged level. Sorted largest first.
pub fn chain_items(tree: &SpaceTree, chain: &[NodeId], mode: SizeMode) -> Vec<NodeId> {
    let mut items = Vec::new();
    for (k, dir) in chain.iter().enumerate() {
        let next = chain.get(k + 1).copied();
        items.extend(
            tree.children(*dir)
                .iter()
                .copied()
                .filter(|c| Some(*c) != next),
        );
    }
    items.retain(|c| tree.node(*c).bytes(mode) > 0);
    items.sort_by_key(|a| std::cmp::Reverse(tree.node(*a).bytes(mode)));
    items
}

pub fn add_ridge(c: &mut [f32; 4], r: Rect, h: f32) {
    let w = r.x1 - r.x0;
    let hh = r.y1 - r.y0;
    if w > 0.0 {
        c[0] += 4.0 * h * (r.x1 + r.x0) / w;
        c[1] -= 4.0 * h / w;
    }
    if hh > 0.0 {
        c[2] += 4.0 * h * (r.y1 + r.y0) / hh;
        c[3] -= 4.0 * h / hh;
    }
}

/// Lays out `root`'s content into `bounds`. The root gets no header (the path bar shows it).
pub fn layout(tree: &SpaceTree, root: NodeId, bounds: Rect, opts: &MapOptions) -> MapLayout {
    let mut out = MapLayout {
        root,
        bounds,
        tiles: Vec::new(),
        headers: Vec::new(),
    };
    if !tree.node(root).is_dir {
        out.tiles.push(Tile {
            node: root,
            rect: bounds,
            kind: TileKind::File,
            hue: 0,
            depth: 0,
            coeffs: ridge_of(bounds, opts.cushion_h),
            hatched: false,
        });
        return out;
    }
    let mut items = tree.sorted_children(root, opts.mode);
    items.retain(|c| tree.node(*c).bytes(opts.mode) > 0);
    let mut l = Layouter {
        tree,
        opts,
        out: &mut out,
    };
    l.body(&items, bounds, 1, None, [0.0; 4]);
    out
}

fn ridge_of(r: Rect, h: f32) -> [f32; 4] {
    let mut c = [0.0; 4];
    add_ridge(&mut c, r, h);
    c
}

/// `weights` are already sorted; only the combined tail tile can be out of order.
fn layout_weights(mut weights: Vec<f64>, rest: Option<f64>, bounds: Rect) -> Vec<Rect> {
    let Some(rest) = rest else {
        return squarify(&weights, bounds);
    };
    // Insert after equal weights to preserve the previous stable sort's tie order.
    let index = weights.partition_point(|weight| *weight >= rest);
    weights.insert(index, rest);
    let mut rects = squarify(&weights, bounds);
    rects[index..].rotate_left(1);
    rects
}

struct Layouter<'a> {
    tree: &'a SpaceTree,
    opts: &'a MapOptions,
    out: &'a mut MapLayout,
}

impl Layouter<'_> {
    fn ridge(&self, depth: u16) -> f32 {
        self.opts.cushion_h * self.opts.cushion_f.powi(i32::from(depth))
    }

    /// Lays out `items` (sorted desc) inside `body`. `hue` is None at the top level.
    fn body(
        &mut self,
        items: &[NodeId],
        body: Rect,
        depth: u16,
        hue: Option<u16>,
        coeffs: [f32; 4],
    ) {
        if items.is_empty() || body.is_empty() {
            return;
        }
        let mode = self.opts.mode;
        let total: u64 = items.iter().map(|c| self.tree.node(*c).bytes(mode)).sum();
        if total == 0 {
            return;
        }
        let px_per_byte = body.area() as f64 / total as f64;
        // Gather the tail of tiny items into one "rest" tile.
        let mut keep = items.len();
        while keep > 1
            && (self.tree.node(items[keep - 1]).bytes(mode) as f64 * px_per_byte)
                < self.opts.min_area as f64
        {
            keep -= 1;
        }
        let rest = &items[keep..];
        let (kept, rest) = if rest.len() == 1 {
            (items, &items[..0])
        } else {
            (&items[..keep], rest)
        };
        let weights: Vec<f64> = kept
            .iter()
            .map(|c| self.tree.node(*c).bytes(mode) as f64)
            .collect();
        let rest_weight = (!rest.is_empty()).then(|| {
            rest.iter()
                .map(|c| self.tree.node(*c).bytes(mode))
                .sum::<u64>() as f64
        });
        let rects = layout_weights(weights, rest_weight, body);

        for (i, node_id) in kept.iter().enumerate() {
            let tile_hue = hue.unwrap_or(i as u16);
            self.item(*node_id, rects[i], depth, tile_hue, coeffs);
        }
        if !rest.is_empty() {
            let r = *rects.last().expect("rest rect");
            let parent = self.tree.node(rest[0]).parent;
            let mut c = coeffs;
            add_ridge(&mut c, r, self.ridge(depth));
            self.out.tiles.push(Tile {
                node: parent,
                rect: gap(r),
                kind: TileKind::Rest {
                    count: rest.len() as u32,
                },
                hue: hue.unwrap_or(kept.len() as u16),
                depth,
                coeffs: c,
                hatched: true,
            });
        }
    }

    fn item(&mut self, id: NodeId, r: Rect, depth: u16, hue: u16, coeffs: [f32; 4]) {
        if r.is_empty() {
            return;
        }
        let node = self.tree.node(id);
        let mut c = coeffs;
        add_ridge(&mut c, r, self.ridge(depth));
        let opts = self.opts;
        let can_open = node.is_dir
            && depth < opts.max_depth
            && r.width() >= 28.0
            && r.height() >= opts.header_h + 10.0
            && !self.tree.children(id).is_empty();
        if !can_open {
            let small = r.width() < opts.hatch_side || r.height() < opts.hatch_side;
            self.out.tiles.push(Tile {
                node: id,
                rect: gap(r),
                kind: if node.is_dir {
                    TileKind::Folder
                } else {
                    TileKind::File
                },
                hue,
                depth,
                coeffs: c,
                hatched: small,
            });
            return;
        }
        let chain = merge_chain(self.tree, id, opts.mode);
        let strip = Rect::new(r.x0, r.y0, r.x1, r.y0 + opts.header_h);
        let body = r.shrink(opts.pad, opts.header_h, opts.pad + 1.0, opts.pad + 1.0);
        let items = chain_items(self.tree, &chain, opts.mode);
        self.out.headers.push(Header {
            chain,
            strip,
            frame: gap(r),
            hue,
            depth,
        });
        self.body(&items, body, depth + 1, Some(hue), c);
    }
}

/// One pixel of space between neighbours (right and bottom edges).
fn gap(r: Rect) -> Rect {
    if r.width() > 2.0 && r.height() > 2.0 {
        Rect::new(r.x0, r.y0, r.x1 - 1.0, r.y1 - 1.0)
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;
    use crate::tree::{SpaceTreeBuilder, ROOT};

    #[test]
    fn layout_weights_matches_stable_sort() {
        let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
        for weights in [vec![], vec![8.0], vec![8.0, 6.0, 6.0, 2.0]] {
            for rest in [None, Some(12.0), Some(6.0), Some(1.0)] {
                let all: Vec<_> = weights.iter().copied().chain(rest).collect();
                let mut order: Vec<_> = (0..all.len()).collect();
                order.sort_by(|&a, &b| f64::total_cmp(&all[b], &all[a]));
                let sorted: Vec<_> = order.iter().map(|&i| all[i]).collect();
                let mut expected = vec![Rect::default(); all.len()];
                for (i, rect) in order.into_iter().zip(squarify(&sorted, bounds)) {
                    expected[i] = rect;
                }
                assert_eq!(layout_weights(weights.clone(), rest, bounds), expected);
            }
        }
    }

    #[test]
    fn merges_dominant_folder_into_header() {
        let t = sample();
        let games = t.find_rel("Games").unwrap();
        let steam = t.find_rel("Games/Steam").unwrap();
        // Steam is 950 of 960 bytes (98.9 %) -> joins.
        assert_eq!(
            merge_chain(&t, games, SizeMode::Logical),
            vec![games, steam]
        );
        // Photos has only a file.
        let photos = t.find_rel("Photos").unwrap();
        assert_eq!(merge_chain(&t, photos, SizeMode::Logical), vec![photos]);
        // Body of the merged header: Steam's files plus Games' leftover readme.
        let items = chain_items(&t, &[games, steam], SizeMode::Logical);
        let names: Vec<&str> = items.iter().map(|i| &*t.node(*i).name).collect();
        assert_eq!(names, ["big.pak", "small.pak", "readme"]);
    }

    #[test]
    fn merge_threshold_is_ninety_percent() {
        let mut b = SpaceTreeBuilder::new("/x", "x");
        let a = b.add_dir(ROOT, "a", 0);
        let big = b.add_dir(a, "big", 0);
        b.add_file(big, "f", 89, 0, 0);
        b.add_file(a, "g", 11, 0, 0);
        let t = b.finish();
        assert_eq!(merge_chain(&t, a, SizeMode::Logical).len(), 1);
        let mut b = SpaceTreeBuilder::new("/x", "x");
        let a = b.add_dir(ROOT, "a", 0);
        let big = b.add_dir(a, "big", 0);
        b.add_file(big, "f", 90, 0, 0);
        b.add_file(a, "g", 10, 0, 0);
        let t = b.finish();
        assert_eq!(merge_chain(&t, a, SizeMode::Logical).len(), 2);
    }

    #[test]
    fn layout_covers_and_assigns_top_level_hues() {
        let t = sample();
        let bounds = Rect::new(0.0, 0.0, 800.0, 600.0);
        let l = layout(&t, ROOT, bounds, &MapOptions::default());
        // Games opened up with a merged header "Games › Steam".
        let games = t.find_rel("Games").unwrap();
        let h = l
            .headers
            .iter()
            .find(|h| h.chain[0] == games)
            .expect("games header");
        assert_eq!(h.chain.len(), 2);
        // Every file tile is inside the bounds, tiles do not overlap.
        for a in &l.tiles {
            assert!(a.rect.x0 >= 0.0 && a.rect.y1 <= 600.0);
        }
        for i in 0..l.tiles.len() {
            for j in i + 1..l.tiles.len() {
                let (a, c) = (l.tiles[i].rect, l.tiles[j].rect);
                let ox = (a.x1.min(c.x1) - a.x0.max(c.x0)).max(0.0);
                let oy = (a.y1.min(c.y1) - a.y0.max(c.y0)).max(0.0);
                assert!(ox * oy < 0.01);
            }
        }
        // Tiles under Games share Games' hue; Photos' differ.
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        let a = t.find_rel("Photos/a.jpg").unwrap();
        let hb = l.tiles.iter().find(|x| x.node == big).unwrap().hue;
        let ha = l.tiles.iter().find(|x| x.node == a).unwrap().hue;
        assert_ne!(hb, ha);
        assert_eq!(hb, h.hue);
        // Hit testing finds the big file in its rectangle and the branch is Games.
        let r = l.tiles.iter().find(|x| x.node == big).unwrap().rect;
        let (cx, cy) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        assert_eq!(l.hit_tile(cx, cy).unwrap().node, big);
        assert_eq!(l.branch_at(cx, cy).unwrap().chain[0], games);
        // Areas are proportional: big.pak (900) vs a.jpg (300).
        let ra = l.tiles.iter().find(|x| x.node == a).unwrap().rect;
        assert!(r.area() > ra.area() * 2.0);
    }

    #[test]
    fn tiny_items_are_gathered_and_hatched() {
        let mut b = SpaceTreeBuilder::new("/x", "x");
        b.add_file(ROOT, "huge", 1_000_000, 0, 0);
        for i in 0..500 {
            b.add_file(ROOT, format!("tiny{i}"), 1, 0, 0);
        }
        let t = b.finish();
        let l = layout(
            &t,
            ROOT,
            Rect::new(0.0, 0.0, 400.0, 300.0),
            &MapOptions::default(),
        );
        assert_eq!(l.tiles.len(), 2);
        let rest = l
            .tiles
            .iter()
            .find(|x| matches!(x.kind, TileKind::Rest { .. }))
            .unwrap();
        assert_eq!(rest.kind, TileKind::Rest { count: 500 });
        assert!(rest.hatched);
    }

    #[test]
    fn size_mode_changes_layout() {
        let t = sample();
        let bounds = Rect::new(0.0, 0.0, 400.0, 300.0);
        let notes = t.find_rel("notes.txt").unwrap();
        let photos = t.find_rel("Photos").unwrap();
        let mut o = MapOptions::default();
        let l = layout(&t, ROOT, bounds, &o);
        let area = |l: &MapLayout, n| {
            l.tiles
                .iter()
                .find(|x| x.node == n)
                .map_or(0.0, |x| x.rect.area())
        };
        assert!(area(&l, notes) < area(&l, t.find_rel("Photos/a.jpg").unwrap()));
        o.mode = SizeMode::OnDisk;
        let l2 = layout(&t, ROOT, bounds, &o);
        // On disk notes.txt (4096) outweighs Photos (300).
        let photos_area = l2
            .headers
            .iter()
            .find(|h| h.chain[0] == photos)
            .map(|h| h.frame.area())
            .unwrap_or_else(|| area(&l2, photos));
        assert!(area(&l2, notes) > photos_area);
    }

    #[test]
    fn cushion_ridge_peaks_in_the_middle() {
        let mut c = [0.0; 4];
        let r = Rect::new(10.0, 20.0, 110.0, 70.0);
        add_ridge(&mut c, r, 0.5);
        // Surface normal x-component is zero at the centre and points outwards at the edges.
        let nx = |x: f32| -(2.0 * c[1] * x + c[0]);
        assert!(nx(60.0).abs() < 1e-4);
        assert!(nx(11.0) < 0.0 && nx(109.0) > 0.0);
    }
}
