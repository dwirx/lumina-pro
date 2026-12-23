use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, Context, CursorIcon, FontId, Frame, Layout, Margin, Pos2, RichText,
    Rounding, ScrollArea, Sense, Stroke, TextEdit, Ui, Vec2,
};

use crate::cleaner;
use crate::types::{
    format_bytes, AdvisoryHogKind, AdvisorySpaceHog, CategoryCleanStatus, CategoryItemDetail,
    CategoryItemInspection, CleanCategory, CleanCategoryDetails, CleanExecutionResult, CleanGroup,
    CleanPhase, CleanRunProgress, CleanSafetyTier, CleanScanProgress, CleanScanReport,
    CleanerError, DetailedCleanResult, DriveInfo, OneClickCleanResult, OneClickOptions,
    SkippedItemReason,
};
use crate::ui::theme::{self, ActionStyle};
use crate::ui::treemap::is_safe_to_recycle;
use crate::ui::wiztree_view::{render_wiztree_view, WizTreeFeedback, WizTreeViewState};

#[path = "system_cleanup_panel.rs"]
mod system_cleanup_panel;

// ---------------------------------------------------------------------------
// Public Types
// ---------------------------------------------------------------------------

pub enum CleanerFeedback {
    Info(String),
    Success(String),
    Error(String),
    OpenLeftovers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanerSubView {
    JunkCleaner,
    DiskExplorer,
}

const GROUP_ORDER: [CleanGroup; 3] = [
    CleanGroup::WindowsSystem,
    CleanGroup::BrowsersApps,
    CleanGroup::GpuDev,
];

// ---------------------------------------------------------------------------
// Active Background Jobs (Zero-Freeze Threading)
// ---------------------------------------------------------------------------

struct DriveRefreshJob {
    rx: Receiver<Vec<DriveInfo>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanPurpose {
    Analyze,
    AutoClean,
    AfterClean,
}

const AUTO_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

struct JunkScanJob {
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<CleanScanProgress>>,
    rx: Receiver<CleanScanReport>,
    purpose: ScanPurpose,
}

enum CleanJobOutput {
    Detailed(DetailedCleanResult),
    OneClick(Box<OneClickCleanResult>),
}

struct CleanRunJob {
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<CleanRunProgress>>,
    rx: Receiver<CleanJobOutput>,
    dry_run: bool,
    is_one_click: bool,
}

struct RecycleSampleJob {
    path: PathBuf,
    rx: Receiver<Result<(), CleanerError>>,
}

struct CategoryInspectJob {
    category_id: String,
    cancel: Arc<AtomicBool>,
    rx: Receiver<CategoryItemInspection>,
}

struct AdvisoryHogsJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<Vec<AdvisorySpaceHog>>,
}

struct CleanReportBanner {
    result: CleanExecutionResult,
    detailed: Option<DetailedCleanResult>,
    dry_run: bool,
    one_click: bool,
    cancelled: bool,
    expanded: bool,
}

#[derive(Clone, Copy, Default)]
struct SafetyTierTotals {
    safe_bytes: u64,
    safe_files: u64,
    safe_count: usize,
    moderate_bytes: u64,
    moderate_files: u64,
    moderate_count: usize,
    caution_bytes: u64,
    caution_files: u64,
    caution_count: usize,
    recycle_bin_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoSelectMode {
    Manual,
    TemporaryFiles,
    AllAvailable,
}

impl AutoSelectMode {
    const ALL: [(Self, &str, &str); 3] = [
        (Self::Manual, "Manual", "Choose categories with their checkboxes."),
        (Self::TemporaryFiles, "Temporary files", "Select available user and Windows temporary-file categories after Analyze."),
        (Self::AllAvailable, "All available", "Select all available categories after Analyze, including offline content and the Recycle Bin."),
    ];

    fn display(self) -> (&'static str, &'static str) {
        match self {
            Self::Manual => (Self::ALL[0].1, Self::ALL[0].2),
            Self::TemporaryFiles => (Self::ALL[1].1, Self::ALL[1].2),
            Self::AllAvailable => (Self::ALL[2].1, Self::ALL[2].2),
        }
    }
}

// ---------------------------------------------------------------------------
// Disk & Cleaner Tab State (CCleaner+ & Embedded WizTree Analyzer)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CleanupScope {
    #[default]
    All,
    Deep,
    Developer,
}

impl CleanupScope {
    const ALL: [Self; 3] = [Self::All, Self::Deep, Self::Developer];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All categories",
            Self::Deep => "Deep Cleaner 2.0",
            Self::Developer => "Developer Cleanup",
        }
    }

    fn includes(self, id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Developer => id.starts_with("dev-"),
            Self::Deep => id.starts_with("deep-") || id.starts_with("dev-")
                || matches!(id, "browser-cache" | "app-caches" | "ai-runtime-cache"
                    | "old-msi-downloads" | "win-update-cache" | "delivery-optimization"),
        }
    }
}

pub struct CleanerTab {
    storage: Option<crate::backend::local_storage::LocalStorage>,
    initialized: bool,
    clean_opened: bool,
    analysis_opened: bool,
    is_elevated: bool,
    sub_view: CleanerSubView,
    auto_select_mode: AutoSelectMode,

    // Drives
    drives: Vec<DriveInfo>,
    drive_job: Option<DriveRefreshJob>,

    // CCleaner+ Quick Cleaner
    categories: Vec<CleanCategory>,
    category_details: HashMap<String, CleanCategoryDetails>,
    has_scanned_once: bool,
    last_scan_ms: Option<u64>,
    selected_ids: HashSet<String>,
    expanded_categories: HashSet<String>,
    collapsed_groups: HashSet<CleanGroup>,
    category_filter: String,
    cleanup_scope: CleanupScope,
    safety_tier_filter: Option<CleanSafetyTier>,
    hide_empty: bool,
    one_click_include_moderate: bool,
    one_click_include_recycle_bin: bool,
    junk_scan_job: Option<JunkScanJob>,
    clean_job: Option<CleanRunJob>,
    recycle_sample_job: Option<RecycleSampleJob>,
    item_inspect_job: Option<CategoryInspectJob>,
    inspected_items: HashMap<String, CategoryItemInspection>,
    inspect_generation: u64,
    inspect_search: HashMap<String, String>,
    inspect_sort_by_age: bool,
    inspect_filter_cache: HashMap<String, (u64, String, bool, Vec<usize>)>,
    advisory_job: Option<AdvisoryHogsJob>,
    advisory_hogs: Vec<AdvisorySpaceHog>,
    advisory_expanded: bool,
    next_auto_clean: Option<Instant>,
    confirming_clean: bool,
    confirm_single_clean_id: Option<String>,
    last_clean_report: Option<CleanReportBanner>,
    project_purge_open: bool,
    project_purge: super::project_purge::ProjectPurge,
    system_cleanup_open: bool,
    system_cleanup: system_cleanup_panel::SystemCleanup,
    system_volume: Option<String>,

    // Frame-loop caches (avoid per-frame Vec<CleanCategory> cloning and volume recomputation)
    categories_generation: u64,
    selection_generation: u64,
    cached_filter_key: (u64, usize, CleanupScope, Option<CleanSafetyTier>, bool),
    cached_filter_query: String,
    cached_filtered_indices: Vec<usize>,
    cached_grouped_indices: Vec<(CleanGroup, Vec<usize>)>,
    cached_volume_key: (u64, usize, CleanupScope, u64, usize),
    cached_volume_estimates: (BTreeMap<String, u64>, u64),
    cached_tier_key: (u64, usize, CleanupScope),
    cached_tier_totals: SafetyTierTotals,
    cached_one_click_key: (u64, usize, bool, bool, bool),
    cached_one_click_estimate: (u64, usize, u64, u64),

    // WizTree Pro Analyzer
    pending_initial_scan: Option<PathBuf>,
    choosing_drive: bool,
    chosen_root: Option<PathBuf>,
    wiztree: WizTreeViewState,
}

impl CleanerTab {
    pub fn new() -> Self {
        Self {
            storage: None,
            initialized: false,
            clean_opened: false,
            analysis_opened: false,
            is_elevated: cleaner::is_elevated(),
            sub_view: CleanerSubView::JunkCleaner,
            auto_select_mode: AutoSelectMode::Manual,
            drives: Vec::new(),
            drive_job: None,
            categories: Vec::new(),
            category_details: HashMap::new(),
            has_scanned_once: false,
            last_scan_ms: None,
            selected_ids: HashSet::new(),
            expanded_categories: HashSet::new(),
            collapsed_groups: HashSet::new(),
            category_filter: String::new(),
            cleanup_scope: CleanupScope::All,
            safety_tier_filter: None,
            hide_empty: false,
            one_click_include_moderate: false,
            one_click_include_recycle_bin: false,
            junk_scan_job: None,
            clean_job: None,
            recycle_sample_job: None,
            item_inspect_job: None,
            inspected_items: HashMap::new(),
            inspect_generation: 0,
            inspect_search: HashMap::new(),
            inspect_sort_by_age: false,
            inspect_filter_cache: HashMap::new(),
            advisory_job: None,
            advisory_hogs: Vec::new(),
            advisory_expanded: false,
            next_auto_clean: None,
            confirming_clean: false,
            confirm_single_clean_id: None,
            last_clean_report: None,
            project_purge_open: false,
            project_purge: super::project_purge::ProjectPurge::default(),
            system_cleanup_open: false,
            system_cleanup: system_cleanup_panel::SystemCleanup::default(),
            system_volume: cleaner::system_volume(),
            categories_generation: 0,
            selection_generation: 0,
            cached_filter_key: (0, 0, CleanupScope::All, None, false),
            cached_filter_query: String::new(),
            cached_filtered_indices: Vec::new(),
            cached_grouped_indices: Vec::new(),
            cached_volume_key: (0, 0, CleanupScope::All, 0, 0),
            cached_volume_estimates: (BTreeMap::new(), 0),
            cached_tier_key: (0, 0, CleanupScope::All),
            cached_tier_totals: SafetyTierTotals::default(),
            cached_one_click_key: (0, 0, false, false, false),
            cached_one_click_estimate: (0, 0, 0, 0),
            pending_initial_scan: None,
            choosing_drive: true,
            chosen_root: None,
            wiztree: WizTreeViewState::new(),
        }
    }

    /// Configures initial sub-view and optional path to scan immediately on first render.
    pub fn set_initial_view(&mut self, sub_view: CleanerSubView, auto_scan_path: Option<PathBuf>) {
        self.sub_view = sub_view;
        if let Some(path) = auto_scan_path {
            self.wiztree.set_default_target(path.clone());
            self.pending_initial_scan = Some(path);
        }
    }

    pub fn set_view(&mut self, view: CleanerSubView) {
        self.sub_view = view;
    }

    pub(crate) fn open_system_cleanup(&mut self) {
        self.system_cleanup_open = true;
        self.project_purge_open = false;
    }

    pub(crate) fn open_project_purge(&mut self) {
        self.project_purge_open = true;
        self.system_cleanup_open = false;
    }

    pub(crate) fn active_relaunch_tab(&self) -> String {
        match self.sub_view {
            CleanerSubView::JunkCleaner if self.system_cleanup_open => "system-cleanup".to_owned(),
            CleanerSubView::JunkCleaner if self.project_purge_open => "project-purge".to_owned(),
            CleanerSubView::JunkCleaner => "clean".to_owned(),
            CleanerSubView::DiskExplorer => {
                if self.choosing_drive {
                    "analyze".to_owned()
                } else {
                    format!("analyze:{}", self.wiztree.target_root().display())
                }
            }
        }
    }

    pub(super) fn apply_space_settings(&mut self, settings: &str) {
        self.wiztree.apply_space_settings(settings);
    }

    pub(super) fn take_space_settings_change(&mut self) -> Option<String> {
        self.wiztree.take_space_settings_change()
    }

    pub(super) fn set_space_history_policy(&mut self, record_scans: bool, keep_days: u32) {
        self.wiztree.set_history_policy(record_scans, keep_days);
    }

    pub(super) fn attach_storage(&mut self, store: Option<crate::backend::local_storage::LocalStorage>) {
        self.project_purge.storage = store.clone();
        self.storage = store;
    }

    pub(super) fn open_developer(&mut self, category: Option<&str>) {
        self.open_cleanup_scope(CleanupScope::Developer, category.unwrap_or_default());
    }

    pub(super) fn open_all_categories(&mut self) {
        self.open_cleanup_scope(CleanupScope::All, "");
    }

    pub(super) fn open_deep_clean(&mut self) {
        self.open_cleanup_scope(CleanupScope::Deep, "");
    }

    fn open_cleanup_scope(&mut self, scope: CleanupScope, query: &str) {
        self.cleanup_scope = scope;
        self.safety_tier_filter = None;
        self.category_filter = query.to_owned();
        self.project_purge_open = false;
        self.system_cleanup_open = false;
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;
    }

    pub(super) fn open_analysis(&mut self, root: PathBuf, ctx: &Context) -> Result<(), String> {
        if !self.wiztree.can_switch_target() {
            return Err("Wait for the current Analyze operation to finish.".into());
        }
        if !cleaner::is_plain_path(&root) || !root.is_dir() {
            return Err("This scan location is no longer an accessible local folder.".into());
        }
        self.analysis_opened = true;
        self.choosing_drive = false;
        self.chosen_root = Some(root.clone());
        self.pending_initial_scan = None;
        self.wiztree.start_scan(root, ctx);
        Ok(())
    }

    pub fn view(&self) -> CleanerSubView {
        self.sub_view
    }

    pub(super) fn finder_visible(&self) -> bool {
        self.sub_view == CleanerSubView::DiskExplorer && !self.choosing_drive && self.wiztree.finder_visible()
    }

    pub fn is_busy(&self) -> bool {
        self.drive_job.is_some()
            || self.junk_scan_job.is_some()
            || self.clean_job.is_some()
            || self.recycle_sample_job.is_some()
            || self.item_inspect_job.is_some()
            || self.system_cleanup.busy()
            || (self.project_purge_open && self.project_purge.is_busy())
            || self.wiztree.is_scanning()
    }

    fn ensure_initialized(&mut self, ctx: &Context) {
        if !self.initialized {
            self.initialized = true;
            self.start_drive_refresh(ctx);
        }
        match self.sub_view {
            CleanerSubView::JunkCleaner
                if !self.clean_opened && !self.system_cleanup_open && !self.project_purge_open =>
            {
                self.clean_opened = true;
                self.start_junk_scan(ctx);
                self.start_advisory_scan(ctx);
            }
            CleanerSubView::DiskExplorer if !self.analysis_opened => {
                self.analysis_opened = true;
                if let Some(path) = self.pending_initial_scan.take() {
                    self.choosing_drive = false;
                    self.wiztree.start_scan(path, ctx);
                }
            }
            _ => {}
        }
    }

    /// Refresh handler when the Disk & Cleaner tab is active.
    pub fn refresh_active(&mut self, ctx: &Context) {
        self.start_drive_refresh(ctx);
        match self.sub_view {
            CleanerSubView::JunkCleaner if self.system_cleanup_open => {}
            CleanerSubView::JunkCleaner if self.project_purge_open => {
                self.project_purge.start_scan(ctx)
            }
            CleanerSubView::JunkCleaner => {
                if self.clean_job.is_none() && self.junk_scan_job.is_none() {
                    self.start_junk_scan(ctx);
                    self.start_advisory_scan(ctx);
                }
            }
            CleanerSubView::DiskExplorer if self.choosing_drive => {}
            CleanerSubView::DiskExplorer => {
                let root = self.wiztree.target_root().to_path_buf();
                self.wiztree.start_scan(root, ctx);
            }
        }
    }

    /// Navigate up one folder level in WizTree Analyzer (Backspace shortcut).
    pub fn navigate_up_if_explorer(&mut self) {
        if self.sub_view == CleanerSubView::DiskExplorer {
            self.wiztree.navigate_up();
        }
    }

    fn start_drive_refresh(&mut self, ctx: &Context) {
        if self.drive_job.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("drive-enum-worker".to_owned())
            .spawn(move || {
                let mut drives = cleaner::list_drives();
                sort_drives_c_first(&mut drives);
                let _ = tx.send(drives);
                repaint_ctx.request_repaint();
            });
        self.drive_job = Some(DriveRefreshJob { rx });
    }

    fn start_junk_scan(&mut self, ctx: &Context) {
        self.start_junk_scan_internal(ctx, ScanPurpose::Analyze);
    }

    fn start_junk_scan_internal(&mut self, ctx: &Context, purpose: ScanPurpose) {
        if self.clean_job.is_some() || self.system_cleanup.busy() {
            return;
        }
        if let Some(prev) = self.junk_scan_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(prev) = self.item_inspect_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let progress = Arc::new(Mutex::new(CleanScanProgress::default()));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("junk-scan-worker".to_owned())
            .spawn(move || {
                let report = cleaner::scan_clean_report(Some(worker_cancel.as_ref()), |snap| {
                    if let Ok(mut guard) = worker_progress.lock() {
                        *guard = snap;
                    }
                });
                let _ = tx.send(report);
                repaint_ctx.request_repaint();
            });

        self.junk_scan_job = Some(JunkScanJob {
            cancel,
            progress,
            rx,
            purpose,
        });
    }

