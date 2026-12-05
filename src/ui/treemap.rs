//! Interactive Bruls-Huizing-van Wijk Squarified Treemap for Lumina Pro's WizTree Analyzer.
//!
//! Computes exact proportional, near-square layout rectangles with zero NaN or overlap,
//! renders beveled dark-mode category tiles with strict text clipping, hover tooltips,
//! selection highlight, double-click folder drill-down, and a right-click context menu.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::{
    Align2, Color32, CursorIcon, FontId, Id, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2,
};

use crate::types::{format_bytes, DiskEntry, FileCategory, FileSearchItem};
use crate::ui::theme;

// ---------------------------------------------------------------------------
// Data Model & Actions
// ---------------------------------------------------------------------------

/// Normalized entry fed into the squarified treemap layout engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreemapItem {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub file_count: u64,
    pub is_dir: bool,
    pub category: FileCategory,
    /// Lowercase extension without leading dot (empty for directories or extensionless files).
    pub ext: String,
    /// When `true`, this block represents an extension bucket (used in File Types view).
    pub is_extension_bucket: bool,
}

impl TreemapItem {
    pub fn from_disk_entry(entry: &DiskEntry) -> Self {
        let ext = if entry.is_dir {
            String::new()
        } else {
            extract_lowercase_ext(&entry.name)
        };
        Self {
            name: entry.name.clone(),
            path: entry.path.clone(),
            size_bytes: entry.size_bytes,
            file_count: entry.file_count,
            is_dir: entry.is_dir,
            category: entry.category,
            ext,
            is_extension_bucket: false,
        }
    }

    pub fn from_file_search_item(item: &FileSearchItem) -> Self {
        Self {
            name: item.name.clone(),
            path: item.path.clone(),
            size_bytes: item.size_bytes,
            file_count: 1,
            is_dir: false,
            category: item.category,
            ext: item.ext.trim_start_matches('.').to_ascii_lowercase(),
            is_extension_bucket: false,
        }
    }
}

/// Positioned treemap rectangle produced by [`compute_squarified_treemap`].
#[derive(Debug, Clone)]
pub struct TreemapBlock {
    pub item: TreemapItem,
    pub rect: Rect,
    /// Proportional share of total bytes represented in the treemap (`0.0..=1.0`).
    pub share: f32,
}

/// Optional highlight/dim filter applied while painting treemap blocks.
#[derive(Debug, Clone, Default)]
pub struct TreemapFilter<'a> {
    pub ext: Option<&'a str>,
    pub category: Option<FileCategory>,
    pub query: Option<&'a str>,
}

impl<'a> TreemapFilter<'a> {
    pub fn is_active(&self) -> bool {
        self.ext.is_some_and(|e| !e.trim().is_empty())
            || self.category.is_some()
            || self.query.is_some_and(|q| !q.trim().is_empty())
    }

    pub fn matches(&self, item: &TreemapItem) -> bool {
        if let Some(cat) = self.category {
            if item.category != cat {
                return false;
            }
        }
        if let Some(ext) = self.ext {
            let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() {
                let item_ext = item.ext.trim_start_matches('.').to_ascii_lowercase();
                if item_ext != norm {
                    return false;
                }
            }
        }
        if let Some(query) = self.query {
            let q = query.trim().to_ascii_lowercase();
            if !q.is_empty() {
                if let Some(wild_ext) = q.strip_prefix("*.") {
                    let item_ext = item.ext.trim_start_matches('.').to_ascii_lowercase();
                    if item_ext != wild_ext {
                        return false;
                    }
                } else if !item.name.to_ascii_lowercase().contains(&q) {
                    return false;
                }
            }
        }
        true
    }
}

/// User interaction emitted by [`render_treemap`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TreemapAction {
    #[default]
    None,
    /// Single-clicked a block (selects it in the synced table).
    Select(PathBuf),
    /// Double-clicked a folder block (drills down into that directory).
    DrillDown(PathBuf),
    /// Clicked an extension bucket in File Types treemap mode.
    FilterExtension(String),
    /// Context menu: Open/reveal in Windows Explorer.
    OpenInExplorer(PathBuf),
    /// Context menu: Copy full path to clipboard.
    CopyPath(PathBuf),
    /// Context menu: Request safe 2-step move to Recycle Bin.
    RequestRecycle(PathBuf),
}

// ---------------------------------------------------------------------------
// Dark-Mode WizTree Color Palette
// ---------------------------------------------------------------------------

