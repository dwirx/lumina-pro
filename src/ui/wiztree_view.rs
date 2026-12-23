//! Full WizTree-Class Interactive Disk Analyzer UI for Lumina Pro.
//!
//! Provides a self-contained [`WizTreeViewState`] + [`render_wiztree_view`] entry point
//! featuring:
//! - Top toolbar with target drive, Scan/Cancel, `NTFS MFT Turbo` vs `Win32 Parallel` engine
//!   badge, 1-click `Enable Turbo MFT (Admin)` prompt when non-admin, and live telemetry.
//! - Drive overview with a clickable treemap and ranked folder contents.
//! - 3 WizTree views: **Tree View** (instant breadcrumb drill-down + folder filter),
//!   **File View** (instant drive-wide largest files search supporting substring & `*.ext`),
//!   and **File Types** (extension breakdown that jumps into filtered File View on click).
//! - Toggleable bottom **Squarified Treemap** bidirectionally synced with selection,
//!   folder drill-down, filters, and right-click actions.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use egui::{
    Align, Align2, Color32, Context, CursorIcon, FontId, Frame, Layout, Margin, RichText, Rounding,
    ScrollArea, Sense, Stroke, TextEdit, Ui, Vec2,
};

use super::analyze_tools::{AnalyzeTools, AnalyzeToolsOptions};
use crate::cleaner::{self, is_analyze_recyclable as is_safe_to_recycle, DiskTree};
use crate::types::{
    format_bytes, CleanerError, DiskEntry, DiskSpaceAccounting, FileCategory, FileSearchItem,
    ScanEngineKind, ScanProgress,
};
use crate::ui::theme::{self, ActionStyle};
use crate::ui::treemap::{self, file_category_color, TreemapAction, TreemapFilter, TreemapItem};

#[path = "analyze_workspace.rs"]
mod workspace;

use workspace::{render_map_workspace, RootView};

// ---------------------------------------------------------------------------
// Public Feedback & Outcome Contracts (Embedded by `cleaner_tab.rs`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizTreeFeedback {
    Info(String),
    Success(String),
    Error(String),
}

#[derive(Debug, Default)]
pub struct WizTreeOutcome {
    pub feedback: Option<WizTreeFeedback>,
    pub relaunch_as_admin: bool,
    pub drives_changed: bool,
    pub choose_drive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizTreeSubTab {
    TreeView,
    FileView,
    FileTypes,
}

struct ScanOutcome {
    tree: DiskTree,
    space: Arc<spacemap::SpaceTree>,
    accounting: Option<DiskSpaceAccounting>,
}

struct DiskScanJob {
    root: PathBuf,
    progress: Arc<Mutex<ScanProgress>>,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<ScanOutcome, CleanerError>>,
}

/// Releases large tree structures on a background thread so rescans and drive switches never
/// stall the UI thread on bulk deallocation.
fn drop_in_background<T: Send + 'static>(value: T) {
    let _ = thread::Builder::new()
        .name("lumina-tree-drop".to_owned())
        .spawn(move || drop(value));
}

// ---------------------------------------------------------------------------
// Self-Contained WizTree Panel State
// ---------------------------------------------------------------------------

pub struct WizTreeViewState {
    is_elevated: bool,
    target_root: PathBuf,
    disk_tree: Option<Arc<DiskTree>>,
    accounting: Option<DiskSpaceAccounting>,
    tree_generation: u64,
    scan_job: Option<DiskScanJob>,

    // Active sub-tab & split treemap toggle
    active_tab: WizTreeSubTab,
    show_treemap: bool,
    map_first: bool,
    finder_open: bool,
    /// `true` when File finder was opened via Space Explorer's "Verify duplicates by hash".
    finder_from_space: bool,
    finder_verify_min_bytes: Option<u64>,
    finder: super::finder_panel::FinderPanel,
    root_view: RootView,
    select_items: bool,

    // Space explorer (cushion map, rings, bands, age / change colours, clean-up ideas)
    space: spacemap::ui::SpaceExplorer,
    space_open: bool,
    /// Selection generation of `analyze_tools` last mirrored into the explorer.
    space_selection_gen: u64,
    /// View settings changed since the host last persisted them.
    space_settings_dirty: bool,

    // Tree View navigation & filter
    current_dir: PathBuf,
    tree_filter: String,
    cached_children_dir: Option<PathBuf>,
    cached_children_gen: u64,
    cached_children: Vec<DiskEntry>,

    // File View instant search
    file_query: String,
    active_ext_filter: Option<String>,
    active_category_filter: Option<FileCategory>,
    cached_file_query: String,
    cached_file_ext: Option<String>,
    cached_file_gen: u64,
    cached_file_results: Vec<FileSearchItem>,

    // Selection, safe 2-step recycle confirmation, and locally recycled paths
    selected_path: Option<PathBuf>,
    confirm_recycle_path: Option<PathBuf>,
    analyze_tools: AnalyzeTools,
    recycled_paths: HashSet<String>,
    recycled_generation: u64,

    // Cached treemap inputs so hovering/moving the cursor never re-queries or re-clones
    cached_treemap_tab: WizTreeSubTab,
    cached_treemap_dir: PathBuf,
    cached_treemap_gen: (u64, u64),
    cached_treemap_query: String,
    cached_treemap_ext: Option<String>,
    cached_treemap_title: String,
    cached_treemap_items: Vec<TreemapItem>,
}

impl Default for WizTreeViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl WizTreeViewState {
    pub fn new() -> Self {
        let default_root = std::env::var_os("SystemDrive")
            .map(|drive| PathBuf::from(format!("{}\\", drive.to_string_lossy())))
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        Self {
            is_elevated: cleaner::is_elevated(),
            target_root: default_root.clone(),
            disk_tree: None,
            accounting: None,
            tree_generation: 0,
            scan_job: None,
            active_tab: WizTreeSubTab::TreeView,
            finder_open: false,
            finder_from_space: false,
            finder_verify_min_bytes: None,
            finder: super::finder_panel::FinderPanel::new(),
            show_treemap: true,
            map_first: true,
            root_view: RootView::Map,
            select_items: false,
            space: new_space_explorer(),
            space_open: true,
            space_selection_gen: 0,
            space_settings_dirty: false,
            current_dir: default_root,
            tree_filter: String::new(),
            cached_children_dir: None,
            cached_children_gen: 0,
            cached_children: Vec::new(),
            file_query: String::new(),
            active_ext_filter: None,
            active_category_filter: None,
            cached_file_query: String::new(),
            cached_file_ext: None,
            cached_file_gen: 0,
            cached_file_results: Vec::new(),
            selected_path: None,
            confirm_recycle_path: None,
            analyze_tools: AnalyzeTools::default(),
            recycled_paths: HashSet::new(),
            recycled_generation: 0,
            cached_treemap_tab: WizTreeSubTab::TreeView,
            cached_treemap_dir: PathBuf::new(),
            cached_treemap_gen: (0, 0),
            cached_treemap_query: String::new(),
            cached_treemap_ext: None,
            cached_treemap_title: String::new(),
            cached_treemap_items: Vec::new(),
        }
    }

    /// Space explorer settings to store with Lumina's preferences (view, colour, size, panels).
    pub fn space_settings(&self) -> String {
        format!("{};open={}", self.space.settings(), u8::from(self.space_open))
    }

    pub fn apply_space_settings(&mut self, text: &str) {
        self.space.apply_settings(text);
        for part in text.split(';') {
            match part.trim() {
                "open=0" => self.space_open = false,
                "open=1" => self.space_open = true,
                _ => {}
            }
        }
        self.space_settings_dirty = false;
    }

    /// The settings text when it changed since the last call.
    pub fn take_space_settings_change(&mut self) -> Option<String> {
        std::mem::take(&mut self.space_settings_dirty).then(|| self.space_settings())
    }

    /// Follows Lumina's Local Storage preferences: no snapshots when scan history is off, and the
    /// same retention period.
    pub fn set_history_policy(&mut self, record_scans: bool, keep_days: u32) {
        self.space.persist_snapshots = record_scans;
        self.space.snapshot_keep_days = Some(keep_days);
    }

    pub fn is_scanning(&self) -> bool {
        self.scan_job.is_some()
    }

    pub fn has_tree(&self) -> bool {
        self.disk_tree.is_some()
    }

    pub fn target_root(&self) -> &Path {
        &self.target_root
    }

    pub fn set_default_target(&mut self, root: PathBuf) {
        if self.disk_tree.is_none() && self.scan_job.is_none() {
            self.target_root = root.clone();
            self.current_dir = root;
            self.cached_children_dir = None;
        }
    }

    pub fn start_scan(&mut self, root: PathBuf, ctx: &Context) {
        if self.analyze_tools.busy() {
            return;
        }
        self.analyze_tools.reset();
        self.finder.reset();
        self.cancel_scan();
        if !paths_match_case_insensitive(&self.target_root, &root) {
            if let Some(old) = self.disk_tree.take() {
                drop_in_background(old);
            }
            self.space.clear_tree();
            self.accounting = None;
            self.selected_path = None;
            self.cached_children.clear();
            self.cached_file_results.clear();
            self.recycled_paths.clear();
            self.recycled_generation = self.recycled_generation.wrapping_add(1);
            self.active_ext_filter = None;
            self.active_category_filter = None;
            self.tree_filter.clear();
            self.file_query.clear();
            self.current_dir = root.clone();
            self.root_view = RootView::Map;
            self.active_tab = WizTreeSubTab::TreeView;
            self.select_items = false;
            self.finder_from_space = false;
            self.finder_verify_min_bytes = None;
        }
        self.target_root = root.clone();
        self.cached_children_dir = None;
        self.confirm_recycle_path = None;

        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let worker_progress = Arc::clone(&progress);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        let scan_root = root.clone();

        let _ = thread::Builder::new()
            .name("wiztree-scan-worker".to_owned())
            .spawn(move || {
                // Build SpaceTree and compute Win32 volume space accounting off the UI thread.
                let res = cleaner::scan_disk_tree(&scan_root, worker_progress, worker_cancel)
                    .map(|tree| {
                        let space = Arc::new(tree.to_space_tree());
                        let accounting = cleaner::compute_disk_space_accounting(
                            tree.root(),
                            tree.total_bytes(),
                            tree.total_allocated_bytes(),
                        );
                        ScanOutcome {
                            tree,
                            space,
                            accounting,
                        }
                    });
                let _ = tx.send(res);
                repaint_ctx.request_repaint();
            });

        self.scan_job = Some(DiskScanJob {
            root,
            progress,
            cancel,
            rx,
        });
    }

    pub(super) fn can_switch_target(&self) -> bool {
        !self.analyze_tools.busy()
    }

    pub(super) fn poll_finder(&mut self) -> Option<String> {
        self.finder.poll()
    }

    pub(super) fn finder_visible(&self) -> bool {
        self.finder_open && self.disk_tree.is_some()
    }

    pub fn cancel_scan(&mut self) {
        if let Some(prev) = self.scan_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Navigates up one directory level when Tree View is active (wired to Backspace).
    pub fn navigate_up(&mut self) {
        if self.space_open
            || self.finder_open
            || (self.active_tab != WizTreeSubTab::TreeView && !self.map_first)
        {
            return;
        }
        if let Some(tree) = &self.disk_tree {
            if let Some(parent) = parent_within_root(&self.current_dir, tree.root()) {
                self.active_tab = WizTreeSubTab::TreeView;
                self.set_current_dir(parent);
            }
        }
    }

    /// Polls the background disk scan worker non-blockingly.
    pub fn poll_scan(&mut self, ctx: &Context) -> Option<WizTreeFeedback> {
        let mut feedback = None;
        if let Some(job) = &self.scan_job {
            let res = match job.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => {
                    self.scan_job = None;
                    return Some(WizTreeFeedback::Error(
                        "Disk scan stopped before returning results. Scan again to retry.".into(),
                    ));
                }
                Err(TryRecvError::Empty) => None,
            };
            if let Some(res) = res {
                let scanned_root = job.root.clone();
                self.scan_job = None;
                match res {
                    Ok(ScanOutcome {
                        tree,
                        space,
                        accounting,
                    }) => {
                        self.space.set_tree(space, ctx);
                        if !self.analyze_tools.busy() {
                            self.analyze_tools.reset();
                        }
                        self.space_selection_gen = self.analyze_tools.selection_generation();
                        let fps = files_per_sec(tree.total_files(), tree.duration_ms());
                        let summary = format!(
                            "Scanned {} [{}] | {} files | {} in {} ({}/s)",
                            scanned_root.display(),
                            tree.engine(),
                            format_count(tree.total_files()),
                            format_bytes(tree.total_bytes()),
                            format_duration_ms(tree.duration_ms()),
                            format_count(fps)
                        );
                        self.current_dir = self
                            .current_dir
                            .ancestors()
                            .take_while(|path| is_path_within_root(path, tree.root()))
                            .find(|path| tree.has_directory(path))
                            .unwrap_or(tree.root())
                            .to_path_buf();
                        self.tree_generation = self.tree_generation.wrapping_add(1).max(1);
                        self.cached_children_dir = None;
                        self.cached_file_query.clear();
                        self.cached_file_ext = None;
                        self.cached_file_gen = 0;
                        self.cached_file_results.clear();
                        self.selected_path = None;
                        self.confirm_recycle_path = None;
                        self.recycled_paths.clear();
                        self.recycled_generation = self.recycled_generation.wrapping_add(1);
                        self.finder.reset();
                        self.finder_from_space = false;
                        self.finder_verify_min_bytes = None;
                        self.accounting = accounting;
                        if let Some(old) = self.disk_tree.replace(Arc::new(tree)) {
                            drop_in_background(old);
                        }
                        feedback = Some(WizTreeFeedback::Success(summary));
                    }
                    Err(CleanerError::Cancelled) => {
                        feedback = Some(WizTreeFeedback::Info("Disk scan cancelled".to_owned()));
                    }
                    Err(err) => {
                        feedback = Some(WizTreeFeedback::Error(format!("Disk scan failed: {err}")));
                    }
                }
            }
        }

        if self.scan_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        feedback
    }