    fn start_clean_ids(
        &mut self,
        ctx: &Context,
        selected_ids: Vec<String>,
        dry_run: bool,
    ) -> Option<CleanerFeedback> {
        if self.clean_job.is_some() || self.system_cleanup.busy() || selected_ids.is_empty() {
            return None;
        }
        if !dry_run {
            if let Some(prev) = self.item_inspect_job.take() {
                prev.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;

        let categories = self.categories.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let progress = Arc::new(Mutex::new(CleanRunProgress {
            phase: CleanPhase::Cleaning,
            total_categories: selected_ids.len(),
            ..Default::default()
        }));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("junk-clean-worker".to_owned())
            .spawn(move || {
                let detailed = cleaner::clean_categories_detailed(
                    &categories,
                    &selected_ids,
                    dry_run,
                    Some(worker_cancel.as_ref()),
                    |snap| {
                        if let Ok(mut guard) = worker_progress.lock() {
                            *guard = snap;
                        }
                    },
                );
                if !dry_run {
                    crate::backend::activity::CLEANED_BYTES.fetch_add(
                        detailed.summary.freed_bytes,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                let _ = tx.send(CleanJobOutput::Detailed(detailed));
                repaint_ctx.request_repaint();
            });

        self.clean_job = Some(CleanRunJob {
            cancel,
            progress,
            rx,
            dry_run,
            is_one_click: false,
        });
        Some(CleanerFeedback::Info(if dry_run {
            "Simulating dry-run cleanup (no files will be deleted)...".to_owned()
        } else {
            "Cleaning selected categories safely...".to_owned()
        }))
    }

    fn start_one_click_clean(&mut self, ctx: &Context, dry_run: bool) -> Option<CleanerFeedback> {
        if self.clean_job.is_some() || self.system_cleanup.busy() {
            return None;
        }
        if let Some(prev) = self.junk_scan_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        if !dry_run {
            if let Some(prev) = self.item_inspect_job.take() {
                prev.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;

        let existing_categories = if self.has_scanned_once && !self.categories.is_empty() {
            Some(self.categories.clone())
        } else {
            None
        };
        let initial_phase = if existing_categories.is_some() {
            CleanPhase::Cleaning
        } else {
            CleanPhase::Scanning
        };
        let options = OneClickOptions {
            include_moderate: self.one_click_include_moderate,
            include_recycle_bin: self.one_click_include_recycle_bin,
            dry_run,
            existing_categories,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let progress = Arc::new(Mutex::new(CleanRunProgress {
            phase: initial_phase,
            ..Default::default()
        }));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("one-click-clean-worker".to_owned())
            .spawn(move || {
                let result =
                    cleaner::run_one_click_clean(options, Some(worker_cancel.as_ref()), |snap| {
                        if let Ok(mut guard) = worker_progress.lock() {
                            *guard = snap;
                        }
                    });
                if !dry_run {
                    crate::backend::activity::CLEANED_BYTES.fetch_add(
                        result.execution.summary.freed_bytes,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                let _ = tx.send(CleanJobOutput::OneClick(Box::new(result)));
                repaint_ctx.request_repaint();
            });

        self.clean_job = Some(CleanRunJob {
            cancel,
            progress,
            rx,
            dry_run,
            is_one_click: true,
        });
        Some(CleanerFeedback::Info(if dry_run {
            "Previewing One-Click Clean All (dry run, no files deleted)...".to_owned()
        } else {
            "Running One-Click Clean All on recommended safe targets...".to_owned()
        }))
    }

    fn start_clean_selected(&mut self, ctx: &Context, dry_run: bool) -> Option<CleanerFeedback> {
        let selected_ids = self.selected_ids_in_scope().into_iter().collect();
        self.start_clean_ids(ctx, selected_ids, dry_run)
    }

    fn selected_ids_in_scope(&self) -> HashSet<String> {
        self.selected_ids.iter().filter(|id| self.cleanup_scope.includes(id)).cloned().collect()
    }

    fn trigger_relaunch_as_admin(&self, ctx: &Context) -> CleanerFeedback {
        let tab = self.active_relaunch_tab();
        match crate::ui::app::relaunch_as_admin(ctx, Some(&tab)) {
            Ok(()) => CleanerFeedback::Success("Launching elevated Lumina Pro...".to_owned()),
            Err(CleanerError::Cancelled) => {
                CleanerFeedback::Info("Administrator elevation cancelled.".to_owned())
            }
            Err(err) => CleanerFeedback::Error(format!("Admin elevation failed: {err}")),
        }
    }

    fn apply_auto_select_mode(&self, cats: &[CleanCategory]) -> HashSet<String> {
        let mut selected = preserve_selection_after_rescan(&self.selected_ids, cats);
        if self.auto_select_mode == AutoSelectMode::Manual {
            return selected;
        }
        selected.retain(|id| !self.cleanup_scope.includes(id));
        selected.extend(cats.iter()
            .filter(|cat| self.cleanup_scope.includes(&cat.id))
            .filter(|cat| selectable_category(cat, self.is_elevated))
            .filter(|cat| {
                self.auto_select_mode == AutoSelectMode::AllAvailable
                    || temp_category_order(&cat.id) < 3
            })
            .map(|cat| cat.id.clone()));
        selected
    }

    fn start_recycle_sample(&mut self, ctx: &Context, path: PathBuf) -> Option<CleanerFeedback> {
        if self.recycle_sample_job.is_some() || self.clean_job.is_some() {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        let worker_path = path.clone();
        let repaint_ctx = ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name("recycle-sample-worker".to_owned())
            .spawn(move || {
                let res = cleaner::move_to_recycle_bin(&worker_path);
                let _ = tx.send(res);
                repaint_ctx.request_repaint();
            })
        {
            return Some(CleanerFeedback::Error(format!("Recycle failed: {err}")));
        }
        let display_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        self.recycle_sample_job = Some(RecycleSampleJob { path, rx });
        Some(CleanerFeedback::Info(format!(
            "Moving {display_name} to Recycle Bin..."
        )))
    }

    fn start_advisory_scan(&mut self, ctx: &Context) {
        if let Some(prev) = self.advisory_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        if thread::Builder::new()
            .name("lumina-advisory-hogs".to_owned())
            .spawn(move || {
                let hogs = cleaner::scan_advisory_space_hogs(Some(worker_cancel.as_ref()));
                let _ = tx.send(hogs);
                repaint_ctx.request_repaint();
            })
            .is_ok()
        {
            self.advisory_job = Some(AdvisoryHogsJob { cancel, rx });
        }
    }

    fn start_category_inspect(&mut self, ctx: &Context, category: CleanCategory) {
        if let Some(prev) = self.item_inspect_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        let category_id = category.id.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        if thread::Builder::new()
            .name("lumina-cat-inspect".to_owned())
            .spawn(move || {
                let inspection = cleaner::inspect_category_items(
                    &category,
                    Some(2000),
                    Some(worker_cancel.as_ref()),
                );
                let _ = tx.send(inspection);
                repaint_ctx.request_repaint();
            })
            .is_ok()
        {
            self.item_inspect_job = Some(CategoryInspectJob {
                category_id,
                cancel,
                rx,
            });
        }
    }

    fn selection_edited(&mut self) {
        self.auto_select_mode = AutoSelectMode::Manual;
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;
        self.selection_generation = self.selection_generation.wrapping_add(1);
    }

    fn ensure_filter_cache(&mut self) {
        let key = (
            self.categories_generation,
            self.categories.len(),
            self.cleanup_scope,
            self.safety_tier_filter,
            self.hide_empty,
        );
        if self.cached_filter_key != key || self.cached_filter_query != self.category_filter {
            let query = self.category_filter.trim().to_ascii_lowercase();
            let filtered: Vec<usize> = self
                .categories
                .iter()
                .enumerate()
                .filter(|(_, cat)| {
                    self.cleanup_scope.includes(&cat.id)
                        && self
                            .safety_tier_filter
                            .is_none_or(|tier| cat.safety_tier() == tier)
                        && category_matches(cat, &query, self.hide_empty)
                })
                .map(|(idx, _)| idx)
                .collect();
            let mut groups: Vec<(CleanGroup, Vec<usize>)> = GROUP_ORDER
                .into_iter()
                .map(|group| (group, Vec::new()))
                .collect();
            for &idx in &filtered {
                let group = self.categories[idx].group;
                if let Some((_, items)) = groups.iter_mut().find(|(g, _)| *g == group) {
                    items.push(idx);
                }
            }
            self.cached_filtered_indices = filtered;
            self.cached_grouped_indices = groups;
            self.cached_filter_key = key;
            self.cached_filter_query.clone_from(&self.category_filter);
        }
    }

    fn ensure_tier_cache(&mut self) {
        let key = (
            self.categories_generation,
            self.categories.len(),
            self.cleanup_scope,
        );
        if self.cached_tier_key != key {
            let mut totals = SafetyTierTotals::default();
            for cat in &self.categories {
                if !self.cleanup_scope.includes(&cat.id) {
                    continue;
                }
                if cat.is_recycle_bin {
                    totals.recycle_bin_bytes =
                        totals.recycle_bin_bytes.saturating_add(cat.size_bytes);
                }
                match cat.safety_tier() {
                    CleanSafetyTier::Safe => {
                        totals.safe_bytes = totals.safe_bytes.saturating_add(cat.size_bytes);
                        totals.safe_files = totals.safe_files.saturating_add(cat.file_count);
                        if has_targets(cat) {
                            totals.safe_count += 1;
                        }
                    }
                    CleanSafetyTier::Moderate => {
                        totals.moderate_bytes =
                            totals.moderate_bytes.saturating_add(cat.size_bytes);
                        totals.moderate_files =
                            totals.moderate_files.saturating_add(cat.file_count);
                        if has_targets(cat) {
                            totals.moderate_count += 1;
                        }
                    }
                    CleanSafetyTier::Caution => {
                        totals.caution_bytes =
                            totals.caution_bytes.saturating_add(cat.size_bytes);
                        totals.caution_files =
                            totals.caution_files.saturating_add(cat.file_count);
                        if has_targets(cat) {
                            totals.caution_count += 1;
                        }
                    }
                }
            }
            self.cached_tier_totals = totals;
            self.cached_tier_key = key;
        }
    }

    fn ensure_one_click_cache(&mut self) -> (u64, usize, u64, u64) {
        let key = (
            self.categories_generation,
            self.categories.len(),
            self.one_click_include_moderate,
            self.one_click_include_recycle_bin,
            self.is_elevated,
        );
        if self.cached_one_click_key != key {
            let ids: HashSet<String> = cleaner::recommended_one_click_ids(
                &self.categories,
                self.one_click_include_moderate,
                self.one_click_include_recycle_bin,
                self.is_elevated,
            )
            .into_iter()
            .collect();
            let mut bytes = 0u64;
            let mut count = 0usize;
            let mut moderate_bytes = 0u64;
            let mut recycle_bytes = 0u64;
            for cat in &self.categories {
                if cat.scan_note.is_none() && (!cat.requires_admin_hint || self.is_elevated) {
                    if cat.safety_tier() == CleanSafetyTier::Moderate {
                        moderate_bytes = moderate_bytes.saturating_add(cat.size_bytes);
                    }
                    if cat.is_recycle_bin {
                        recycle_bytes = recycle_bytes.saturating_add(cat.size_bytes);
                    }
                }
                if ids.contains(&cat.id) {
                    bytes = bytes.saturating_add(cat.size_bytes);
                    count += 1;
                }
            }
            self.cached_one_click_estimate = (bytes, count, moderate_bytes, recycle_bytes);
            self.cached_one_click_key = key;
        }
        self.cached_one_click_estimate
    }

    #[cfg(test)]
    fn one_click_estimated_bytes(&self) -> (u64, usize) {
        let ids: HashSet<String> = cleaner::recommended_one_click_ids(
            &self.categories,
            self.one_click_include_moderate,
            self.one_click_include_recycle_bin,
            self.is_elevated,
        )
        .into_iter()
        .collect();
        let mut bytes = 0u64;
        let mut count = 0usize;
        for cat in &self.categories {
            if ids.contains(&cat.id) {
                bytes = bytes.saturating_add(cat.size_bytes);
                count += 1;
            }
        }
        (bytes, count)
    }

    fn ensure_volume_cache(&mut self) {
        let key = (
            self.categories_generation,
            self.categories.len(),
            self.cleanup_scope,
            self.selection_generation,
            self.selected_ids.len(),
        );
        if self.cached_volume_key != key {
            let any_selected = self
                .selected_ids
                .iter()
                .any(|id| self.cleanup_scope.includes(id));
            let estimates = cleaner::volume_estimates(
                self.categories
                    .iter()
                    .filter(|category| self.cleanup_scope.includes(&category.id))
                    .filter(|category| !any_selected || self.selected_ids.contains(&category.id)),
            );
            self.cached_volume_estimates = estimates;
            self.cached_volume_key = key;
        }
    }

    /// Polls all background workers non-blockingly and returns any user-facing status toast.
    pub fn poll_jobs(&mut self, ctx: &Context) -> Option<CleanerFeedback> {
        use crate::backend::local_storage::Kind;
        let mut feedback: Option<CleanerFeedback> = None;

        if self.project_purge.poll() {
            self.start_drive_refresh(ctx);
        }
        if let Some(detail) = self.wiztree.poll_finder() {
            if let Some(store) = &self.storage {
                store.record(Kind::Scan, "File finder", Some(self.wiztree.target_root()), detail);
            }
        }
        if let Some(action) = self.system_cleanup.poll() {
            let cleanup = action == cleaner::system_cleanup::Action::Cleanup;
            if let (Some(store), Some(report)) = (&self.storage, self.system_cleanup.report()) {
                let path = self.system_volume.as_deref().map(Path::new);
                let (kind, title) = if cleanup {
                    (Kind::Operation, "Windows component cleanup")
                } else {
                    (Kind::Scan, "Windows component store")
                };
                let detail = match report {
                    Ok(report) if report.restart_required() => "Completed · Restart required".into(),
                    Ok(report) if report.succeeded() => "Completed".into(),
                    Ok(report) => format!("Windows servicing failed · Exit code {}", report.code),
                    Err(_) => "Windows servicing failed before returning a report.".into(),
                };
                store.record(kind, title, path, detail);
            }
            if cleanup {
                self.start_drive_refresh(ctx);
                if self.clean_opened {
                    self.start_junk_scan_internal(ctx, ScanPurpose::AfterClean);
                }
            }
        }
        if let Some(next) = self.next_auto_clean {
            let remaining = next.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if self.clean_job.is_none()
                    && self.junk_scan_job.is_none()
                    && !self.system_cleanup_open
                    && !self.confirming_clean
                    && self.confirm_single_clean_id.is_none()
                {
                    self.start_junk_scan_internal(ctx, ScanPurpose::AutoClean);
                    self.next_auto_clean = Some(Instant::now() + AUTO_INTERVAL);
                }
                ctx.request_repaint_after(Duration::from_secs(2));
            } else {
                ctx.request_repaint_after(remaining);
            }
        }

        // 1. Drive list refresh
        if let Some(job) = &self.drive_job {
            match job.rx.try_recv() {
                Ok(drives) => {
                    if let Some(first) = drives.first() {
                        if !self.wiztree.has_tree()
                            && !self.wiztree.is_scanning()
                            && self.pending_initial_scan.is_none()
                        {
                            self.wiztree.set_default_target(PathBuf::from(&first.root));
                        }
                    }
                    self.drives = drives;
                    self.drive_job = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.drive_job = None;
                    feedback = Some(CleanerFeedback::Error(
                        "Drive discovery stopped. Refresh to retry.".into(),
                    ));
                }
            }
        }

        // 2. Junk category scan
        if let Some(job) = &self.junk_scan_job {
            match job.rx.try_recv() {
                Ok(report) => {
                    let was_cancelled = report.cancelled || job.cancel.load(Ordering::Relaxed);
                    let purpose = job.purpose;
                    self.junk_scan_job = None;
                    if !was_cancelled {
                        let mut cats = report.categories;
                        let elapsed_ms = report.duration_ms;
                        cats.sort_by(|a, b| {
                            temp_category_order(&a.id)
                                .cmp(&temp_category_order(&b.id))
                                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                                .then_with(|| a.name.cmp(&b.name))
                        });
                        self.selected_ids =
                            if purpose == ScanPurpose::Analyze || !self.has_scanned_once {
                                self.apply_auto_select_mode(&cats)
                            } else {
                                preserve_selection_after_rescan(&self.selected_ids, &cats)
                            };
                        self.has_scanned_once = true;
                        self.last_scan_ms = Some(elapsed_ms);
                        let reclaimable: u64 = cats
                            .iter()
                            .fold(0u64, |acc, c| acc.saturating_add(c.size_bytes));
                        self.categories = cats;
                        self.category_details = report.details;
                        self.inspected_items.clear();
                        self.inspect_filter_cache.clear();
                        self.categories_generation = self.categories_generation.wrapping_add(1);
                        self.selection_generation = self.selection_generation.wrapping_add(1);
                        if purpose != ScanPurpose::AfterClean {
                            if let Some(store) = &self.storage {
                                store.record(
                                    Kind::Scan,
                                    "Cache scan",
                                    None,
                                    format!(
                                        "{} estimated · {} categories · {elapsed_ms} ms",
                                        format_bytes(reclaimable),
                                        self.categories.len()
                                    ),
                                );
                            }
                        }
                        if purpose == ScanPurpose::AutoClean {
                            let ids: Vec<_> = recommended_auto_clean_selection(&self.categories)
                                .into_iter()
                                .collect();
                            if ids.is_empty() {
                                self.last_clean_report = Some(CleanReportBanner {
                                    result: CleanExecutionResult {
                                        notes: vec!["No recommended caches were found.".into()],
                                        ..Default::default()
                                    },
                                    detailed: None,
                                    dry_run: false,
                                    one_click: false,
                                    cancelled: false,
                                    expanded: false,
                                });
                                feedback = Some(CleanerFeedback::Info(
                                    "Auto Clean found no recommended caches.".into(),
                                ));
                            } else {
                                feedback = self.start_clean_ids(ctx, ids, false);
                            }
                        } else if purpose == ScanPurpose::Analyze {
                            feedback = Some(CleanerFeedback::Success(format!(
                                "Analyze complete in {} ms | {} reclaimable across {} categories",
                                elapsed_ms,
                                format_bytes(reclaimable),
                                self.categories.len()
                            )));
                        }
                    } else if purpose != ScanPurpose::AfterClean {
                        feedback = Some(CleanerFeedback::Info("Junk scan cancelled".to_owned()));
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.junk_scan_job = None;
                    feedback = Some(CleanerFeedback::Error(
                        "The cache scan stopped. You can scan again.".into(),
                    ));
                }
            }
        }

        // 3. Cleanup execution (real, dry-run, or One-Click Clean All)
        if let Some(job) = &self.clean_job {
            match job.rx.try_recv() {
                Ok(output) => {
                    let was_dry_run = job.dry_run;
                    let was_one_click = job.is_one_click;
                    let job_cancelled = job.cancel.load(Ordering::Relaxed);
                    self.clean_job = None;

                    let detailed = match output {
                        CleanJobOutput::Detailed(d) => d,
                        CleanJobOutput::OneClick(oc) => {
                            let oc = *oc;
                            if let Some(scan) = oc.scan_report {
                                let mut cats = scan.categories;
                                cats.sort_by(|a, b| {
                                    temp_category_order(&a.id)
                                        .cmp(&temp_category_order(&b.id))
                                        .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                                        .then_with(|| a.name.cmp(&b.name))
                                });
                                self.has_scanned_once = true;
                                self.last_scan_ms = Some(scan.duration_ms);
                                self.categories = cats;
                                self.category_details = scan.details;
                                self.inspected_items.clear();
                                self.inspect_filter_cache.clear();
                                self.categories_generation =
                                    self.categories_generation.wrapping_add(1);
                                self.selection_generation =
                                    self.selection_generation.wrapping_add(1);
                            }
                            oc.execution
                        }
                    };
                    let cancelled = job_cancelled || detailed.cancelled;
                    let result = detailed.summary.clone();
                    let summary = format_clean_summary(&result, was_dry_run);
                    let complete = result.deleted_files > 0
                        && result.skipped_files == 0
                        && result.notes.is_empty();
                    if !was_dry_run {
                        if let Some(store) = &self.storage {
                            let outcome = if cancelled { "Stopped" } else { "Finished" };
                            let title = if was_one_click {
                                "One-Click Clean All"
                            } else {
                                "Cache cleanup"
                            };
                            store.record(
                                Kind::Operation,
                                title,
                                None,
                                format!("{outcome} · {summary}"),
                            );
                        }
                    }
                    let has_breakdown = !detailed.categories.is_empty();
                    self.last_clean_report = Some(CleanReportBanner {
                        result,
                        detailed: Some(detailed),
                        dry_run: was_dry_run,
                        one_click: was_one_click,
                        cancelled,
                        expanded: !was_dry_run && has_breakdown,
                    });
                    feedback = Some(if cancelled {
                        CleanerFeedback::Info(format!("Stopped · {summary}"))
                    } else if !was_dry_run && complete {
                        CleanerFeedback::Success(if was_one_click {
                            format!("One-Click Clean All · {summary}")
                        } else {
                            summary
                        })
                    } else {
                        CleanerFeedback::Info(if was_one_click {
                            format!("One-Click Clean All · {summary}")
                        } else {
                            summary
                        })
                    });
                    if !was_dry_run {
                        self.inspected_items.clear();
                        self.inspect_filter_cache.clear();
                        self.start_drive_refresh(ctx);
                        self.start_junk_scan_internal(ctx, ScanPurpose::AfterClean);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    let was_dry_run = job.dry_run;
                    self.clean_job = None;
                    if !was_dry_run {
                        if let Some(store) = &self.storage {
                            store.record(Kind::Operation, "Cache cleanup", None, "Interrupted before the final report.");
                        }
                    }
                    feedback = Some(CleanerFeedback::Error("Cleanup stopped before a final report was available. Scan again to refresh the estimates.".into()));
                }
            }
        }

        // 3b. Background sample recycle
        if let Some(job) = &self.recycle_sample_job {
            match job.rx.try_recv() {
                Ok(res) => {
                    let path = job.path.clone();
                    self.recycle_sample_job = None;
                    match res {
                        Ok(()) => {
                            if let Some(store) = &self.storage {
                                store.record(
                                    Kind::Operation,
                                    "Recycle cache sample",
                                    Some(&path),
                                    "Moved to Recycle Bin.",
                                );
                            }
                            feedback = Some(CleanerFeedback::Success(format!(
                                "Moved {} to Recycle Bin",
                                path.file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string())
                            )));
                            self.inspected_items.clear();
                            self.inspect_filter_cache.clear();
                            self.start_drive_refresh(ctx);
                            self.start_junk_scan_internal(ctx, ScanPurpose::AfterClean);
                        }
                        Err(err) => {
                            feedback = Some(CleanerFeedback::Error(format!("Recycle failed: {err}")));
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.recycle_sample_job = None;
                    feedback = Some(CleanerFeedback::Error(
                        "Recycle operation stopped unexpectedly.".into(),
                    ));
                }
            }
        }

        // 3c. Category complete item drill-down inspection
        if let Some(job) = &self.item_inspect_job {
            match job.rx.try_recv() {
                Ok(inspection) => {
                    let was_cancelled =
                        inspection.cancelled || job.cancel.load(Ordering::Relaxed);
                    self.item_inspect_job = None;
                    if !was_cancelled {
                        let cat_id = inspection.category_id.clone();
                        self.inspected_items.insert(cat_id.clone(), inspection);
                        self.inspect_filter_cache.remove(&cat_id);
                        self.inspect_generation = self.inspect_generation.wrapping_add(1);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.item_inspect_job = None;
                }
            }
        }

        // 3d. Deep Advisory Space Hogs (read-only) discovery
        if let Some(job) = &self.advisory_job {
            match job.rx.try_recv() {
                Ok(hogs) => {
                    let was_cancelled = job.cancel.load(Ordering::Relaxed);
                    self.advisory_job = None;
                    if !was_cancelled {
                        self.advisory_hogs = hogs;
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.advisory_job = None;
                }
            }
        }

        // 4. WizTree background scan poll (so scans finish cleanly even on Quick Cleaner sub-tab)
        if let Some(wt_fb) = self.wiztree.poll_scan(ctx) {
            if let Some(store) = &self.storage {
                let summary = match &wt_fb {
                    WizTreeFeedback::Success(text) | WizTreeFeedback::Info(text) | WizTreeFeedback::Error(text) => text,
                };
                store.record(Kind::Scan, "Disk analysis", Some(self.wiztree.target_root()), summary.clone());
            }
            feedback = Some(map_wiztree_feedback(wt_fb));
        }

        if self.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        feedback
    }

    // -----------------------------------------------------------------------
    // Top-Level Render Entry Point
    // -----------------------------------------------------------------------

    pub fn ui(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        self.ensure_initialized(ctx);
        if self.sub_view == CleanerSubView::JunkCleaner {
            if self.system_cleanup_open {
                let available = self.clean_job.is_none() && self.junk_scan_job.is_none() && !self.project_purge.is_busy();
                return match self.system_cleanup.show(ui, self.is_elevated, available) {
                    Some(system_cleanup_panel::Navigation::Back) => {
                        self.system_cleanup_open = false;
                        None
                    }
                    Some(system_cleanup_panel::Navigation::Elevate) => Some(self.trigger_relaunch_as_admin(ctx)),
                    None => None,
                };
            }
            if self.project_purge_open {
                if self.project_purge.show(ui, self.clean_job.is_none()) {
                    self.project_purge_open = false;
                }
                return None;
            }
            return self.render_ccleaner_view(ui, ctx);
        }
        if self.choosing_drive {
            return self.drive_landing(ui, ctx);
        }

        let feedback = self.render_admin_status_bar(ui, ctx);
        ui.add_space(6.0);

        let outcome = render_wiztree_view(ui, ctx, &mut self.wiztree);
        if outcome.choose_drive {
            self.choosing_drive = true;
            self.start_drive_refresh(ctx);
        }
        if outcome.drives_changed {
            if let (Some(store), Some(WizTreeFeedback::Success(summary))) = (&self.storage, &outcome.feedback) {
                store.record(crate::backend::local_storage::Kind::Operation, "Analyze recycle", Some(self.wiztree.target_root()), summary.clone());
            }
            self.start_drive_refresh(ctx);
        }
        if outcome.relaunch_as_admin {
            Some(self.trigger_relaunch_as_admin(ctx))
        } else {
            outcome.feedback.map(map_wiztree_feedback).or(feedback)
        }
    }

    // -----------------------------------------------------------------------
    // Section 1: Admin Elevation Status / Turbo MFT Bar
    // -----------------------------------------------------------------------

    fn drive_landing(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        let root = self
            .chosen_root
            .as_ref()
            .and_then(|path| self.drives.iter().find(|d| Path::new(&d.root) == path))
            .or_else(|| {
                self.drives.iter().find(|d| {
                    paths_match_case_insensitive(Path::new(&d.root), self.wiztree.target_root())
                })
            })
            .or_else(|| self.drives.first())
            .cloned();
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).clamp(12.0, 90.0));
            super::planet::show(ui, (ui.available_height() * 0.31).clamp(72.0, 165.0), false);
            ui.add_space(12.0);
            ui.heading("Map your disk");
            ui.label("Choose a drive to explore folders and find your largest files.");
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.add_space(((ui.available_width() - 285.0) * 0.5).max(0.0));
                egui::ComboBox::from_id_salt("analyze_drive")
                    .width(285.0)
                    .selected_text(
                        root.as_ref()
                            .map_or_else(|| "Choose a drive".into(), drive_display_title),
                    )
                    .show_ui(ui, |ui| {
                        for drive in &self.drives {
                            let label = format!(
                                "{} · {} free of {}",
                                drive_display_title(drive),
                                format_bytes(drive.free_bytes),
                                format_bytes(drive.total_bytes)
                            );
                            if ui
                                .selectable_label(
                                    root.as_ref().is_some_and(|r| r.root == drive.root),
                                    label,
                                )
                                .clicked()
                            {
                                self.chosen_root = Some(PathBuf::from(&drive.root));
                            }
                        }
                    });
            });
            if let Some(d) = &root {
                ui.label(format!(
                    "{} free of {}",
                    format_bytes(d.free_bytes),
                    format_bytes(d.total_bytes)
                ));
            }
            if ui
                .add_enabled(
                    root.is_some() && !self.wiztree.is_scanning(),
                    egui::Button::new("Map selected drive"),
                )
                .clicked()
            {
                if let Some(d) = root {
                    self.choosing_drive = false;
                    self.wiztree.start_scan(PathBuf::from(d.root), ctx);
                }
            }
        });
        let drive_action = ui
            .collapsing("Drive details", |ui| self.render_drive_strip(ui, ctx))
            .body_returned
            .flatten();
        if self.wiztree.is_scanning() {
            self.choosing_drive = false;
        }
        drive_action
    }

    fn render_admin_status_bar(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        let mut feedback: Option<CleanerFeedback> = None;

        ui.horizontal(|ui| {
            let drives_summary = if self.drives.is_empty() {
                "Scanning Windows drives...".to_owned()
            } else {
                let total_free: u64 = self.drives.iter().map(|d| d.free_bytes).sum();
                format!(
                    "{} drives mounted · {} total free · Select a drive to analyze",
                    self.drives.len(),
                    format_bytes(total_free)
                )
            };

            let left_w = (ui.available_width() - 310.0).max(160.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 24.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(drives_summary)
                                .size(11.5)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    );
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.is_elevated {
                    let badge_size = Vec2::new(178.0, 24.0);
                    let (rect, resp) = ui.allocate_exact_size(badge_size, Sense::hover());
                    resp.on_hover_text(
                        "Running with Administrator privileges: Direct NTFS MFT Turbo scan and full Windows system cleanup are enabled.",
                    );
                    let painter = ui.painter();
                    painter.rect_filled(rect, Rounding::same(12.0), theme::CLEANER_SOFT_BG);
                    painter.rect_stroke(
                        rect,
                        Rounding::same(12.0),
                        Stroke::new(1.0_f32, theme::CLEANER_BORDER),
                    );
                    theme::draw_shield_icon(
                        painter,
                        Pos2::new(rect.left() + 14.0, rect.center().y),
                        13.0,
                        theme::CLEANER_ACCENT_LIGHT,
                    );
                    painter.text(
                        Pos2::new(rect.left() + 26.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        "Admin / MFT Turbo Ready",
                        FontId::proportional(11.0),
                        theme::CLEANER_ACCENT_LIGHT,
                    );
                } else {
                    let btn_size = Vec2::new(288.0, 24.0);
                    let (rect, resp) = ui.allocate_exact_size(btn_size, Sense::click());
                    let resp = resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(
                            "Relaunch Lumina Pro with Administrator privileges to unlock Direct NTFS MFT Turbo speed and clean protected Windows system caches.",
                        );
                    let (bg, border, fg) = if resp.is_pointer_button_down_on() {
                        (theme::ACCENT, theme::ACCENT_LIGHT, theme::BG_DARK)
                    } else if resp.hovered() {
                        (theme::ACCENT_SOFT_BG, theme::ACCENT, theme::ACCENT_LIGHT)
                    } else {
                        (
                            theme::ACCENT_SOFT_BG,
                            theme::ACCENT_BORDER,
                            theme::ACCENT_LIGHT,
                        )
                    };
                    let painter = ui.painter();
                    painter.rect_filled(rect, Rounding::same(12.0), bg);
                    painter.rect_stroke(rect, Rounding::same(12.0), Stroke::new(1.0_f32, border));
                    theme::draw_shield_icon(
                        painter,
                        Pos2::new(rect.left() + 14.0, rect.center().y),
                        13.0,
                        fg,
                    );
                    painter.text(
                        Pos2::new(rect.left() + 26.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        "Relaunch as Admin (Turbo MFT + Full Clean)",
                        FontId::proportional(11.0),
                        fg,
                    );
                    if resp.clicked() {
                        feedback = Some(self.trigger_relaunch_as_admin(ctx));
                    }
                }
            });
        });

        feedback
    }

    // -----------------------------------------------------------------------
    // Section 2: Compact Horizontal 2-4 Column Drive Cards Strip
    // -----------------------------------------------------------------------

    fn render_drive_strip(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        let mut feedback: Option<CleanerFeedback> = None;
        let mut scan_drive_root: Option<PathBuf> = None;
        let mut open_drive_root: Option<PathBuf> = None;

        if self.drives.is_empty() {
            Frame::none()
                .fill(theme::CARD_BG)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(Rounding::same(10.0))
                .inner_margin(Margin::symmetric(12.0, 10.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(if self.drive_job.is_some() {
                            "Detecting Windows drives..."
                        } else {
                            "No mounted drives detected"
                        })
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                    );
                });
            return None;
        }

        let drives_snapshot = self.drives.clone();
        let max_strip_h = if drives_snapshot.len() > 4 {
            142.0
        } else {
            96.0
        };

        ScrollArea::vertical()
            .id_salt("drive_strip_scroll")
            .max_height(max_strip_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let cols = drive_grid_columns(drives_snapshot.len(), avail_w);
                let gap = 8.0;
                let card_w = ((avail_w - gap * (cols.saturating_sub(1) as f32)) / cols as f32)
                    .floor()
                    .max(150.0);
                let compact_stats = card_w < 245.0;

                for chunk in drives_snapshot.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for drive in chunk {
                            let is_active_target = self.sub_view == CleanerSubView::DiskExplorer
                                && paths_match_case_insensitive(
                                    self.wiztree.target_root(),
                                    Path::new(&drive.root),
                                );
                            let is_c_drive = drive.root.eq_ignore_ascii_case(r"C:\");
                            let border_color = if is_active_target {
                                theme::CLEANER_ACCENT
                            } else if is_c_drive {
                                theme::CLEANER_BORDER
                            } else {
                                theme::BORDER
                            };

                            let card_resp = ui
                                .allocate_ui_with_layout(
                                    Vec2::new(card_w, 0.0),
                                    Layout::top_down(Align::LEFT),
                                    |ui| {
                                        ui.set_max_width(card_w);
                                        Frame::none()
                                            .fill(theme::CARD_BG)
                                            .stroke(Stroke::new(1.0_f32, border_color))
                                            .rounding(Rounding::same(9.0))
                                            .inner_margin(Margin::symmetric(9.0, 7.0))
                                            .show(ui, |ui| {
                                                let inner_w = (card_w - 18.0).max(120.0);
                                                ui.set_min_width(inner_w);
                                                ui.set_max_width(inner_w);
                                                let mut open_clicked = false;

                                                // Top row: Icon + Drive title + Open button
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(inner_w, 20.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        let (icon_rect, _) = ui
                                                            .allocate_exact_size(
                                                                Vec2::new(16.0, 16.0),
                                                                Sense::hover(),
                                                            );
                                                        let pct = drive.used_percent();
                                                        let accent = theme::drive_usage_color(pct);
                                                        theme::draw_drive_icon(
                                                            ui.painter(),
                                                            icon_rect.center(),
                                                            15.0,
                                                            accent,
                                                        );

                                                        let title = drive_display_title(drive);
                                                        let title_w =
                                                            (inner_w - 66.0).max(52.0);
                                                        ui.allocate_ui_with_layout(
                                                            Vec2::new(title_w, 18.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(&title)
                                                                            .size(11.5)
                                                                            .strong()
                                                                            .color(
                                                                                theme::TEXT_PRIMARY,
                                                                            ),
                                                                    )
                                                                    .truncate(),
                                                                )
                                                                .on_hover_text(format!(
                                                                    "{} ({})\n{} used / {} total ({:.1}%)\nClick card to analyze in WizTree",
                                                                    title,
                                                                    drive.drive_type,
                                                                    format_bytes(drive.used_bytes),
                                                                    format_bytes(drive.total_bytes),
                                                                    pct
                                                                ));
                                                            },
                                                        );

                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                let open_btn = theme::action_button(
                                                                    ui,
                                                                    "Open",
                                                                    Vec2::new(38.0, 19.0),
                                                                    ActionStyle::Neutral,
                                                                    true,
                                                                )
                                                                .on_hover_text(format!(
                                                                    "Open {} in Windows Explorer",
                                                                    drive.root
                                                                ));
                                                                if open_btn.clicked() {
                                                                    open_clicked = true;
                                                                }
                                                            },
                                                        );
                                                    },
                                                );

                                                ui.add_space(4.0);

                                                // Color-coded usage bar
                                                let pct = drive.used_percent();
                                                let bar_color = theme::drive_usage_color(pct);
                                                let (bar_rect, _) = ui.allocate_exact_size(
                                                    Vec2::new(inner_w, 5.0),
                                                    Sense::hover(),
                                                );
                                                theme::draw_usage_bar(
                                                    ui.painter(),
                                                    bar_rect,
                                                    pct / 100.0,
                                                    bar_color,
                                                );

                                                ui.add_space(3.0);

                                                // Compact bottom stats row
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(inner_w, 15.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{} free",
                                                                format_bytes(drive.free_bytes)
                                                            ))
                                                            .size(10.0)
                                                            .strong()
                                                            .color(bar_color),
                                                        );

                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                let right_txt = if compact_stats {
                                                                    format!(
                                                                        "{} ({:.0}%)",
                                                                        format_bytes(
                                                                            drive.total_bytes
                                                                        ),
                                                                        pct
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{}/{} ({:.0}%)",
                                                                        format_bytes(
                                                                            drive.used_bytes
                                                                        ),
                                                                        format_bytes(
                                                                            drive.total_bytes
                                                                        ),
                                                                        pct
                                                                    )
                                                                };
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(right_txt)
                                                                            .size(10.0)
                                                                            .color(
                                                                                theme::TEXT_SECONDARY,
                                                                            ),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );

                                                open_clicked
                                            })
                                    },
                                )
                                .inner;

                            let open_clicked = card_resp.inner;
                            let card_rect = card_resp.response.rect;

                            if open_clicked {
                                open_drive_root = Some(PathBuf::from(&drive.root));
                            } else if ui.rect_contains_pointer(card_rect) {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                if ui.input(|i| i.pointer.primary_clicked()) {
                                    scan_drive_root = Some(PathBuf::from(&drive.root));
                                }
                            }
                        }
                    });
                    ui.add_space(5.0);
                }
            });

        if let Some(path) = open_drive_root {
            feedback = Some(open_path_feedback(&path));
        } else if let Some(root) = scan_drive_root {
            self.sub_view = CleanerSubView::DiskExplorer;
            self.analysis_opened = true;
            self.wiztree.start_scan(root.clone(), ctx);
            feedback = Some(CleanerFeedback::Info(format!(
                "Analyzing {} in WizTree...",
                root.display()
            )));
        }

        feedback
    }

    // -----------------------------------------------------------------------
    // Clean workspace
    // -----------------------------------------------------------------------

    fn render_quick_select(&mut self, ui: &mut Ui, busy: bool) {
        const PRESETS: [(&str, &[&str]); 7] = [
            ("Temp", &["aged-user-temp", "user-temp", "win-temp"]),
            ("Browsers", &["browser-cache", "inet-cache"]),
            ("Apps", &["app-caches", "store-temp-state"]),
            ("GPU & Dev", &["gpu-shader-cache", "directx-cache"]),
            ("Developer", &[]),
            ("Recycle Bin", &["recycle-bin"]),
            (
                "Logs & Dumps",
                &["crash-wer", "win-logs", "update-installer-leftovers"],
            ),
        ];
        ui.horizontal_wrapped(|ui| {
            for (label, ids) in PRESETS {
                let eligible: Vec<_> = self
                    .categories
                    .iter()
                    .filter(|cat| {
                        self.cleanup_scope.includes(&cat.id) && (ids.contains(&cat.id.as_str())
                            || (label == "Developer" && cat.id.starts_with("dev-")))
                            && selectable_category(cat, self.is_elevated)
                    })
                    .collect();
                let bytes = eligible.iter().map(|cat| cat.size_bytes).sum();
                let all_selected = !eligible.is_empty()
                    && eligible
                        .iter()
                        .all(|cat| self.selected_ids.contains(&cat.id));
                let text = if eligible.is_empty() {
                    label.to_owned()
                } else {
                    format!("{label} ({})", format_bytes(bytes))
                };
                if ui
                    .add_enabled(
                        !busy && !eligible.is_empty(),
                        egui::SelectableLabel::new(all_selected, text),
                    )
                    .on_hover_text(format!("Toggle {label} categories for cleanup"))
                    .clicked()
                {
                    for cat in eligible {
                        if all_selected {
                            self.selected_ids.remove(&cat.id);
                        } else {
                            self.selected_ids.insert(cat.id.clone());
                        }
                    }
                    self.selection_edited();
                }
            }
        });
    }

    fn render_clean_tools(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        let mut feedback = None;
        ui.menu_button("More", |ui| {
            if ui.button("Uninstalled App Leftovers…").clicked() {
                feedback = Some(CleanerFeedback::OpenLeftovers);
                ui.close_menu();
            }
            let can_auto = self.clean_job.is_none()
                && !self.confirming_clean
                && self.confirm_single_clean_id.is_none()
                && self.junk_scan_job.as_ref().is_none_or(|job| {
                    job.purpose == ScanPurpose::Analyze && !job.cancel.load(Ordering::Relaxed)
                });
            if ui.add_enabled(can_auto, egui::Button::new("Auto Clean now"))
                .on_hover_text("Scan and remove recommended caches and eligible old temporary files.")
                .clicked()
            {
                if let Some(job) = &mut self.junk_scan_job {
                    job.purpose = ScanPurpose::AutoClean;
                } else {
                    self.start_junk_scan_internal(ctx, ScanPurpose::AutoClean);
                }
                ui.close_menu();
            }
            let mut daily = self.next_auto_clean.is_some();
            if ui.checkbox(&mut daily, "Auto Clean every 24 hours")
                .on_hover_text("Runs while Lumina is open.")
                .changed()
            {
                self.next_auto_clean = daily.then(|| Instant::now() + AUTO_INTERVAL);
                ctx.request_repaint();
            }
            ui.separator();
            if ui.button("Delivery Optimization…")
                .on_hover_text("Open Windows Disk Cleanup to manage Delivery Optimization files.")
                .clicked()
            {
                feedback = Some(match cleaner::open_windows_disk_cleanup() {
                    Ok(()) => CleanerFeedback::Info("In Windows Disk Cleanup, select Delivery Optimization Files and review the other selections.".into()),
                    Err(error) => CleanerFeedback::Error(error.to_string()),
                });
                ui.close_menu();
            }
            if self.is_elevated {
                ui.small("Administrator active");
            } else {
                let protected: u64 = self.categories.iter()
                    .filter(|cat| cat.requires_admin_hint)
                    .map(|cat| cat.size_bytes)
                    .sum();
                if ui.add_enabled(self.junk_scan_job.is_none() && self.clean_job.is_none(), egui::Button::new("Run as Administrator"))
                    .on_hover_text(format!("Unlock protected Windows cleanup categories ({} detected).", format_bytes(protected)))
                    .clicked()
                {
                    feedback = Some(self.trigger_relaunch_as_admin(ctx));
                    ui.close_menu();
                }
            }
            ui.separator();
            ui.collapsing("Scan details", |ui| {
                ui.small(format!("{} supported cache locations", cleaner::supported_cache_locations()));
                if let Some(ms) = self.last_scan_ms {
                    ui.small(format!("Last scan took {ms} ms"));
                }
            });
        });
        feedback
    }

    fn render_clean_header(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        total_reclaimable: u64,
    ) -> Option<CleanerFeedback> {
        let mut feedback = None;
        ui.horizontal(|ui| {
            ui.heading(match self.cleanup_scope {
                CleanupScope::All => "Temporary files",
                scope => scope.label(),
            });
            if self.clean_job.is_some() || self.junk_scan_job.is_some() {
                ui.spinner();
                let status = match (&self.clean_job, &self.junk_scan_job) {
                    (Some(job), _) if job.cancel.load(Ordering::Relaxed) => "Stopping…",
                    (_, Some(job)) if job.cancel.load(Ordering::Relaxed) => "Stopping…",
                    (Some(job), _) if job.dry_run => "Running dry run…",
                    (Some(_), _) => "Cleaning…",
                    (_, Some(job)) if job.purpose == ScanPurpose::AutoClean => {
                        "Auto Clean scanning…"
                    }
                    _ => "Scanning…",
                };
                ui.label(RichText::new(status).color(theme::TEXT_SECONDARY));
            } else if self.has_scanned_once {
                ui.label(
                    RichText::new(format!("{} found", format_bytes(total_reclaimable)))
                        .color(theme::TEXT_SECONDARY),
                )
                .on_hover_text("Estimated size of the categories in this view from the latest scan.");
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                feedback = self.render_clean_tools(ui, ctx);
                if ui
                    .add_enabled(
                        self.clean_job.is_none()
                            && !self.confirming_clean
                            && self.confirm_single_clean_id.is_none(),
                        egui::Button::new("Project Purge"),
                    )
                    .on_hover_text(self.project_purge.summary_tooltip())
                    .clicked()
                {
                    self.project_purge_open = true;
                }
                if let Some(job) = &self.clean_job {
                    if theme::action_button(
                        ui,
                        "Stop",
                        Vec2::new(82.0, 28.0),
                        ActionStyle::AmberSubtle,
                        !job.cancel.load(Ordering::Relaxed),
                    )
                    .clicked()
                    {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else if let Some(job) = &self.junk_scan_job {
                    if theme::action_button(
                        ui,
                        "Cancel scan",
                        Vec2::new(96.0, 28.0),
                        ActionStyle::AmberSubtle,
                        !job.cancel.load(Ordering::Relaxed),
                    )
                    .clicked()
                    {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else if theme::action_button(
                    ui,
                    "Analyze",
                    Vec2::new(82.0, 28.0),
                    ActionStyle::EmeraldSubtle,
                    true,
                )
                .clicked()
                {
                    self.start_junk_scan(ctx);
                }
            });
        });
        feedback
    }

    fn render_clean_filters(&mut self, ui: &mut Ui, busy: bool) {
        ui.horizontal_wrapped(|ui| {
            for scope in CleanupScope::ALL {
                if ui.add_enabled(!busy, egui::SelectableLabel::new(self.cleanup_scope == scope, scope.label()))
                    .clicked() && self.cleanup_scope != scope
                {
                    self.open_cleanup_scope(scope, "");
                }
            }
            if let Some(tier) = self.safety_tier_filter {
                let (_, _, fg) = safety_tier_colors(tier);
                if ui
                    .small_button(RichText::new(format!("Tier: {} ×", tier.label())).color(fg))
                    .on_hover_text("Clear safety tier filter")
                    .clicked()
                {
                    self.safety_tier_filter = None;
                }
            }
        });
        ui.horizontal(|ui| {
            let can_clear = !self.category_filter.is_empty();
            let search_width = (ui.available_width() - 245.0).clamp(106.0, 610.0);
            ui.add_sized(
                Vec2::new(search_width, 28.0),
                TextEdit::singleline(&mut self.category_filter)
                    .hint_text("Search categories or files"),
            )
            .on_hover_text("Search by category name, target path, or sample file.");
            if can_clear
                && ui
                    .small_button("Clear")
                    .on_hover_text("Clear search")
                    .clicked()
            {
                self.category_filter.clear();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("View", |ui| {
                    let empty = self
                        .categories
                        .iter()
                        .filter(|cat| self.cleanup_scope.includes(&cat.id) && !has_targets(cat))
                        .count();
                    ui.checkbox(&mut self.hide_empty, format!("Hide empty ({empty})"));
                    let any_expanded = !self.expanded_categories.is_empty();
                    if ui
                        .button(if any_expanded {
                            "Collapse details"
                        } else {
                            "Expand details"
                        })
                        .clicked()
                    {
                        if any_expanded {
                            self.expanded_categories.clear();
                        } else {
                            self.expanded_categories = self
                                .categories
                                .iter()
                                .filter(|cat| has_category_details(cat))
                                .map(|cat| cat.id.clone())
                                .collect();
                        }
                        ui.close_menu();
                    }
                });

                let (mode_label, description) = self.auto_select_mode.display();
                ui.menu_button(format!("Selection · {mode_label}"), |ui| {
                    for (mode, label, tip) in AutoSelectMode::ALL {
                        if ui
                            .add_enabled(
                                !busy,
                                egui::SelectableLabel::new(self.auto_select_mode == mode, label),
                            )
                            .on_hover_text(tip)
                            .clicked()
                        {
                            self.selection_edited();
                            self.auto_select_mode = mode;
                            self.selected_ids = self.apply_auto_select_mode(&self.categories);
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.collapsing("Quick select", |ui| {
                        ui.set_max_width(255.0);
                        self.render_quick_select(ui, busy);
                    });
                    if ui
                        .add_enabled(
                            !busy && self.selected_ids.iter().any(|id| self.cleanup_scope.includes(id)),
                            egui::Button::new("Clear selection"),
                        )
                        .clicked()
                    {
                        self.selected_ids.retain(|id| !self.cleanup_scope.includes(id));
                        self.selection_edited();
                        ui.close_menu();
                    }
                })
                .response
                .on_hover_text(description);
            });
        });
    }

    fn render_storage_summary(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        busy: bool,
    ) -> Option<CleanerFeedback> {
        self.ensure_volume_cache();
        let root = self.system_volume.as_deref().unwrap_or(r"C:\");
        let drive = self
            .drives
            .iter()
            .find(|drive| drive.root.eq_ignore_ascii_case(root));
        let selected = self
            .selected_ids
            .iter()
            .any(|id| self.cleanup_scope.includes(id));
        let (estimates, unassigned) = &self.cached_volume_estimates;
        let unassigned = *unassigned;
        let title = root.trim_end_matches('\\');
        let mut open_system = false;
        let mut elevate_clicked = false;
        let protected_bytes: u64 = self
            .categories
            .iter()
            .filter(|cat| cat.requires_admin_hint)
            .fold(0u64, |acc, cat| acc.saturating_add(cat.size_bytes));
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .rounding(7.0)
            .inner_margin(Margin::symmetric(8.0, 4.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{title} storage"));
                    if let Some(drive) = drive {
                        ui.label(format!(
                            "{} free of {}",
                            format_bytes(drive.free_bytes),
                            format_bytes(drive.total_bytes)
                        ));
                    }
                    if self.has_scanned_once {
                        let bytes = estimates
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(root))
                            .map(|(_, v)| *v)
                            .unwrap_or(0);
                        ui.colored_label(
                            theme::CLEANER_ACCENT_LIGHT,
                            format!(
                                "{} {} on {title}",
                                format_bytes(bytes),
                                if selected { "selected" } else { "found" }
                            ),
                        )
                        .on_hover_text(
                            "Estimated logical size. Categories can overlap. Free space gained depends on the files and Windows storage.",
                        );
                        ui.menu_button("By drive", |ui| {
                            ui.strong(if selected {
                                "Selected estimates"
                            } else {
                                "Scan estimates"
                            });
                            for (root, bytes) in estimates {
                                ui.label(format!("{root} · {}", format_bytes(*bytes)));
                            }
                            if unassigned > 0 {
                                ui.label(format!(
                                    "Drive not determined · {}",
                                    format_bytes(unassigned)
                                ))
                                .on_hover_text(
                                    "Includes the all-drive Recycle Bin and Windows-managed caches without a known drive.",
                                );
                            }
                            if estimates.is_empty() && unassigned == 0 {
                                ui.weak("No estimated bytes");
                            }
                        });
                    }
                    if ui
                        .add_enabled(
                            self.clean_job.is_none()
                                && !self.confirming_clean
                                && self.confirm_single_clean_id.is_none(),
                            egui::Button::new("System Cleanup"),
                        )
                        .clicked()
                    {
                        open_system = true;
                    }
                    if self.is_elevated {
                        ui.colored_label(theme::CLEANER_ACCENT_LIGHT, "Admin active");
                    } else if ui
                        .add_enabled(!busy, egui::Button::new("Run as Admin"))
                        .on_hover_text(format!(
                            "Relaunch elevated to inspect and clean protected Windows categories ({} detected).",
                            format_bytes(protected_bytes)
                        ))
                        .clicked()
                    {
                        elevate_clicked = true;
                    }
                });
                if let Some(drive) = drive.filter(|drive| drive.total_bytes > 0) {
                    let used =
                        (1.0 - drive.free_bytes as f32 / drive.total_bytes as f32).clamp(0.0, 1.0);
                    ui.add(
                        egui::ProgressBar::new(used)
                            .desired_height(4.0)
                            .fill(theme::drive_usage_color(used * 100.0)),
                    )
                    .on_hover_text(format!("{:.0}% used on {title}", used * 100.0));
                }
            });
        if open_system {
            self.system_cleanup_open = true;
        }
        if elevate_clicked {
            return Some(self.trigger_relaunch_as_admin(ctx));
        }
        None
    }

    fn render_one_click_bar(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        busy: bool,
    ) -> Option<CleanerFeedback> {
        self.ensure_tier_cache();
        let totals = self.cached_tier_totals;
        let (one_click_bytes, one_click_count, one_click_moderate_bytes, one_click_recycle_bytes) =
            if self.has_scanned_once {
                self.ensure_one_click_cache()
            } else {
                (0, 0, 0, 0)
            };
        let mut feedback = None;

        Frame::none()
            .fill(theme::CLEANER_SOFT_BG)
            .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let can_one_click = !busy
                        && !self.system_cleanup.busy()
                        && (!self.has_scanned_once || one_click_count > 0);
                    let btn_label = if self.has_scanned_once && one_click_bytes > 0 {
                        format!("One-Click Clean All · {}", format_bytes(one_click_bytes))
                    } else {
                        "One-Click Clean All".to_owned()
                    };
                    let btn_w = (btn_label.len() as f32 * 6.5 + 22.0).clamp(142.0, 232.0);
                    let tip = if self.has_scanned_once {
                        format!(
                            "Clean {one_click_count} recommended categories ({}) in one click.\nSafe caches & aged temp files only unless extra tiers are enabled in Options.",
                            format_bytes(one_click_bytes)
                        )
                    } else {
                        "Scan and clean all recommended Safe caches & aged temporary files in one click. Caution items stay opt-in.".to_owned()
                    };
                    if theme::action_button(
                        ui,
                        &btn_label,
                        Vec2::new(btn_w, 26.0),
                        ActionStyle::EmeraldSolid,
                        can_one_click,
                    )
                    .on_hover_text(tip)
                    .clicked()
                    {
                        feedback = self.start_one_click_clean(ctx, false);
                    }

                    ui.menu_button("Options", |ui| {
                        ui.set_min_width(250.0);
                        ui.strong("One-Click Clean All Scope");
                        ui.small("Always includes Safe caches & aged temporary files.");
                        ui.add_space(4.0);
                        ui.add_enabled(
                            !busy,
                            egui::Checkbox::new(
                                &mut self.one_click_include_moderate,
                                format!(
                                    "Include Moderate ({})",
                                    format_bytes(one_click_moderate_bytes)
                                ),
                            ),
                        )
                        .on_hover_text(CleanSafetyTier::Moderate.description());
                        ui.add_enabled(
                            !busy,
                            egui::Checkbox::new(
                                &mut self.one_click_include_recycle_bin,
                                format!(
                                    "Include Recycle Bin ({})",
                                    format_bytes(one_click_recycle_bytes)
                                ),
                            ),
                        )
                        .on_hover_text(
                            "Permanently empties the Windows Recycle Bin during One-Click Clean All.",
                        );
                        ui.separator();
                        if ui
                            .add_enabled(
                                can_one_click,
                                egui::Button::new("Preview One-Click (Dry Run)"),
                            )
                            .on_hover_text("Simulate One-Click Clean All without deleting any files.")
                            .clicked()
                        {
                            feedback = self.start_one_click_clean(ctx, true);
                            ui.close_menu();
                        }
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("Caution & protected items remain excluded by default.")
                                .size(10.0)
                                .color(theme::TEXT_MUTED),
                        );
                    });

                    if self.has_scanned_once && !self.categories.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for (tier, bytes, count) in [
                                (CleanSafetyTier::Caution, totals.caution_bytes, totals.caution_count),
                                (CleanSafetyTier::Moderate, totals.moderate_bytes, totals.moderate_count),
                                (CleanSafetyTier::Safe, totals.safe_bytes, totals.safe_count),
                            ] {
                                let selected = self.safety_tier_filter == Some(tier);
                                let (_, _, fg) = safety_tier_colors(tier);
                                let text = format!("{} {}", tier.label(), format_bytes(bytes));
                                let resp = ui
                                    .selectable_label(selected, RichText::new(text).size(10.5).color(fg))
                                    .on_hover_text(format!(
                                        "{} ({} active categories)\n{}\nClick to filter list by this tier.",
                                        tier.label(),
                                        count,
                                        tier.description()
                                    ));
                                if resp.clicked() {
                                    self.safety_tier_filter = if selected { None } else { Some(tier) };
                                }
                            }
                        });
                    }
                });
            });

        feedback
    }

    fn render_live_progress_bar(&mut self, ui: &mut Ui) {
        if let Some(job) = &self.clean_job {
            let snap = job
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let stopping = job.cancel.load(Ordering::Relaxed);
            let title = if stopping {
                "Stopping cleanup…".to_owned()
            } else if job.is_one_click && job.dry_run {
                format!("One-Click Preview · {}", snap.phase.label())
            } else if job.is_one_click {
                format!("One-Click Clean · {}", snap.phase.label())
            } else if job.dry_run {
                "Dry Run Cleanup".to_owned()
            } else {
                format!("{} Selected Categories", snap.phase.label())
            };
            let current = if snap.current_category_name.is_empty() {
                "Preparing…".to_owned()
            } else {
                snap.current_category_name.clone()
            };
            let counts = if snap.total_categories > 0 {
                format!("{}/{}", snap.completed_categories, snap.total_categories)
            } else {
                String::new()
            };
            let prefix = if counts.is_empty() {
                current
            } else {
                format!("{current} · {counts}")
            };
            let metric_line = match snap.phase {
                CleanPhase::Scanning => {
                    if snap.freed_bytes_so_far > 0 || snap.deleted_files_so_far > 0 {
                        format!(
                            "{prefix} · {} found · {} files",
                            format_bytes(snap.freed_bytes_so_far),
                            format_count(snap.deleted_files_so_far)
                        )
                    } else {
                        prefix
                    }
                }
                CleanPhase::Cleaning | CleanPhase::Finished => {
                    let verb = if job.dry_run { "eligible" } else { "freed" };
                    let skipped = if snap.skipped_files_so_far > 0 {
                        format!(" · {} skipped", format_count(snap.skipped_files_so_far))
                    } else {
                        String::new()
                    };
                    format!(
                        "{prefix} · {} {verb} · {} files{skipped}",
                        format_bytes(snap.freed_bytes_so_far),
                        format_count(snap.deleted_files_so_far)
                    )
                }
            };
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(9.0, 6.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(title)
                                .size(11.5)
                                .strong()
                                .color(theme::CLEANER_ACCENT_LIGHT),
                        );
                        let detail_w = (ui.available_width() - 118.0).max(48.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(detail_w, 22.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&metric_line)
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&metric_line);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::action_button(
                                ui,
                                if stopping { "Stopping" } else { "Cancel" },
                                Vec2::new(66.0, 22.0),
                                ActionStyle::AmberSubtle,
                                !stopping,
                            )
                            .clicked()
                            {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                            if snap.elapsed_ms > 0 {
                                ui.label(
                                    RichText::new(format!("{:.1}s", snap.elapsed_ms as f64 / 1000.0))
                                        .size(10.5)
                                        .color(theme::TEXT_MUTED),
                                );
                            }
                        });
                    });
                    ui.add_space(3.0);
                    ui.add(
                        egui::ProgressBar::new(snap.fraction())
                            .desired_height(5.0)
                            .fill(theme::CLEANER_ACCENT)
                            .animate(true),
                    );
                });
        } else if let Some(job) = &self.junk_scan_job {
            let snap = job
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let stopping = job.cancel.load(Ordering::Relaxed);
            let title = if stopping {
                "Cancelling scan…"
            } else if job.purpose == ScanPurpose::AutoClean {
                "Auto Clean scanning"
            } else {
                "Analyzing cleanup targets"
            };
            let current = if snap.current_category.is_empty() {
                "Discovering locations…".to_owned()
            } else {
                snap.current_category.clone()
            };
            let detail = if snap.total_categories > 0 {
                format!(
                    "{current} · {}/{} · {} found · {} files",
                    snap.completed_categories,
                    snap.total_categories,
                    format_bytes(snap.bytes_found),
                    format_count(snap.files_found)
                )
            } else {
                current
            };
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::AUDIO_BORDER))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(9.0, 5.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(title)
                                .size(11.5)
                                .strong()
                                .color(theme::AUDIO_ACCENT_LIGHT),
                        );
                        let detail_w = (ui.available_width() - 78.0).max(48.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(detail_w, 20.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&detail)
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&detail);
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::action_button(
                                ui,
                                if stopping { "Stopping" } else { "Cancel" },
                                Vec2::new(62.0, 20.0),
                                ActionStyle::AmberSubtle,
                                !stopping,
                            )
                            .clicked()
                            {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                        });
                    });
                    ui.add_space(3.0);
                    ui.add(
                        egui::ProgressBar::new(snap.fraction())
                            .desired_height(4.0)
                            .fill(theme::AUDIO_ACCENT)
                            .animate(true),
                    );
                });
        }
    }

    fn render_clean_report(&mut self, ui: &mut Ui) {
        let Some(report) = &mut self.last_clean_report else {
            return;
        };
        let mut dismiss = false;
        let has_detailed = report
            .detailed
            .as_ref()
            .is_some_and(|d| !d.categories.is_empty());
        let border_col = if report.cancelled {
            theme::ACCENT_BORDER
        } else if report.dry_run {
            theme::AUDIO_BORDER
        } else if report.result.skipped_files > 0 {
            theme::ACCENT_BORDER
        } else {
            theme::CLEANER_BORDER
        };
        let heading = match (report.one_click, report.dry_run, report.cancelled) {
            (true, true, _) => "One-Click dry run",
            (true, false, true) => "One-Click stopped",
            (true, false, false) => "One-Click Clean complete",
            (false, true, _) => "Dry run",
            (false, false, true) => "Cleanup stopped",
            (false, false, false) => "Last cleanup",
        };
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, border_col))
            .rounding(8.0)
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(heading);
                    let mut summary = format_clean_summary(&report.result, report.dry_run);
                    if let Some(change) = &report.result.system_space {
                        summary.push_str(&format!(
                            " | {} free {}",
                            change.root.trim_end_matches('\\'),
                            change.free_space_change()
                        ));
                    }
                    let right_reserve = if has_detailed { 222.0 } else { 145.0 };
                    let summary_width = (ui.available_width() - right_reserve).max(0.0);
                    ui.add_sized(
                        Vec2::new(summary_width, 22.0),
                        egui::Label::new(RichText::new(&summary).color(theme::TEXT_SECONDARY))
                            .truncate(),
                    )
                    .on_hover_text(&summary);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        dismiss = ui.small_button("Dismiss").clicked();
                        if has_detailed {
                            let label = if report.expanded {
                                "Hide breakdown"
                            } else {
                                "Breakdown"
                            };
                            if ui.small_button(label).clicked() {
                                report.expanded = !report.expanded;
                            }
                        }
                        ui.menu_button("Details", |ui| {
                            ui.set_max_width(380.0);
                            ui.label(format!(
                                "{} directories · {} ms",
                                format_count(report.result.deleted_dirs),
                                report.result.duration_ms
                            ));
                            if let Some(change) = &report.result.system_space {
                                ui.label(format!("Free before · {}", format_bytes(change.before)));
                                ui.label(format!("Free after · {}", format_bytes(change.after)));
                                ui.label(format!(
                                    "Observed change · {}",
                                    change.free_space_change()
                                ));
                            }
                            for note in &report.result.notes {
                                ui.label(note);
                            }
                        });
                    });
                });

                if report.expanded {
                    if let Some(detailed) = &report.detailed {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.small(format!(
                                "{} / {} categories cleaned · {} dirs · {} ms",
                                detailed.categories_cleaned,
                                detailed.total_categories_attempted,
                                format_count(detailed.summary.deleted_dirs),
                                detailed.summary.duration_ms
                            ));
                            if detailed.categories_with_skips > 0 {
                                ui.colored_label(
                                    theme::ACCENT_LIGHT,
                                    format!(
                                        "{} categories had skipped/locked items",
                                        detailed.categories_with_skips
                                    ),
                                );
                            }
                            if let Some(change) = &detailed.summary.system_space {
                                ui.small(format!(
                                    "{} free: {} → {} ({})",
                                    change.root,
                                    format_bytes(change.before),
                                    format_bytes(change.after),
                                    change.free_space_change()
                                ));
                            }
                        });

                        ui.add_space(3.0);
                        ScrollArea::vertical()
                            .id_salt("clean_report_breakdown_scroll")
                            .max_height(110.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                for cat_rep in &detailed.categories {
                                    let (st_bg, st_bdr, st_fg) =
                                        clean_status_colors(&cat_rep.status);
                                    Frame::none()
                                        .fill(theme::BG_DARK)
                                        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                        .rounding(Rounding::same(5.0))
                                        .inner_margin(Margin::symmetric(8.0, 4.0))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                let left_w =
                                                    (ui.available_width() - 240.0).max(110.0);
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(left_w, 20.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&cat_rep.name)
                                                                    .size(11.5)
                                                                    .strong()
                                                                    .color(theme::TEXT_PRIMARY),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(&cat_rep.name);
                                                        theme::draw_pill_badge(
                                                            ui,
                                                            cat_rep.status.label(),
                                                            st_bg,
                                                            st_bdr,
                                                            st_fg,
                                                        );
                                                    },
                                                );
                                                ui.with_layout(
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{} ms",
                                                                cat_rep.duration_ms
                                                            ))
                                                            .size(10.0)
                                                            .color(theme::TEXT_MUTED),
                                                        );
                                                        if cat_rep.skipped_files > 0 {
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "{} skipped",
                                                                    format_count(
                                                                        cat_rep.skipped_files
                                                                    )
                                                                ))
                                                                .size(10.5)
                                                                .color(theme::ACCENT_LIGHT),
                                                            );
                                                        }
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{} files",
                                                                format_count(cat_rep.deleted_files)
                                                            ))
                                                            .size(10.5)
                                                            .color(theme::TEXT_SECONDARY),
                                                        );
                                                        ui.label(
                                                            RichText::new(format_bytes(
                                                                cat_rep.freed_bytes,
                                                            ))
                                                            .size(11.0)
                                                            .strong()
                                                            .color(if cat_rep.freed_bytes > 0 {
                                                                theme::CLEANER_ACCENT_LIGHT
                                                            } else {
                                                                theme::TEXT_SECONDARY
                                                            }),
                                                        );
                                                    },
                                                );
                                            });
                                            if let Some(note) = &cat_rep.note {
                                                ui.label(
                                                    RichText::new(note)
                                                        .size(10.5)
                                                        .color(theme::TEXT_SECONDARY),
                                                );
                                            }
                                            if !cat_rep.skipped_items.is_empty() {
                                                ui.push_id((&cat_rep.id, "skipped_items"), |ui| {
                                                    ui.collapsing(
                                                        format!(
                                                            "Skipped / locked items ({})",
                                                            cat_rep.skipped_items.len()
                                                        ),
                                                        |ui| {
                                                            for item in &cat_rep.skipped_items {
                                                                let (r_bg, r_bdr, r_fg) =
                                                                    skipped_reason_colors(
                                                                        &item.reason,
                                                                    );
                                                                ui.horizontal(|ui| {
                                                                    theme::draw_pill_badge(
                                                                        ui,
                                                                        item.reason.label(),
                                                                        r_bg,
                                                                        r_bdr,
                                                                        r_fg,
                                                                    );
                                                                    let p = item
                                                                        .path
                                                                        .display()
                                                                        .to_string();
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(&p)
                                                                                .size(10.5)
                                                                                .color(
                                                                                    theme::TEXT_SECONDARY,
                                                                                ),
                                                                        )
                                                                        .truncate(),
                                                                    )
                                                                    .on_hover_text(format!(
                                                                        "{p}\n{}: {}",
                                                                        item.reason, item.detail
                                                                    ));
                                                                });
                                                            }
                                                        },
                                                    );
                                                });
                                            }
                                        });
                                }
                                if !detailed.summary.notes.is_empty() {
                                    for note in &detailed.summary.notes {
                                        ui.label(
                                            RichText::new(note)
                                                .size(10.5)
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    }
                                }
                            });
                    }
                }
            });
        if dismiss {
            self.last_clean_report = None;
        }
    }

    fn render_advisory_hogs_banner(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
    ) -> Option<CleanerFeedback> {
        if self.advisory_hogs.is_empty() {
            return None;
        }
        let mut feedback: Option<CleanerFeedback> = None;
        let total_bytes: u64 = self
            .advisory_hogs
            .iter()
            .fold(0u64, |acc, hog| acc.saturating_add(hog.size_bytes));
        let count = self.advisory_hogs.len();
        let mut trigger_refresh = false;
        let mut open_path: Option<PathBuf> = None;
        let mut copy_path: Option<PathBuf> = None;

        ui.add_space(4.0);
        Frame::none()
            .fill(Color32::from_rgba_unmultiplied(
                theme::ACCENT.r(),
                theme::ACCENT.g(),
                theme::ACCENT.b(),
                18,
            ))
            .stroke(Stroke::new(
                1.0_f32,
                Color32::from_rgba_unmultiplied(
                    theme::ACCENT.r(),
                    theme::ACCENT.g(),
                    theme::ACCENT.b(),
                    65,
                ),
            ))
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::symmetric(10.0, 6.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let chevron = if self.advisory_expanded { "▾" } else { "▸" };
                    if ui
                        .selectable_label(
                            self.advisory_expanded,
                            RichText::new(format!(
                                "{chevron} Deep Advisory Space Hogs (Read-Only)"
                            ))
                            .size(11.0)
                            .strong()
                            .color(theme::ACCENT_LIGHT),
                        )
                        .on_hover_text(
                            "Large Windows system, virtualization, and ML model stores. Strictly read-only — never auto-cleaned.",
                        )
                        .clicked()
                    {
                        self.advisory_expanded = !self.advisory_expanded;
                    }
                    ui.label(
                        RichText::new(format!(
                            "{count} {} · {} · Never auto-cleaned",
                            if count == 1 { "item" } else { "items" },
                            format_bytes(total_bytes)
                        ))
                        .size(10.5)
                        .color(theme::TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let toggle_label = if self.advisory_expanded { "Hide" } else { "Inspect" };
                        if theme::action_button(
                            ui,
                            toggle_label,
                            Vec2::new(56.0, 19.0),
                            ActionStyle::AmberSubtle,
                            true,
                        )
                        .clicked()
                        {
                            self.advisory_expanded = !self.advisory_expanded;
                        }
                        if self.advisory_expanded {
                            let refreshing = self.advisory_job.is_some();
                            if theme::action_button(
                                ui,
                                if refreshing { "Scanning..." } else { "Refresh" },
                                Vec2::new(66.0, 19.0),
                                ActionStyle::Neutral,
                                !refreshing,
                            )
                            .clicked()
                            {
                                trigger_refresh = true;
                            }
                        }
                    });
                });

                if self.advisory_expanded {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Advisory only — these files are managed by Windows, WSL/Docker, or ML runtimes and are never deleted by Lumina.",
                        )
                        .size(10.0)
                        .color(theme::TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("cleaner-advisory-hogs-scroll")
                        .max_height(148.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for hog in &self.advisory_hogs {
                                Frame::none()
                                    .fill(theme::SURFACE_ALT)
                                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                    .rounding(Rounding::same(5.0))
                                    .inner_margin(Margin::symmetric(8.0, 5.0))
                                    .show(ui, |ui| {
                                        let kind_color = advisory_kind_color(hog.kind);
                                        let path_text = hog.path.display().to_string();
                                        let tooltip = format!(
                                            "{}\n{}\n\n{}",
                                            hog.name, path_text, hog.guidance
                                        );
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(ui.available_width(), 20.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                let left_w =
                                                    (ui.available_width() - 170.0).max(80.0);
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(left_w, 20.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        ui.label(
                                                            RichText::new(hog.kind.label())
                                                                .size(9.5)
                                                                .strong()
                                                                .color(kind_color),
                                                        );
                                                        ui.label(
                                                            RichText::new("· Read-only")
                                                                .size(9.5)
                                                                .color(theme::TEXT_MUTED),
                                                        );
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&hog.name)
                                                                    .size(11.0)
                                                                    .strong()
                                                                    .color(theme::TEXT_PRIMARY),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(&tooltip);
                                                    },
                                                );

                                                ui.with_layout(
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        if theme::action_button(
                                                            ui,
                                                            "Open",
                                                            Vec2::new(40.0, 18.0),
                                                            ActionStyle::Neutral,
                                                            true,
                                                        )
                                                        .on_hover_text(format!(
                                                            "Reveal {} in Explorer",
                                                            path_text
                                                        ))
                                                        .clicked()
                                                        {
                                                            open_path = Some(hog.path.clone());
                                                        }
                                                        if theme::action_button(
                                                            ui,
                                                            "Copy",
                                                            Vec2::new(40.0, 18.0),
                                                            ActionStyle::Neutral,
                                                            true,
                                                        )
                                                        .on_hover_text(format!(
                                                            "Copy path: {path_text}"
                                                        ))
                                                        .clicked()
                                                        {
                                                            copy_path = Some(hog.path.clone());
                                                        }
                                                        ui.add_space(4.0);
                                                        ui.label(
                                                            RichText::new(format_bytes(
                                                                hog.size_bytes,
                                                            ))
                                                            .size(11.0)
                                                            .strong()
                                                            .color(theme::TEXT_PRIMARY),
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                        ui.label(
                                            RichText::new(&hog.guidance)
                                                .size(10.0)
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    });
                                ui.add_space(3.0);
                            }
                        });
                }
            });

        if trigger_refresh {
            self.start_advisory_scan(ctx);
        }
        if let Some(path) = open_path {
            feedback = Some(open_path_feedback(&path));
        }
        if let Some(path) = copy_path {
            let text = path.display().to_string();
            ctx.copy_text(text.clone());
            feedback = Some(CleanerFeedback::Info(format!("Copied path: {text}")));
        }
        feedback
    }

    fn render_ccleaner_view(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        const DETAILS_WIDTH: f32 = 24.0;
        const SIZE_WIDTH: f32 = 75.0;
        const FILES_WIDTH: f32 = 86.0;

        let mut feedback = None;
        let total_reclaimable: u64 = self.categories.iter()
            .filter(|category| self.cleanup_scope.includes(&category.id))
            .fold(0, |total, category| total.saturating_add(category.size_bytes));
        let mut single_clean_id: Option<String> = None;
        let mut recycle_sample_path: Option<PathBuf> = None;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(12.0, 10.0))
            .show(ui, |ui| {
                feedback = self.render_clean_header(ui, ctx, total_reclaimable);
                let is_scanning = self.junk_scan_job.is_some();
                let busy = is_scanning || self.clean_job.is_some();
                if let Some(oc_fb) = self.render_one_click_bar(ui, ctx, busy) {
                    feedback = Some(oc_fb);
                }
                if busy {
                    ui.add_space(4.0);
                    self.render_live_progress_bar(ui);
                }
                ui.add_space(3.0);
                if let Some(st_fb) = self.render_storage_summary(ui, ctx, busy) {
                    feedback = Some(st_fb);
                }

                if !self.categories.is_empty() {
                    ui.add_space(4.0);
                    self.render_clean_filters(ui, busy);
                }
                self.render_clean_report(ui);
                if let Some(adv_fb) = self.render_advisory_hogs_banner(ui, ctx) {
                    feedback = Some(adv_fb);
                }
                ui.separator();

                self.ensure_filter_cache();
                if !self.cached_filtered_indices.is_empty() {
                    let (available, selected) = selection_counts_by_indices(
                        &self.categories,
                        &self.cached_filtered_indices,
                        &self.selected_ids,
                        self.is_elevated,
                    );
                    let mut all = available > 0 && selected == available;
                    let partial = selected > 0 && !all;
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        let label = if self.category_filter.trim().is_empty()
                            && self.safety_tier_filter.is_none()
                        {
                            "Select all"
                        } else {
                            "Select results"
                        };
                        if ui.add_enabled(!busy && available > 0, egui::Checkbox::new(&mut all, label).indeterminate(partial))
                            .on_hover_text("Toggle available categories in the current results. Review offline content and the Recycle Bin before cleaning.")
                            .changed()
                        {
                            toggle_selection_by_indices(
                                &mut self.selected_ids,
                                &self.categories,
                                &self.cached_filtered_indices,
                                self.is_elevated,
                            );
                            self.selection_edited();
                        }
                    });
                }

                let list_height = (ui.available_height() - 56.0).max(60.0);
                let mut open_target: Option<(bool, PathBuf)> = None;
                let mut copy_item_path: Option<PathBuf> = None;
                let mut inspect_request: Option<CleanCategory> = None;
                let mut cancel_inspect = false;
                let mut hide_inspect_id: Option<String> = None;
                let mut selection_changed = false;

                ScrollArea::vertical()
                    .id_salt("ccleaner_groups_scroll")
                    .max_height(list_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;

                        if self.categories.is_empty() && !is_scanning {
                            ui.add_space(20.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(
                                        "Run Analyze to find cleanup targets.",
                                    )
                                    .size(12.5)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            });
                            return;
                        }

                        if self.cached_filtered_indices.is_empty() && !is_scanning {
                            ui.add_space(18.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(
                                        "No categories match your filters.",
                                    )
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            });
                            return;
                        }

                        for (group, item_indices) in &self.cached_grouped_indices {
                            if item_indices.is_empty() {
                                continue;
                            }

                            let group = *group;
                            let group_bytes: u64 = item_indices
                                .iter()
                                .filter_map(|&idx| self.categories.get(idx))
                                .fold(0u64, |acc, c| acc.saturating_add(c.size_bytes));
                            let group_collapsed = self.collapsed_groups.contains(&group);
                            let group_accent = group_accent_color(group);
                            let (group_available, group_selected) = selection_counts_by_indices(
                                &self.categories,
                                item_indices,
                                &self.selected_ids,
                                self.is_elevated,
                            );
                            let mut all = group_available > 0 && group_selected == group_available;
                            let partial = group_selected > 0 && !all;

                            Frame::none()
                                .fill(theme::SURFACE_ALT)
                                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                .rounding(Rounding::same(7.0))
                                .inner_margin(Margin::symmetric(9.0, 5.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let name = RichText::new(group.to_string()).size(12.5).strong();
                                        if ui.add_enabled(!busy && group_available > 0,
                                            egui::Checkbox::new(&mut all, name).indeterminate(partial))
                                            .on_hover_text("Toggle available categories in this group and current results.")
                                            .changed()
                                        {
                                            toggle_selection_by_indices(
                                                &mut self.selected_ids,
                                                &self.categories,
                                                item_indices,
                                                self.is_elevated,
                                            );
                                            selection_changed = true;
                                        }

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if theme::action_button(ui, if group_collapsed { ">" } else { "v" },
                                                Vec2::new(DETAILS_WIDTH, 22.0), ActionStyle::Neutral, true)
                                                .on_hover_text(if group_collapsed { "Show categories" } else { "Hide categories" })
                                                .clicked()
                                            {
                                                toggle_group_collapsed(&mut self.collapsed_groups, group);
                                            }
                                            ui.allocate_ui_with_layout(Vec2::new(SIZE_WIDTH, 22.0),
                                                Layout::right_to_left(Align::Center), |ui| {
                                                    ui.set_min_width(SIZE_WIDTH);
                                                    ui.label(RichText::new(format_bytes(group_bytes)).size(11.5).strong()
                                                        .color(if group_bytes > 0 { group_accent } else { theme::TEXT_SECONDARY }));
                                                });
                                        });
                                    });
                                });

                            if group_collapsed {
                                continue;
                            }

                            for &cat_idx in item_indices {
                                let Some(cat) = self.categories.get(cat_idx) else {
                                    continue;
                                };
                                let mut checked = self.selected_ids.contains(&cat.id);
                                let allowed = !cat.requires_admin_hint || self.is_elevated;
                                let is_expanded = self.expanded_categories.contains(&cat.id);
                                let has_details = has_category_details(cat);
                                let is_empty_cat = !has_targets(cat);

                                let row_bg = if checked {
                                    theme::SURFACE_ALT
                                } else {
                                    theme::CARD_BG
                                };
                                let row_border = if checked {
                                    theme::CLEANER_BORDER
                                } else {
                                    theme::BORDER_SUBTLE
                                };

                                Frame::none()
                                    .fill(row_bg)
                                    .stroke(Stroke::new(1.0_f32, row_border))
                                    .rounding(Rounding::same(8.0))
                                    .inner_margin(Margin::symmetric(9.0, 5.0))
                                    .show(ui, |ui| {
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(ui.available_width(), 28.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                let right_width = DETAILS_WIDTH + SIZE_WIDTH + FILES_WIDTH + 4.0 * ui.spacing().item_spacing.x;
                                                let name_width = (ui.available_width() - right_width).max(0.0);
                                                ui.allocate_ui_with_layout(Vec2::new(name_width, 26.0), Layout::left_to_right(Align::Center), |ui| {
                                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                                    let name = RichText::new(&cat.name).size(13.0).strong().color(if is_empty_cat {
                                                        theme::TEXT_SECONDARY
                                                    } else {
                                                        theme::TEXT_PRIMARY
                                                    });
                                                    let checkbox = egui::Checkbox::new(&mut checked, name);
                                                    if ui.add_enabled(!busy && selectable_category(cat, self.is_elevated), checkbox)
                                                        .on_hover_text(format!("{}\n{}", cat.name, cat.description))
                                                        .on_disabled_hover_text(if !allowed {
                                                            "Requires Administrator. Use More to relaunch."
                                                        } else if busy {
                                                            "Wait for the active scan or cleanup."
                                                        } else {
                                                            "No cleanup targets found."
                                                        }).changed()
                                                    {
                                                        if checked {
                                                            self.selected_ids.insert(cat.id.clone());
                                                        } else {
                                                            self.selected_ids.remove(&cat.id);
                                                        }
                                                        selection_changed = true;
                                                    }
                                                    if !allowed {
                                                        ui.label(RichText::new("Needs admin").size(11.0).color(theme::ACCENT_LIGHT))
                                                            .on_hover_text("Choose More → Run as Administrator to unlock this category.");
                                                    } else {
                                                        let tier = cat.safety_tier();
                                                        let (t_bg, t_bdr, t_fg) = safety_tier_colors(tier);
                                                        theme::draw_pill_badge(ui, tier.label(), t_bg, t_bdr, t_fg);
                                                    }
                                                });

                                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                    if theme::action_button(ui, if is_expanded { "v" } else { ">" },
                                                        Vec2::new(DETAILS_WIDTH, 22.0), ActionStyle::Neutral, has_details)
                                                        .on_hover_text(if is_expanded { "Hide details" } else { "Show details" })
                                                        .clicked()
                                                    {
                                                        toggle_category_expanded(&mut self.expanded_categories, &cat.id);
                                                    }
                                                    for (text, width, color) in [
                                                        (if cat.scan_note.is_some() { "—".to_owned() } else { format_bytes(cat.size_bytes) }, SIZE_WIDTH, theme::TEXT_PRIMARY),
                                                        (if cat.scan_note.is_some() { "Unavailable".into() } else { format!("{} files", format_count(cat.file_count)) }, FILES_WIDTH, theme::TEXT_SECONDARY),
                                                    ] {
                                                        ui.allocate_ui_with_layout(Vec2::new(width, 22.0),
                                                            Layout::right_to_left(Align::Center), |ui| {
                                                                ui.set_min_width(width);
                                                                ui.add(egui::Label::new(RichText::new(&text).size(11.5).color(color)).truncate())
                                                                    .on_hover_text(text);
                                                            },
                                                        );
                                                    }
                                                });
                                            },
                                        );

                                        // Inline Detailed Breakdown & File Preview drawer when expanded
                                        if is_expanded && has_details {
                                            let cat_details = self.category_details.get(&cat.id);
                                            let tier = cat_details
                                                .map(|d| d.safety_tier)
                                                .unwrap_or_else(|| cat.safety_tier());
                                            let (t_bg, t_bdr, t_fg) = safety_tier_colors(tier);
                                            ui.add_space(5.0);
                                            Frame::none()
                                                .fill(theme::BG_DARK)
                                                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                                .rounding(Rounding::same(6.0))
                                                .inner_margin(Margin::symmetric(10.0, 6.0))
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 3.0;
                                                    ui.horizontal_wrapped(|ui| {
                                                        theme::draw_pill_badge(
                                                            ui,
                                                            tier.label(),
                                                            t_bg,
                                                            t_bdr,
                                                            t_fg,
                                                        );
                                                        if cat_details.is_some_and(|d| d.recommended_one_click)
                                                            || (cat_details.is_none()
                                                                && cat.is_one_click_recommended())
                                                        {
                                                            theme::draw_pill_badge(
                                                                ui,
                                                                "One-Click Safe",
                                                                theme::CLEANER_SOFT_BG,
                                                                theme::CLEANER_BORDER,
                                                                theme::CLEANER_ACCENT_LIGHT,
                                                            );
                                                        }
                                                        if let Some(ms) = cat_details
                                                            .map(|d| d.scan_duration_ms)
                                                            .filter(|&ms| ms > 0)
                                                        {
                                                            ui.small(format!("Scanned in {ms} ms"));
                                                        }
                                                        ui.label(
                                                            RichText::new(tier.description())
                                                                .size(10.5)
                                                                .color(theme::TEXT_MUTED),
                                                        );
                                                    });
                                                    ui.label(
                                                        RichText::new(&cat.description)
                                                            .size(11.0)
                                                            .color(theme::TEXT_SECONDARY),
                                                    );
                                                    if let Some(risk) = cat_details.and_then(|d| d.risk_note.as_deref()) {
                                                        ui.colored_label(theme::ACCENT_LIGHT, risk);
                                                    }
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.small(format!(
                                                            "{} files · {} estimated",
                                                            format_count(cat.file_count),
                                                            format_bytes(cat.size_bytes)
                                                        ));
                                                        if let Some(note) = &cat.scan_note {
                                                            ui.colored_label(theme::ACCENT_LIGHT, note);
                                                        }
                                                        if !cat.volume_bytes.is_empty() {
                                                            ui.horizontal_wrapped(|ui| {
                                                                for (root, bytes) in &cat.volume_bytes {
                                                                    ui.small(format!(
                                                                        "{root} · {}",
                                                                        format_bytes(*bytes)
                                                                    ));
                                                                }
                                                            });
                                                        }
                                                        if ui.small_button("Open in Explorer").clicked() {
                                                            open_target =
                                                                Some((cat.is_recycle_bin, cat.open_path.clone()));
                                                        }
                                                    });
                                                    if let Some(details) = cat_details.filter(|d| !d.targets.is_empty()) {
                                                        ui.push_id((&cat.id, "target_breakdown"), |ui| {
                                                            egui::CollapsingHeader::new(format!(
                                                                "Target breakdown ({})",
                                                                details.targets.len()
                                                            ))
                                                            .default_open(details.targets.len() <= 6)
                                                            .show(ui, |ui| {
                                                                ScrollArea::vertical()
                                                                    .max_height(156.0)
                                                                    .show_rows(
                                                                        ui,
                                                                        22.0,
                                                                        details.targets.len(),
                                                                        |ui, rows| {
                                                                            for target in &details.targets[rows] {
                                                                                ui.allocate_ui_with_layout(
                                                                                    Vec2::new(
                                                                                        ui.available_width(),
                                                                                        22.0,
                                                                                    ),
                                                                                    Layout::left_to_right(
                                                                                        Align::Center,
                                                                                    ),
                                                                                    |ui| {
                                                                                        let (ic_rect, _) = ui
                                                                                            .allocate_exact_size(
                                                                                                Vec2::new(
                                                                                                    14.0, 14.0,
                                                                                                ),
                                                                                                Sense::hover(),
                                                                                            );
                                                                                        if target.is_dir {
                                                                                            theme::draw_folder_icon(
                                                                                                ui.painter(),
                                                                                                ic_rect.center(),
                                                                                                12.0,
                                                                                                theme::ACCENT_LIGHT,
                                                                                            );
                                                                                        } else {
                                                                                            theme::draw_file_icon(
                                                                                                ui.painter(),
                                                                                                ic_rect.center(),
                                                                                                12.0,
                                                                                                theme::AUDIO_ACCENT,
                                                                                            );
                                                                                        }
                                                                                        let path_str = target
                                                                                            .path
                                                                                            .display()
                                                                                            .to_string();
                                                                                        let label_w = (ui
                                                                                            .available_width()
                                                                                            - 236.0)
                                                                                            .max(60.0);
                                                                                        ui.allocate_ui_with_layout(
                                                                                            Vec2::new(
                                                                                                label_w, 20.0,
                                                                                            ),
                                                                                            Layout::left_to_right(
                                                                                                Align::Center,
                                                                                            ),
                                                                                            |ui| {
                                                                                                ui.add(
                                                                                                    egui::Label::new(
                                                                                                        RichText::new(
                                                                                                            &target.label,
                                                                                                        )
                                                                                                        .size(11.0)
                                                                                                        .color(
                                                                                                            theme::TEXT_PRIMARY,
                                                                                                        ),
                                                                                                    )
                                                                                                    .truncate(),
                                                                                                )
                                                                                                .on_hover_ui(|ui| {
                                                                                                    ui.label(&path_str);
                                                                                                    if let Some(note) = &target.note {
                                                                                                        ui.colored_label(
                                                                                                            theme::ACCENT_LIGHT,
                                                                                                            note,
                                                                                                        );
                                                                                                    }
                                                                                                });
                                                                                            },
                                                                                        );
                                                                                        ui.with_layout(
                                                                                            Layout::right_to_left(
                                                                                                Align::Center,
                                                                                            ),
                                                                                            |ui| {
                                                                                                if ui
                                                                                                    .small_button("Copy")
                                                                                                    .clicked()
                                                                                                {
                                                                                                    ctx.copy_text(
                                                                                                        path_str.clone(),
                                                                                                    );
                                                                                                }
                                                                                                if !cat.is_recycle_bin
                                                                                                    && ui
                                                                                                        .small_button(
                                                                                                            "Open",
                                                                                                        )
                                                                                                        .clicked()
                                                                                                {
                                                                                                    feedback = Some(
                                                                                                        open_path_feedback(
                                                                                                            &target.path,
                                                                                                        ),
                                                                                                    );
                                                                                                }
                                                                                                ui.label(
                                                                                                    RichText::new(
                                                                                                        format_bytes(
                                                                                                            target
                                                                                                                .size_bytes,
                                                                                                        ),
                                                                                                    )
                                                                                                    .size(10.5)
                                                                                                    .strong()
                                                                                                    .color(
                                                                                                        theme::TEXT_PRIMARY,
                                                                                                    ),
                                                                                                );
                                                                                                ui.label(
                                                                                                    RichText::new(
                                                                                                        format!(
                                                                                                            "{} files",
                                                                                                            format_count(
                                                                                                                target
                                                                                                                    .file_count,
                                                                                                            )
                                                                                                        ),
                                                                                                    )
                                                                                                    .size(10.0)
                                                                                                    .color(
                                                                                                        theme::TEXT_MUTED,
                                                                                                    ),
                                                                                                );
                                                                                            },
                                                                                        );
                                                                                    },
                                                                                );
                                                                            }
                                                                        },
                                                                    );
                                                            });
                                                        });
                                                    } else if !cat.paths.is_empty() {
                                                        ui.push_id((&cat.id, "locations"), |ui| {
                                                            ui.collapsing(format!("Target locations ({})", cat.paths.len()), |ui| {
                                                                ScrollArea::vertical().max_height(156.0).show_rows(
                                                                    ui, 20.0, cat.paths.len(), |ui, rows| {
                                                                        for loc in &cat.paths[rows] {
                                                                            ui.allocate_ui_with_layout(Vec2::new(ui.available_width(), 20.0), Layout::left_to_right(Align::Center), |ui| {
                                                                                if ui.small_button("Open").clicked() {
                                                                                    feedback = Some(open_path_feedback(loc));
                                                                                }
                                                                                let path = loc.display().to_string();
                                                                                if ui.small_button("Copy").clicked() {
                                                                                    ctx.copy_text(path.clone());
                                                                                }
                                                                                ui.add(egui::Label::new(&path).truncate()).on_hover_text(path);
                                                                            });
                                                                        }
                                                                    });
                                                            });
                                                        });
                                                    }
                                                    let inspecting_this = self
                                                        .item_inspect_job
                                                        .as_ref()
                                                        .is_some_and(|job| job.category_id == cat.id);
                                                    let has_inspection =
                                                        self.inspected_items.contains_key(&cat.id);

                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.small(if has_inspection {
                                                            "Complete item breakdown".to_owned()
                                                        } else if cat.top_items.is_empty() {
                                                            "No file preview available".to_owned()
                                                        } else {
                                                            format!("Largest items ({})", cat.top_items.len())
                                                        });
                                                        if inspecting_this {
                                                            ui.spinner();
                                                            if theme::action_button(
                                                                ui,
                                                                "Stop",
                                                                Vec2::new(42.0, 19.0),
                                                                ActionStyle::Neutral,
                                                                true,
                                                            )
                                                            .clicked()
                                                            {
                                                                cancel_inspect = true;
                                                            }
                                                        } else if has_inspection {
                                                            if theme::action_button(
                                                                ui,
                                                                "Refresh items",
                                                                Vec2::new(82.0, 19.0),
                                                                ActionStyle::Neutral,
                                                                !busy,
                                                            )
                                                            .on_hover_text(
                                                                "Re-inspect complete item list for this category",
                                                            )
                                                            .clicked()
                                                            {
                                                                inspect_request = Some(cat.clone());
                                                            }
                                                            if theme::action_button(
                                                                ui,
                                                                "Summary",
                                                                Vec2::new(58.0, 19.0),
                                                                ActionStyle::Neutral,
                                                                true,
                                                            )
                                                            .on_hover_text(
                                                                "Return to compact top-items preview",
                                                            )
                                                            .clicked()
                                                            {
                                                                hide_inspect_id =
                                                                    Some(cat.id.clone());
                                                            }
                                                        } else if theme::action_button(
                                                            ui,
                                                            "Inspect all items",
                                                            Vec2::new(98.0, 19.0),
                                                            ActionStyle::Neutral,
                                                            !busy
                                                                && (cat.size_bytes > 0
                                                                    || cat.file_count > 0
                                                                    || !cat.paths.is_empty()),
                                                        )
                                                        .on_hover_text(format!(
                                                            "Load complete item breakdown for {} (up to 2,000 items, non-blocking)",
                                                            cat.name
                                                        ))
                                                        .clicked()
                                                        {
                                                            inspect_request = Some(cat.clone());
                                                        }
                                                        // Single-category quick clean with 2-step confirmation
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                let confirming_this = self
                                                                    .confirm_single_clean_id
                                                                    .as_deref()
                                                                    == Some(cat.id.as_str());
                                                                if confirming_this && !busy && allowed {
                                                                    if theme::action_button(
                                                                        ui,
                                                                        "Cancel",
                                                                        Vec2::new(50.0, 19.0),
                                                                        ActionStyle::Neutral,
                                                                        true,
                                                                    )
                                                                    .clicked()
                                                                    {
                                                                        self.confirm_single_clean_id =
                                                                            None;
                                                                    }
                                                                    ui.add_space(4.0);
                                                                    if theme::action_button(
                                                                        ui,
                                                                        "Confirm",
                                                                        Vec2::new(66.0, 19.0),
                                                                        ActionStyle::DangerSolid,
                                                                        true,
                                                                    )
                                                                    .clicked()
                                                                    {
                                                                        single_clean_id =
                                                                            Some(cat.id.clone());
                                                                    }
                                                                } else if theme::action_button(
                                                                    ui,
                                                                    "Clean This",
                                                                    Vec2::new(72.0, 19.0),
                                                                    ActionStyle::EmeraldSubtle,
                                                                    !busy && allowed
                                                                        && (cat.size_bytes > 0
                                                                            || cat.file_count > 0),
                                                                )
                                                                .on_hover_text(format!(
                                                                    "Clean only {} ({})",
                                                                    cat.name,
                                                                    format_bytes(cat.size_bytes)
                                                                ))
                                                                .clicked()
                                                                {
                                                                    self.confirm_single_clean_id =
                                                                        Some(cat.id.clone());
                                                                    self.confirming_clean = false;
                                                                }
                                                            },
                                                        );
                                                    });

                                                    if inspecting_this && !has_inspection {
                                                        ui.label(
                                                            RichText::new(
                                                                "Inspecting category items in background…",
                                                            )
                                                            .size(10.5)
                                                            .color(theme::TEXT_MUTED),
                                                        );
                                                    }

                                                    if let Some(insp) =
                                                        self.inspected_items.get(&cat.id)
                                                    {
                                                        let query = self
                                                            .inspect_search
                                                            .entry(cat.id.clone())
                                                            .or_default();
                                                        ui.horizontal_wrapped(|ui| {
                                                            let cap_note = if insp.truncated {
                                                                " · capped"
                                                            } else {
                                                                ""
                                                            };
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "{} of {} items · {} logical · {} on disk · {} ms{cap_note}",
                                                                    format_count(insp.items.len() as u64),
                                                                    format_count(insp.total_items as u64),
                                                                    format_bytes(insp.total_bytes),
                                                                    format_bytes(insp.total_allocated_bytes),
                                                                    insp.duration_ms
                                                                ))
                                                                .size(10.0)
                                                                .color(theme::TEXT_MUTED),
                                                            );
                                                            ui.add(
                                                                TextEdit::singleline(query)
                                                                    .hint_text("Filter items…")
                                                                    .desired_width(126.0),
                                                            );
                                                            if !query.is_empty()
                                                                && ui.small_button("×").clicked()
                                                            {
                                                                query.clear();
                                                            }
                                                            let sort_label =
                                                                if self.inspect_sort_by_age {
                                                                    "Sort: Oldest"
                                                                } else {
                                                                    "Sort: Largest"
                                                                };
                                                            if theme::action_button(
                                                                ui,
                                                                sort_label,
                                                                Vec2::new(78.0, 18.0),
                                                                ActionStyle::Neutral,
                                                                true,
                                                            )
                                                            .on_hover_text(
                                                                "Toggle item ordering between largest size and oldest age",
                                                            )
                                                            .clicked()
                                                            {
                                                                self.inspect_sort_by_age =
                                                                    !self.inspect_sort_by_age;
                                                            }
                                                        });
                                                        if let Some(note) = &insp.note {
                                                            ui.label(
                                                                RichText::new(note)
                                                                    .size(10.0)
                                                                    .color(theme::TEXT_SECONDARY),
                                                            );
                                                        }

                                                        let indices = ensure_inspect_indices(
                                                            &mut self.inspect_filter_cache,
                                                            &cat.id,
                                                            self.inspect_generation,
                                                            query.as_str(),
                                                            self.inspect_sort_by_age,
                                                            &insp.items,
                                                        );

                                                        if indices.is_empty() {
                                                            ui.label(
                                                                RichText::new(if query.trim().is_empty() {
                                                                    "No files or folders found in this category."
                                                                } else {
                                                                    "No inspected items match your filter."
                                                                })
                                                                .size(10.5)
                                                                .color(theme::TEXT_MUTED),
                                                            );
                                                        } else {
                                                            ScrollArea::vertical()
                                                                .id_salt((
                                                                    "cat_inspect_rows",
                                                                    &cat.id,
                                                                ))
                                                                .max_height(176.0)
                                                                .auto_shrink([false, true])
                                                                .show_rows(
                                                                    ui,
                                                                    20.0,
                                                                    indices.len(),
                                                                    |ui, row_range| {
                                                                        for row_idx in row_range {
                                                                            let Some(&item_idx) =
                                                                                indices.get(row_idx)
                                                                            else {
                                                                                continue;
                                                                            };
                                                                            let Some(item) =
                                                                                insp.items
                                                                                    .get(item_idx)
                                                                            else {
                                                                                continue;
                                                                            };
                                                                            render_inspected_item_row(
                                                                                ui,
                                                                                item,
                                                                                cat.is_recycle_bin,
                                                                                busy,
                                                                                &mut recycle_sample_path,
                                                                                &mut open_target,
                                                                                &mut copy_item_path,
                                                                            );
                                                                        }
                                                                    },
                                                                );
                                                        }
                                                    } else {
                                                        for sample in &cat.top_items {
                                                            let can_recycle = !cat.is_recycle_bin
                                                                && !busy
                                                                && is_safe_to_recycle(&sample.path);
                                                            ui.allocate_ui_with_layout(
                                                                Vec2::new(ui.available_width(), 20.0),
                                                                Layout::left_to_right(Align::Center),
                                                                |ui| {
                                                                    let (ic_rect, _) = ui
                                                                        .allocate_exact_size(
                                                                            Vec2::new(15.0, 15.0),
                                                                            Sense::hover(),
                                                                        );
                                                                    if sample.is_dir {
                                                                        theme::draw_folder_icon(
                                                                            ui.painter(),
                                                                            ic_rect.center(),
                                                                            13.0,
                                                                            theme::ACCENT_LIGHT,
                                                                        );
                                                                    } else {
                                                                        theme::draw_file_icon(
                                                                            ui.painter(),
                                                                            ic_rect.center(),
                                                                            13.0,
                                                                            theme::AUDIO_ACCENT,
                                                                        );
                                                                    }

                                                                    let name_w = (ui.available_width() - 198.0).max(0.0);
                                                                    ui.allocate_ui_with_layout(
                                                                        Vec2::new(name_w, 18.0),
                                                                        Layout::left_to_right(
                                                                            Align::Center,
                                                                        ),
                                                                        |ui| {
                                                                            ui.add(
                                                                                egui::Label::new(
                                                                                    RichText::new(
                                                                                        &sample.name,
                                                                                    )
                                                                                    .size(11.0)
                                                                                    .color(
                                                                                        theme::TEXT_SECONDARY,
                                                                                    ),
                                                                                )
                                                                                .truncate(),
                                                                            )
                                                                            .on_hover_text(
                                                                                sample
                                                                                    .path
                                                                                    .display()
                                                                                    .to_string(),
                                                                            );
                                                                        },
                                                                    );

                                                                    ui.with_layout(
                                                                        Layout::right_to_left(
                                                                            Align::Center,
                                                                        ),
                                                                        |ui| {
                                                                            if can_recycle {
                                                                                if theme::action_button(
                                                                                    ui,
                                                                                    "Recycle",
                                                                                    Vec2::new(
                                                                                        52.0, 18.0,
                                                                                    ),
                                                                                    ActionStyle::AmberSubtle,
                                                                                    true,
                                                                                )
                                                                                .on_hover_text(format!(
                                                                                    "Move {} to Windows Recycle Bin",
                                                                                    sample.path.display()
                                                                                ))
                                                                                .clicked()
                                                                                {
                                                                                    recycle_sample_path =
                                                                                        Some(
                                                                                            sample
                                                                                                .path
                                                                                                .clone(),
                                                                                        );
                                                                                }
                                                                            } else {
                                                                                ui.allocate_space(Vec2::new(52.0, 18.0));
                                                                            }

                                                                            if theme::action_button(
                                                                                ui,
                                                                                "Open",
                                                                                Vec2::new(40.0, 18.0),
                                                                                ActionStyle::Neutral,
                                                                                true,
                                                                            )
                                                                            .on_hover_text(format!(
                                                                                "Reveal {} in Explorer",
                                                                                sample.path.display()
                                                                            ))
                                                                            .clicked()
                                                                            {
                                                                                open_target = Some((
                                                                                    cat.is_recycle_bin,
                                                                                    sample.path.clone(),
                                                                                ));
                                                                            }

                                                                            ui.add_space(6.0);
                                                                            ui.label(
                                                                                RichText::new(
                                                                                    format_bytes(
                                                                                        sample
                                                                                            .size_bytes,
                                                                                    ),
                                                                                )
                                                                                .size(11.0)
                                                                                .color(
                                                                                    theme::TEXT_PRIMARY,
                                                                                ),
                                                                            );
                                                                        },
                                                                    );
                                                                },
                                                            );
                                                        }
                                                    }
                                                });
                                        }
                                    });
                            }
                        }
                    });

                if selection_changed {
                    self.selection_edited();
                }

                if cancel_inspect {
                    if let Some(prev) = self.item_inspect_job.take() {
                        prev.cancel.store(true, Ordering::Relaxed);
                    }
                }
                if let Some(cat_id) = hide_inspect_id {
                    self.inspected_items.remove(&cat_id);
                    self.inspect_filter_cache.remove(&cat_id);
                }
                if let Some(cat) = inspect_request {
                    self.start_category_inspect(ctx, cat);
                }
                if let Some(path) = copy_item_path {
                    let text = path.display().to_string();
                    ctx.copy_text(text.clone());
                    feedback = Some(CleanerFeedback::Info(format!("Copied path: {text}")));
                }

                if let Some((is_recycle, path)) = open_target {
                    feedback = Some(if is_recycle {
                        open_recycle_bin_feedback()
                    } else {
                        open_path_feedback(&path)
                    });
                }

                ui.add_space(7.0);

                let (mut selected_bytes, mut selected_count, mut selected_files) = (0u64, 0usize, 0u64);
                for cat in &self.categories {
                    if self.cleanup_scope.includes(&cat.id) && self.selected_ids.contains(&cat.id) {
                        selected_bytes = selected_bytes.saturating_add(cat.size_bytes);
                        selected_count += 1;
                        selected_files = selected_files.saturating_add(cat.file_count);
                    }
                }
                let visible_selected = self
                    .cached_filtered_indices
                    .iter()
                    .filter_map(|&idx| self.categories.get(idx))
                    .filter(|cat| {
                        self.cleanup_scope.includes(&cat.id) && self.selected_ids.contains(&cat.id)
                    })
                    .count();
                let hidden = selected_count.saturating_sub(visible_selected);
                ui.separator();
                ui.horizontal(|ui| {
                    let confirming = self.confirming_clean && !busy;
                    let summary = if confirming {
                        format!("Permanently clean {} across {} categories?", format_bytes(selected_bytes), selected_count)
                    } else if selected_count > 0 {
                        format!("{} estimated · {} files · {} selected", format_bytes(selected_bytes), format_count(selected_files), selected_count)
                    } else {
                        "No categories selected".to_owned()
                    };

                    let summary_width = (ui.available_width() - 214.0).max(0.0);
                    ui.allocate_ui_with_layout(Vec2::new(summary_width, 28.0), Layout::top_down(Align::Min), |ui| {
                        ui.add(egui::Label::new(RichText::new(&summary).strong()).truncate())
                            .on_hover_text(summary);
                        if hidden > 0 {
                            ui.label(RichText::new(format!("{hidden} selected outside the filter")).small().color(theme::ACCENT_LIGHT));
                        }
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if confirming {
                            if theme::action_button(ui, "Confirm Clean", Vec2::new(116.0, 28.0), ActionStyle::DangerSolid, selected_count > 0).clicked() {
                                feedback = self.start_clean_selected(ctx, false);
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirming_clean = false;
                            }
                        } else {
                            let can_clean = !busy && selected_count > 0;
                            if theme::action_button(ui, "Clean Selected", Vec2::new(116.0, 28.0), ActionStyle::EmeraldSolid, can_clean).clicked() {
                                self.confirming_clean = true;
                                self.confirm_single_clean_id = None;
                            }
                            if ui.add_enabled(can_clean, egui::Button::new("Dry Run"))
                                .on_hover_text("Check the current cleanup candidates without deleting files.").clicked()
                            {
                                feedback = self.start_clean_selected(ctx, true);
                            }
                        }
                    });
                });
            });

        if let Some(cat_id) = single_clean_id {
            if let Some(fb) = self.start_clean_ids(ctx, vec![cat_id], false) {
                feedback = Some(fb);
            }
        } else if let Some(path) = recycle_sample_path {
            if let Some(fb) = self.start_recycle_sample(ctx, path) {
                feedback = Some(fb);
            }
        }

        feedback
    }
}