/// Distinct, refined dark-mode accent color per [`FileCategory`].
pub fn file_category_color(category: FileCategory) -> Color32 {
    match category {
        FileCategory::Video => Color32::from_rgb(0xF4, 0x3F, 0x5E), // Coral
        FileCategory::Audio => Color32::from_rgb(0xA8, 0x55, 0xF7), // Violet
        FileCategory::Image => Color32::from_rgb(0x10, 0xB9, 0x81), // Emerald
        FileCategory::Archive => Color32::from_rgb(0xF5, 0x9E, 0x0B), // Amber
        FileCategory::Executable => Color32::from_rgb(0x0E, 0xA5, 0xE9), // Sky
        FileCategory::Document => Color32::from_rgb(0x3B, 0x82, 0xF6), // Blue
        FileCategory::Code => Color32::from_rgb(0x14, 0xB8, 0xA6),  // Teal
        FileCategory::DiskImage => Color32::from_rgb(0xEC, 0x48, 0x99), // Pink
        FileCategory::System => Color32::from_rgb(0x64, 0x74, 0x8B), // Slate
        FileCategory::Other => Color32::from_rgb(0x47, 0x55, 0x69), // Muted Steel
    }
}

/// Ordered legend categories shown in the treemap header.
pub const LEGEND_CATEGORIES: [FileCategory; 9] = [
    FileCategory::Video,
    FileCategory::Archive,
    FileCategory::Executable,
    FileCategory::Image,
    FileCategory::Audio,
    FileCategory::Code,
    FileCategory::Document,
    FileCategory::DiskImage,
    FileCategory::System,
];

/// Returns `(fill, border, highlight_bevel)` colors for a treemap block.
fn block_palette(
    item: &TreemapItem,
    hovered: bool,
    selected: bool,
    dimmed: bool,
) -> (Color32, Color32, Color32) {
    let base = if item.is_dir {
        // Folder containers get a warm-tinted dark slate subtly infused with their dominant category.
        let warm_folder = Color32::from_rgb(0xD9, 0x9B, 0x38);
        if item.category == FileCategory::Other {
            warm_folder
        } else {
            blend_rgb(warm_folder, file_category_color(item.category), 0.35)
        }
    } else {
        file_category_color(item.category)
    };

    // Dark-mode surface fill keeps crisp contrast for white/light labels.
    let fill_mix = if item.is_dir { 0.34 } else { 0.56 };
    let mut fill = blend_rgb(theme::SURFACE_ALT, base, fill_mix);
    let mut border = blend_rgb(theme::BG_DARK, base, if item.is_dir { 0.72 } else { 0.45 });
    let mut bevel = blend_rgb(fill, Color32::WHITE, 0.22);

    if dimmed {
        fill = blend_rgb(theme::SURFACE_ALT, fill, 0.26);
        border = blend_rgb(theme::BG_DARK, border, 0.35);
        bevel = blend_rgb(fill, Color32::WHITE, 0.06);
    } else if selected {
        fill = blend_rgb(fill, Color32::WHITE, 0.16);
        border = Color32::from_rgb(0xF8, 0xFA, 0xFC);
        bevel = Color32::from_rgba_unmultiplied(255, 255, 255, 110);
    } else if hovered {
        fill = blend_rgb(fill, Color32::WHITE, 0.12);
        border = blend_rgb(base, Color32::WHITE, 0.45);
        bevel = blend_rgb(fill, Color32::WHITE, 0.30);
    }

    (fill, border, bevel)
}

fn blend_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let r = (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t).round() as u8;
    let g = (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t).round() as u8;
    let bl = (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t).round() as u8;
    Color32::from_rgb(r, g, bl)
}