    // Internal navigation & filter helpers (also unit-tested)

    pub(crate) fn set_current_dir(&mut self, dir: PathBuf) {
        if self.current_dir != dir {
            self.current_dir = dir;
            self.root_view = RootView::Map;
            self.cached_children_dir = None;
            self.selected_path = None;
            self.confirm_recycle_path = None;
        }
    }

    pub(crate) fn jump_to_extension(&mut self, ext: &str) {
        let norm = normalize_ext_filter(ext);
        self.active_ext_filter = norm;
        self.active_tab = WizTreeSubTab::FileView;
        self.confirm_recycle_path = None;
    }

    pub(crate) fn clear_extension_filter(&mut self) {
        self.active_ext_filter = None;
    }

    fn ensure_children_cache(&mut self) {
        let needs_refresh = self.cached_children_dir.as_ref() != Some(&self.current_dir)
            || self.cached_children_gen != self.tree_generation;
        if needs_refresh {
            if let Some(tree) = &self.disk_tree {
                self.cached_children = tree.children_of(&self.current_dir);
                self.cached_children_dir = Some(self.current_dir.clone());
                self.cached_children_gen = self.tree_generation;
            } else {
                self.cached_children.clear();
            }
        }
    }

    fn ensure_file_search_cache(&mut self) {
        let needs_refresh = self.cached_file_gen != self.tree_generation
            || self.cached_file_query != self.file_query
            || self.cached_file_ext.as_deref() != self.active_ext_filter.as_deref();
        if needs_refresh {
            if let Some(tree) = &self.disk_tree {
                let ext_ref = self.active_ext_filter.as_deref();
                self.cached_file_results = tree.top_files(&self.file_query, ext_ref, 300);
            } else {
                self.cached_file_results.clear();
            }
            self.cached_file_query.clone_from(&self.file_query);
            self.cached_file_ext.clone_from(&self.active_ext_filter);
            self.cached_file_gen = self.tree_generation;
        }
    }

    fn is_recycled(&self, path: &Path) -> bool {
        !self.recycled_paths.is_empty()
            && path
                .ancestors()
                .any(|ancestor| self.recycled_paths.contains(&normalize_path_key(ancestor)))
    }
}

// ---------------------------------------------------------------------------
// Space explorer (diskray-style views)
// ---------------------------------------------------------------------------

/// The explorer wired to Lumina: its marks are Lumina's Analyze selection, its Recycle Bin
/// requests go through the same confirmation, and duplicates are confirmed by the File finder.
fn new_space_explorer() -> spacemap::ui::SpaceExplorer {
    let mut space = spacemap::ui::SpaceExplorer::new();
    space.set_checkable(is_safe_to_recycle);
    space.verify_duplicates_externally = true;
    space.palette = spacemap::ui::Palette {
        panel_bg: theme::SURFACE_ALT,
        muted: theme::TEXT_SECONDARY,
        accent: theme::CLEANER_ACCENT_LIGHT,
        active_bg: theme::SURFACE_ALT.lerp_to_gamma(theme::CLEANER_ACCENT, 0.24),
        hover_bg: theme::CARD_BG_HOVER,
        check: theme::ACCENT_LIGHT,
        danger: theme::STATUS_ERR,
    };
    space
}

/// Lumina's selection (table checkboxes, earlier marks) is the explorer's selection too.
fn sync_space_selection(state: &mut WizTreeViewState) {
    let generation = state.analyze_tools.selection_generation();
    if generation != state.space_selection_gen {
        state.space.set_checked_paths(&state.analyze_tools.selected_paths());
        state.space_selection_gen = generation;
    }
}

fn render_space_explorer(ui: &mut Ui, state: &mut WizTreeViewState, outcome: &mut WizTreeOutcome) {
    sync_space_selection(state);
    // Fill the exact remaining space in the card without overflowing compact windows.
    // Inside an unbounded scroll area, fall back to the remaining viewport height.
    let avail = ui.available_height();
    let height = if avail.is_finite() && avail < 10_000.0 {
        avail.max(160.0)
    } else {
        (ui.ctx().screen_rect().bottom() - ui.cursor().top() - 14.0).max(320.0)
    };
    let width = ui.available_width().max(1.0);
    let size = egui::vec2(width, height);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("lumina_space_explorer_host")
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    // Scope standard egui controls inside Space Explorer (view tabs, dropdowns, radios) to
    // Lumina's Analyze emerald accent rather than the global Controls amber selection tint.
    {
        let visuals = child.visuals_mut();
        visuals.selection.bg_fill = theme::CLEANER_SOFT_BG;
        visuals.selection.stroke = Stroke::new(1.0_f32, theme::CLEANER_ACCENT);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, theme::CLEANER_BORDER);
        visuals.widgets.active.bg_fill = theme::CLEANER_SOFT_BG;
        visuals.widgets.active.weak_bg_fill = theme::CLEANER_SOFT_BG;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, theme::CLEANER_ACCENT);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, theme::CLEANER_ACCENT_LIGHT);
    }
    let actions = state.space.show(&mut child);
    for action in actions {
        apply_space_action(state, action, outcome);
    }
}

fn apply_space_action(
    state: &mut WizTreeViewState,
    action: spacemap::ui::ExplorerAction,
    outcome: &mut WizTreeOutcome,
) {
    use spacemap::ui::ExplorerAction;
    match action {
        // Both Open and Reveal route through Windows Explorer (`/select` for files) so clicking
        // arbitrary scanned files inside the disk analyzer never executes untrusted binaries.
        ExplorerAction::Open(path) => {
            outcome.feedback = Some(open_path_feedback(&path));
        }
        ExplorerAction::Reveal(path) => {
            outcome.feedback = Some(reveal_path_feedback(&path));
        }
        ExplorerAction::Checked(paths) => {
            state
                .analyze_tools
                .set_selection(paths.into_iter().filter(|p| is_safe_to_recycle(p)));
            state.space_selection_gen = state.analyze_tools.selection_generation();
        }
        ExplorerAction::Recycle(paths) => {
            if state.analyze_tools.busy() || state.is_scanning() {
                outcome.feedback = Some(WizTreeFeedback::Info(
                    "Wait for the current scan or Recycle Bin move to finish".into(),
                ));
                return;
            }
            let total = paths.len();
            let safe: Vec<PathBuf> = paths.into_iter().filter(|p| is_safe_to_recycle(p)).collect();
            if safe.len() < total {
                outcome.feedback = Some(WizTreeFeedback::Info(format!(
                    "{} protected Windows item(s) left out",
                    total - safe.len()
                )));
            }
            if !safe.is_empty() {
                state.analyze_tools.review_many(safe);
            }
        }
        ExplorerAction::VerifyDuplicates { min_bytes } => {
            if state.analyze_tools.busy() {
                return;
            }
            state.finder.preset_exact(min_bytes);
            state.finder_open = true;
            state.finder_from_space = true;
            state.finder_verify_min_bytes = Some(min_bytes);
            state.space_open = false;
        }
        ExplorerAction::SettingsChanged => state.space_settings_dirty = true,
    }
}

/// Returns the focused path in Space Explorer and whether it is a directory (O(1), no disk I/O).
fn space_focused_info(state: &WizTreeViewState) -> Option<(PathBuf, bool)> {
    let path = state.space.focused_path()?;
    let is_dir = state
        .space
        .tree()
        .and_then(|t| t.find_path(&path).map(|id| t.node(id).is_dir))
        .unwrap_or_else(|| {
            state
                .disk_tree
                .as_ref()
                .is_some_and(|t| t.has_directory(&path))
        });
    Some((path, is_dir))
}

/// Recycle Bin review, selection bar and file details shared by the Space explorer and the
/// tables. Items that were moved leave every view of the scan, the explorer included.
fn run_analyze_tools(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
    outcome: &mut WizTreeOutcome,
) {
    if let Some(path) = state.confirm_recycle_path.take() {
        state.analyze_tools.review_one(path);
    }
    let scanning = state.is_scanning();
    let (selection, selection_is_dir, directory, show_selection_bar, show_file_use_bar) =
        if state.space_open {
            let focused = space_focused_info(state);
            let (sel, is_dir) = match focused {
                Some((p, d)) => (Some(p), d),
                None => (None, false),
            };
            (
                sel,
                is_dir,
                state
                    .space
                    .view_root_path()
                    .unwrap_or_else(|| state.current_dir.clone()),
                // Space Explorer's own sidebar already displays the batch selection summary & actions,
                // and focused-item file-use controls live inline on the Analyze mode bar to prevent
                // vertical map jumps on click / double-click.
                false,
                false,
            )
        } else {
            let sel = state.selected_path.clone();
            let is_dir = sel.as_deref().is_some_and(|p| {
                state
                    .disk_tree
                    .as_ref()
                    .is_some_and(|t| t.has_directory(p))
            });
            (sel, is_dir, state.current_dir.clone(), true, true)
        };
    let moved = state.analyze_tools.show(
        ui,
        selection.as_deref(),
        &directory,
        scanning,
        AnalyzeToolsOptions {
            selection_is_dir,
            show_selection_bar,
            show_file_use_bar,
        },
    );
    on_recycled(ctx, state, moved, outcome);
}

/// Items that reached the Recycle Bin leave every view of the scan without a rescan.
fn on_recycled(
    ctx: &Context,
    state: &mut WizTreeViewState,
    moved: Vec<PathBuf>,
    outcome: &mut WizTreeOutcome,
) {
    if moved.is_empty() {
        return;
    }
    outcome.drives_changed = true;
    outcome.feedback = Some(WizTreeFeedback::Success(format!(
        "{} moved to Recycle Bin",
        moved.len()
    )));
    state.analyze_tools.purge_recycled(&moved);
    state.space.remove_paths(&moved, ctx);
    state.space_selection_gen = state.analyze_tools.selection_generation();
    if let (Some(acc), Some(space)) = (state.accounting.as_mut(), state.space.tree()) {
        let root = space.root();
        acc.scanned_bytes = root.size;
        acc.scanned_allocated_bytes = root.on_disk;
        let scanned_effective = acc.scanned_allocated_bytes.max(acc.scanned_bytes);
        acc.unaccounted_system_bytes = acc.volume_used_bytes.saturating_sub(scanned_effective);
    }
    state
        .recycled_paths
        .extend(moved.into_iter().map(|p| normalize_path_key(&p)));
    state.recycled_generation = state.recycled_generation.wrapping_add(1);
    if state.is_recycled(&state.current_dir) {
        if let Some(root) = state.disk_tree.as_ref().map(|tree| tree.root()) {
            let dir = state
                .current_dir
                .ancestors()
                .take_while(|path| is_path_within_root(path, root))
                .find(|path| !state.is_recycled(path))
                .unwrap_or(root)
                .to_path_buf();
            state.set_current_dir(dir);
        }
    }
    if state
        .selected_path
        .as_ref()
        .is_some_and(|path| state.is_recycled(path))
    {
        state.selected_path = None;
    }
}

// ---------------------------------------------------------------------------
// Top-Level Render Entry Point
// ---------------------------------------------------------------------------