impl Drop for CleanerTab {
    fn drop(&mut self) {
        if let Some(job) = &self.junk_scan_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.clean_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.item_inspect_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.advisory_job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.wiztree.cancel_scan();
    }
}

// ---------------------------------------------------------------------------
// Pure Helpers (Unit-Tested & ASCII-Safe)
// ---------------------------------------------------------------------------

fn map_wiztree_feedback(fb: WizTreeFeedback) -> CleanerFeedback {
    match fb {
        WizTreeFeedback::Info(m) => CleanerFeedback::Info(m),
        WizTreeFeedback::Success(m) => CleanerFeedback::Success(m),
        WizTreeFeedback::Error(m) => CleanerFeedback::Error(m),
    }
}

fn open_path_feedback(path: &Path) -> CleanerFeedback {
    match cleaner::open_in_explorer(path) {
        Ok(()) => CleanerFeedback::Info(format!("Opened {}", path.display())),
        Err(err) => CleanerFeedback::Error(format!("Open failed: {err}")),
    }
}

fn open_recycle_bin_feedback() -> CleanerFeedback {
    match cleaner::open_recycle_bin() {
        Ok(()) => CleanerFeedback::Info("Opened Recycle Bin".to_owned()),
        Err(err) => CleanerFeedback::Error(format!("Open failed: {err}")),
    }
}