pub(crate) fn extract_lowercase_ext(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// UI-side safety rail matching backend protection rules (prevents accidental Recycle on OS roots).
pub(crate) fn is_safe_to_recycle(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    if trimmed.len() <= 2 {
        // Drive root like "C:" or empty
        return false;
    }
    if path.parent().is_none() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();
    // Reject top-level critical Windows folders on any drive letter (e.g. "c:\windows").
    let after_drive = if lower.as_bytes().get(1) == Some(&b':') {
        lower.get(2..).unwrap_or("")
    } else {
        lower.as_str()
    };

    !matches!(
        after_drive,
        "" | "\\windows"
            | "\\program files"
            | "\\program files (x86)"
            | "\\programdata"
            | "\\users"
            | "\\system volume information"
            | "\\$recycle.bin"
            | "\\recovery"
            | "\\boot"
    )
}

// ---------------------------------------------------------------------------
// Bruls-Huizing-van Wijk Squarified Treemap Algorithm
// ---------------------------------------------------------------------------

/// Computes a true Bruls-Huizing-van Wijk squarified treemap inside `bounds`.
///
/// Guarantees:
/// - Zero NaN or non-finite coordinates.
/// - Every emitted block lies strictly within `bounds` with non-negative area.
/// - Exact proportional area conservation (sum of block areas == `bounds.area()`).
/// - Pairwise non-overlapping interiors.
pub fn compute_squarified_treemap(items: &[TreemapItem], bounds: Rect) -> Vec<TreemapBlock> {
    if items.is_empty()
        || !bounds.is_positive()
        || !bounds.min.x.is_finite()
        || !bounds.min.y.is_finite()
        || !bounds.max.x.is_finite()
        || !bounds.max.y.is_finite()
    {
        return Vec::new();
    }

    let mut weighted: Vec<&TreemapItem> = items.iter().filter(|i| i.size_bytes > 0).collect();
    if weighted.is_empty() {
        return Vec::new();
    }

    // Sort descending by size (deterministic tie-break by name, then path).
    weighted.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_bytes: f64 = weighted.iter().map(|i| i.size_bytes as f64).sum();
    if total_bytes <= 0.0 || !total_bytes.is_finite() {
        return Vec::new();
    }

    let mut rem_x = bounds.min.x as f64;
    let mut rem_y = bounds.min.y as f64;
    let mut rem_w = (bounds.max.x as f64 - rem_x).max(0.0);
    let mut rem_h = (bounds.max.y as f64 - rem_y).max(0.0);
    let total_area = rem_w * rem_h;
    if total_area <= 0.0 || !total_area.is_finite() {
        return Vec::new();
    }

    let areas: Vec<f64> = weighted
        .iter()
        .map(|i| (i.size_bytes as f64 / total_bytes) * total_area)
        .collect();

    let mut out = Vec::with_capacity(weighted.len());
    let mut idx = 0usize;
    let n = weighted.len();

    while idx < n {
        if rem_w <= 1e-6 || rem_h <= 1e-6 {
            break;
        }

        let short_side = rem_w.min(rem_h);
        let row_start = idx;
        let mut row_end = idx + 1;
        let mut row_sum = areas[row_start];
        let row_max = areas[row_start]; // descending order -> first item is max
        let mut row_min = areas[row_start];

        let mut cur_worst = worst_aspect_ratio(row_max, row_min, row_sum, short_side);

        while row_end < n {
            let next_area = areas[row_end];
            let candidate_sum = row_sum + next_area;
            let candidate_min = row_min.min(next_area);
            let candidate_worst =
                worst_aspect_ratio(row_max, candidate_min, candidate_sum, short_side);
            if candidate_worst <= cur_worst {
                row_sum = candidate_sum;
                row_min = candidate_min;
                cur_worst = candidate_worst;
                row_end += 1;
            } else {
                break;
            }
        }

        let is_last_row = row_end == n;

        if rem_w >= rem_h {
            // Lay out a vertical strip along the left edge of the remaining rect.
            let strip_w = if is_last_row || rem_h <= 1e-9 {
                rem_w
            } else {
                (row_sum / rem_h).clamp(0.0, rem_w)
            };
            let x0 = rem_x;
            let x1 = (rem_x + strip_w).min(bounds.max.x as f64);
            let mut cur_y = rem_y;
            let strip_bottom = (rem_y + rem_h).min(bounds.max.y as f64);

            let row_len = row_end - row_start;
            for (offset, (item, &item_area)) in weighted[row_start..row_end]
                .iter()
                .zip(&areas[row_start..row_end])
                .enumerate()
            {
                let y0 = cur_y;
                let y1 = if offset + 1 == row_len || strip_w <= 1e-9 {
                    strip_bottom
                } else {
                    (cur_y + item_area / strip_w).min(strip_bottom)
                };
                cur_y = y1;

                let rect = clamped_rect(x0, y0, x1, y1, bounds);
                out.push(TreemapBlock {
                    item: (*item).clone(),
                    rect,
                    share: (item.size_bytes as f64 / total_bytes).clamp(0.0, 1.0) as f32,
                });
            }

            rem_x = x1;
            rem_w = ((bounds.max.x as f64) - rem_x).max(0.0);
        } else {
            // Lay out a horizontal strip along the top edge of the remaining rect.
            let strip_h = if is_last_row || rem_w <= 1e-9 {
                rem_h
            } else {
                (row_sum / rem_w).clamp(0.0, rem_h)
            };
            let y0 = rem_y;
            let y1 = (rem_y + strip_h).min(bounds.max.y as f64);
            let mut cur_x = rem_x;
            let strip_right = (rem_x + rem_w).min(bounds.max.x as f64);

            let row_len = row_end - row_start;
            for (offset, (item, &item_area)) in weighted[row_start..row_end]
                .iter()
                .zip(&areas[row_start..row_end])
                .enumerate()
            {
                let x0 = cur_x;
                let x1 = if offset + 1 == row_len || strip_h <= 1e-9 {
                    strip_right
                } else {
                    (cur_x + item_area / strip_h).min(strip_right)
                };
                cur_x = x1;

                let rect = clamped_rect(x0, y0, x1, y1, bounds);
                out.push(TreemapBlock {
                    item: (*item).clone(),
                    rect,
                    share: (item.size_bytes as f64 / total_bytes).clamp(0.0, 1.0) as f32,
                });
            }

            rem_y = y1;
            rem_h = ((bounds.max.y as f64) - rem_y).max(0.0);
        }

        idx = row_end;
    }

    out
}

/// Evaluates the Bruls-Huizing-van Wijk worst aspect ratio for a candidate strip.
#[inline]
fn worst_aspect_ratio(max_area: f64, min_area: f64, sum_area: f64, side: f64) -> f64 {
    if min_area <= 0.0 || sum_area <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = sum_area * sum_area;
    let w2 = side * side;
    let r1 = (w2 * max_area) / s2;
    let r2 = s2 / (w2 * min_area);
    r1.max(r2)
}

#[inline]
fn clamped_rect(x0: f64, y0: f64, x1: f64, y1: f64, bounds: Rect) -> Rect {
    let min_x = (x0 as f32).clamp(bounds.min.x, bounds.max.x);
    let min_y = (y0 as f32).clamp(bounds.min.y, bounds.max.y);
    let max_x = (x1 as f32).clamp(min_x, bounds.max.x);
    let max_y = (y1 as f32).clamp(min_y, bounds.max.y);
    Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y))
}