pub fn render_wiztree_view(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
) -> WizTreeOutcome {
    let mut outcome = WizTreeOutcome::default();

    Frame::none()
        .fill(theme::CARD_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .rounding(Rounding::same(theme::CARD_ROUNDING))
        .inner_margin(Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            // 1. Top Toolbar (Target, Scan/Cancel, Engine Badge, Admin Turbo prompt, Telemetry)
            render_top_toolbar(ui, ctx, state, &mut outcome);

            // Live scanning path banner
            if let Some(job) = &state.scan_job {
                let snap = job.progress.lock().map(|g| g.clone()).unwrap_or_default();
                ui.add_space(6.0);
                render_live_scan_banner(ui, &job.root, &snap);
            }

            // Empty state or initial scanning state before first scan completes
            if state.disk_tree.is_none() {
                if let Some(job) = &state.scan_job {
                    let snap = job.progress.lock().map(|g| g.clone()).unwrap_or_default();
                    render_initial_scanning_state(ui, &job.root, &snap);
                } else {
                    render_empty_prompt(ui);
                }
                return;
            }

            if let Some(acc) = &state.accounting {
                ui.add_space(6.0);
                render_space_accounting_bar(ui, acc);
            }

            ui.add_space(6.0);

            // 2. Analyze Mode Switcher (Space explorer | Disk map | Detailed tables | File finder)
            render_analyze_mode_bar(ui, state, &mut outcome);

            if state.space_open {
                ui.add_space(6.0);
                run_analyze_tools(ui, ctx, state, &mut outcome);
                render_space_explorer(ui, state, &mut outcome);
                return;
            }
            if state.finder_open {
                if state.finder_from_space {
                    ui.add_space(6.0);
                    render_finder_return_banner(ui, state);
                    if state.space_open {
                        ui.add_space(6.0);
                        run_analyze_tools(ui, ctx, state, &mut outcome);
                        render_space_explorer(ui, state, &mut outcome);
                        return;
                    }
                }
                let scanning = state.is_scanning();
                if let Some(index) = &state.disk_tree {
                    state.finder.show(ui, index, scanning);
                }
                return;
            }
            if !state.map_first {
                ui.add_space(4.0);
                render_sub_tab_bar(ui, state);
            }

            run_analyze_tools(ui, ctx, state, &mut outcome);

            ui.add_space(6.0);

            if state.map_first {
                render_map_workspace(ui, ctx, state, &mut outcome);
                return;
            }
            // Allocate vertical split between active table view and bottom Squarified Treemap.
            let total_avail_h = ui.available_height().max(200.0);
            let treemap_block_h = if state.show_treemap {
                (total_avail_h * 0.40).clamp(145.0, 250.0)
            } else {
                0.0
            };
            // Reserve space for treemap header + spacing when treemap is visible.
            let table_area_h = if state.show_treemap {
                (total_avail_h - treemap_block_h - 38.0).max(110.0)
            } else {
                total_avail_h.max(140.0)
            };

            // 3. Active Sub-View (Tree View / File View / File Types)
            match state.active_tab {
                WizTreeSubTab::TreeView => {
                    render_tree_view(ui, state, table_area_h, &mut outcome);
                }
                WizTreeSubTab::FileView => {
                    render_file_view(ui, ctx, state, table_area_h, &mut outcome);
                }
                WizTreeSubTab::FileTypes => {
                    render_file_types_view(ui, state, table_area_h);
                }
            }

            // 4. Bottom Split Squarified Treemap Panel
            if state.show_treemap {
                ui.add_space(8.0);
                render_bottom_treemap(ui, ctx, state, treemap_block_h, &mut outcome);
            }
        });

    outcome
}

fn render_finder_return_banner(ui: &mut Ui, state: &mut WizTreeViewState) {
    let min_label = state
        .finder_verify_min_bytes
        .filter(|&b| b > 0)
        .map(|b| format!(" (≥ {})", format_bytes(b)))
        .unwrap_or_default();
    Frame::none()
        .fill(theme::CLEANER_SOFT_BG)
        .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
        .rounding(Rounding::same(7.0))
        .inner_margin(Margin::symmetric(10.0, 5.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Verifying likely duplicates from Space explorer{min_label}"
                    ))
                    .size(11.5)
                    .color(theme::CLEANER_ACCENT_LIGHT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::action_button(
                        ui,
                        "← Back to Space explorer",
                        Vec2::new(158.0, 22.0),
                        ActionStyle::EmeraldSubtle,
                        true,
                    )
                    .clicked()
                    {
                        state.space_open = true;
                        state.finder_open = false;
                        state.finder_from_space = false;
                    }
                });
            });
        });
}

fn sync_from_space_to_classic(state: &mut WizTreeViewState) {
    if let Some(dir) = state.space.view_root_path() {
        if state
            .disk_tree
            .as_ref()
            .is_some_and(|tree| tree.has_directory(&dir))
            && !state.is_recycled(&dir)
        {
            state.set_current_dir(dir);
        }
    }
    if let Some(focused) = state.space.focused_path() {
        if !state.is_recycled(&focused) {
            state.selected_path = Some(focused);
        }
    }
}

fn sync_from_classic_to_space(state: &mut WizTreeViewState) {
    let target_dir = state.current_dir.clone();
    let current_space_root = state.space.view_root_path();
    if current_space_root
        .as_deref()
        .is_none_or(|cur| !paths_match_case_insensitive(cur, &target_dir))
    {
        state.space.navigate_path(&target_dir);
    }
    if let Some(selected) = state.selected_path.as_deref() {
        if !state.is_recycled(selected) {
            state.space.focus_path(selected);
        }
    }
}

fn render_analyze_mode_bar(
    ui: &mut Ui,
    state: &mut WizTreeViewState,
    outcome: &mut WizTreeOutcome,
) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AnalyzeMode {
        SpaceExplorer,
        DiskMap,
        DetailedTables,
        FileFinder,
    }

    let current = if state.space_open {
        AnalyzeMode::SpaceExplorer
    } else if state.finder_open {
        AnalyzeMode::FileFinder
    } else if state.map_first {
        AnalyzeMode::DiskMap
    } else {
        AnalyzeMode::DetailedTables
    };

    let tabs = [
        (
            AnalyzeMode::SpaceExplorer,
            "Space explorer",
            98.0_f32,
            "Cushion map, rings and bands; colour by folder, age or change since the last scan; clean-up ideas",
            true,
        ),
        (
            AnalyzeMode::DiskMap,
            "Disk map",
            70.0_f32,
            "Visual drive overview and ranked folder browser",
            true,
        ),
        (
            AnalyzeMode::DetailedTables,
            "Detailed tables",
            100.0_f32,
            "Classic Tree View, File View, and File Types tables with split treemap",
            true,
        ),
        (
            AnalyzeMode::FileFinder,
            "File finder",
            78.0_f32,
            if state.analyze_tools.busy() {
                "Wait for the Recycle Bin move to finish"
            } else {
                "Find exact duplicate, similar, or large files by hash"
            },
            !state.analyze_tools.busy(),
        ),
    ];

    let total_w: f32 = tabs.iter().map(|t| t.2).sum::<f32>() + 18.0;
    let scale = (ui.available_width() / total_w).clamp(0.76, 1.0);
    let mut next_mode = None;

    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 29.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;

            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::same(2.5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        for (mode, label, base_w, tip, enabled) in tabs {
                            let active = current == mode;
                            let w = (base_w * scale).floor();
                            let sense = if enabled {
                                Sense::click()
                            } else {
                                Sense::hover()
                            };
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), sense);
                            let resp = if enabled {
                                resp.on_hover_cursor(CursorIcon::PointingHand)
                            } else {
                                resp
                            };
                            resp.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    enabled,
                                    active,
                                    label,
                                )
                            });
                            let (bg, border, fg) = if !enabled {
                                (Color32::TRANSPARENT, Color32::TRANSPARENT, theme::TEXT_MUTED)
                            } else if active {
                                (
                                    theme::CLEANER_SOFT_BG,
                                    theme::CLEANER_BORDER,
                                    theme::CLEANER_ACCENT_LIGHT,
                                )
                            } else if resp.hovered() {
                                (theme::CARD_BG_HOVER, theme::BORDER, theme::TEXT_PRIMARY)
                            } else {
                                (
                                    Color32::TRANSPARENT,
                                    Color32::TRANSPARENT,
                                    theme::TEXT_SECONDARY,
                                )
                            };

                            let p = ui.painter();
                            if bg != Color32::TRANSPARENT {
                                p.rect_filled(rect, Rounding::same(6.0), bg);
                            }
                            if border != Color32::TRANSPARENT {
                                p.rect_stroke(
                                    rect,
                                    Rounding::same(6.0),
                                    Stroke::new(1.0_f32, border),
                                );
                            }
                            p.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                label,
                                FontId::proportional(11.0),
                                fg,
                            );

                            if resp.on_hover_text(tip).clicked() && enabled {
                                next_mode = Some(mode);
                            }
                        }
                    });
                });

            if state.space_open && ui.available_width() >= 110.0 {
                if let Some((focused_path, is_dir)) = space_focused_info(state) {
                    let mut copied = false;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        copied = state
                            .analyze_tools
                            .show_inline_file_use(ui, &focused_path, is_dir);
                    });
                    if copied {
                        outcome.feedback = Some(WizTreeFeedback::Info(format!(
                            "Copied path: {}",
                            focused_path.display()
                        )));
                    }
                }
            }
        },
    );

    if let Some(mode) = next_mode {
        if mode != current {
            let space_was_open = state.space_open;
            let was_classic = !state.space_open && !state.finder_open;
            match mode {
                AnalyzeMode::SpaceExplorer => {
                    if was_classic {
                        sync_from_classic_to_space(state);
                    }
                    state.space_open = true;
                    state.finder_open = false;
                    state.finder_from_space = false;
                }
                AnalyzeMode::DiskMap => {
                    if space_was_open {
                        sync_from_space_to_classic(state);
                    }
                    state.map_first = true;
                    state.finder_open = false;
                    state.finder_from_space = false;
                    state.space_open = false;
                }
                AnalyzeMode::DetailedTables => {
                    if space_was_open {
                        sync_from_space_to_classic(state);
                    }
                    state.map_first = false;
                    state.finder_open = false;
                    state.finder_from_space = false;
                    state.space_open = false;
                }
                AnalyzeMode::FileFinder => {
                    state.finder_open = true;
                    state.finder_from_space = false;
                    state.space_open = false;
                }
            }
            // Only persist the user's preferred primary explorer view (Space explorer vs classic
            // Disk map / Detailed tables); jumping to File finder is a transient tool view.
            if mode != AnalyzeMode::FileFinder && state.space_open != space_was_open {
                state.space_settings_dirty = true;
            }
        }
    }
}

fn render_space_accounting_bar(ui: &mut Ui, acc: &DiskSpaceAccounting) {
    let total = acc.volume_total_bytes.max(1) as f64;
    let scanned_effective = acc.scanned_allocated_bytes.max(acc.scanned_bytes);
    let scanned_frac = ((scanned_effective as f64) / total).clamp(0.0, 1.0) as f32;
    let unaccounted_frac = ((acc.unaccounted_system_bytes as f64) / total)
        .clamp(0.0, (1.0 - scanned_frac as f64).max(0.0)) as f32;

    let tooltip = format!(
        "Volume {}\nTotal: {} · Used: {} · Free: {}\nScanned: {} logical ({} on disk)\nUnaccounted / Protected: {}\n\n{}",
        acc.volume_root,
        format_bytes(acc.volume_total_bytes),
        format_bytes(acc.volume_used_bytes),
        format_bytes(acc.volume_free_bytes),
        format_bytes(acc.scanned_bytes),
        format_bytes(acc.scanned_allocated_bytes),
        format_bytes(acc.unaccounted_system_bytes),
        acc.explanation
    );

    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(10.0, 5.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Space accounting ({})", acc.volume_root))
                        .size(10.5)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                )
                .on_hover_text(&tooltip);
                ui.label(
                    RichText::new(format!("Scanned {}", format_bytes(scanned_effective)))
                        .size(10.5)
                        .color(theme::CLEANER_ACCENT_LIGHT),
                )
                .on_hover_text(&tooltip);
                if acc.unaccounted_system_bytes > 0 {
                    ui.label(
                        RichText::new(format!(
                            "· Unaccounted / Protected {}",
                            format_bytes(acc.unaccounted_system_bytes)
                        ))
                        .size(10.5)
                        .color(theme::ACCENT_LIGHT),
                    )
                    .on_hover_text(&tooltip);
                }
                ui.label(
                    RichText::new(format!(
                        "· Free {} of {}",
                        format_bytes(acc.volume_free_bytes),
                        format_bytes(acc.volume_total_bytes)
                    ))
                    .size(10.5)
                    .color(theme::TEXT_SECONDARY),
                )
                .on_hover_text(&tooltip);
                if !acc.elevated && acc.unaccounted_system_bytes > 0 {
                    ui.label(
                        RichText::new("· Run as Admin for full MFT visibility")
                            .size(10.0)
                            .color(theme::TEXT_MUTED),
                    )
                    .on_hover_text(&tooltip);
                }
            });

            ui.add_space(4.0);
            let bar_w = ui.available_width().max(40.0);
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(bar_w, 6.0), Sense::hover());
            let painter = ui.painter();
            let rounding = Rounding::same(3.0);
            painter.rect_filled(rect, rounding, theme::CONTROL_BG);

            let scanned_w = (rect.width() * scanned_frac).clamp(0.0, rect.width());
            if scanned_w > 0.5 {
                let scanned_rect =
                    egui::Rect::from_min_size(rect.min, Vec2::new(scanned_w, rect.height()));
                painter.rect_filled(scanned_rect, rounding, theme::CLEANER_ACCENT);
            }
            let unaccounted_w =
                (rect.width() * unaccounted_frac).clamp(0.0, (rect.width() - scanned_w).max(0.0));
            if unaccounted_w > 0.5 {
                let unacc_rect = egui::Rect::from_min_size(
                    egui::pos2(rect.min.x + scanned_w, rect.min.y),
                    Vec2::new(unaccounted_w, rect.height()),
                );
                painter.rect_filled(unacc_rect, Rounding::ZERO, theme::ACCENT);
            }
            resp.on_hover_text(&tooltip);
        });
}

// ---------------------------------------------------------------------------
// Section 1: Top Toolbar + Engine Badge + Telemetry
// ---------------------------------------------------------------------------