fn drive_display_title(drive: &DriveInfo) -> String {
    let label = drive.label.trim();
    if label.is_empty() {
        format!("{} Local Disk", drive.root)
    } else {
        format!("{} {}", drive.root, label)
    }
}

/// Computes responsive horizontal strip column count (up to 4 columns at 900px wide).
fn drive_grid_columns(drive_count: usize, avail_w: f32) -> usize {
    if drive_count <= 1 {
        return 1;
    }
    let max_by_width = if avail_w >= 760.0 {
        4
    } else if avail_w >= 540.0 {
        3
    } else if avail_w >= 360.0 {
        2
    } else {
        1
    };
    drive_count.min(max_by_width).max(1)
}

/// Shortens a scanned path into a compact label suitable for sub-tab pills (<= 10 chars).
fn group_accent_color(group: CleanGroup) -> Color32 {
    match group {
        CleanGroup::WindowsSystem => theme::CLEANER_ACCENT_LIGHT,
        CleanGroup::BrowsersApps => theme::AUDIO_ACCENT,
        CleanGroup::GpuDev => theme::ACCENT_LIGHT,
    }
}

fn temp_category_order(id: &str) -> u8 {
    match id {
        "user-temp" => 0,
        "win-temp" => 1,
        "aged-user-temp" => 2,
        _ => 3,
    }
}