#[derive(Clone)]
struct CachedTreemapLayout {
    fingerprint: u64,
    item_count: usize,
    bounds_bits: [u32; 4],
    blocks: Arc<Vec<TreemapBlock>>,
}

fn treemap_fingerprint(items: &[TreemapItem], bounds_bits: [u32; 4]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bounds_bits.hash(&mut hasher);
    items.len().hash(&mut hasher);
    for item in items {
        item.size_bytes.hash(&mut hasher);
        item.is_dir.hash(&mut hasher);
        item.is_extension_bucket.hash(&mut hasher);
        item.category.hash(&mut hasher);
        item.name.hash(&mut hasher);
        item.path.hash(&mut hasher);
    }
    hasher.finish()
}

/// Computes (or reuses from egui frame memory) a squarified treemap layout for `(items, bounds)`.
/// Avoids sorting, cloning items, and recomputing rectangles on hover/cursor-move frames.
pub fn compute_squarified_treemap_cached(
    ui: &Ui,
    id_salt: impl Hash,
    items: &[TreemapItem],
    bounds: Rect,
) -> Arc<Vec<TreemapBlock>> {
    let bounds_bits = [
        bounds.min.x.to_bits(),
        bounds.min.y.to_bits(),
        bounds.max.x.to_bits(),
        bounds.max.y.to_bits(),
    ];
    let fingerprint = treemap_fingerprint(items, bounds_bits);
    let cache_id = ui.make_persistent_id(("treemap_layout_cache", id_salt));
    if let Some(cached) = ui.data(|d| d.get_temp::<CachedTreemapLayout>(cache_id)) {
        if cached.fingerprint == fingerprint
            && cached.item_count == items.len()
            && cached.bounds_bits == bounds_bits
        {
            return cached.blocks;
        }
    }
    let blocks = Arc::new(compute_squarified_treemap(items, bounds));
    ui.data_mut(|d| {
        d.insert_temp(
            cache_id,
            CachedTreemapLayout {
                fingerprint,
                item_count: items.len(),
                bounds_bits,
                blocks: Arc::clone(&blocks),
            },
        );
    });
    blocks
}

// ---------------------------------------------------------------------------
// Interactive Treemap Renderer
// ---------------------------------------------------------------------------

