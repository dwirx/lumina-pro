//! Disk space map core used by Lumina Pro's Space explorer.
//!
//! Everything except [`ui`] is plain logic with no GUI dependency, so it is unit tested on
//! Windows, Linux and macOS alike:
//!
//! - [`tree`]: compact space tree (size, size on disk, last modification) per node.
//! - [`map`]: nested squarified treemap with merged headers and van Wijk cushion coefficients.
//! - [`cushion`]: renders the map once into an RGBA buffer (soft relief, 1 px gaps, hatching).
//! - [`rings`] / [`bands`]: sunburst (one ring per level) and icicle (one row per level) layouts.
//! - [`color`]: equal-intensity folder hues, age ramp, change colours, text contrast.
//! - [`filter`]: `steam`, `*.mp4|*.mkv`, `>1GB`, `>2y` query language.
//! - [`ideas`]: clean-up ideas (big files, sleeping data, archives, duplicates...).
//! - [`snapshot`]: persisted scan snapshots and change-over-time diffs.
//! - [`sizes`]: size-on-disk helpers (NTFS compression, sparse, cloud placeholders, Unix blocks).
//! - [`scan`]: a small portable scanner (used by tests and the demo).

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod bands;
pub mod color;
pub mod cushion;
pub mod filter;
pub mod format;
pub mod geom;
pub mod ideas;
pub mod map;
pub mod rings;
pub mod scan;
pub mod sizes;
pub mod snapshot;
pub mod tree;
pub mod ui;

pub use tree::{NodeId, SizeMode, SpaceTree, SpaceTreeBuilder};