fn render_top_toolbar(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
    outcome: &mut WizTreeOutcome,
) {
    let is_scanning = state.is_scanning();
    let avail_w = ui.available_width();
    let telemetry_text = if let Some(job) = &state.scan_job {
        let snap = job.progress.lock().map(|g| g.clone()).unwrap_or_default();
        let fps = files_per_sec(snap.files_scanned, snap.elapsed_ms);
        format!(
            "{} files | {} dirs | {} | {}/s | {}",
            format_count(snap.files_scanned),
            format_count(snap.dirs_scanned),
            format_bytes(snap.bytes_scanned),
            format_count(fps),
            format_duration_ms(snap.elapsed_ms)
        )
    } else if let Some(tree) = &state.disk_tree {
        let (files, dirs, bytes) = if !state.recycled_paths.is_empty() {
            if let Some(space) = state.space.tree() {
                (space.root().files, space.live_dir_count(), space.root().size)
            } else {
                (tree.total_files(), tree.total_dirs(), tree.total_bytes())
            }
        } else {
            (tree.total_files(), tree.total_dirs(), tree.total_bytes())
        };
        let fps = files_per_sec(tree.total_files(), tree.duration_ms());
        format!(
            "{} files | {} dirs | {} | {}/s | {}",
            format_count(files),
            format_count(dirs),
            format_bytes(bytes),
            format_count(fps),
            format_duration_ms(tree.duration_ms())
        )
    } else {
        format!("Target: {}", state.target_root.display())
    };
    let telemetry_col = if is_scanning {
        theme::CLEANER_ACCENT_LIGHT
    } else {
        theme::TEXT_SECONDARY
    };

    let mut telemetry_on_second_line = false;

    ui.allocate_ui_with_layout(
        Vec2::new(avail_w, 26.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            if theme::action_button(
                ui,
                "All drives",
                Vec2::new(74.0, 26.0),
                ActionStyle::Neutral,
                !is_scanning && !state.analyze_tools.busy(),
            )
            .on_hover_text("Choose another drive to analyze")
            .clicked()
            {
                outcome.choose_drive = true;
            }

            // Scan / Cancel button
            if is_scanning {
                if theme::action_button(
                    ui,
                    "Cancel",
                    Vec2::new(68.0, 26.0),
                    ActionStyle::AmberSubtle,
                    !state.analyze_tools.busy(),
                )
                .clicked()
                {
                    state.cancel_scan();
                }
            } else {
                let scan_lbl = short_scan_button_label(&state.target_root);
                let btn_w = (scan_lbl.len() as f32 * 7.2 + 20.0).clamp(78.0, 118.0);
                if theme::action_button(
                    ui,
                    &scan_lbl,
                    Vec2::new(btn_w, 26.0),
                    ActionStyle::EmeraldSolid,
                    true,
                )
                .on_hover_text(format!("Scan {}", state.target_root.display()))
                .clicked()
                {
                    let root = state.target_root.clone();
                    state.start_scan(root.clone(), ctx);
                    outcome.feedback = Some(WizTreeFeedback::Info(format!(
                        "Scanning {}...",
                        root.display()
                    )));
                }
            }

            // Engine badge (NTFS MFT Turbo vs Win32 Parallel)
            let active_engine = if let Some(job) = &state.scan_job {
                job.progress
                    .lock()
                    .map(|g| g.engine)
                    .unwrap_or(ScanEngineKind::Win32Parallel)
            } else if let Some(tree) = &state.disk_tree {
                tree.engine()
            } else if state.is_elevated {
                ScanEngineKind::NtfsMft
            } else {
                ScanEngineKind::Win32Parallel
            };

            draw_engine_badge(ui, active_engine);

            // Subtle clickable Admin Turbo button when running non-elevated
            if !state.is_elevated && active_engine != ScanEngineKind::NtfsMft {
                let (turbo_lbl, turbo_w) = if avail_w < 840.0 {
                    ("Turbo MFT", 82.0)
                } else {
                    ("Enable Turbo MFT (Admin)", 152.0)
                };
                if theme::action_button(
                    ui,
                    turbo_lbl,
                    Vec2::new(turbo_w, 24.0),
                    ActionStyle::AmberSubtle,
                    true,
                )
                .on_hover_text(
                    "Relaunch Lumina Pro as Administrator to read NTFS $MFT directly",
                )
                .clicked()
                {
                    outcome.relaunch_as_admin = true;
                }
            }

            // Right-aligned live / completed telemetry (drops cleanly to a second line if squeezed)
            if ui.available_width() >= 110.0 {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&telemetry_text)
                                .size(11.0)
                                .color(telemetry_col),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&telemetry_text);
                });
            } else {
                telemetry_on_second_line = true;
            }
        },
    );

    if telemetry_on_second_line {
        ui.add_space(3.0);
        ui.add(
            egui::Label::new(
                RichText::new(&telemetry_text)
                    .size(10.5)
                    .color(telemetry_col),
            )
            .truncate(),
        )
        .on_hover_text(&telemetry_text);
    }
}

fn draw_engine_badge(ui: &mut Ui, engine: ScanEngineKind) {
    match engine {
        ScanEngineKind::NtfsMft => {
            theme::draw_pill_badge(
                ui,
                "NTFS MFT Turbo",
                Color32::from_rgb(0x16, 0x33, 0x24),
                Color32::from_rgb(0xF5, 0xA6, 0x23),
                Color32::from_rgb(0xFF, 0xD1, 0x66),
            );
        }
        ScanEngineKind::Win32Parallel => {
            theme::draw_pill_badge(
                ui,
                "Win32 Parallel",
                Color32::from_rgb(0x16, 0x26, 0x36),
                Color32::from_rgb(0x28, 0x52, 0x73),
                theme::AUDIO_ACCENT_LIGHT,
            );
        }
    }
}

fn render_live_scan_banner(ui: &mut Ui, root: &Path, snap: &ScanProgress) {
    Frame::none()
        .fill(theme::CLEANER_SOFT_BG)
        .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
        .rounding(Rounding::same(7.0))
        .inner_margin(Margin::symmetric(10.0, 5.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let scanning_path = if snap.current_path.is_empty() {
                format!("Scanning {} ({})...", root.display(), snap.engine)
            } else {
                snap.current_path.clone()
            };
            let live_stats = format!(
                "{} files · {}",
                format_count(snap.files_scanned),
                format_bytes(snap.bytes_scanned)
            );
            ui.horizontal(|ui| {
                ui.spinner();
                let show_stats = ui.available_width() >= 260.0 && snap.files_scanned > 0;
                let path_max_w = if show_stats {
                    (ui.available_width() - 150.0).max(80.0)
                } else {
                    ui.available_width().max(80.0)
                };
                ui.allocate_ui_with_layout(
                    Vec2::new(path_max_w, 16.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&scanning_path)
                                    .size(11.0)
                                    .color(theme::CLEANER_ACCENT_LIGHT),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&scanning_path);
                    },
                );
                if show_stats {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(live_stats)
                                .size(10.5)
                                .color(theme::TEXT_SECONDARY),
                        );
                    });
                }
            });
        });
}

fn render_initial_scanning_state(ui: &mut Ui, root: &Path, snap: &ScanProgress) {
    let pad = (ui.available_height() * 0.22).clamp(20.0, 72.0);
    ui.add_space(pad);
    ui.vertical_centered(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(46.0, 40.0), Sense::hover());
        theme::draw_drive_icon(
            ui.painter(),
            icon_rect.center(),
            34.0,
            theme::CLEANER_ACCENT_LIGHT,
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!("Analyzing {}…", root.display()))
                .size(14.0)
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        let summary = format!(
            "{} files · {} folders · {} · {}",
            format_count(snap.files_scanned),
            format_count(snap.dirs_scanned),
            format_bytes(snap.bytes_scanned),
            format_duration_ms(snap.elapsed_ms)
        );
        ui.label(
            RichText::new(summary)
                .size(11.5)
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(24.0);
}

fn render_empty_prompt(ui: &mut Ui) {
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(46.0, 40.0), Sense::hover());
        theme::draw_drive_icon(
            ui.painter(),
            icon_rect.center(),
            34.0,
            theme::TEXT_MUTED,
        );
        ui.add_space(6.0);
        ui.label(
            RichText::new("Press Scan or click All drives to analyze storage")
                .size(13.5)
                .strong()
                .color(theme::TEXT_PRIMARY),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Explore space with cushion treemaps, rings, bands, age & change overlays, clean-up ideas, detailed tables, and duplicate verification.",
            )
            .size(11.5)
            .color(theme::TEXT_SECONDARY),
        );
    });
    ui.add_space(28.0);
}

// ---------------------------------------------------------------------------
// Section 2: WizTree 3-View Sub-Bar + Treemap Toggle + Confirm Bar
// ---------------------------------------------------------------------------