/// Renders an interactive squarified treemap for `items` inside a canvas of `desired_height`.
///
/// - Hovering highlights the block and displays a detailed tooltip.
/// - Single-click emits [`TreemapAction::Select`] (or [`TreemapAction::FilterExtension`] for extension buckets).
/// - Double-click on a folder emits [`TreemapAction::DrillDown`].
/// - Right-click opens a context menu with `Open in Explorer`, `Copy Path`, and safe `Move to Recycle Bin`.
pub fn render_treemap(
    ui: &mut Ui,
    items: &[TreemapItem],
    desired_height: f32,
    selected_path: Option<&Path>,
    filter: &TreemapFilter<'_>,
) -> TreemapAction {
    let avail_w = ui.available_width().max(120.0);
    let canvas_h = desired_height.max(100.0);
    let (canvas_rect, response) =
        ui.allocate_exact_size(Vec2::new(avail_w, canvas_h), Sense::click());

    let painter = ui.painter();
    painter.rect_filled(canvas_rect, Rounding::same(8.0), theme::BG_DARK);
    painter.rect_stroke(
        canvas_rect,
        Rounding::same(8.0),
        Stroke::new(1.0_f32, theme::BORDER),
    );

    let inner_bounds = canvas_rect.shrink(3.0);
    let blocks = compute_squarified_treemap_cached(ui, "main_treemap", items, inner_bounds);

    if blocks.is_empty() {
        painter.text(
            canvas_rect.center(),
            Align2::CENTER_CENTER,
            "No sized items to visualize in this view",
            FontId::proportional(11.5),
            theme::TEXT_MUTED,
        );
        return TreemapAction::None;
    }

    let pointer_pos = ui.input(|i| i.pointer.hover_pos());
    let hovered_idx = pointer_pos.and_then(|pos| {
        if canvas_rect.contains(pos) {
            blocks.iter().position(|b| b.rect.contains(pos))
        } else {
            None
        }
    });

    if hovered_idx.is_some() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let filter_active = filter.is_active();
    let mut action = TreemapAction::None;

    // Paint all blocks with crisp bevels and clipped labels.
    for (idx, block) in blocks.iter().enumerate() {
        let gap = if block.rect.width() > 6.0 && block.rect.height() > 6.0 {
            1.0
        } else {
            0.0
        };
        let draw_rect = block.rect.shrink(gap);
        if !draw_rect.is_positive() {
            continue;
        }

        let is_hovered = hovered_idx == Some(idx);
        let is_selected = selected_path.is_some_and(|p| p == block.item.path);
        let matches = !filter_active || filter.matches(&block.item);
        let dimmed = filter_active && !matches;

        let (fill, border, bevel) = block_palette(&block.item, is_hovered, is_selected, dimmed);
        let rounding = if draw_rect.width() >= 10.0 && draw_rect.height() >= 10.0 {
            Rounding::same(3.0)
        } else {
            Rounding::ZERO
        };

        painter.rect_filled(draw_rect, rounding, fill);

        // Subtle tactile WizTree bevel along top & left edges for blocks large enough to read it.
        if draw_rect.width() >= 8.0 && draw_rect.height() >= 8.0 {
            let inset = 1.0;
            painter.line_segment(
                [
                    Pos2::new(draw_rect.left() + inset, draw_rect.top() + inset),
                    Pos2::new(draw_rect.right() - inset, draw_rect.top() + inset),
                ],
                Stroke::new(1.0_f32, bevel),
            );
            painter.line_segment(
                [
                    Pos2::new(draw_rect.left() + inset, draw_rect.top() + inset),
                    Pos2::new(draw_rect.left() + inset, draw_rect.bottom() - inset),
                ],
                Stroke::new(1.0_f32, bevel),
            );
        }

        let stroke_w: f32 = if is_selected {
            1.8
        } else if is_hovered {
            1.4
        } else {
            1.0
        };
        painter.rect_stroke(draw_rect, rounding, Stroke::new(stroke_w, border));

        // Crisp inner folder accent bar on left edge for directory blocks.
        if block.item.is_dir && draw_rect.width() >= 18.0 && draw_rect.height() >= 14.0 {
            let accent_bar = Rect::from_min_max(
                Pos2::new(draw_rect.left() + 2.0, draw_rect.top() + 2.0),
                Pos2::new(draw_rect.left() + 4.5, draw_rect.bottom() - 2.0),
            );
            let bar_col = if dimmed {
                blend_rgb(theme::SURFACE_ALT, theme::ACCENT, 0.30)
            } else {
                theme::ACCENT_LIGHT
            };
            painter.rect_filled(accent_bar, Rounding::same(1.0), bar_col);
        }

        // Clipped name + size labels (zero text bleed outside block rect).
        let text_pad_x = if block.item.is_dir { 7.5 } else { 5.0 };
        let text_pad_y = 3.5;
        let text_rect = Rect::from_min_max(
            Pos2::new(draw_rect.left() + text_pad_x, draw_rect.top() + text_pad_y),
            Pos2::new(draw_rect.right() - 4.0, draw_rect.bottom() - 3.0),
        );

        if text_rect.width() >= 34.0 && text_rect.height() >= 13.0 {
            let clipped = painter.with_clip_rect(text_rect);
            let title_col = if dimmed {
                theme::TEXT_MUTED
            } else {
                Color32::from_rgb(0xF8, 0xFA, 0xFC)
            };
            let sub_col = if dimmed {
                theme::TEXT_MUTED
            } else {
                Color32::from_rgb(0xD6, 0xDE, 0xEB)
            };

            let show_meta = text_rect.height() >= 29.0 && text_rect.width() >= 42.0;
            let show_icon = text_rect.height() >= 64.0 && text_rect.width() >= 84.0;
            let title_y = text_rect.center().y
                + if show_icon {
                    3.0
                } else if show_meta {
                    -8.0
                } else {
                    0.0
                };
            let center_x = text_rect.center().x;
            if show_icon {
                let center = Pos2::new(center_x, title_y - 17.0);
                if block.item.is_dir {
                    theme::draw_folder_icon(&clipped, center, 16.0, title_col);
                } else {
                    theme::draw_file_icon(&clipped, center, 15.0, title_col);
                }
            }
            let title_font = FontId::proportional(if show_icon { 13.0 } else { 11.0 });
            let title = fit_ascii_label(
                &clipped,
                &block.item.name,
                title_font.clone(),
                text_rect.width(),
            );
            clipped.text(
                Pos2::new(center_x, title_y),
                Align2::CENTER_CENTER,
                title,
                title_font,
                title_col,
            );
            if show_meta {
                let meta = format!(
                    "{} ({:.1}%)",
                    format_bytes(block.item.size_bytes),
                    block.share * 100.0
                );
                let meta_fit = fit_ascii_label(
                    &clipped,
                    &meta,
                    FontId::proportional(10.0),
                    text_rect.width(),
                );
                clipped.text(
                    Pos2::new(center_x, title_y + 15.0),
                    Align2::CENTER_CENTER,
                    meta_fit,
                    FontId::proportional(10.0),
                    sub_col,
                );
            }
        }
    }

    // Handle left-click & double-click interactions.
    if let Some(idx) = hovered_idx {
        let hovered_block = &blocks[idx];
        if response.double_clicked() {
            if hovered_block.item.is_extension_bucket {
                action = TreemapAction::FilterExtension(hovered_block.item.ext.clone());
            } else if hovered_block.item.is_dir {
                action = TreemapAction::DrillDown(hovered_block.item.path.clone());
            } else {
                action = TreemapAction::Select(hovered_block.item.path.clone());
            }
        } else if response.clicked() {
            if hovered_block.item.is_extension_bucket {
                action = TreemapAction::FilterExtension(hovered_block.item.ext.clone());
            } else {
                action = TreemapAction::Select(hovered_block.item.path.clone());
            }
        }
    }

    // Store right-clicked item in egui temp data so the context menu stays bound while hovering it.
    let ctx_data_id = Id::new("wiztree_treemap_ctx_item");
    if response.secondary_clicked() {
        if let Some(idx) = hovered_idx {
            let item = blocks[idx].item.clone();
            ui.data_mut(|d| d.insert_temp(ctx_data_id, item));
        } else {
            ui.data_mut(|d| d.remove::<TreemapItem>(ctx_data_id));
        }
    }

    // Right-click context menu for non-bucket file/folder items.
    let ctx_item: Option<TreemapItem> = ui.data(|d| d.get_temp(ctx_data_id));
    let mut menu_open = false;
    if let Some(target_item) = ctx_item.filter(|i| !i.is_extension_bucket) {
        menu_open = response
            .context_menu(|ui| {
                ui.set_min_width(178.0);
                ui.label(
                    egui::RichText::new(&target_item.name)
                        .size(11.5)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.label(
                    egui::RichText::new(format_bytes(target_item.size_bytes))
                        .size(10.5)
                        .color(theme::CLEANER_ACCENT_LIGHT),
                );
                ui.separator();

                if target_item.is_dir && ui.button("Drill Into Folder").clicked() {
                    action = TreemapAction::DrillDown(target_item.path.clone());
                    ui.close_menu();
                }

                if ui.button("Open in Explorer").clicked() {
                    action = TreemapAction::OpenInExplorer(target_item.path.clone());
                    ui.close_menu();
                }

                if ui.button("Copy Path").clicked() {
                    action = TreemapAction::CopyPath(target_item.path.clone());
                    ui.close_menu();
                }

                ui.separator();
                let safe = crate::cleaner::is_analyze_recyclable(&target_item.path);
                let recycle_btn = ui.add_enabled(
                    safe,
                    egui::Button::new(egui::RichText::new("Move to Recycle Bin").color(if safe {
                        theme::MUTED_FG
                    } else {
                        theme::TEXT_MUTED
                    })),
                );
                if recycle_btn
                    .on_disabled_hover_text("Protected system root cannot be recycled")
                    .clicked()
                {
                    action = TreemapAction::RequestRecycle(target_item.path.clone());
                    ui.close_menu();
                }
            })
            .is_some();
    }

    // Rich hover tooltip (suppressed while context menu is open).
    if let Some(idx) = hovered_idx.filter(|_| !menu_open) {
        let block = &blocks[idx];
        let kind_line = if block.item.is_extension_bucket {
            format!(
                "Extension Group ({}) | {} files",
                block.item.category, block.item.file_count
            )
        } else if block.item.is_dir {
            format!("Folder | {} files", block.item.file_count)
        } else if block.item.ext.is_empty() {
            format!("File ({})", block.item.category)
        } else {
            format!("File (.{} | {})", block.item.ext, block.item.category)
        };

        let hint = if block.item.is_extension_bucket {
            "Click to filter File View by this extension"
        } else if block.item.is_dir {
            "Click to select | Double-click to drill down | Right-click for menu"
        } else {
            "Click to select | Right-click for Explorer / Copy / Recycle"
        };

        let tip = if block.item.is_extension_bucket {
            format!(
                "{}\n{} ({:.1}% of view)\n{}\n{}",
                block.item.name,
                format_bytes(block.item.size_bytes),
                block.share * 100.0,
                kind_line,
                hint
            )
        } else {
            format!(
                "{}\n{}\n{} ({:.1}% of view)\n{}\n{}",
                block.item.name,
                block.item.path.display(),
                format_bytes(block.item.size_bytes),
                block.share * 100.0,
                kind_line,
                hint
            )
        };

        response.on_hover_text(tip);
    }

    action
}

/// Renders a compact, clickable category color legend strip for the treemap.
/// Clicking an already active category clears it.
pub fn render_category_legend(ui: &mut Ui, active_category: &mut Option<FileCategory>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
        for cat in LEGEND_CATEGORIES {
            let selected = *active_category == Some(cat);
            let col = file_category_color(cat);
            let label = cat.to_string();
            let font = FontId::proportional(10.0);
            let galley = ui
                .painter()
                .layout_no_wrap(label.clone(), font, theme::TEXT_SECONDARY);
            let desired = Vec2::new(galley.size().x + 16.0, 16.0);
            let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);

            if ui.is_rect_visible(rect) {
                let p = ui.painter();
                if selected {
                    p.rect_filled(
                        rect,
                        Rounding::same(4.0),
                        blend_rgb(theme::SURFACE_ALT, col, 0.28),
                    );
                    p.rect_stroke(rect, Rounding::same(4.0), Stroke::new(1.0_f32, col));
                } else if resp.hovered() {
                    p.rect_filled(rect, Rounding::same(4.0), theme::CONTROL_BG);
                }

                let dot_rect = Rect::from_center_size(
                    Pos2::new(rect.left() + 6.5, rect.center().y),
                    Vec2::new(7.0, 7.0),
                );
                p.rect_filled(dot_rect, Rounding::same(1.5), col);

                let text_col = if selected || resp.hovered() {
                    theme::TEXT_PRIMARY
                } else {
                    theme::TEXT_SECONDARY
                };
                p.text(
                    Pos2::new(rect.left() + 13.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::proportional(10.0),
                    text_col,
                );
            }

            if resp
                .on_hover_text(format!("Click to highlight {cat} blocks"))
                .clicked()
            {
                if selected {
                    *active_category = None;
                } else {
                    *active_category = Some(cat);
                }
            }
        }
    });
}