fn selectable_category(cat: &CleanCategory, elevated: bool) -> bool {
    has_targets(cat) && (!cat.requires_admin_hint || elevated)
}

fn has_targets(cat: &CleanCategory) -> bool {
    cat.size_bytes > 0 || cat.file_count > 0
}

fn has_category_details(cat: &CleanCategory) -> bool {
    cat.is_recycle_bin || cat.scan_note.is_some() || !cat.paths.is_empty() || !cat.top_items.is_empty()
}

fn category_matches(cat: &CleanCategory, query: &str, hide_empty: bool) -> bool {
    (!hide_empty || has_targets(cat) || cat.scan_note.is_some())
        && (query.is_empty()
            || [&cat.name, &cat.description, &cat.id]
                .iter()
                .any(|text| text.to_ascii_lowercase().contains(query))
            || cat
                .paths
                .iter()
                .any(|path| path.to_string_lossy().to_ascii_lowercase().contains(query))
            || cat.top_items.iter().any(|item| {
                item.name.to_ascii_lowercase().contains(query)
                    || item
                        .path
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains(query)
            }))
}

#[cfg(test)]
fn filter_categories(
    categories: &[CleanCategory],
    scope: CleanupScope,
    query: &str,
    hide_empty: bool,
) -> Vec<CleanCategory> {
    let query = query.trim().to_ascii_lowercase();
    categories
        .iter()
        .filter(|cat| scope.includes(&cat.id) && category_matches(cat, &query, hide_empty))
        .cloned()
        .collect()
}