fn render_sub_tab_bar(ui: &mut Ui, state: &mut WizTreeViewState) {
    let ext_count = state
        .disk_tree
        .as_ref()
        .map(|t| t.extension_stats().len())
        .unwrap_or(0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::same(2.5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    let tabs = [
                        (WizTreeSubTab::TreeView, "Tree View".to_owned()),
                        (WizTreeSubTab::FileView, "File View".to_owned()),
                        (
                            WizTreeSubTab::FileTypes,
                            if ext_count > 0 {
                                format!("File Types ({ext_count})")
                            } else {
                                "File Types".to_owned()
                            },
                        ),
                    ];
                    for (tab, label) in tabs {
                        let active = state.active_tab == tab;
                        let w = (label.len() as f32 * 6.8 + 22.0).clamp(84.0, 146.0);
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);

                        let (bg, border, fg) = if active {
                            (
                                theme::CLEANER_SOFT_BG,
                                theme::CLEANER_BORDER,
                                theme::CLEANER_ACCENT_LIGHT,
                            )
                        } else if resp.hovered() {
                            (theme::CARD_BG_HOVER, theme::BORDER, theme::TEXT_PRIMARY)
                        } else {
                            (
                                Color32::TRANSPARENT,
                                Color32::TRANSPARENT,
                                theme::TEXT_SECONDARY,
                            )
                        };

                        let p = ui.painter();
                        p.rect_filled(rect, Rounding::same(6.0), bg);
                        if border != Color32::TRANSPARENT {
                            p.rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, border));
                        }
                        p.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            label,
                            FontId::proportional(11.0),
                            fg,
                        );

                        if resp.clicked() {
                            state.active_tab = tab;
                            state.confirm_recycle_path = None;
                        }
                    }
                });
            });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let tm_label = if state.show_treemap {
                "Hide Treemap"
            } else {
                "Show Treemap"
            };
            let tm_style = if state.show_treemap {
                ActionStyle::EmeraldSubtle
            } else {
                ActionStyle::Neutral
            };
            if theme::action_button(ui, tm_label, Vec2::new(98.0, 26.0), tm_style, true)
                .on_hover_text("Toggle bottom interactive Squarified Treemap")
                .clicked()
            {
                state.show_treemap = !state.show_treemap;
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Section 3A: Tree View (Breadcrumbs + Folder Filter + Ranked Table)
// ---------------------------------------------------------------------------

fn render_tree_view(
    ui: &mut Ui,
    state: &mut WizTreeViewState,
    area_height: f32,
    outcome: &mut WizTreeOutcome,
) {
    let Some(tree_root) = state.disk_tree.as_ref().map(|t| t.root().to_path_buf()) else {
        return;
    };

    let can_go_up = parent_within_root(&state.current_dir, &tree_root).is_some();
    let mut navigate_to: Option<PathBuf> = None;
    let mut open_path: Option<PathBuf> = None;

    // Navigation & quick filter strip
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(8.0, 5.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if theme::action_button(
                    ui,
                    "Up",
                    Vec2::new(34.0, 22.0),
                    ActionStyle::Neutral,
                    can_go_up,
                )
                .on_hover_text("Go to parent folder (Backspace)")
                .clicked()
                {
                    navigate_to = parent_within_root(&state.current_dir, &tree_root);
                }

                // Breadcrumbs inside horizontal scroll area
                let filter_box_w = 136.0;
                let open_btn_w = 82.0;
                let crumb_w = (ui.available_width() - filter_box_w - open_btn_w - 22.0).max(80.0);

                ui.allocate_ui(Vec2::new(crumb_w, 22.0), |ui| {
                    ScrollArea::horizontal()
                        .id_salt("wiztree_breadcrumbs_scroll")
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;
                                let crumbs = build_breadcrumbs(&state.current_dir, &tree_root);
                                let last_idx = crumbs.len().saturating_sub(1);
                                for (idx, (label, path)) in crumbs.into_iter().enumerate() {
                                    if idx > 0 {
                                        ui.label(
                                            RichText::new(">").size(11.0).color(theme::TEXT_MUTED),
                                        );
                                    }
                                    let is_last = idx == last_idx;
                                    let text_col = if is_last {
                                        theme::CLEANER_ACCENT_LIGHT
                                    } else {
                                        theme::TEXT_SECONDARY
                                    };
                                    let resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(label)
                                                    .size(11.5)
                                                    .strong()
                                                    .color(text_col),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_cursor(CursorIcon::PointingHand);
                                    if resp.clicked() && !is_last {
                                        navigate_to = Some(path);
                                    }
                                }
                            });
                        });
                });

                // Quick folder filter input
                ui.add_sized(
                    Vec2::new(filter_box_w, 22.0),
                    TextEdit::singleline(&mut state.tree_filter)
                        .hint_text("Filter folder...")
                        .font(FontId::proportional(11.0)),
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::action_button(
                        ui,
                        "Open Folder",
                        Vec2::new(open_btn_w, 22.0),
                        ActionStyle::EmeraldSubtle,
                        true,
                    )
                    .on_hover_text(format!(
                        "Open {} in Windows Explorer",
                        state.current_dir.display()
                    ))
                    .clicked()
                    {
                        open_path = Some(state.current_dir.clone());
                    }
                });
            });
        });

    ui.add_space(4.0);

    // Column header bar
    render_tree_column_header(ui);

    // Ensure children cache is up to date (<1ms)
    state.ensure_children_cache();

    let filter_lower = state.tree_filter.trim().to_ascii_lowercase();
    let visible_indices: Vec<usize> = state
        .cached_children
        .iter()
        .enumerate()
        .filter(|(_, e)| !state.is_recycled(&e.path) && entry_matches_filter(e, &filter_lower))
        .map(|(i, _)| i)
        .collect();

    let parent_total: u64 = state
        .cached_children
        .iter()
        .filter(|e| !state.is_recycled(&e.path))
        .map(|e| e.size_bytes)
        .sum::<u64>()
        .max(1);

    let list_h = (area_height - 54.0).max(80.0);
    let mut select_target: Option<PathBuf> = None;
    let recycle_ready = !state.analyze_tools.busy() && !state.is_scanning();
    let mut recycle_request: Option<PathBuf> = None;

    if visible_indices.is_empty() {
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            let msg = if filter_lower.is_empty() {
                "Empty folder (or no accessible files)"
            } else {
                "No entries match this folder filter"
            };
            ui.label(RichText::new(msg).size(11.5).color(theme::TEXT_MUTED));
        });
    } else {
        let cap = visible_indices.len().min(300);
        let row_h = 34.0;
        let show_footer = visible_indices.len() > cap;
        let scroll_h = if show_footer {
            (list_h - 22.0).max(60.0)
        } else {
            list_h
        };
        ScrollArea::vertical()
            .id_salt("wiztree_tree_entries_scroll")
            .max_height(scroll_h)
            .auto_shrink([false, false])
            .show_rows(ui, row_h, cap, |ui, range| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for &idx in &visible_indices[range] {
                    let entry = &state.cached_children[idx];
                    let share =
                        (entry.size_bytes as f64 / parent_total as f64).clamp(0.0, 1.0) as f32;
                    let pct = share * 100.0;
                    let is_dir = entry.is_dir;
                    let is_selected = state.selected_path.as_deref() == Some(entry.path.as_path());
                    let safe_recycle = is_safe_to_recycle(&entry.path);

                    let row_bg = if is_selected {
                        theme::CLEANER_SOFT_BG
                    } else {
                        theme::SURFACE_ALT
                    };
                    let row_border = if is_selected {
                        theme::CLEANER_BORDER
                    } else {
                        theme::BORDER_SUBTLE
                    };

                    let row_resp = Frame::none()
                        .fill(row_bg)
                        .stroke(Stroke::new(1.0_f32, row_border))
                        .rounding(Rounding::same(6.0))
                        .inner_margin(Margin::symmetric(8.0, 4.0))
                        .show(ui, |ui| {
                            let mut row_action_clicked = false;

                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), 24.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;

                                    row_action_clicked |= state.analyze_tools.checkbox(
                                        ui,
                                        &entry.path,
                                        safe_recycle,
                                        recycle_ready,
                                    );

                                    // Icon (folder vs file with category tint)
                                    let (icon_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(16.0, 16.0),
                                        Sense::hover(),
                                    );
                                    if is_dir {
                                        theme::draw_folder_icon(
                                            ui.painter(),
                                            icon_rect.center(),
                                            15.0,
                                            theme::ACCENT_LIGHT,
                                        );
                                    } else {
                                        theme::draw_file_icon(
                                            ui.painter(),
                                            icon_rect.center(),
                                            14.0,
                                            file_category_color(entry.category),
                                        );
                                    }

                                    // Name + proportional bar
                                    let right_cols_w = 274.0;
                                    let mid_w = (ui.available_width() - right_cols_w).max(90.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(mid_w, 24.0),
                                        Layout::top_down(Align::LEFT),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            let name_lbl = ui.add(
                                                egui::Label::new(
                                                    RichText::new(&entry.name)
                                                        .size(11.5)
                                                        .strong()
                                                        .color(if is_dir {
                                                            theme::TEXT_PRIMARY
                                                        } else {
                                                            theme::TEXT_SECONDARY
                                                        }),
                                                )
                                                .truncate(),
                                            );
                                            name_lbl.on_hover_ui(|ui| {
                                                if is_dir {
                                                    ui.label(format!(
                                                        "{}\n{} | {} files | {:.1}% of folder\nClick row to drill down",
                                                        entry.path.display(),
                                                        format_bytes(entry.size_bytes),
                                                        format_count(entry.file_count),
                                                        pct
                                                    ));
                                                } else {
                                                    ui.label(format!(
                                                        "{}\n{} ({}) | {:.1}% of folder",
                                                        entry.path.display(),
                                                        format_bytes(entry.size_bytes),
                                                        entry.category,
                                                        pct
                                                    ));
                                                }
                                            });

                                            let (bar_rect, _) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width(), 4.0),
                                                Sense::hover(),
                                            );
                                            let bar_col = if is_dir {
                                                theme::CLEANER_ACCENT_LIGHT
                                            } else {
                                                file_category_color(entry.category)
                                            };
                                            theme::draw_usage_bar(
                                                ui.painter(),
                                                bar_rect,
                                                share,
                                                bar_col,
                                            );
                                        },
                                    );

                                    // Right-aligned metric columns + actions
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;

                                        if theme::action_button(
                                            ui,
                                            "Recycle",
                                            Vec2::new(54.0, 20.0),
                                            ActionStyle::Neutral,
                                            safe_recycle && recycle_ready,
                                        )
                                        .on_hover_text(if safe_recycle {
                                            "Move to Recycle Bin (asks confirmation)"
                                        } else {
                                            "Protected system folder"
                                        })
                                        .clicked()
                                        {
                                            recycle_request = Some(entry.path.clone());
                                            row_action_clicked = true;
                                        }

                                        if theme::action_button(
                                            ui,
                                            "Open",
                                            Vec2::new(40.0, 20.0),
                                            ActionStyle::Neutral,
                                            true,
                                        )
                                        .on_hover_ui(|ui| {
                                            ui.label(format!(
                                                "Reveal {} in Windows Explorer",
                                                entry.path.display()
                                            ));
                                        })
                                        .clicked()
                                        {
                                            open_path = Some(entry.path.clone());
                                            row_action_clicked = true;
                                        }

                                        // Files count column
                                        let count_str = if is_dir {
                                            format_count(entry.file_count)
                                        } else {
                                            entry.category.to_string()
                                        };
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(56.0, 20.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(count_str)
                                                            .size(10.5)
                                                            .color(theme::TEXT_MUTED),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );

                                        // % of parent column
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(44.0, 20.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format!("{pct:.1}%"))
                                                        .size(10.5)
                                                        .color(theme::TEXT_SECONDARY),
                                                );
                                            },
                                        );

                                        // Exact size column
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(66.0, 20.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format_bytes(entry.size_bytes))
                                                        .size(11.0)
                                                        .strong()
                                                        .color(theme::TEXT_PRIMARY),
                                                );
                                            },
                                        );
                                    });
                                },
                            );

                            row_action_clicked
                        });

                    let action_clicked = row_resp.inner;
                    let rect = row_resp.response.rect;
                    if !action_clicked && ui.rect_contains_pointer(rect) {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        if ui.input(|i| i.pointer.primary_clicked()) {
                            if is_dir {
                                navigate_to = Some(entry.path.clone());
                            } else {
                                select_target = Some(entry.path.clone());
                            }
                        }
                    }
                }
            });

        if show_footer {
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Showing top {} of {} entries (use filter to narrow)",
                        cap,
                        visible_indices.len()
                    ))
                    .size(10.5)
                    .color(theme::TEXT_MUTED),
                );
            });
        }
    }

    if let Some(dir) = navigate_to {
        state.set_current_dir(dir);
    }
    if let Some(sel) = select_target {
        state.selected_path = Some(sel);
    }
    if let Some(path) = recycle_request {
        state.confirm_recycle_path = Some(path);
    }
    if let Some(path) = open_path {
        outcome.feedback = Some(open_path_feedback(&path));
    }
}

fn render_tree_column_header(ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.add_space(ui.spacing().icon_width + 36.0);
        ui.label(
            RichText::new("Name")
                .size(10.0)
                .strong()
                .color(theme::TEXT_MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.add_space(4.0);
            ui.allocate_ui_with_layout(
                Vec2::new(99.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Actions")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(56.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Files/Type")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(44.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("% Parent")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(66.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Size")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
        });
    });
}

// ---------------------------------------------------------------------------
// Section 3B: File View (Largest Files & Instant Search)
// ---------------------------------------------------------------------------

fn render_file_view(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
    area_height: f32,
    outcome: &mut WizTreeOutcome,
) {
    let drive_total = state
        .disk_tree
        .as_ref()
        .map(|t| t.total_bytes().max(1))
        .unwrap_or(1);

    // Search bar + active extension/category filter chips
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(8.0, 5.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("Search:")
                        .size(11.0)
                        .strong()
                        .color(theme::TEXT_SECONDARY),
                );

                let input_w = (ui.available_width() * 0.44).clamp(150.0, 290.0);
                ui.add_sized(
                    Vec2::new(input_w, 22.0),
                    TextEdit::singleline(&mut state.file_query)
                        .hint_text("filename or *.mp4, *.zip...")
                        .font(FontId::proportional(11.0)),
                );

                if !state.file_query.is_empty()
                    && theme::action_button(
                        ui,
                        "x",
                        Vec2::new(22.0, 22.0),
                        ActionStyle::Neutral,
                        true,
                    )
                    .on_hover_text("Clear search query")
                    .clicked()
                {
                    state.file_query.clear();
                }

                // Active extension filter chip
                if let Some(ext) = state.active_ext_filter.clone() {
                    let chip_label = format!("ext: {}  x", display_ext(&ext));
                    let chip_w = (chip_label.len() as f32 * 6.8 + 16.0).clamp(72.0, 140.0);
                    if theme::action_button(
                        ui,
                        &chip_label,
                        Vec2::new(chip_w, 22.0),
                        ActionStyle::EmeraldSubtle,
                        true,
                    )
                    .on_hover_text("Click to clear extension filter")
                    .clicked()
                    {
                        state.clear_extension_filter();
                    }
                }

                // Active category filter chip (if clicked in treemap legend)
                if let Some(cat) = state.active_category_filter {
                    let chip_label = format!("{cat}  x");
                    let chip_w = (chip_label.len() as f32 * 6.8 + 16.0).clamp(66.0, 120.0);
                    if theme::action_button(
                        ui,
                        &chip_label,
                        Vec2::new(chip_w, 22.0),
                        ActionStyle::AmberSubtle,
                        true,
                    )
                    .on_hover_text("Click to clear category filter")
                    .clicked()
                    {
                        state.active_category_filter = None;
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    state.ensure_file_search_cache();
                    let count = state
                        .cached_file_results
                        .iter()
                        .filter(|f| {
                            !state.is_recycled(&f.path)
                                && state.active_category_filter.is_none_or(|c| f.category == c)
                        })
                        .count();
                    ui.label(
                        RichText::new(format!("Top {count} files"))
                            .size(10.5)
                            .color(theme::TEXT_MUTED),
                    );
                });
            });
        });

    ui.add_space(4.0);
    state.ensure_file_search_cache();

    let visible_indices: Vec<usize> = state
        .cached_file_results
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            !state.is_recycled(&item.path)
                && state
                    .active_category_filter
                    .is_none_or(|c| item.category == c)
        })
        .map(|(i, _)| i)
        .collect();

    let list_h = (area_height - 42.0).max(80.0);
    let mut open_path: Option<PathBuf> = None;
    let mut copy_path: Option<PathBuf> = None;
    let recycle_ready = !state.analyze_tools.busy() && !state.is_scanning();
    let mut recycle_request: Option<PathBuf> = None;
    let mut select_target: Option<PathBuf> = None;

    if visible_indices.is_empty() {
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("No files match the current search or extension filter")
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
        });
    } else {
        ScrollArea::vertical()
            .id_salt("wiztree_file_view_scroll")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, 36.0, visible_indices.len(), |ui, range| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for &idx in &visible_indices[range] {
                    let item = &state.cached_file_results[idx];
                    let pct =
                        ((item.size_bytes as f64 / drive_total as f64) * 100.0).clamp(0.0, 100.0);
                    let is_selected = state.selected_path.as_deref() == Some(item.path.as_path());
                    let safe_recycle = is_safe_to_recycle(&item.path);
                    let cat_color = file_category_color(item.category);

                    let row_bg = if is_selected {
                        theme::CLEANER_SOFT_BG
                    } else {
                        theme::SURFACE_ALT
                    };
                    let row_border = if is_selected {
                        theme::CLEANER_BORDER
                    } else {
                        theme::BORDER_SUBTLE
                    };

                    let row_resp = Frame::none()
                        .fill(row_bg)
                        .stroke(Stroke::new(1.0_f32, row_border))
                        .rounding(Rounding::same(6.0))
                        .inner_margin(Margin::symmetric(8.0, 4.0))
                        .show(ui, |ui| {
                            let mut action_clicked = false;

                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), 26.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;

                                    action_clicked |= state.analyze_tools.checkbox(
                                        ui,
                                        &item.path,
                                        safe_recycle,
                                        recycle_ready,
                                    );

                                    // Category color dot
                                    let (dot_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(10.0, 10.0),
                                        Sense::hover(),
                                    );
                                    ui.painter()
                                        .circle_filled(dot_rect.center(), 4.2, cat_color);

                                    // Filename + parent directory snippet
                                    let right_w = 276.0;
                                    let mid_w = (ui.available_width() - right_w).max(100.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(mid_w, 26.0),
                                        Layout::top_down(Align::LEFT),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.y = 0.0;
                                            let parent_str = item
                                                .path
                                                .parent()
                                                .map(|p| p.display().to_string())
                                                .unwrap_or_default();

                                            let show_tip = |ui: &mut Ui| {
                                                ui.label(format!(
                                                    "{}\nSize: {} (Allocated: {})\nType: {} | {:.2}% of drive",
                                                    item.path.display(),
                                                    format_bytes(item.size_bytes),
                                                    format_bytes(item.allocated_bytes),
                                                    item.category,
                                                    pct
                                                ));
                                            };

                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&item.name)
                                                        .size(11.5)
                                                        .strong()
                                                        .color(theme::TEXT_PRIMARY),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_ui(show_tip);

                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(parent_str)
                                                        .size(9.8)
                                                        .color(theme::TEXT_MUTED),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_ui(show_tip);
                                        },
                                    );

                                    // Right side: Size, % drive, Copy, Open, Recycle
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;

                                        if theme::action_button(
                                            ui,
                                            "Recycle",
                                            Vec2::new(54.0, 20.0),
                                            ActionStyle::Neutral,
                                            safe_recycle && recycle_ready,
                                        )
                                        .on_hover_text(if safe_recycle {
                                            "Move to Recycle Bin (asks confirmation)"
                                        } else {
                                            "Protected system path"
                                        })
                                        .clicked()
                                        {
                                            recycle_request = Some(item.path.clone());
                                            action_clicked = true;
                                        }

                                        if theme::action_button(
                                            ui,
                                            "Open",
                                            Vec2::new(40.0, 20.0),
                                            ActionStyle::Neutral,
                                            true,
                                        )
                                        .on_hover_text("Highlight file in Windows Explorer")
                                        .clicked()
                                        {
                                            open_path = Some(item.path.clone());
                                            action_clicked = true;
                                        }

                                        if theme::action_button(
                                            ui,
                                            "Copy",
                                            Vec2::new(40.0, 20.0),
                                            ActionStyle::Neutral,
                                            true,
                                        )
                                        .on_hover_text("Copy full file path to clipboard")
                                        .clicked()
                                        {
                                            copy_path = Some(item.path.clone());
                                            action_clicked = true;
                                        }

                                        // % of drive
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(44.0, 20.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format!("{pct:.1}%"))
                                                        .size(10.5)
                                                        .color(theme::TEXT_SECONDARY),
                                                );
                                            },
                                        );

                                        // Exact size
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(66.0, 20.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format_bytes(item.size_bytes))
                                                        .size(11.0)
                                                        .strong()
                                                        .color(theme::TEXT_PRIMARY),
                                                );
                                            },
                                        );
                                    });
                                },
                            );

                            action_clicked
                        });

                    let action_clicked = row_resp.inner;
                    if !action_clicked && ui.rect_contains_pointer(row_resp.response.rect) {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        if ui.input(|i| i.pointer.primary_clicked()) {
                            select_target = Some(item.path.clone());
                        }
                    }
                }
            });
    }

    if let Some(sel) = select_target {
        state.selected_path = Some(sel);
    }
    if let Some(path) = copy_path {
        let s = path.display().to_string();
        ctx.copy_text(s.clone());
        outcome.feedback = Some(WizTreeFeedback::Info(format!("Copied path: {s}")));
    }
    if let Some(path) = open_path {
        outcome.feedback = Some(open_path_feedback(&path));
    }
    if let Some(path) = recycle_request {
        state.confirm_recycle_path = Some(path);
    }
}