/// Truncates a label with ASCII `"..."` so it fits comfortably within `max_width`.
fn fit_ascii_label(painter: &egui::Painter, text: &str, font: FontId, max_width: f32) -> String {
    if painter
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_width
    {
        return text.to_owned();
    }

    let byte_offsets: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
    if byte_offsets.len() <= 3 {
        return text.to_owned();
    }

    let mut lo = 1usize;
    let mut hi = byte_offsets.len();
    let mut candidate = String::with_capacity(text.len().min(64) + 3);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let slice_end = byte_offsets.get(mid).copied().unwrap_or(text.len());
        candidate.clear();
        candidate.push_str(&text[..slice_end]);
        candidate.push_str("...");
        let w = painter
            .layout_no_wrap(candidate.clone(), font.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let slice_end = byte_offsets.get(lo).copied().unwrap_or(text.len());
    let mut out = String::with_capacity(slice_end + 3);
    out.push_str(&text[..slice_end]);
    out.push_str("...");
    out
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(name: &str, size_bytes: u64, is_dir: bool, cat: FileCategory) -> TreemapItem {
        TreemapItem {
            name: name.to_owned(),
            path: PathBuf::from(format!(r"C:\Test\{name}")),
            size_bytes,
            file_count: 1,
            is_dir,
            category: cat,
            ext: if is_dir {
                String::new()
            } else {
                extract_lowercase_ext(name)
            },
            is_extension_bucket: false,
        }
    }

    #[test]
    fn treemap_empty_and_zero_sizes_return_empty() {
        let bounds = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(400.0, 200.0));
        assert!(compute_squarified_treemap(&[], bounds).is_empty());

        let zeros = vec![
            sample_item("a.bin", 0, false, FileCategory::Other),
            sample_item("b.bin", 0, false, FileCategory::Other),
        ];
        assert!(compute_squarified_treemap(&zeros, bounds).is_empty());

        let degenerate = Rect::from_min_size(Pos2::ZERO, Vec2::ZERO);
        let one = vec![sample_item("a.mp4", 1000, false, FileCategory::Video)];
        assert!(compute_squarified_treemap(&one, degenerate).is_empty());
    }

    #[test]
    fn treemap_single_item_fills_exact_bounds() {
        let bounds = Rect::from_min_size(Pos2::new(12.0, 24.0), Vec2::new(500.0, 250.0));
        let items = vec![sample_item(
            "movie.mkv",
            4_000_000_000,
            false,
            FileCategory::Video,
        )];
        let blocks = compute_squarified_treemap(&items, bounds);

        assert_eq!(blocks.len(), 1);
        let r = blocks[0].rect;
        assert!((r.min.x - bounds.min.x).abs() < 1e-3);
        assert!((r.min.y - bounds.min.y).abs() < 1e-3);
        assert!((r.max.x - bounds.max.x).abs() < 1e-3);
        assert!((r.max.y - bounds.max.y).abs() < 1e-3);
        assert!((blocks[0].share - 1.0).abs() < 1e-5);
    }

    #[test]
    fn treemap_conserves_area_stays_in_bounds_and_has_no_overlap() {
        let bounds = Rect::from_min_size(Pos2::new(5.0, 10.0), Vec2::new(800.0, 300.0));
        let items = vec![
            sample_item("Games", 60_000, true, FileCategory::Archive),
            sample_item("video.mp4", 40_000, false, FileCategory::Video),
            sample_item("backup.zip", 25_000, false, FileCategory::Archive),
            sample_item("app.exe", 18_000, false, FileCategory::Executable),
            sample_item("photo.png", 12_000, false, FileCategory::Image),
            sample_item("song.flac", 8_000, false, FileCategory::Audio),
            sample_item("source.rs", 5_000, false, FileCategory::Code),
            sample_item("disk.iso", 4_000, false, FileCategory::DiskImage),
            sample_item("trace.log", 2_000, false, FileCategory::System),
            sample_item("tiny.dat", 500, false, FileCategory::Other),
        ];

        let blocks = compute_squarified_treemap(&items, bounds);
        assert_eq!(blocks.len(), items.len());

        let mut total_area = 0.0f64;
        let mut total_share = 0.0f64;
        for b in &blocks {
            assert!(b.rect.min.x.is_finite() && b.rect.min.y.is_finite());
            assert!(b.rect.max.x.is_finite() && b.rect.max.y.is_finite());
            assert!(b.rect.width() >= 0.0 && b.rect.height() >= 0.0);
            assert!(b.rect.min.x >= bounds.min.x - 1e-3);
            assert!(b.rect.min.y >= bounds.min.y - 1e-3);
            assert!(b.rect.max.x <= bounds.max.x + 1e-3);
            assert!(b.rect.max.y <= bounds.max.y + 1e-3);
            total_area += (b.rect.width() as f64) * (b.rect.height() as f64);
            total_share += b.share as f64;
        }

        let expected_area = (bounds.width() as f64) * (bounds.height() as f64);
        assert!(
            (total_area - expected_area).abs() < 1.0,
            "area mismatch: got {total_area}, expected {expected_area}"
        );
        assert!((total_share - 1.0).abs() < 1e-4);

        // Verify pairwise non-overlapping interiors (allowing 0.05px float tolerance).
        for i in 0..blocks.len() {
            for j in (i + 1)..blocks.len() {
                let inter = blocks[i].rect.intersect(blocks[j].rect);
                if inter.is_positive() {
                    let overlap_area = inter.width() * inter.height();
                    assert!(
                        overlap_area < 0.1,
                        "blocks {} and {} overlap by {}",
                        blocks[i].item.name,
                        blocks[j].item.name,
                        overlap_area
                    );
                }
            }
        }
    }

    #[test]
    fn treemap_handles_many_items_and_extreme_skew_without_nan() {
        let bounds = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 220.0));
        let mut items = Vec::with_capacity(120);
        items.push(sample_item(
            "huge.vhdx",
            50_000_000_000,
            false,
            FileCategory::DiskImage,
        ));
        for i in 0..119 {
            items.push(sample_item(
                &format!("file_{i}.log"),
                (i as u64 + 1) * 1024,
                false,
                FileCategory::System,
            ));
        }

        let blocks = compute_squarified_treemap(&items, bounds);
        assert!(!blocks.is_empty());
        for b in &blocks {
            assert!(b.rect.min.x.is_finite() && b.rect.max.x.is_finite());
            assert!(b.rect.min.y.is_finite() && b.rect.max.y.is_finite());
            assert!(b.rect.width() >= 0.0 && b.rect.height() >= 0.0);
        }
        // Largest block should dominate the area proportionally.
        assert!(blocks[0].share > 0.99);
    }

    #[test]
    fn treemap_filter_matches_extension_category_and_wildcard_query() {
        let video = sample_item("clip.MP4", 1024, false, FileCategory::Video);
        let zip = sample_item("data.zip", 1024, false, FileCategory::Archive);

        let f_ext = TreemapFilter {
            ext: Some(".mp4"),
            ..Default::default()
        };
        assert!(f_ext.matches(&video));
        assert!(!f_ext.matches(&zip));

        let f_wild = TreemapFilter {
            query: Some("*.zip"),
            ..Default::default()
        };
        assert!(!f_wild.matches(&video));
        assert!(f_wild.matches(&zip));

        let f_cat = TreemapFilter {
            category: Some(FileCategory::Video),
            ..Default::default()
        };
        assert!(f_cat.matches(&video));
        assert!(!f_cat.matches(&zip));
    }

    #[test]
    fn recycle_safety_rails_block_os_roots() {
        assert!(!is_safe_to_recycle(Path::new(r"C:\")));
        assert!(!is_safe_to_recycle(Path::new(r"C:\Windows")));
        assert!(!is_safe_to_recycle(Path::new(r"C:\Program Files")));
        assert!(!is_safe_to_recycle(Path::new(r"C:\Program Files (x86)")));
        assert!(!is_safe_to_recycle(Path::new(r"C:\Users")));
        assert!(is_safe_to_recycle(Path::new(
            r"C:\Users\alice\Downloads\big.iso"
        )));
        assert!(is_safe_to_recycle(Path::new(r"D:\Games\OldBuild")));
    }
}