fn selection_counts_by_indices(
    categories: &[CleanCategory],
    indices: &[usize],
    selected: &HashSet<String>,
    elevated: bool,
) -> (usize, usize) {
    indices
        .iter()
        .filter_map(|&idx| categories.get(idx))
        .filter(|cat| selectable_category(cat, elevated))
        .fold((0, 0), |(available, checked), cat| {
            (
                available + 1,
                checked + usize::from(selected.contains(&cat.id)),
            )
        })
}

fn toggle_selection_by_indices(
    selected: &mut HashSet<String>,
    categories: &[CleanCategory],
    indices: &[usize],
    elevated: bool,
) {
    let all_selected = indices
        .iter()
        .filter_map(|&idx| categories.get(idx))
        .filter(|cat| selectable_category(cat, elevated))
        .all(|cat| selected.contains(&cat.id));
    for &idx in indices {
        if let Some(cat) = categories.get(idx) {
            if selectable_category(cat, elevated) {
                if all_selected {
                    selected.remove(&cat.id);
                } else {
                    selected.insert(cat.id.clone());
                }
            }
        }
    }
}

fn preserve_selection_after_rescan(
    previous: &HashSet<String>,
    categories: &[CleanCategory],
) -> HashSet<String> {
    let mut kept = HashSet::new();
    for cat in categories {
        if previous.contains(&cat.id)
            && cat.scan_note.is_none()
            && (cat.size_bytes > 0 || cat.file_count > 0)
        {
            kept.insert(cat.id.clone());
        }
    }
    kept
}