// ---------------------------------------------------------------------------
// Section 3C: File Types (Extensions Breakdown)
// ---------------------------------------------------------------------------

fn render_file_types_view(ui: &mut Ui, state: &mut WizTreeViewState, area_height: f32) {
    let Some(tree) = state.disk_tree.as_ref().map(Arc::clone) else {
        return;
    };
    let stats = tree.extension_stats();
    let drive_total = tree.total_bytes().max(1);

    // Header hint
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.label(
            RichText::new("Extension")
                .size(10.0)
                .strong()
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(62.0);
        ui.label(
            RichText::new("Click any file type to inspect its largest files in File View")
                .size(10.0)
                .color(theme::TEXT_MUTED),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(8.0);
            ui.allocate_ui_with_layout(
                Vec2::new(72.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Files")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(50.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("% Drive")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(74.0, 14.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Total Size")
                            .size(10.0)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                },
            );
        });
    });

    ui.add_space(3.0);

    let list_h = (area_height - 22.0).max(80.0);
    let mut jump_ext: Option<String> = None;

    if stats.is_empty() {
        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("No file extension statistics available")
                    .size(11.5)
                    .color(theme::TEXT_MUTED),
            );
        });
    } else {
        let cap = stats.len().min(200);
        ScrollArea::vertical()
            .id_salt("wiztree_file_types_scroll")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, 31.0, cap, |ui, range| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for stat in &stats[range] {
                let share = (stat.size_bytes as f64 / drive_total as f64).clamp(0.0, 1.0) as f32;
                let pct = share * 100.0;
                let col = file_category_color(stat.category);
                let is_active = state
                    .active_ext_filter
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(&stat.ext));

                let row_resp = Frame::none()
                    .fill(if is_active {
                        theme::CLEANER_SOFT_BG
                    } else {
                        theme::SURFACE_ALT
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_active {
                            theme::CLEANER_BORDER
                        } else {
                            theme::BORDER_SUBTLE
                        },
                    ))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(Margin::symmetric(8.0, 4.5))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 20.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;

                                // Category color dot
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                                ui.painter().circle_filled(dot_rect.center(), 4.5, col);

                                // Extension label
                                ui.allocate_ui_with_layout(
                                    Vec2::new(76.0, 20.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(display_ext(&stat.ext))
                                                    .size(11.5)
                                                    .strong()
                                                    .color(theme::TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );

                                // Category tag
                                ui.allocate_ui_with_layout(
                                    Vec2::new(68.0, 20.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(stat.category.to_string())
                                                .size(10.0)
                                                .color(col),
                                        );
                                    },
                                );

                                // Proportional bar
                                let bar_w = (ui.available_width() - 216.0).max(50.0);
                                let (bar_rect, _) =
                                    ui.allocate_exact_size(Vec2::new(bar_w, 5.5), Sense::hover());
                                theme::draw_usage_bar(ui.painter(), bar_rect, share, col);

                                // Right-aligned metrics
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(68.0, 20.0),
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} files",
                                                    format_count(stat.file_count)
                                                ))
                                                .size(10.5)
                                                .color(theme::TEXT_MUTED),
                                            );
                                        },
                                    );
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(46.0, 20.0),
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!("{pct:.1}%"))
                                                    .size(10.5)
                                                    .color(theme::TEXT_SECONDARY),
                                            );
                                        },
                                    );
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(72.0, 20.0),
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format_bytes(stat.size_bytes))
                                                    .size(11.0)
                                                    .strong()
                                                    .color(theme::TEXT_PRIMARY),
                                            );
                                        },
                                    );
                                });
                            },
                        );
                    });

                let rect = row_resp.response.rect;
                if ui.rect_contains_pointer(rect) {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    if ui.input(|i| i.pointer.primary_clicked()) {
                        jump_ext = Some(stat.ext.clone());
                    }
                }
            }
        });
    }

    if let Some(ext) = jump_ext {
        state.jump_to_extension(&ext);
    }
}

// ---------------------------------------------------------------------------
// Section 4: Bottom Split Interactive Squarified Treemap
// ---------------------------------------------------------------------------