#[cfg(test)]
fn selection_counts(
    items: &[CleanCategory],
    selected: &HashSet<String>,
    elevated: bool,
) -> (usize, usize) {
    items
        .iter()
        .filter(|cat| selectable_category(cat, elevated))
        .fold((0, 0), |(available, checked), cat| {
            (
                available + 1,
                checked + usize::from(selected.contains(&cat.id)),
            )
        })
}

#[cfg(test)]
fn toggle_selection(selected: &mut HashSet<String>, items: &[CleanCategory], elevated: bool) {
    let eligible = items
        .iter()
        .filter(|cat| selectable_category(cat, elevated));
    if eligible.clone().all(|cat| selected.contains(&cat.id)) {
        for cat in eligible {
            selected.remove(&cat.id);
        }
    } else {
        selected.extend(eligible.map(|cat| cat.id.clone()));
    }
}

#[cfg(test)]
fn group_categories(categories: Vec<CleanCategory>) -> Vec<(CleanGroup, Vec<CleanCategory>)> {
    let mut groups: Vec<_> = GROUP_ORDER
        .into_iter()
        .map(|group| (group, Vec::new()))
        .collect();
    for category in categories {
        if let Some((_, items)) = groups
            .iter_mut()
            .find(|(group, _)| *group == category.group)
        {
            items.push(category);
        }
    }
    groups
}

fn toggle_category_expanded(expanded: &mut HashSet<String>, id: &str) {
    if !expanded.remove(id) {
        expanded.insert(id.to_owned());
    }
}

fn toggle_group_collapsed(collapsed: &mut HashSet<CleanGroup>, group: CleanGroup) {
    if !collapsed.remove(&group) {
        collapsed.insert(group);
    }
}

/// Keeps `C:\` first while sorting remaining drives alphabetically by root.
fn sort_drives_c_first(drives: &mut [DriveInfo]) {
    drives.sort_by(|a, b| {
        let a_is_c = a.root.eq_ignore_ascii_case(r"C:\");
        let b_is_c = b.root.eq_ignore_ascii_case(r"C:\");
        b_is_c.cmp(&a_is_c).then_with(|| a.root.cmp(&b.root))
    });
}

/// Auto Clean uses fresh, rebuildable targets independently of the checklist.
fn recommended_auto_clean_selection(categories: &[CleanCategory]) -> HashSet<String> {
    categories
        .iter()
        .filter(|cat| !cat.is_advanced && !cat.is_recycle_bin && selectable_category(cat, false))
        .map(|c| c.id.clone())
        .collect()
}

#[cfg(test)]
fn selected_totals(
    categories: &[CleanCategory],
    selected_ids: &HashSet<String>,
) -> (u64, usize, u64) {
    let mut bytes = 0u64;
    let mut count = 0usize;
    let mut files = 0u64;
    for cat in categories {
        if selected_ids.contains(&cat.id) {
            bytes = bytes.saturating_add(cat.size_bytes);
            count += 1;
            files = files.saturating_add(cat.file_count);
        }
    }
    (bytes, count, files)
}

fn format_clean_summary(result: &CleanExecutionResult, dry_run: bool) -> String {
    let mut parts = vec![
        format!(
            "{} {}",
            if dry_run { "Estimated" } else { "Data removed" },
            format_bytes(result.freed_bytes)
        ),
        format!(
            "{} files {}",
            format_count(result.deleted_files),
            if dry_run { "eligible" } else { "removed" }
        ),
    ];
    if result.skipped_files > 0 {
        parts.push(format!("{} skipped", format_count(result.skipped_files)));
    }
    parts.join(" | ")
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

fn advisory_kind_color(kind: AdvisoryHogKind) -> Color32 {
    match kind {
        AdvisoryHogKind::WindowsSystemFile | AdvisoryHogKind::WindowsUpgradeBackup => {
            theme::ACCENT_LIGHT
        }
        AdvisoryHogKind::WslVirtualDisk
        | AdvisoryHogKind::DockerVirtualDisk
        | AdvisoryHogKind::AndroidEmulatorImage => theme::AUDIO_ACCENT_LIGHT,
        AdvisoryHogKind::MlModelStore => theme::CLEANER_ACCENT_LIGHT,
    }
}

fn format_age_short(days: u64) -> String {
    if days == 0 {
        "<1d".to_owned()
    } else if days >= 365 {
        format!("{}y", days / 365)
    } else {
        format!("{days}d")
    }
}

fn ensure_inspect_indices<'a>(
    cache: &'a mut HashMap<String, (u64, String, bool, Vec<usize>)>,
    cat_id: &str,
    generation: u64,
    query: &str,
    sort_by_age: bool,
    items: &[CategoryItemDetail],
) -> &'a [usize] {
    let needs_rebuild = cache.get(cat_id).is_none_or(
        |(cached_gen, cached_q, cached_sort, _)| {
            *cached_gen != generation || cached_q != query || *cached_sort != sort_by_age
        },
    );
    if needs_rebuild {
        let needle = query.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                needle.is_empty()
                    || item.name.to_ascii_lowercase().contains(&needle)
                    || item
                        .path
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect();
        if sort_by_age {
            indices.sort_by(|&a, &b| {
                items[b]
                    .age_days
                    .cmp(&items[a].age_days)
                    .then_with(|| items[b].size_bytes.cmp(&items[a].size_bytes))
            });
        } else {
            indices.sort_by(|&a, &b| {
                items[b]
                    .size_bytes
                    .cmp(&items[a].size_bytes)
                    .then_with(|| items[a].name.cmp(&items[b].name))
            });
        }
        cache.insert(
            cat_id.to_owned(),
            (generation, query.to_owned(), sort_by_age, indices),
        );
    }
    cache
        .get(cat_id)
        .map(|entry| entry.3.as_slice())
        .unwrap_or(&[])
}

fn render_inspected_item_row(
    ui: &mut Ui,
    item: &CategoryItemDetail,
    is_recycle_bin: bool,
    busy: bool,
    recycle_sample_path: &mut Option<PathBuf>,
    open_target: &mut Option<(bool, PathBuf)>,
    copy_item_path: &mut Option<PathBuf>,
) {
    let can_recycle = !is_recycle_bin && !busy && is_safe_to_recycle(&item.path);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 20.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            let (ic_rect, _) = ui.allocate_exact_size(Vec2::new(15.0, 15.0), Sense::hover());
            if item.is_dir {
                theme::draw_folder_icon(
                    ui.painter(),
                    ic_rect.center(),
                    13.0,
                    theme::ACCENT_LIGHT,
                );
            } else {
                theme::draw_file_icon(
                    ui.painter(),
                    ic_rect.center(),
                    13.0,
                    theme::AUDIO_ACCENT,
                );
            }

            let name_w = (ui.available_width() - 270.0).max(40.0);
            let mut tooltip = format!(
                "{}\nLogical: {} · On disk: {} · Age: {}d",
                item.path.display(),
                format_bytes(item.size_bytes),
                format_bytes(item.allocated_bytes),
                item.age_days,
            );
            if item.is_dir && item.file_count > 0 {
                tooltip.push_str(&format!(" · {} files", format_count(item.file_count)));
            }
            if let Some(note) = &item.safety_note {
                tooltip.push_str(&format!("\nNote: {note}"));
            }
            ui.allocate_ui_with_layout(
                Vec2::new(name_w, 18.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&item.name)
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&tooltip);
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if can_recycle {
                    if theme::action_button(
                        ui,
                        "Recycle",
                        Vec2::new(50.0, 18.0),
                        ActionStyle::AmberSubtle,
                        true,
                    )
                    .on_hover_text(format!(
                        "Move {} to Windows Recycle Bin",
                        item.path.display()
                    ))
                    .clicked()
                    {
                        *recycle_sample_path = Some(item.path.clone());
                    }
                } else {
                    ui.allocate_space(Vec2::new(50.0, 18.0));
                }

                if theme::action_button(
                    ui,
                    "Open",
                    Vec2::new(38.0, 18.0),
                    ActionStyle::Neutral,
                    true,
                )
                .on_hover_text(format!("Reveal {} in Explorer", item.path.display()))
                .clicked()
                {
                    *open_target = Some((is_recycle_bin, item.path.clone()));
                }

                if theme::action_button(
                    ui,
                    "Copy",
                    Vec2::new(38.0, 18.0),
                    ActionStyle::Neutral,
                    true,
                )
                .on_hover_text(format!("Copy path: {}", item.path.display()))
                .clicked()
                {
                    *copy_item_path = Some(item.path.clone());
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(format_age_short(item.age_days))
                        .size(10.0)
                        .color(theme::TEXT_MUTED),
                )
                .on_hover_text(format!("Modified {} days ago", item.age_days));

                ui.add_space(4.0);
                let size_lbl = ui.label(
                    RichText::new(format_bytes(item.size_bytes))
                        .size(11.0)
                        .color(theme::TEXT_PRIMARY),
                );
                if item.allocated_bytes != item.size_bytes && item.allocated_bytes > 0 {
                    size_lbl.on_hover_text(format!(
                        "On disk: {}",
                        format_bytes(item.allocated_bytes)
                    ));
                }
            });
        },
    );
}

fn safety_tier_colors(tier: CleanSafetyTier) -> (Color32, Color32, Color32) {
    match tier {
        CleanSafetyTier::Safe => (
            theme::CLEANER_SOFT_BG,
            theme::CLEANER_BORDER,
            theme::CLEANER_ACCENT_LIGHT,
        ),
        CleanSafetyTier::Moderate => (
            theme::AUDIO_SOFT_BG,
            theme::AUDIO_BORDER,
            theme::AUDIO_ACCENT_LIGHT,
        ),
        CleanSafetyTier::Caution => (
            theme::ACCENT_SOFT_BG,
            theme::ACCENT_BORDER,
            theme::ACCENT_LIGHT,
        ),
    }
}

fn clean_status_colors(status: &CategoryCleanStatus) -> (Color32, Color32, Color32) {
    match status {
        CategoryCleanStatus::Cleaned => (
            theme::CLEANER_SOFT_BG,
            theme::CLEANER_BORDER,
            theme::CLEANER_ACCENT_LIGHT,
        ),
        CategoryCleanStatus::PartiallyCleaned | CategoryCleanStatus::SkippedRequiresAdmin => (
            theme::ACCENT_SOFT_BG,
            theme::ACCENT_BORDER,
            theme::ACCENT_LIGHT,
        ),
        CategoryCleanStatus::AlreadyClean | CategoryCleanStatus::SkippedCancelled => (
            theme::CONTROL_BG,
            theme::BORDER,
            theme::TEXT_SECONDARY,
        ),
        CategoryCleanStatus::Failed(_) => (
            theme::MUTED_BG,
            theme::MUTED_BORDER,
            theme::MUTED_FG,
        ),
    }
}

fn skipped_reason_colors(reason: &SkippedItemReason) -> (Color32, Color32, Color32) {
    match reason {
        SkippedItemReason::InUseLocked | SkippedItemReason::NotEmpty => (
            theme::ACCENT_SOFT_BG,
            theme::ACCENT_BORDER,
            theme::ACCENT_LIGHT,
        ),
        SkippedItemReason::AccessDenied | SkippedItemReason::Other(_) => (
            theme::MUTED_BG,
            theme::MUTED_BORDER,
            theme::MUTED_FG,
        ),
        SkippedItemReason::ReparsePoint
        | SkippedItemReason::ProtectedPath
        | SkippedItemReason::RuleNotMatched => (
            theme::AUDIO_SOFT_BG,
            theme::AUDIO_BORDER,
            theme::AUDIO_ACCENT_LIGHT,
        ),
    }
}

fn paths_match_case_insensitive(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    let ta = sa.trim_end_matches(['\\', '/']);
    let tb = sb.trim_end_matches(['\\', '/']);
    ta.eq_ignore_ascii_case(tb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CleanFileSample;

    fn sample_cat(
        id: &str,
        group: CleanGroup,
        size_bytes: u64,
        file_count: u64,
        is_advanced: bool,
    ) -> CleanCategory {
        CleanCategory {
            id: id.to_owned(),
            name: id.to_owned(),
            description: "desc".to_owned(),
            group,
            open_path: PathBuf::from(r"C:\Temp"),
            paths: vec![PathBuf::from(r"C:\Temp")],
            size_bytes,
            file_count,
            volume_bytes: Vec::new(),
            scan_note: None,
            top_items: vec![CleanFileSample {
                name: "big.tmp".to_owned(),
                path: PathBuf::from(r"C:\Temp\big.tmp"),
                size_bytes,
                is_dir: false,
            }],
            is_advanced,
            is_recycle_bin: false,
            requires_admin_hint: false,
        }
    }

    #[test]
    fn auto_clean_uses_fresh_recommended_targets_even_after_manual_selection() {
        use std::fs;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("lumina-auto-test-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut categories = Vec::new();
        for id in ["cache", "offline", "admin"] {
            let path = root.join(id);
            fs::write(&path, b"1234").unwrap();
            let mut cat = sample_cat(id, CleanGroup::BrowsersApps, 4, 1, id == "offline");
            cat.requires_admin_hint = id == "admin";
            cat.paths = vec![path];
            categories.push(cat);
        }
        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        tab.selected_ids.insert("offline".into());
        let (tx, rx) = mpsc::channel();
        tx.send(CleanScanReport {
            categories,
            duration_ms: 1,
            ..Default::default()
        })
        .unwrap();
        tab.junk_scan_job = Some(JunkScanJob {
            cancel: Default::default(),
            progress: Default::default(),
            rx,
            purpose: ScanPurpose::AutoClean,
        });
        let ctx = Context::default();
        tab.poll_jobs(&ctx);
        if let Some(job) = tab.clean_job.take() {
            let output = job.rx.recv_timeout(Duration::from_secs(20)).unwrap();
            let freed = match output {
                CleanJobOutput::Detailed(d) => d.summary.freed_bytes,
                CleanJobOutput::OneClick(oc) => oc.execution.summary.freed_bytes,
            };
            assert_eq!(freed, 4);
        } else {
            assert_eq!(
                tab.last_clean_report.as_ref().unwrap().result.freed_bytes,
                4
            );
        }
        assert!(!root.join("cache").exists());
        for id in ["offline", "admin"] {
            assert_eq!(fs::read(root.join(id)).unwrap(), b"1234");
            fs::remove_file(root.join(id)).unwrap();
        }
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn scan_starts_unchecked_and_manual_preserves_temp_selection() {
        let mut admin = sample_cat("win-temp", CleanGroup::WindowsSystem, 90, 3, true);
        admin.requires_admin_hint = true;
        let cats = [
            sample_cat("new-cache", CleanGroup::BrowsersApps, 100, 1, false),
            sample_cat("user-temp", CleanGroup::WindowsSystem, 80, 2, true),
            sample_cat("empty", CleanGroup::WindowsSystem, 0, 0, false),
            admin,
        ];
        let mut tab = CleanerTab::new();
        tab.is_elevated = false;
        let ctx = Context::default();
        for (purpose, mode, expected) in [
            (ScanPurpose::Analyze, AutoSelectMode::Manual, &[][..]),
            (
                ScanPurpose::Analyze,
                AutoSelectMode::TemporaryFiles,
                &["user-temp"][..],
            ),
            (
                ScanPurpose::AfterClean,
                AutoSelectMode::AllAvailable,
                &["user-temp"][..],
            ),
            (
                ScanPurpose::Analyze,
                AutoSelectMode::AllAvailable,
                &["new-cache", "user-temp"][..],
            ),
            (
                ScanPurpose::Analyze,
                AutoSelectMode::Manual,
                &["user-temp"][..],
            ),
        ] {
            if tab.has_scanned_once && mode == AutoSelectMode::Manual {
                tab.selected_ids = HashSet::from(["user-temp".to_owned(), "empty".to_owned()]);
            }
            tab.auto_select_mode = mode;
            let (tx, rx) = mpsc::channel();
            tx.send(CleanScanReport {
                categories: cats.to_vec(),
                duration_ms: 1,
                ..Default::default()
            })
            .unwrap();
            tab.junk_scan_job = Some(JunkScanJob {
                cancel: Default::default(),
                progress: Default::default(),
                rx,
                purpose,
            });
            tab.poll_jobs(&ctx);
            assert_eq!(
                tab.selected_ids,
                expected.iter().map(|id| (*id).to_owned()).collect()
            );
        }
        let mut selected = HashSet::from(["hidden-category".to_owned()]);
        toggle_selection(&mut selected, &cats, false);
        assert_eq!(selection_counts(&cats, &selected, false), (2, 2));
        assert!(!selected.contains("win-temp"));
        toggle_selection(&mut selected, &cats, false);
        assert_eq!(selected, HashSet::from(["hidden-category".to_owned()]));

        tab.is_elevated = true;
        tab.auto_select_mode = AutoSelectMode::TemporaryFiles;
        assert_eq!(
            tab.apply_auto_select_mode(&cats),
            HashSet::from(["user-temp".to_owned(), "win-temp".to_owned()])
        );
    }

    #[test]
    fn cleanup_controls_and_numeric_columns_align_at_supported_window_sizes() {
        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        tab.categories = vec![
            sample_cat("browser-cache", CleanGroup::BrowsersApps, 4096, 38, false),
            sample_cat("app-caches", CleanGroup::BrowsersApps, 16_384, 1200, false),
        ];
        tab.selected_ids.insert("browser-cache".to_owned());
        tab.last_clean_report = Some(CleanReportBanner {
            result: CleanExecutionResult {
                notes: vec!["Fixture report details".to_owned()],
                ..Default::default()
            },
            detailed: None,
            dry_run: true,
            one_click: false,
            cancelled: false,
            expanded: false,
        });
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for (width, height) in [(720.0, 460.0), (900.0, 620.0), (1200.0, 720.0)] {
            let render = |tab: &mut CleanerTab, events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(width, height),
                    )),
                    events,
                    ..Default::default()
                };
                ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        tab.render_ccleaner_view(ui, ctx);
                        assert!(ui.min_rect().width() <= available + 1.0);
                    });
                })
            };
            let output = render(&mut tab, Vec::new());

            let mut labels = std::collections::HashMap::new();
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let bounds = text.galley.rect.translate(text.pos.to_vec2());
                    labels.insert(text.galley.text(), (bounds, shape.clip_rect));
                }
            }
            let rect = |label: &str| {
                labels
                    .get(label)
                    .unwrap_or_else(|| panic!("missing {label} at {width}"))
                    .0
            };
            assert!(rect("Search categories or files").left() < rect("Selection · Manual").left());
            assert!((rect("Analyze").center().y - rect("More").center().y).abs() < 4.0);
            for (first, second) in [
                ("38 files", "1,200 files"),
                ("4.00 KB", "16.0 KB"),
                ("20.0 KB", "16.0 KB"),
            ] {
                let right = rect(first).right();
                let other = rect(second).right();
                assert!(
                    (right - other).abs() <= 1.0,
                    "{first} at {right} and {second} at {other} on {width}"
                );
            }
            let clean = rect("Clean Selected");
            assert!(rect("Dry Run").right() < clean.left());
            assert!(
                clean.bottom() <= height && clean.bottom() <= labels["Clean Selected"].1.bottom()
            );
            assert!(rect("Select all").left() < rect("browser-cache").left() + 5.0);
            assert!(!labels.contains_key("Auto Clean now"));
            assert!(!labels.contains_key("Fixture report details"));
            if width == 720.0 {
                let click = |tab: &mut CleanerTab, pos| {
                    let button = |pressed| egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    };
                    let _ = render(tab, vec![egui::Event::PointerMoved(pos), button(true)]);
                    let _ = render(tab, vec![button(false)]);
                };
                click(&mut tab, rect("Select all").center());
                assert_eq!(tab.selected_ids.len(), 2);
                click(&mut tab, rect("browser-cache").center());
                assert_eq!(tab.selected_ids, HashSet::from(["app-caches".to_owned()]));
                click(&mut tab, rect("Browsers & Apps").center());
                assert_eq!(tab.selected_ids.len(), 2);
                click(&mut tab, rect("Select all").center());
                assert!(tab.selected_ids.is_empty());
            }
        }
    }

    #[test]
    fn daily_clean_waits_for_manual_confirmation() {
        let mut tab = CleanerTab::new();
        assert!(tab.next_auto_clean.is_none());
        tab.next_auto_clean = Some(Instant::now());
        tab.confirming_clean = true;
        let ctx = Context::default();
        tab.poll_jobs(&ctx);
        assert!(tab.junk_scan_job.is_none());
        assert!(tab.next_auto_clean.unwrap() <= Instant::now());
    }

    #[test]
    fn cancelled_auto_scan_never_starts_cleanup() {
        let mut bin = sample_cat("bin", CleanGroup::WindowsSystem, 10, 1, false);
        bin.is_recycle_bin = true;
        assert!(recommended_auto_clean_selection(&[bin]).is_empty());
        let mut tab = CleanerTab::new();
        let (tx, rx) = mpsc::channel();
        tx.send(CleanScanReport {
            categories: vec![sample_cat("cache", CleanGroup::BrowsersApps, 50, 1, false)],
            duration_ms: 1,
            cancelled: true,
            ..Default::default()
        })
        .unwrap();
        tab.junk_scan_job = Some(JunkScanJob {
            cancel: Arc::new(AtomicBool::new(true)),
            progress: Default::default(),
            rx,
            purpose: ScanPurpose::AutoClean,
        });
        tab.poll_jobs(&Context::default());
        assert!(tab.clean_job.is_none() && tab.last_clean_report.is_none());
    }

    #[test]
    fn sort_drives_places_c_first() {
        let mut drives = vec![
            DriveInfo {
                root: r"E:\".into(),
                label: "Data".into(),
                drive_type: "Fixed".into(),
                total_bytes: 1000,
                free_bytes: 500,
                used_bytes: 500,
            },
            DriveInfo {
                root: r"C:\".into(),
                label: "Windows".into(),
                drive_type: "Fixed".into(),
                total_bytes: 1000,
                free_bytes: 200,
                used_bytes: 800,
            },
            DriveInfo {
                root: r"D:\".into(),
                label: "Games".into(),
                drive_type: "Fixed".into(),
                total_bytes: 1000,
                free_bytes: 700,
                used_bytes: 300,
            },
        ];

        sort_drives_c_first(&mut drives);
        assert_eq!(drives[0].root, r"C:\");
        assert_eq!(drives[1].root, r"D:\");
        assert_eq!(drives[2].root, r"E:\");
    }

    #[test]
    fn drive_grid_columns_adapts_cleanly_to_width() {
        assert_eq!(drive_grid_columns(4, 868.0), 4);
        assert_eq!(drive_grid_columns(4, 680.0), 3);
        assert_eq!(drive_grid_columns(4, 480.0), 2);
        assert_eq!(drive_grid_columns(2, 868.0), 2);
        assert_eq!(drive_grid_columns(1, 868.0), 1);
    }

    #[test]
    fn recommended_auto_clean_selection_and_grouping_work_as_expected() {
        let cats = vec![
            sample_cat("user-temp", CleanGroup::WindowsSystem, 500_000, 12, false),
            sample_cat("empty-safe", CleanGroup::WindowsSystem, 0, 0, false),
            sample_cat(
                "browser-cache",
                CleanGroup::BrowsersApps,
                1_500_000,
                88,
                false,
            ),
            sample_cat("dev-caches", CleanGroup::GpuDev, 9_000_000, 500, true),
        ];

        let selected = recommended_auto_clean_selection(&cats);
        assert!(selected.contains("user-temp"));
        assert!(selected.contains("browser-cache"));
        assert!(!selected.contains("empty-safe"));
        assert!(!selected.contains("dev-caches"));

        let (bytes, count, files) = selected_totals(&cats, &selected);
        assert_eq!(bytes, 2_000_000);
        assert_eq!(count, 2);
        assert_eq!(files, 100);

        let grouped = group_categories(cats);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].0, CleanGroup::WindowsSystem);
        assert_eq!(grouped[0].1.len(), 2);
        assert_eq!(grouped[1].0, CleanGroup::BrowsersApps);
        assert_eq!(grouped[1].1.len(), 1);
        assert_eq!(grouped[2].0, CleanGroup::GpuDev);
        assert_eq!(grouped[2].1.len(), 1);
    }

    #[test]
    fn expansion_and_group_collapse_toggles_state_cleanly() {
        let mut expanded = HashSet::new();
        toggle_category_expanded(&mut expanded, "user-temp");
        assert!(expanded.contains("user-temp"));
        toggle_category_expanded(&mut expanded, "user-temp");
        assert!(!expanded.contains("user-temp"));

        let mut collapsed = HashSet::new();
        toggle_group_collapsed(&mut collapsed, CleanGroup::GpuDev);
        assert!(collapsed.contains(&CleanGroup::GpuDev));
        toggle_group_collapsed(&mut collapsed, CleanGroup::GpuDev);
        assert!(!collapsed.contains(&CleanGroup::GpuDev));
    }

    #[test]
    fn format_helpers_produce_clean_ascii_output() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(142_300), "142,300");

        let res = CleanExecutionResult {
            freed_bytes: 2 * 1024 * 1024,
            deleted_files: 1_234,
            deleted_dirs: 12,
            skipped_files: 3,
            duration_ms: 800,
            notes: Vec::new(),
            system_space: None,
        };
        let summary = format_clean_summary(&res, false);
        assert!(summary.is_ascii());
        assert_eq!(summary, "Data removed 2.00 MB | 1,234 files removed | 3 skipped");
    }

    #[test]
    fn storage_estimates_separate_selected_drive_bytes_from_unassigned_totals() {
        let mut browser = sample_cat("browser-cache", CleanGroup::BrowsersApps, 100, 10, false);
        browser.volume_bytes = vec![(r"C:\".into(), 60), (r"D:\".into(), 40)];
        let mut unavailable = sample_cat("delivery", CleanGroup::WindowsSystem, 0, 0, true);
        unavailable.scan_note = Some("Windows did not report a size".into());
        let recycle = sample_cat("recycle-bin", CleanGroup::WindowsSystem, 300, 10, true);
        let (drives, unassigned) = cleaner::volume_estimates([&browser, &unavailable, &recycle]);
        assert_eq!(drives.get(r"C:\"), Some(&60));
        assert_eq!(drives.get(r"D:\"), Some(&40));
        assert_eq!(unassigned, 300);
        assert_eq!(cleaner::volume_estimates([&browser]).1, 0);
        assert!(category_matches(&unavailable, "", true));
        assert!(!selectable_category(&unavailable, true));
    }

    #[test]
    fn deep_cleanup_keeps_its_scope_when_search_changes() {
        let cats = vec![
            sample_cat("user-temp", CleanGroup::WindowsSystem, 25, 1, false),
            sample_cat("deep-video", CleanGroup::BrowsersApps, 100, 1, true),
            sample_cat("dev-caches", CleanGroup::GpuDev, 200, 1, true),
        ];
        let mut tab = CleanerTab::new();
        tab.selected_ids = cats.iter().map(|category| category.id.clone()).collect();
        tab.confirming_clean = true;
        tab.open_deep_clean();
        assert!(!tab.confirming_clean);
        assert_eq!(tab.selected_ids_in_scope(), HashSet::from(["deep-video".into(), "dev-caches".into()]));
        assert_eq!(filter_categories(&cats, tab.cleanup_scope, "user-temp", false).len(), 0);
        assert_eq!(filter_categories(&cats, tab.cleanup_scope, "video", false).len(), 1);
        assert_eq!(filter_categories(&cats, tab.cleanup_scope, "", false).len(), 2);
        tab.open_all_categories();
        assert_eq!(tab.selected_ids_in_scope().len(), 3);
    }

    #[test]
    fn filter_hide_empty_group_toggle_and_rescan_preservation_work() {
        let cats = vec![
            sample_cat("user-temp", CleanGroup::WindowsSystem, 500_000, 12, false),
            sample_cat("empty-safe", CleanGroup::WindowsSystem, 0, 0, false),
            sample_cat(
                "browser-cache",
                CleanGroup::BrowsersApps,
                1_500_000,
                88,
                false,
            ),
            sample_cat("dev-caches", CleanGroup::GpuDev, 9_000_000, 500, true),
        ];

        // Hide empty removes 0 B categories
        let non_empty = filter_categories(&cats, CleanupScope::All, "", true);
        assert_eq!(non_empty.len(), 3);
        assert!(!non_empty.iter().any(|c| c.id == "empty-safe"));

        // Text filter matches category name or preview item filename
        let by_name = filter_categories(&cats, CleanupScope::All, "browser", false);
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].id, "browser-cache");
        let by_sample = filter_categories(&cats, CleanupScope::All, "big.tmp", true);
        assert_eq!(by_sample.len(), 3);
        assert_eq!(filter_categories(&cats, CleanupScope::All, r"c:\temp", true).len(), 3);

        // Preserve user's intentional advanced selection across rescans while dropping emptied items
        let mut prev = HashSet::from([
            "user-temp".to_owned(),
            "dev-caches".to_owned(),
            "empty-safe".to_owned(),
        ]);
        let preserved = preserve_selection_after_rescan(&prev, &cats);
        assert!(preserved.contains("user-temp"));
        assert!(preserved.contains("dev-caches"));
        assert!(!preserved.contains("empty-safe"));

        // Group selection toggle
        let win_group: Vec<CleanCategory> = cats
            .iter()
            .filter(|c| c.group == CleanGroup::WindowsSystem)
            .cloned()
            .collect();
        prev.clear();
        toggle_selection(&mut prev, &win_group, false);
        assert!(prev.contains("user-temp"));
        assert!(!prev.contains("empty-safe"));
        toggle_selection(&mut prev, &win_group, false);
        assert!(!prev.contains("user-temp"));
        assert!(!prev.contains("empty-safe"));
    }

    #[test]
    fn drive_usage_color_follows_thresholds() {
        assert_eq!(theme::drive_usage_color(55.0), theme::CLEANER_ACCENT_LIGHT);
        assert_eq!(theme::drive_usage_color(75.0), theme::ACCENT);
        assert_eq!(theme::drive_usage_color(92.0), theme::MUTED_FG);
    }

    #[test]
    fn one_click_clean_bar_and_safety_tier_filtering_work() {
        let mut recycle = sample_cat("recycle-bin", CleanGroup::WindowsSystem, 8_192, 12, true);
        recycle.is_recycle_bin = true;
        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        tab.categories = vec![
            sample_cat("browser-cache", CleanGroup::BrowsersApps, 4_096, 20, false),
            sample_cat("dev-cargo", CleanGroup::GpuDev, 16_384, 80, true),
            recycle,
        ];
        tab.ensure_tier_cache();
        assert_eq!(tab.cached_tier_totals.safe_bytes, 4_096);
        assert_eq!(tab.cached_tier_totals.moderate_bytes, 16_384);
        assert_eq!(tab.cached_tier_totals.caution_bytes, 8_192);
        assert_eq!(tab.cached_tier_totals.recycle_bin_bytes, 8_192);

        // Default One-Click Clean All includes only Safe tier
        assert_eq!(tab.one_click_estimated_bytes(), (4_096, 1));
        tab.one_click_include_moderate = true;
        assert_eq!(tab.one_click_estimated_bytes(), (20_480, 2));
        tab.one_click_include_recycle_bin = true;
        assert_eq!(tab.one_click_estimated_bytes(), (28_672, 3));

        // Safety tier filter narrows cached_filtered_indices
        tab.safety_tier_filter = Some(CleanSafetyTier::Safe);
        tab.ensure_filter_cache();
        assert_eq!(tab.cached_filtered_indices.len(), 1);
        assert_eq!(
            tab.categories[tab.cached_filtered_indices[0]].id,
            "browser-cache"
        );

        tab.safety_tier_filter = Some(CleanSafetyTier::Moderate);
        tab.ensure_filter_cache();
        assert_eq!(tab.cached_filtered_indices.len(), 1);
        assert_eq!(tab.categories[tab.cached_filtered_indices[0]].id, "dev-cargo");

        tab.safety_tier_filter = None;
        tab.ensure_filter_cache();
        assert_eq!(tab.cached_filtered_indices.len(), 3);
    }

    #[test]
    fn detailed_post_clean_report_and_category_target_breakdown_render_cleanly() {
        use crate::types::{CategoryCleanReport, CleanTargetDetail, SkippedItemDetail};

        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        tab.categories = vec![sample_cat(
            "browser-cache",
            CleanGroup::BrowsersApps,
            20_480,
            45,
            false,
        )];
        tab.category_details.insert(
            "browser-cache".to_owned(),
            CleanCategoryDetails {
                category_id: "browser-cache".to_owned(),
                safety_tier: CleanSafetyTier::Safe,
                targets: vec![CleanTargetDetail {
                    label: "Chrome · Default · Cache".to_owned(),
                    path: PathBuf::from(r"C:\Users\Demo\Chrome\Cache"),
                    size_bytes: 20_480,
                    file_count: 45,
                    is_dir: true,
                    note: None,
                }],
                scan_duration_ms: 14,
                recommended_one_click: true,
                risk_note: None,
            },
        );
        tab.expanded_categories.insert("browser-cache".to_owned());
        tab.last_clean_report = Some(CleanReportBanner {
            result: CleanExecutionResult {
                freed_bytes: 16_384,
                deleted_files: 40,
                deleted_dirs: 2,
                skipped_files: 1,
                duration_ms: 120,
                notes: Vec::new(),
                system_space: None,
            },
            detailed: Some(DetailedCleanResult {
                summary: CleanExecutionResult {
                    freed_bytes: 16_384,
                    deleted_files: 40,
                    deleted_dirs: 2,
                    skipped_files: 1,
                    duration_ms: 120,
                    notes: Vec::new(),
                    system_space: None,
                },
                categories: vec![CategoryCleanReport {
                    id: "browser-cache".to_owned(),
                    name: "Browser Caches".to_owned(),
                    group: CleanGroup::BrowsersApps,
                    safety_tier: CleanSafetyTier::Safe,
                    freed_bytes: 16_384,
                    deleted_files: 40,
                    deleted_dirs: 2,
                    skipped_files: 1,
                    skipped_items: vec![SkippedItemDetail {
                        path: PathBuf::from(r"C:\Users\Demo\Chrome\Cache\index.lock"),
                        reason: SkippedItemReason::InUseLocked,
                        detail: "File is open in chrome.exe".to_owned(),
                    }],
                    duration_ms: 110,
                    status: CategoryCleanStatus::PartiallyCleaned,
                    note: None,
                }],
                dry_run: false,
                cancelled: false,
                total_categories_attempted: 1,
                categories_cleaned: 1,
                categories_with_skips: 1,
            }),
            dry_run: false,
            one_click: true,
            cancelled: false,
            expanded: true,
        });

        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for (width, height) in [(720.0, 680.0), (960.0, 720.0)] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(width, height),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        tab.render_ccleaner_view(ui, ctx);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "detailed cleaner overflowed at {width}"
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
                texts.iter().any(|t| t.contains("One-Click Clean All")),
                "missing One-Click button at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("One-Click Clean complete")),
                "missing One-Click report heading at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("Browser Caches")),
                "missing per-category breakdown row at {width}"
            );
            assert!(
                texts
                    .iter()
                    .any(|t| t.contains("Chrome · Default · Cache")),
                "missing expanded target detail at {width}"
            );
        }
    }

    #[test]
    fn category_drill_down_and_advisory_hogs_render_without_overflow() {
        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        let mut cat = sample_cat("browser-cache", CleanGroup::BrowsersApps, 20_480, 45, false);
        cat.name = "Browser Caches".to_owned();
        tab.categories = vec![cat];
        tab.expanded_categories.insert("browser-cache".to_owned());
        tab.inspected_items.insert(
            "browser-cache".to_owned(),
            CategoryItemInspection {
                category_id: "browser-cache".to_owned(),
                category_name: "Browser Caches".to_owned(),
                items: vec![
                    CategoryItemDetail {
                        name: "f_0001a2_large_cache_blob.bin".to_owned(),
                        path: PathBuf::from(r"C:\Users\Demo\Chrome\Cache\f_0001a2_large_cache_blob.bin"),
                        size_bytes: 12_288,
                        allocated_bytes: 16_384,
                        file_count: 1,
                        is_dir: false,
                        modified_unix: 1_700_000_000,
                        age_days: 14,
                        safety_note: Some("Safe to delete; rebuilt automatically".to_owned()),
                    },
                    CategoryItemDetail {
                        name: "ShaderCache".to_owned(),
                        path: PathBuf::from(r"C:\Users\Demo\Chrome\Cache\ShaderCache"),
                        size_bytes: 8_192,
                        allocated_bytes: 8_192,
                        file_count: 12,
                        is_dir: true,
                        modified_unix: 1_695_000_000,
                        age_days: 45,
                        safety_note: None,
                    },
                ],
                total_items: 2,
                total_bytes: 20_480,
                total_allocated_bytes: 24_576,
                truncated: false,
                cancelled: false,
                duration_ms: 9,
                note: None,
            },
        );
        tab.advisory_hogs = vec![
            AdvisorySpaceHog {
                kind: AdvisoryHogKind::WindowsSystemFile,
                name: "hiberfil.sys".to_owned(),
                path: PathBuf::from(r"C:\hiberfil.sys"),
                size_bytes: 12 * 1024 * 1024 * 1024,
                is_dir: false,
                guidance: "Windows hibernation file. Disable via `powercfg /h off` in an elevated prompt if unused.".to_owned(),
            },
            AdvisorySpaceHog {
                kind: AdvisoryHogKind::WslVirtualDisk,
                name: "ext4.vhdx (Ubuntu)".to_owned(),
                path: PathBuf::from(r"C:\Users\Demo\AppData\Local\Packages\Ubuntu\LocalState\ext4.vhdx"),
                size_bytes: 18 * 1024 * 1024 * 1024,
                is_dir: false,
                guidance: "WSL2 virtual disk. Compact with `wsl --shutdown` and `Optimize-VHD`.".to_owned(),
            },
        ];
        tab.advisory_expanded = true;

        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for (width, height) in [(720.0, 720.0), (960.0, 760.0)] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(width, height),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        tab.render_ccleaner_view(ui, ctx);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "drill-down/advisory cleaner overflowed at {width}"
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
                texts.iter().any(|t| t.contains("Deep Advisory Space Hogs")),
                "missing Deep Advisory banner at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("hiberfil.sys")),
                "missing advisory hog entry at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("Complete item breakdown")),
                "missing complete item breakdown heading at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("f_0001a2_large_cache_blob.bin")),
                "missing inspected item row at {width}"
            );
        }
    }

    #[test]
    fn active_relaunch_tab_and_open_project_purge_preserve_exact_subview() {
        let mut tab = CleanerTab::new();
        assert_eq!(tab.active_relaunch_tab(), "clean");

        tab.open_project_purge();
        assert!(tab.project_purge_open && !tab.system_cleanup_open);
        assert_eq!(tab.active_relaunch_tab(), "project-purge");

        tab.open_system_cleanup();
        assert!(tab.system_cleanup_open && !tab.project_purge_open);
        assert_eq!(tab.active_relaunch_tab(), "system-cleanup");

        tab.set_view(CleanerSubView::DiskExplorer);
        assert_eq!(tab.active_relaunch_tab(), "analyze");
        tab.choosing_drive = false;
        tab.wiztree.set_default_target(PathBuf::from(r"D:\Work"));
        assert_eq!(tab.active_relaunch_tab(), r"analyze:D:\Work");
    }

    #[test]
    fn preserve_selection_drops_unavailable_categories_with_scan_note() {
        let mut unavailable = sample_cat("win-temp", CleanGroup::WindowsSystem, 1024, 2, true);
        unavailable.scan_note = Some("Requires Administrator privileges to inspect.".into());
        let ok = sample_cat("browser-cache", CleanGroup::BrowsersApps, 2048, 4, false);
        let prev: HashSet<String> = ["win-temp".into(), "browser-cache".into()]
            .into_iter()
            .collect();
        let kept = preserve_selection_after_rescan(&prev, &[unavailable, ok]);
        assert_eq!(kept.len(), 1);
        assert!(kept.contains("browser-cache"));
    }

    #[test]
    fn cached_one_click_estimate_tracks_unscoped_moderate_and_recycle_totals() {
        let mut tab = CleanerTab::new();
        tab.has_scanned_once = true;
        tab.is_elevated = true;
        let safe = sample_cat("browser-cache", CleanGroup::BrowsersApps, 1_000, 2, false);
        let moderate = sample_cat("dev-cargo", CleanGroup::GpuDev, 5_000, 10, true);
        let mut bin = sample_cat("recycle-bin", CleanGroup::WindowsSystem, 2_000, 3, true);
        bin.is_recycle_bin = true;
        tab.categories = vec![safe, moderate, bin];
        tab.categories_generation = 1;

        assert_eq!(tab.ensure_one_click_cache(), (1_000, 1, 5_000, 2_000));
        tab.one_click_include_moderate = true;
        assert_eq!(tab.ensure_one_click_cache(), (6_000, 2, 5_000, 2_000));
        tab.one_click_include_recycle_bin = true;
        assert_eq!(tab.ensure_one_click_cache(), (8_000, 3, 5_000, 2_000));
    }
}