fn render_bottom_treemap(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
    height: f32,
    outcome: &mut WizTreeOutcome,
) {
    // Build or reuse cached treemap items synced with the active sub-tab
    let treemap_gen = (state.tree_generation, state.recycled_generation);
    let needs_treemap_rebuild = {
        let active_query = if state.active_tab == WizTreeSubTab::FileView {
            state.file_query.as_str()
        } else {
            ""
        };
        let active_ext = if state.active_tab == WizTreeSubTab::FileView {
            state.active_ext_filter.as_deref()
        } else {
            None
        };
        state.cached_treemap_tab != state.active_tab
            || state.cached_treemap_dir != state.current_dir
            || state.cached_treemap_gen != treemap_gen
            || state.cached_treemap_query != active_query
            || state.cached_treemap_ext.as_deref() != active_ext
    };
    if needs_treemap_rebuild {
        let (title, items): (String, Vec<TreemapItem>) = match state.active_tab {
            WizTreeSubTab::TreeView => {
                let entries = state
                    .disk_tree
                    .as_ref()
                    .map(|t| t.treemap_entries(&state.current_dir, 140))
                    .unwrap_or_default();
                let tm_items = entries
                    .iter()
                    .filter(|e| !state.is_recycled(&e.path))
                    .map(TreemapItem::from_disk_entry)
                    .collect();
                (
                    format!("Treemap: {}", state.current_dir.display()),
                    tm_items,
                )
            }
            WizTreeSubTab::FileView => {
                state.ensure_file_search_cache();
                let tm_items = state
                    .cached_file_results
                    .iter()
                    .filter(|f| !state.is_recycled(&f.path))
                    .take(140)
                    .map(TreemapItem::from_file_search_item)
                    .collect();
                let label = match (&state.active_ext_filter, state.file_query.trim().is_empty()) {
                    (Some(ext), true) => format!("Treemap: Top {} Files", display_ext(ext)),
                    (Some(ext), false) => {
                        format!(
                            "Treemap: {} matching \"{}\"",
                            display_ext(ext),
                            state.file_query.trim()
                        )
                    }
                    (None, false) => format!("Treemap: Search \"{}\"", state.file_query.trim()),
                    (None, true) => "Treemap: Largest Files on Drive".to_owned(),
                };
                (label, tm_items)
            }
            WizTreeSubTab::FileTypes => {
                let tm_items = state
                    .disk_tree
                    .as_ref()
                    .map(|t| {
                        t.extension_stats()
                            .iter()
                            .take(100)
                            .map(|s| TreemapItem {
                                name: display_ext(&s.ext),
                                path: PathBuf::from(&s.ext),
                                size_bytes: s.size_bytes,
                                file_count: s.file_count,
                                is_dir: false,
                                category: s.category,
                                ext: s.ext.clone(),
                                is_extension_bucket: true,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (
                    "Treemap: Space by File Extension (click to inspect)".to_owned(),
                    tm_items,
                )
            }
        };
        state.cached_treemap_title = title;
        state.cached_treemap_items = items;
        state.cached_treemap_tab = state.active_tab;
        state.cached_treemap_dir.clone_from(&state.current_dir);
        state.cached_treemap_gen = treemap_gen;
        state.cached_treemap_query.clear();
        if state.active_tab == WizTreeSubTab::FileView {
            state.cached_treemap_query.push_str(&state.file_query);
            state.cached_treemap_ext.clone_from(&state.active_ext_filter);
        } else {
            state.cached_treemap_ext = None;
        }
    }

    ui.horizontal(|ui| {
        let category = state
            .active_category_filter
            .map_or_else(|| "File types".to_owned(), |cat| cat.to_string());
        ui.menu_button(category, |ui| {
            ui.set_max_width(240.0);
            treemap::render_category_legend(ui, &mut state.active_category_filter);
            if ui.button("Show all types").clicked() {
                state.active_category_filter = None;
                ui.close_menu();
            }
        });
        ui.add(
            egui::Label::new(
                RichText::new(&state.cached_treemap_title)
                    .small()
                    .color(theme::TEXT_SECONDARY),
            )
            .truncate(),
        )
        .on_hover_text(&state.cached_treemap_title);
    });

    ui.add_space(3.0);

    let filter = TreemapFilter {
        ext: if state.active_tab == WizTreeSubTab::TreeView {
            state.active_ext_filter.as_deref()
        } else {
            None
        },
        category: state.active_category_filter,
        query: if state.active_tab == WizTreeSubTab::TreeView
            && !state.tree_filter.trim().is_empty()
        {
            Some(state.tree_filter.as_str())
        } else {
            None
        },
    };

    let canvas_h = (height - 20.0).max(110.0);
    let action = treemap::render_treemap(
        ui,
        &state.cached_treemap_items,
        canvas_h,
        state.selected_path.as_deref(),
        &filter,
    );

    match action {
        TreemapAction::None => {}
        TreemapAction::Select(path) => {
            state.selected_path = Some(path);
        }
        TreemapAction::DrillDown(dir) => {
            state.active_tab = WizTreeSubTab::TreeView;
            state.set_current_dir(dir);
        }
        TreemapAction::FilterExtension(ext) => {
            state.jump_to_extension(&ext);
        }
        TreemapAction::OpenInExplorer(path) => {
            outcome.feedback = Some(open_path_feedback(&path));
        }
        TreemapAction::CopyPath(path) => {
            let s = path.display().to_string();
            ctx.copy_text(s.clone());
            outcome.feedback = Some(WizTreeFeedback::Info(format!("Copied path: {s}")));
        }
        TreemapAction::RequestRecycle(path) => {
            if !state.analyze_tools.busy() && !state.is_scanning() {
                state.confirm_recycle_path = Some(path);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Navigation, Filter & Formatting Helpers
// ---------------------------------------------------------------------------

fn open_path_feedback(path: &Path) -> WizTreeFeedback {
    match cleaner::open_in_explorer(path) {
        Ok(()) => WizTreeFeedback::Info(format!("Opened {} in Explorer", path.display())),
        Err(err) => WizTreeFeedback::Error(format!("Explorer error: {err}")),
    }
}

fn reveal_path_feedback(path: &Path) -> WizTreeFeedback {
    match cleaner::open_in_explorer(path) {
        Ok(()) => WizTreeFeedback::Info(format!("Revealed {} in Explorer", path.display())),
        Err(err) => WizTreeFeedback::Error(format!("Explorer error: {err}")),
    }
}

fn entry_matches_filter(entry: &DiskEntry, filter_lower: &str) -> bool {
    if filter_lower.is_empty() {
        return true;
    }
    if let Some(wild_ext) = filter_lower.strip_prefix("*.") {
        if entry.is_dir {
            return false;
        }
        return treemap::extract_lowercase_ext(&entry.name) == wild_ext;
    }
    entry.name.to_ascii_lowercase().contains(filter_lower)
}

fn normalize_ext_filter(ext: &str) -> Option<String> {
    let trimmed = ext.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("(no ext)") {
        return Some("(no ext)".to_owned());
    }
    let clean = trimmed.trim_start_matches('.').to_ascii_lowercase();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn display_ext(ext: &str) -> String {
    let trimmed = ext.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("(no ext)") {
        "(no ext)".to_owned()
    } else if trimmed.starts_with('.') {
        trimmed.to_ascii_lowercase()
    } else {
        format!(".{}", trimmed.to_ascii_lowercase())
    }
}

fn short_scan_button_label(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.len() <= 4 {
        format!("Scan {}", raw.trim_end_matches('\\'))
    } else {
        "Scan Folder".to_owned()
    }
}

pub(crate) fn files_per_sec(files: u64, elapsed_ms: u64) -> u64 {
    if files == 0 {
        return 0;
    }
    let ms = elapsed_ms.max(1);
    ((files as u128 * 1000) / ms as u128) as u64
}

pub(crate) fn parent_within_root(current: &Path, root: &Path) -> Option<PathBuf> {
    if paths_match_case_insensitive(current, root) {
        return None;
    }
    let parent = current.parent()?;
    if is_path_within_root(parent, root) {
        Some(parent.to_path_buf())
    } else {
        Some(root.to_path_buf())
    }
}

pub(crate) fn build_breadcrumbs(current: &Path, root: &Path) -> Vec<(String, PathBuf)> {
    let root_label = root.to_string_lossy().into_owned();
    let mut crumbs = vec![(root_label, root.to_path_buf())];

    if is_path_within_root(current, root) {
        let mut path = root.to_path_buf();
        for component in current.components().skip(root.components().count()) {
            if let Component::Normal(name) = component {
                path.push(name);
                crumbs.push((name.to_string_lossy().into_owned(), path.clone()));
            }
        }
    }
    crumbs
}

fn is_path_within_root(path: &Path, root: &Path) -> bool {
    let p = normalize_path_key(path);
    let r = normalize_path_key(root);
    p == r || p.starts_with(&format!("{r}\\")) || (r.ends_with('\\') && p.starts_with(&r))
}

fn paths_match_case_insensitive(a: &Path, b: &Path) -> bool {
    normalize_path_key(a) == normalize_path_key(b)
}

fn normalize_path_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('/', "\\");
    let lower = s.to_ascii_lowercase();
    if lower.len() <= 3 && lower.ends_with(":\\") {
        lower
    } else {
        lower.trim_end_matches('\\').to_owned()
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.2} s", ms as f64 / 1000.0)
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use spacemap::ui::ExplorerAction;

    /// A finished scan of D:\ installed in both the tables and the Space explorer.
    fn scanned_state(ctx: &Context) -> WizTreeViewState {
        let mut state = WizTreeViewState::new();
        state.space.persist_snapshots = false;
        state.space.snapshot_base = Some(std::env::temp_dir().join("lumina-test-space-wiring"));
        let tree = cleaner::disk_tree_for_tests(
            Path::new(r"D:\"),
            &[
                ("Games/big.pak", 900 << 20),
                ("Games/small.pak", 50 << 20),
                ("Videos/a.mkv", 64 << 20),
                ("Backups/a.mkv", 64 << 20),
                ("Windows/System32/kernel.dll", 30 << 20),
            ],
        );
        let space = Arc::new(tree.to_space_tree());
        state.space.set_tree(Arc::clone(&space), ctx);
        state.target_root = PathBuf::from(r"D:\");
        state.current_dir = PathBuf::from(r"D:\");
        state.disk_tree = Some(Arc::new(tree));
        state
    }

    #[test]
    fn space_explorer_shares_names_and_totals_with_the_scan() {
        let ctx = Context::default();
        let state = scanned_state(&ctx);
        let disk = state.disk_tree.as_ref().unwrap();
        let space = state.space.tree().unwrap();
        assert_eq!(space.root().size, disk.total_bytes());
        assert_eq!(space.root().on_disk, disk.total_allocated_bytes());
        assert_eq!(space.root().files, disk.total_files());
        let big = space.find_path(Path::new(r"D:\Games\big.pak")).expect("same paths");
        assert_eq!(space.node(big).size, 900 << 20);
    }

    #[test]
    fn space_explorer_marks_are_luminas_selection_both_ways() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();
        let big = PathBuf::from(r"D:\Games\big.pak");
        let kernel = PathBuf::from(r"D:\Windows\System32\kernel.dll");

        // Explorer -> Lumina: protected Windows files never enter the selection.
        apply_space_action(
            &mut state,
            ExplorerAction::Checked(vec![big.clone(), kernel.clone()]),
            &mut outcome,
        );
        assert_eq!(state.analyze_tools.selected_paths(), vec![big.clone()]);

        // Lumina -> explorer (a table checkbox, "Clear selection"…), without an echo back.
        let video = PathBuf::from(r"D:\Videos\a.mkv");
        state.analyze_tools.set_selection([video.clone()]);
        sync_space_selection(&mut state);
        assert_eq!(state.space.checked_paths(), vec![video.clone()]);
        state.analyze_tools.set_selection(Vec::new());
        sync_space_selection(&mut state);
        assert_eq!(state.space.checked_count(), 0);
    }

    #[test]
    fn space_explorer_recycle_goes_through_luminas_review_and_updates_every_view() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();
        let big = PathBuf::from(r"D:\Games\big.pak");
        let kernel = PathBuf::from(r"D:\Windows\System32\kernel.dll");

        apply_space_action(
            &mut state,
            ExplorerAction::Recycle(vec![big.clone(), kernel]),
            &mut outcome,
        );
        // Nothing is deleted yet: the usual two-step confirmation shows the safe item only.
        assert_eq!(state.analyze_tools.reviewing(), std::slice::from_ref(&big));
        assert!(matches!(outcome.feedback, Some(WizTreeFeedback::Info(ref m)) if m.contains("protected")));
        let before = state.space.tree().unwrap().root().size;

        // Once Windows moved it, the map, the tables and the totals drop it without a rescan.
        on_recycled(&ctx, &mut state, vec![big.clone()], &mut outcome);
        assert_eq!(state.space.tree().unwrap().root().size, before - (900 << 20));
        assert!(state.is_recycled(&big));
        assert!(outcome.drives_changed);
        assert!(state.space.tree().unwrap().find_path(&big).is_none());
    }

    #[test]
    fn space_explorer_settings_history_and_duplicate_check_use_lumina() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();

        // Saved with Lumina's preferences and restored at start-up.
        assert_eq!(state.take_space_settings_change(), None);
        state.apply_space_settings("view=bands;color=age;size=disk;tree=0;open=0");
        assert!(!state.space_open);
        assert_eq!(
            state.space_settings(),
            "view=bands;color=age;size=disk;tree=0;open=0"
        );
        apply_space_action(&mut state, ExplorerAction::SettingsChanged, &mut outcome);
        assert!(state.take_space_settings_change().is_some());
        assert_eq!(state.take_space_settings_change(), None);

        // Local Storage's "Record scan history" and retention drive the snapshots.
        state.set_history_policy(false, 30);
        assert!(!state.space.persist_snapshots);
        assert_eq!(state.space.snapshot_keep_days, Some(30));

        // Likely duplicates are confirmed by Lumina's File finder (full hash), not re-read here.
        assert!(state.space.verify_duplicates_externally);
        state.space_open = true;
        apply_space_action(
            &mut state,
            ExplorerAction::VerifyDuplicates { min_bytes: 32 << 20 },
            &mut outcome,
        );
        assert!(state.finder_open && !state.space_open);
    }

    fn sample_entry(name: &str, is_dir: bool) -> DiskEntry {
        DiskEntry {
            name: name.to_owned(),
            path: PathBuf::from(format!(r"C:\Demo\{name}")),
            size_bytes: 1024,
            allocated_bytes: 4096,
            file_count: 1,
            dir_count: 0,
            is_dir,
            modified_unix: 0,
            category: FileCategory::Other,
        }
    }

    #[test]
    fn disk_map_fits_supported_window_widths() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let tree = cleaner::scan_disk_tree(&root, Default::default(), Default::default()).unwrap();
        let mut state = WizTreeViewState::new();
        state.space_open = false; // these tests cover the classic Disk map
        state.target_root.clone_from(&root);
        state.disk_tree = Some(Arc::new(tree));
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for width in [720.0, 900.0, 1200.0, 1920.0] {
            for (tab, dir) in [
                (WizTreeSubTab::TreeView, root.clone()),
                (WizTreeSubTab::TreeView, root.join("ui")),
                (WizTreeSubTab::FileView, root.clone()),
            ] {
                state.active_tab = tab;
                state.set_current_dir(dir);
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 560.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        let bottom = ui.max_rect().bottom();
                        render_map_workspace(ui, ctx, &mut state, &mut WizTreeOutcome::default());
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "map exceeds {width}: {:?}",
                            ui.min_rect()
                        );
                        assert!(ui.min_rect().bottom() <= bottom + 1.0, "workspace exceeds vertical bounds");
                    });
                });
            }
        }
    }

    #[test]
    fn clicking_a_drive_tile_opens_the_folder_and_up_returns_to_the_map() {
        use egui::{Event, FullOutput, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};

        fn frame(ctx: &Context, state: &mut WizTreeViewState, events: Vec<Event>) -> FullOutput {
            ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 620.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        render_map_workspace(ui, ctx, state, &mut WizTreeOutcome::default());
                    });
                },
            )
        }

        fn label(output: &FullOutput, label: &str, min_x: f32) -> Pos2 {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == label && text.pos.x > min_x => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                _ => None,
            }).unwrap_or_else(|| panic!("Missing visible label {label:?}"))
        }

        fn click(ctx: &Context, state: &mut WizTreeViewState, pos: Pos2, button: PointerButton) -> FullOutput {
            let event = |pressed| Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE };
            frame(ctx, state, vec![Event::PointerMoved(pos), event(true)]);
            frame(ctx, state, vec![event(false)]);
            frame(ctx, state, Vec::new())
        }

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let tree = cleaner::scan_disk_tree(&root, Default::default(), Default::default()).unwrap();
        let mut state = WizTreeViewState::new();
        state.space_open = false; // these tests cover the classic Disk map
        state.current_dir.clone_from(&root);
        state.target_root.clone_from(&root);
        state.disk_tree = Some(Arc::new(tree));
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        frame(&ctx, &mut state, Vec::new());
        let output = frame(&ctx, &mut state, Vec::new());
        let tile = label(&output, "ui", 320.0);
        let folder = click(&ctx, &mut state, tile, PointerButton::Primary);
        assert_eq!(state.current_dir, root.join("ui"));
        label(&folder, "Folder contents", 200.0);
        label(&folder, "Latest change", 200.0);

        let row = label(&folder, "wiztree_view.rs", 200.0);
        let menu = click(&ctx, &mut state, row, PointerButton::Secondary);
        label(&menu, "Copy path", 0.0);
        assert_eq!(state.current_dir, root.join("ui"));
        frame(&ctx, &mut state, vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
        let output = frame(&ctx, &mut state, Vec::new());
        let up = label(&output, "‹ Up", 0.0);
        let map = click(&ctx, &mut state, up, PointerButton::Primary);
        assert_eq!(state.current_dir, root);
        label(&map, "ui", 320.0);
    }

    #[test]
    fn rescan_keeps_the_current_folder_and_a_disconnected_scan_ends() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut state = WizTreeViewState::new();
        state.space_open = false; // these tests cover the classic Disk map
        // Keep test scans out of the user's real snapshot folder.
        state.space.persist_snapshots = false;
        state.space.snapshot_base = Some(std::env::temp_dir().join("lumina-test-snapshots"));
        state.target_root.clone_from(&root);
        state.current_dir = root.join("ui");
        let (tx, rx) = mpsc::channel();
        let tree = cleaner::scan_disk_tree(&root, Default::default(), Default::default()).unwrap();
        let space = Arc::new(tree.to_space_tree());
        tx.send(Ok(ScanOutcome {
            tree,
            space,
            accounting: None,
        }))
        .unwrap();
        state.scan_job = Some(DiskScanJob {
            root: root.clone(),
            progress: Default::default(),
            cancel: Default::default(),
            rx,
        });
        let ctx = Context::default();
        assert!(matches!(state.poll_scan(&ctx), Some(WizTreeFeedback::Success(_))));
        assert_eq!(state.current_dir, root.join("ui"));
        // The Space explorer received the same scan.
        let space = state.space.tree().expect("space explorer tree");
        assert_eq!(space.root().size, state.disk_tree.as_ref().unwrap().total_bytes());
        let (tx, rx) = mpsc::channel();
        drop(tx);
        state.scan_job = Some(DiskScanJob {
            root,
            progress: Default::default(),
            cancel: Default::default(),
            rx,
        });
        assert!(matches!(state.poll_scan(&ctx), Some(WizTreeFeedback::Error(_))));
        assert!(!state.is_scanning());
        assert!(state.has_tree());
    }

    #[test]
    fn breadcrumbs_and_parent_navigation_respect_root_boundary() {
        let root = Path::new(r"C:\");
        let deep = Path::new(r"C:\Users\hendr\Downloads");

        let crumbs = build_breadcrumbs(deep, root);
        assert_eq!(crumbs.len(), 4);
        assert_eq!(crumbs[0], (r"C:\".to_owned(), PathBuf::from(r"C:\")));
        assert_eq!(crumbs[1].0, "Users");
        assert_eq!(crumbs[2].0, "hendr");
        assert_eq!(crumbs[3].0, "Downloads");

        assert_eq!(
            parent_within_root(deep, root),
            Some(PathBuf::from(r"C:\Users\hendr"))
        );
        assert_eq!(parent_within_root(root, root), None);
        let library = Path::new(r"C:\Music");
        assert_eq!(
            build_breadcrumbs(Path::new(r"C:\MusicBox\Albums"), library).len(),
            1
        );
        assert_eq!(
            build_breadcrumbs(Path::new(r"c:\MUSIC\Albums"), library)[1].0,
            "Albums"
        );
    }

    #[test]
    fn wiztree_state_extension_jump_and_clear_work() {
        let mut state = WizTreeViewState::new();
        state.space_open = false; // these tests cover the classic Disk map
        assert_eq!(state.active_tab, WizTreeSubTab::TreeView);
        assert!(state.show_treemap);

        state.jump_to_extension(".MP4");
        assert_eq!(state.active_tab, WizTreeSubTab::FileView);
        assert_eq!(state.active_ext_filter.as_deref(), Some("mp4"));

        state.clear_extension_filter();
        assert_eq!(state.active_ext_filter, None);

        state.jump_to_extension("(no ext)");
        assert_eq!(state.active_ext_filter.as_deref(), Some("(no ext)"));
    }

    #[test]
    fn tree_entry_filter_supports_substring_and_wildcard() {
        let dir = sample_entry("Videos", true);
        let mp4 = sample_entry("demo_clip.mp4", false);
        let zip = sample_entry("archive.zip", false);

        assert!(entry_matches_filter(&dir, ""));
        assert!(entry_matches_filter(&dir, "vid"));
        assert!(!entry_matches_filter(&dir, "*.mp4"));
        assert!(entry_matches_filter(&mp4, "*.mp4"));
        assert!(!entry_matches_filter(&zip, "*.mp4"));
        assert!(entry_matches_filter(&mp4, "clip"));
    }

    #[test]
    fn telemetry_formatting_helpers_are_clean_ascii() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_duration_ms(42), "42 ms");
        assert_eq!(format_duration_ms(1500), "1.50 s");
        assert_eq!(files_per_sec(50_000, 500), 100_000);
        assert_eq!(files_per_sec(0, 100), 0);
        assert_eq!(display_ext("mp4"), ".mp4");
        assert_eq!(display_ext(".ZIP"), ".zip");
        assert_eq!(display_ext("(no ext)"), "(no ext)");
    }

    #[test]
    fn set_current_dir_resets_cache_and_selection() {
        let mut state = WizTreeViewState::new();
        state.space_open = false; // these tests cover the classic Disk map
        state.selected_path = Some(PathBuf::from(r"C:\test.bin"));
        state.confirm_recycle_path = Some(PathBuf::from(r"C:\test.bin"));
        state.cached_children_dir = Some(PathBuf::from(r"C:\"));

        state.set_current_dir(PathBuf::from(r"C:\Windows"));
        assert_eq!(state.current_dir, PathBuf::from(r"C:\Windows"));
        assert!(state.selected_path.is_none());
        assert!(state.confirm_recycle_path.is_none());
        assert!(state.cached_children_dir.is_none());
    }

    #[test]
    fn space_accounting_bar_renders_cleanly_across_widths() {
        let acc = DiskSpaceAccounting {
            volume_root: r"C:\".to_owned(),
            volume_total_bytes: 512 * 1024 * 1024 * 1024,
            volume_used_bytes: 340 * 1024 * 1024 * 1024,
            volume_free_bytes: 172 * 1024 * 1024 * 1024,
            scanned_bytes: 280 * 1024 * 1024 * 1024,
            scanned_allocated_bytes: 292 * 1024 * 1024 * 1024,
            unaccounted_system_bytes: 48 * 1024 * 1024 * 1024,
            elevated: false,
            explanation: "Unaccounted space includes NTFS metadata, shadow copies, and protected system folders.".to_owned(),
        };
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for width in [720.0_f32, 960.0, 1200.0] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        render_space_accounting_bar(ui, &acc);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "space accounting bar overflowed at {width}"
                        );
                    });
                },
            );
            let texts: Vec<&str> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text()),
                    _ => None,
                })
                .collect();
            assert!(
                texts.iter().any(|t| t.contains("Space accounting")),
                "missing accounting heading at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("Unaccounted / Protected")),
                "missing unaccounted breakdown at {width}"
            );
        }
    }

    #[test]
    fn apply_space_settings_re_enables_space_open_and_verify_duplicates_preserves_pref() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();

        state.apply_space_settings("view=rings;open=0");
        assert!(!state.space_open);
        assert_eq!(state.take_space_settings_change(), None);

        // `open=1` must re-enable Space Explorer when restoring settings.
        state.apply_space_settings("view=map;open=1");
        assert!(state.space_open);
        assert_eq!(state.take_space_settings_change(), None);

        // Jumping to File finder via VerifyDuplicates is a transient action and must not overwrite
        // the user's saved `open=1` preference.
        apply_space_action(
            &mut state,
            ExplorerAction::VerifyDuplicates { min_bytes: 32 << 20 },
            &mut outcome,
        );
        assert!(state.finder_open && !state.space_open);
        assert_eq!(state.take_space_settings_change(), None);
    }

    #[test]
    fn recycling_parent_folder_clears_selected_descendants_in_both_views() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();
        let folder = PathBuf::from(r"D:\Games");
        let child = PathBuf::from(r"D:\Games\big.pak");
        let sibling = PathBuf::from(r"D:\Videos\a.mkv");

        state
            .analyze_tools
            .set_selection([child.clone(), sibling.clone()]);
        sync_space_selection(&mut state);
        assert_eq!(state.space.checked_count(), 2);

        // Recycle the parent folder; the selected child inside it must be cleared while the
        // unrelated sibling remains selected in both AnalyzeTools and SpaceExplorer.
        on_recycled(&ctx, &mut state, vec![folder], &mut outcome);
        assert_eq!(state.analyze_tools.selected_paths(), vec![sibling.clone()]);
        assert_eq!(state.space.checked_paths(), vec![sibling]);
    }

    #[test]
    fn poll_scan_resets_stale_selection_and_syncs_space_explorer() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let stale = PathBuf::from(r"D:\Games\big.pak");
        state.analyze_tools.set_selection([stale]);
        sync_space_selection(&mut state);
        assert_eq!(state.analyze_tools.selected_paths().len(), 1);

        let (tx, rx) = mpsc::channel();
        let tree = cleaner::scan_disk_tree(&root, Default::default(), Default::default()).unwrap();
        let space = Arc::new(tree.to_space_tree());
        tx.send(Ok(ScanOutcome {
            tree,
            space,
            accounting: None,
        }))
        .unwrap();
        state.scan_job = Some(DiskScanJob {
            root,
            progress: Default::default(),
            cancel: Default::default(),
            rx,
        });
        assert!(matches!(
            state.poll_scan(&ctx),
            Some(WizTreeFeedback::Success(_))
        ));
        assert!(state.analyze_tools.selected_paths().is_empty());
        assert_eq!(state.space.checked_count(), 0);
        assert_eq!(
            state.space_selection_gen,
            state.analyze_tools.selection_generation()
        );
    }

    #[test]
    fn space_explorer_host_fits_compact_and_wide_viewports_without_duplicate_selection_bar() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut state = scanned_state(&ctx);
        state.space_open = true;
        let big = PathBuf::from(r"D:\Games\big.pak");
        state.analyze_tools.set_selection([big]);

        for (width, height) in [
            (720.0_f32, 560.0_f32),
            (900.0, 620.0),
            (1200.0, 760.0),
            (1920.0, 960.0),
        ] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, height),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        let bottom = ui.max_rect().bottom();
                        let _ = render_wiztree_view(ui, ctx, &mut state);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "Space Explorer host overflowed width at {width}x{height}: {:?}",
                            ui.min_rect()
                        );
                        assert!(
                            ui.min_rect().bottom() <= bottom + 1.0,
                            "Space Explorer host overflowed height at {width}x{height}: {:?} > {bottom}",
                            ui.min_rect()
                        );
                    });
                },
            );
            // AnalyzeTools must NOT render its duplicate "Review Recycle Bin move" bar when
            // Space Explorer's own sidebar selection block is active.
            let texts: Vec<&str> = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.text()),
                    _ => None,
                })
                .collect();
            assert!(
                !texts.iter().any(|t| t.contains("Review Recycle Bin move")),
                "duplicate AnalyzeTools selection bar appeared while Space Explorer was open"
            );
        }
    }

    #[test]
    fn on_recycled_updates_accounting_and_matches_paths_case_insensitively() {
        let ctx = Context::default();
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();
        let initial_bytes = state.space.tree().unwrap().root().size;
        state.accounting = Some(DiskSpaceAccounting {
            volume_root: r"D:\".to_owned(),
            volume_total_bytes: 2_000 << 20,
            volume_used_bytes: 1_500 << 20,
            volume_free_bytes: 500 << 20,
            scanned_bytes: initial_bytes,
            scanned_allocated_bytes: initial_bytes,
            unaccounted_system_bytes: (1_500 << 20) - initial_bytes,
            elevated: false,
            explanation: String::new(),
        });

        let big = PathBuf::from(r"D:\Games\big.pak");
        on_recycled(&ctx, &mut state, vec![big], &mut outcome);

        assert!(state.is_recycled(Path::new(r"d:\games\BIG.PAK")));
        assert!(state.is_recycled(Path::new(r"D:/Games/big.pak")));
        let acc = state.accounting.as_ref().unwrap();
        assert_eq!(acc.scanned_bytes, initial_bytes - (900 << 20));
        assert_eq!(
            acc.unaccounted_system_bytes,
            acc.volume_used_bytes - acc.scanned_allocated_bytes.max(acc.scanned_bytes)
        );
    }

    #[test]
    fn verify_duplicates_return_flow_and_cross_view_directory_sync() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut state = scanned_state(&ctx);
        let mut outcome = WizTreeOutcome::default();

        // 1. Space explorer -> Disk map/Detailed tables syncs drilled-in folder and focused item.
        assert!(state.space.navigate_path(Path::new(r"D:\Games")));
        assert!(state.space.focus_path(Path::new(r"D:\Games\big.pak")));
        sync_from_space_to_classic(&mut state);
        assert_eq!(state.current_dir, PathBuf::from(r"D:\Games"));
        assert_eq!(
            state.selected_path.as_deref(),
            Some(Path::new(r"D:\Games\big.pak"))
        );

        // 2. Classic -> Space explorer syncs back to another subfolder and focused file.
        state.set_current_dir(PathBuf::from(r"D:\Videos"));
        state.selected_path = Some(PathBuf::from(r"D:\Videos\a.mkv"));
        sync_from_classic_to_space(&mut state);
        assert_eq!(
            state.space.view_root_path().as_deref(),
            Some(Path::new(r"D:\Videos"))
        );
        assert_eq!(
            state.space.focused_path().as_deref(),
            Some(Path::new(r"D:\Videos\a.mkv"))
        );

        // 3. VerifyDuplicates opens File finder with return banner and without clobbering open pref.
        state.space_open = true;
        apply_space_action(
            &mut state,
            ExplorerAction::VerifyDuplicates { min_bytes: 32 << 20 },
            &mut outcome,
        );
        assert!(state.finder_open && state.finder_from_space && !state.space_open);
        assert_eq!(state.take_space_settings_change(), None);

        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(960.0, 620.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_wiztree_view(ui, ctx, &mut state);
                });
            },
        );
        let texts: Vec<&str> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("Back to Space explorer")),
            "expected Back to Space explorer button when File finder was opened from VerifyDuplicates"
        );
    }
}
