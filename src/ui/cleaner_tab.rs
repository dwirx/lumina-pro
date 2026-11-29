use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, Context, CursorIcon, FontId, Frame, Layout, Margin, Pos2, RichText,
    Rounding, ScrollArea, Sense, Stroke, TextEdit, Ui, Vec2, ViewportCommand,
};

use crate::cleaner;
use crate::types::{
    format_bytes, CleanCategory, CleanExecutionResult, CleanGroup, CleanerError, DriveInfo,
};
use crate::ui::theme::{self, ActionStyle};
use crate::ui::treemap::is_safe_to_recycle;
use crate::ui::wiztree_view::{render_wiztree_view, WizTreeFeedback, WizTreeViewState};

// ---------------------------------------------------------------------------
// Public Types
// ---------------------------------------------------------------------------

pub enum CleanerFeedback {
    Info(String),
    Success(String),
    Error(String),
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
    rx: Receiver<(Vec<CleanCategory>, u64)>,
    purpose: ScanPurpose,
}

struct CleanRunJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<CleanExecutionResult>,
    dry_run: bool,
}

struct CleanReportBanner {
    result: CleanExecutionResult,
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoSelectMode {
    Safe,
    SafeAndTemp,
    Deep,
    Manual,
}

impl AutoSelectMode {
    const ALL: [(Self, &str, &str); 4] = [
        (Self::Safe, "Safe", "Auto-select recommended Safe rebuildable caches after each scan"),
        (Self::SafeAndTemp, "Safe+Temp", "Auto-select Safe caches plus User & Windows Temp folders after each scan"),
        (Self::Deep, "Deep", "Auto-select all eligible non-empty categories for maximum C: drive cleanup"),
        (Self::Manual, "Manual", "Keep your custom manual selection across rescans"),
    ];
}

// ---------------------------------------------------------------------------
// Disk & Cleaner Tab State (CCleaner+ & Embedded WizTree Analyzer)
// ---------------------------------------------------------------------------

pub struct CleanerTab {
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
    has_scanned_once: bool,
    last_scan_ms: Option<u64>,
    selected_ids: HashSet<String>,
    expanded_categories: HashSet<String>,
    collapsed_groups: HashSet<CleanGroup>,
    category_filter: String,
    hide_empty: bool,
    junk_scan_job: Option<JunkScanJob>,
    clean_job: Option<CleanRunJob>,
    next_auto_clean: Option<Instant>,
    confirming_clean: bool,
    confirm_single_clean_id: Option<String>,
    last_clean_report: Option<CleanReportBanner>,

    // WizTree Pro Analyzer
    pending_initial_scan: Option<PathBuf>,
    choosing_drive: bool,
    chosen_root: Option<PathBuf>,
    wiztree: WizTreeViewState,
}

impl CleanerTab {
    pub fn new() -> Self {
        Self {
            initialized: false,
            clean_opened: false,
            analysis_opened: false,
            is_elevated: cleaner::is_elevated(),
            sub_view: CleanerSubView::JunkCleaner,
            auto_select_mode: AutoSelectMode::Safe,
            drives: Vec::new(),
            drive_job: None,
            categories: Vec::new(),
            has_scanned_once: false,
            last_scan_ms: None,
            selected_ids: HashSet::new(),
            expanded_categories: HashSet::new(),
            collapsed_groups: HashSet::new(),
            category_filter: String::new(),
            hide_empty: false,
            junk_scan_job: None,
            clean_job: None,
            next_auto_clean: None,
            confirming_clean: false,
            confirm_single_clean_id: None,
            last_clean_report: None,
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

    pub fn view(&self) -> CleanerSubView {
        self.sub_view
    }

    pub fn is_busy(&self) -> bool {
        self.drive_job.is_some()
            || self.junk_scan_job.is_some()
            || self.clean_job.is_some()
            || self.wiztree.is_scanning()
    }

    fn ensure_initialized(&mut self, ctx: &Context) {
        if !self.initialized {
            self.initialized = true;
            self.start_drive_refresh(ctx);
        }
        match self.sub_view {
            CleanerSubView::JunkCleaner if !self.clean_opened => {
                self.clean_opened = true;
                self.start_junk_scan(ctx);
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
            CleanerSubView::JunkCleaner => {
                if self.clean_job.is_none() && self.junk_scan_job.is_none() {
                    self.start_junk_scan(ctx);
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
        if let Some(prev) = self.junk_scan_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("junk-scan-worker".to_owned())
            .spawn(move || {
                let started = Instant::now();
                let cats = cleaner::scan_clean_categories(Some(worker_cancel.as_ref()));
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let _ = tx.send((cats, elapsed_ms));
                repaint_ctx.request_repaint();
            });

        self.junk_scan_job = Some(JunkScanJob {
            cancel,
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
        if self.clean_job.is_some() || selected_ids.is_empty() {
            return None;
        }
        self.confirming_clean = false;
        self.confirm_single_clean_id = None;

        let categories = self.categories.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        let _ = thread::Builder::new()
            .name("junk-clean-worker".to_owned())
            .spawn(move || {
                let result = cleaner::clean_categories(
                    &categories,
                    &selected_ids,
                    dry_run,
                    Some(worker_cancel.as_ref()),
                );
                if !dry_run {
                    crate::backend::activity::CLEANED_BYTES
                        .fetch_add(result.freed_bytes, std::sync::atomic::Ordering::Relaxed);
                }
                let _ = tx.send(result);
                repaint_ctx.request_repaint();
            });

        self.clean_job = Some(CleanRunJob {
            cancel,
            rx,
            dry_run,
        });
        Some(CleanerFeedback::Info(if dry_run {
            "Simulating dry-run cleanup (no files will be deleted)...".to_owned()
        } else {
            "Cleaning selected categories safely...".to_owned()
        }))
    }

    fn start_clean_selected(&mut self, ctx: &Context, dry_run: bool) -> Option<CleanerFeedback> {
        let selected_ids: Vec<String> = self.selected_ids.iter().cloned().collect();
        self.start_clean_ids(ctx, selected_ids, dry_run)
    }

    fn trigger_relaunch_as_admin(&self, ctx: &Context) -> CleanerFeedback {
        let tab = match self.sub_view {
            CleanerSubView::JunkCleaner => "cleaner",
            CleanerSubView::DiskExplorer => "wiztree",
        };
        match cleaner::relaunch_as_admin_for_tab(Some(tab)) {
            Ok(()) => {
                ctx.send_viewport_cmd(ViewportCommand::Close);
                CleanerFeedback::Success("Launching elevated Lumina Pro...".to_owned())
            }
            Err(CleanerError::Cancelled) => {
                CleanerFeedback::Info("Administrator elevation cancelled".to_owned())
            }
            Err(err) => CleanerFeedback::Error(format!("Admin elevation failed: {err}")),
        }
    }

    fn apply_auto_select_mode(&self, cats: &[CleanCategory]) -> HashSet<String> {
        match self.auto_select_mode {
            AutoSelectMode::Safe => default_safe_selection(cats),
            AutoSelectMode::SafeAndTemp => {
                let mut ids = default_safe_selection(cats);
                for c in cats {
                    if matches!(c.id.as_str(), "aged-user-temp" | "user-temp" | "win-temp")
                        && (c.size_bytes > 0 || c.file_count > 0)
                        && (!c.requires_admin_hint || self.is_elevated)
                    {
                        ids.insert(c.id.clone());
                    }
                }
                ids
            }
            AutoSelectMode::Deep => cats
                .iter()
                .filter(|c| {
                    (c.size_bytes > 0 || c.file_count > 0)
                        && (!c.requires_admin_hint || self.is_elevated)
                })
                .map(|c| c.id.clone())
                .collect(),
            AutoSelectMode::Manual => preserve_selection_after_rescan(&self.selected_ids, cats),
        }
    }

    /// Polls all background workers non-blockingly and returns any user-facing status toast.
    pub fn poll_jobs(&mut self, ctx: &Context) -> Option<CleanerFeedback> {
        let mut feedback: Option<CleanerFeedback> = None;

        if let Some(next) = self.next_auto_clean {
            let remaining = next.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if self.clean_job.is_none()
                    && self.junk_scan_job.is_none()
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
                Ok((mut cats, elapsed_ms)) => {
                    let was_cancelled = job.cancel.load(Ordering::Relaxed);
                    let purpose = job.purpose;
                    self.junk_scan_job = None;
                    if !was_cancelled {
                        cats.sort_by(|a, b| {
                            a.is_advanced
                                .cmp(&b.is_advanced)
                                .then_with(|| b.size_bytes.cmp(&a.size_bytes))
                                .then_with(|| a.name.cmp(&b.name))
                        });
                        if self.has_scanned_once {
                            self.selected_ids = match self.auto_select_mode {
                                AutoSelectMode::Manual | AutoSelectMode::Safe => {
                                    preserve_selection_after_rescan(&self.selected_ids, &cats)
                                }
                                AutoSelectMode::SafeAndTemp | AutoSelectMode::Deep => {
                                    self.apply_auto_select_mode(&cats)
                                }
                            };
                        } else {
                            self.selected_ids = self.apply_auto_select_mode(&cats);
                            self.has_scanned_once = true;
                        }
                        self.last_scan_ms = Some(elapsed_ms);
                        let reclaimable: u64 = cats.iter().map(|c| c.size_bytes).sum();
                        self.categories = cats;
                        if purpose == ScanPurpose::AutoClean {
                            let ids: Vec<_> = default_safe_selection(&self.categories)
                                .into_iter()
                                .collect();
                            if ids.is_empty() {
                                self.last_clean_report = Some(CleanReportBanner {
                                    result: CleanExecutionResult {
                                        notes: vec!["No recommended caches were found.".into()],
                                        ..Default::default()
                                    },
                                    dry_run: false,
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

        // 3. Cleanup execution (real or dry-run)
        if let Some(job) = &self.clean_job {
            match job.rx.try_recv() {
                Ok(result) => {
                    let was_dry_run = job.dry_run;
                    let cancelled = job.cancel.load(Ordering::Relaxed);
                    self.clean_job = None;
                    let summary = format_clean_summary(&result, was_dry_run);
                    self.last_clean_report = Some(CleanReportBanner {
                        result,
                        dry_run: was_dry_run,
                    });
                    feedback = Some(if cancelled {
                        CleanerFeedback::Info(format!("Stopped · {summary}"))
                    } else if was_dry_run {
                        CleanerFeedback::Info(summary)
                    } else {
                        CleanerFeedback::Success(summary)
                    });
                    if !was_dry_run {
                        self.start_drive_refresh(ctx);
                        self.start_junk_scan_internal(ctx, ScanPurpose::AfterClean);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.clean_job = None;
                    feedback = Some(CleanerFeedback::Error("Cleanup stopped before a final report was available. Scan again to refresh the estimates.".into()));
                }
            }
        }

        // 4. WizTree background scan poll (so scans finish cleanly even on Quick Cleaner sub-tab)
        if let Some(wt_fb) = self.wiztree.poll_scan(ctx) {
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
        let mut feedback = None;

        if self.sub_view == CleanerSubView::DiskExplorer && self.choosing_drive {
            return self.drive_landing(ui, ctx).or(feedback);
        }

        // 1. Compact Top Status Bar with Admin / MFT Turbo Badge or Relaunch Button
        if let Some(fb) = self.render_admin_status_bar(ui, ctx) {
            feedback = Some(fb);
        }
        ui.add_space(6.0);

        // 2. Compact Responsive 2-4 Column Drive Cards Strip
        if self.sub_view == CleanerSubView::DiskExplorer {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.wiztree.is_scanning(), egui::Button::new("All drives"))
                    .clicked()
                {
                    self.choosing_drive = true;
                    self.start_drive_refresh(ctx);
                }
                ui.label(self.wiztree.target_root().display().to_string());
            });
            ui.add_space(7.0);
        }

        let sub_fb = match self.sub_view {
            CleanerSubView::JunkCleaner => self.render_ccleaner_view(ui, ctx),
            CleanerSubView::DiskExplorer => {
                let outcome = render_wiztree_view(ui, ctx, &mut self.wiztree);
                if outcome.drives_changed {
                    self.start_drive_refresh(ctx);
                }
                if outcome.relaunch_as_admin {
                    Some(self.trigger_relaunch_as_admin(ctx))
                } else {
                    outcome.feedback.map(map_wiztree_feedback)
                }
            }
        };
        if sub_fb.is_some() {
            feedback = sub_fb;
        }

        feedback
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
            let drives_summary = if self.sub_view == CleanerSubView::JunkCleaner {
                "Rebuildable caches are preselected. Review opt-in items before cleanup.".to_owned()
            } else if self.drives.is_empty() {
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

    fn render_ccleaner_view(&mut self, ui: &mut Ui, ctx: &Context) -> Option<CleanerFeedback> {
        let mut feedback: Option<CleanerFeedback> = None;
        let is_scanning = self.junk_scan_job.is_some();
        let is_cleaning = self.clean_job.is_some();
        let busy = is_scanning || is_cleaning;

        let total_reclaimable: u64 = self.categories.iter().map(|c| c.size_bytes).sum();
        let (selected_bytes, selected_count) =
            selected_totals(&self.categories, &self.selected_ids);
        let admin_reclaimable: u64 = self
            .categories
            .iter()
            .filter(|c| c.requires_admin_hint)
            .map(|c| c.size_bytes)
            .sum();

        let mut relaunch_requested = false;
        let mut single_clean_id: Option<String> = None;
        let mut recycle_sample_path: Option<PathBuf> = None;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(12.0, 10.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.heading("Cache cleanup");
                    ui.label(RichText::new(format!("{} supported cache locations", cleaner::supported_cache_locations())).color(theme::TEXT_SECONDARY));
                    if ui.button("Delivery Optimization…").on_hover_text("Open Windows Disk Cleanup and select Delivery Optimization Files").clicked() {
                        feedback = Some(match cleaner::open_delivery_cleanup() {
                            Ok(()) => CleanerFeedback::Info("In Windows Disk Cleanup, select Delivery Optimization Files and review the other selections.".into()),
                            Err(error) => CleanerFeedback::Error(error.to_string()),
                        });
                    }
                });
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    let can_auto = !is_cleaning && self.junk_scan_job.as_ref().is_none_or(|job|
                        job.purpose == ScanPurpose::Analyze && !job.cancel.load(Ordering::Relaxed));
                    if ui.add_enabled(can_auto && !self.confirming_clean && self.confirm_single_clean_id.is_none(),
                        egui::Button::new(RichText::new("Auto Clean now").strong()))
                        .on_hover_text("Analyze and clean recommended items, including eligible old .tmp files.").clicked() {
                        if let Some(job) = &mut self.junk_scan_job {
                            job.purpose = ScanPurpose::AutoClean;
                        } else {
                            self.start_junk_scan_internal(ctx, ScanPurpose::AutoClean);
                        }
                    }
                    let mut daily = self.next_auto_clean.is_some();
                    if ui.checkbox(&mut daily, "Every 24 hours while Lumina is open").changed() {
                        self.next_auto_clean = daily.then(|| Instant::now() + AUTO_INTERVAL);
                        ctx.request_repaint();
                    }
                });
                let eligible: u64 = self.categories.iter().filter(|cat| bulk_selectable(cat)).map(|cat| cat.size_bytes).sum();
                let hint = if self.has_scanned_once {
                    format!("Recommended caches: {} detected. Offline downloads, system cleanup and the Recycle Bin require manual review.", format_bytes(eligible))
                } else {
                    "Auto Clean checks rebuildable caches and local .tmp files last modified at least 7 days ago.".into()
                };
                ui.small(hint);
                if self.has_scanned_once {
                    let available = self.categories.iter().filter(|cat| bulk_selectable(cat) && (cat.size_bytes > 0 || cat.file_count > 0));
                    let highest = available.clone().next();
                    let label = highest.map_or_else(|| "No recommended items".to_owned(), |cat| {
                        format!("Largest recommendation: {} ({})", cat.name, format_bytes(cat.size_bytes))
                    });
                    ui.collapsing(label, |ui| {
                        let mut found = false;
                        for cat in available {
                            found = true;
                            ui.horizontal_wrapped(|ui| {
                                ui.strong(&cat.name).on_hover_text(&cat.description);
                                ui.label(format!("{} · {} files", format_bytes(cat.size_bytes), format_count(cat.file_count)));
                            });
                        }
                        if !found { ui.label("No recommended items found in the latest scan."); }
                    });

                    // Drive C: Storage Impact & Per-Group Breakdown Strip
                    let c_drive = self
                        .drives
                        .iter()
                        .find(|d| d.root.to_ascii_uppercase().starts_with('C'))
                        .or_else(|| self.drives.first());
                    let sys_bytes: u64 = self
                        .categories
                        .iter()
                        .filter(|c| c.group == CleanGroup::WindowsSystem)
                        .map(|c| c.size_bytes)
                        .sum();
                    let apps_bytes: u64 = self
                        .categories
                        .iter()
                        .filter(|c| c.group == CleanGroup::BrowsersApps)
                        .map(|c| c.size_bytes)
                        .sum();
                    let dev_bytes: u64 = self
                        .categories
                        .iter()
                        .filter(|c| c.group == CleanGroup::GpuDev)
                        .map(|c| c.size_bytes)
                        .sum();

                    ui.add_space(4.0);
                    Frame::none()
                        .fill(theme::SURFACE_ALT)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
                            ui.horizontal_wrapped(|ui| {
                                if let Some(d) = c_drive {
                                    let projected = d.free_bytes.saturating_add(selected_bytes);
                                    ui.label(
                                        RichText::new(format!(
                                            "{} Free: {}",
                                            d.root.trim_end_matches('\\'),
                                            format_bytes(d.free_bytes)
                                        ))
                                        .size(12.0)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                    );
                                    if selected_bytes > 0 {
                                        ui.label(
                                            RichText::new(format!(
                                                "→ {} (+{})",
                                                format_bytes(projected),
                                                format_bytes(selected_bytes)
                                            ))
                                            .size(12.0)
                                            .strong()
                                            .color(theme::CLEANER_ACCENT_LIGHT),
                                        );
                                    }
                                    ui.label(RichText::new("|").color(theme::BORDER));
                                }
                                ui.label(
                                    RichText::new(format!(
                                        "System: {}  ·  Browsers & Apps: {}  ·  GPU & Dev: {}",
                                        format_bytes(sys_bytes),
                                        format_bytes(apps_bytes),
                                        format_bytes(dev_bytes),
                                    ))
                                    .size(11.0)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            });

                            // Visual 3-segment Drive C: Storage Gauge (Used / Reclaimable Selected / Free)
                            if let Some(d) = c_drive.filter(|d| d.total_bytes > 0) {
                                let bar_w = ui.available_width().max(80.0);
                                let (bar_rect, _) =
                                    ui.allocate_exact_size(Vec2::new(bar_w, 7.0), Sense::hover());
                                let p = ui.painter();
                                p.rect_filled(bar_rect, Rounding::same(3.5), theme::TRACK_BG);

                                let used_bytes = d.total_bytes.saturating_sub(d.free_bytes);
                                let used_frac =
                                    (used_bytes as f32 / d.total_bytes as f32).clamp(0.0, 1.0);
                                let sel_frac = (selected_bytes.min(used_bytes) as f32
                                    / d.total_bytes as f32)
                                    .clamp(0.0, used_frac);
                                let remaining_used_frac = (used_frac - sel_frac).max(0.0);

                                let used_color = theme::drive_usage_color(used_frac);
                                if remaining_used_frac > 0.0 {
                                    let mut r = bar_rect;
                                    r.max.x = r.left() + bar_rect.width() * remaining_used_frac;
                                    p.rect_filled(r, Rounding::same(3.5), used_color);
                                }
                                if sel_frac > 0.0 {
                                    let mut r = bar_rect;
                                    r.min.x = bar_rect.left()
                                        + bar_rect.width() * remaining_used_frac;
                                    r.max.x = (bar_rect.left() + bar_rect.width() * used_frac)
                                        .max(r.min.x + 3.0)
                                        .min(bar_rect.right());
                                    p.rect_filled(
                                        r,
                                        Rounding::same(3.5),
                                        theme::CLEANER_ACCENT_LIGHT,
                                    );
                                }
                            }
                        });
                }
                ui.separator();
                // Top action toolbar
                ui.horizontal(|ui| {
                    if is_scanning {
                        if theme::action_button(
                            ui,
                            "Cancel Analyze",
                            Vec2::new(108.0, 26.0),
                            ActionStyle::AmberSubtle,
                            true,
                        )
                        .clicked()
                        {
                            if let Some(job) = &self.junk_scan_job {
                                job.cancel.store(true, Ordering::Relaxed);
                            }
                        }
                    } else if theme::action_button(
                        ui,
                        "Analyze / Scan Junk",
                        Vec2::new(134.0, 26.0),
                        ActionStyle::EmeraldSubtle,
                        !is_cleaning,
                    )
                    .clicked()
                    {
                        self.start_junk_scan(ctx);
                        feedback = Some(CleanerFeedback::Info(
                            "Analyzing Windows, browser, app & developer caches...".to_owned(),
                        ));
                    }

                    ui.add_space(6.0);
                    let status_summary = if is_scanning {
                        "Scanning caches & collecting largest file previews...".to_owned()
                    } else if let Some(ms) = self.last_scan_ms {
                        format!("{} reclaimable ({} ms)", format_bytes(total_reclaimable), ms)
                    } else {
                        format!("{} reclaimable", format_bytes(total_reclaimable))
                    };
                    ui.label(
                        RichText::new(status_summary)
                            .size(12.5)
                            .strong()
                            .color(if total_reclaimable > 0 {
                                theme::CLEANER_ACCENT_LIGHT
                            } else {
                                theme::TEXT_SECONDARY
                            }),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // 1-Click Clean Selected button (immediate clean without 2-step confirmation)
                        let can_quick_clean = !busy && selected_count > 0 && selected_bytes > 0;
                        let quick_clean_label = if selected_bytes > 0 {
                            format!("1-Click Clean ({})", format_bytes(selected_bytes))
                        } else {
                            "1-Click Clean".to_owned()
                        };
                        if theme::action_button(
                            ui,
                            &quick_clean_label,
                            Vec2::new(146.0, 26.0),
                            ActionStyle::EmeraldSolid,
                            can_quick_clean,
                        )
                        .on_hover_text(
                            "Clean all currently selected categories immediately in 1 click",
                        )
                        .clicked()
                        {
                            self.confirming_clean = false;
                            self.confirm_single_clean_id = None;
                            let ids: Vec<String> = self.selected_ids.iter().cloned().collect();
                            feedback = self.start_clean_ids(ctx, ids, false);
                        }

                        ui.add_space(4.0);
                        if theme::action_button(
                            ui,
                            "None",
                            Vec2::new(46.0, 24.0),
                            ActionStyle::Neutral,
                            !busy && !self.selected_ids.is_empty(),
                        )
                        .on_hover_text("Clear all selections")
                        .clicked()
                        {
                            self.selected_ids.clear();
                            self.confirming_clean = false;
                        }

                        if theme::action_button(
                            ui,
                            "Deep",
                            Vec2::new(46.0, 24.0),
                            ActionStyle::AmberSubtle,
                            !busy && !self.categories.is_empty(),
                        )
                        .on_hover_text("Select all eligible non-empty categories (including Advanced & Dev caches) for maximum C: drive cleanup")
                        .clicked()
                        {
                            self.selected_ids = self
                                .categories
                                .iter()
                                .filter(|c| {
                                    (c.size_bytes > 0 || c.file_count > 0)
                                        && (!c.requires_admin_hint || self.is_elevated)
                                })
                                .map(|c| c.id.clone())
                                .collect();
                            self.confirming_clean = false;
                        }

                        if theme::action_button(
                            ui,
                            "Safe",
                            Vec2::new(44.0, 24.0),
                            ActionStyle::Neutral,
                            !busy && !self.categories.is_empty(),
                        )
                        .on_hover_text("Select recommended Safe categories with reclaimable space")
                        .clicked()
                        {
                            self.auto_select_mode = AutoSelectMode::Safe;
                            self.selected_ids = default_safe_selection(&self.categories);
                            self.confirming_clean = false;
                        }
                    });
                });

                // Auto-Select Mode Bar + 1-Click Quick-Select Preset Chips
                if !self.categories.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                        ui.label(
                            RichText::new("Auto-Select:")
                                .size(11.0)
                                .strong()
                                .color(theme::TEXT_SECONDARY),
                        );
                        for (mode, label, tip) in AutoSelectMode::ALL {
                            let active = self.auto_select_mode == mode;
                            let style = if active {
                                ActionStyle::AmberSubtle
                            } else {
                                ActionStyle::Neutral
                            };
                            let w = (label.len() as f32 * 6.8 + 16.0).clamp(48.0, 88.0);
                            if theme::action_button(ui, label, Vec2::new(w, 22.0), style, !busy)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                self.auto_select_mode = mode;
                                if mode != AutoSelectMode::Manual {
                                    self.selected_ids =
                                        self.apply_auto_select_mode(&self.categories);
                                }
                                self.confirming_clean = false;
                            }
                        }

                        ui.label(RichText::new("|").color(theme::BORDER));
                        ui.label(
                            RichText::new("Quick Select:")
                                .size(11.0)
                                .strong()
                                .color(theme::TEXT_SECONDARY),
                        );

                        let presets: [(&str, &[&str]); 6] = [
                            ("Temp", &["aged-user-temp", "user-temp", "win-temp"]),
                            ("Browsers", &["browser-cache", "inet-cache"]),
                            ("Apps", &["app-caches", "store-temp-state"]),
                            (
                                "GPU & Dev",
                                &["gpu-shader-cache", "directx-cache", "dev-caches"],
                            ),
                            ("Recycle Bin", &["recycle-bin"]),
                            (
                                "Logs & Dumps",
                                &["crash-wer", "win-logs", "update-installer-leftovers"],
                            ),
                        ];

                        for (label, ids) in presets {
                            let eligible_ids: Vec<&str> = self
                                .categories
                                .iter()
                                .filter(|c| {
                                    ids.contains(&c.id.as_str())
                                        && (!c.requires_admin_hint || self.is_elevated)
                                })
                                .map(|c| c.id.as_str())
                                .collect();
                            let preset_bytes: u64 = self
                                .categories
                                .iter()
                                .filter(|c| eligible_ids.contains(&c.id.as_str()))
                                .map(|c| c.size_bytes)
                                .sum();
                            let all_selected = !eligible_ids.is_empty()
                                && eligible_ids
                                    .iter()
                                    .all(|id| self.selected_ids.contains(*id));
                            let chip_text = if preset_bytes > 0 {
                                format!("{label} ({})", format_bytes(preset_bytes))
                            } else {
                                label.to_owned()
                            };
                            let style = if all_selected {
                                ActionStyle::EmeraldSubtle
                            } else {
                                ActionStyle::Neutral
                            };
                            let btn_w = (chip_text.len() as f32 * 6.4 + 16.0).clamp(58.0, 175.0);
                            if theme::action_button(
                                ui,
                                &chip_text,
                                Vec2::new(btn_w, 22.0),
                                style,
                                !busy && !eligible_ids.is_empty(),
                            )
                            .on_hover_text(format!("Toggle {label} categories for cleanup"))
                            .clicked()
                            {
                                if all_selected {
                                    for id in eligible_ids {
                                        self.selected_ids.remove(id);
                                    }
                                } else {
                                    for id in eligible_ids {
                                        self.selected_ids.insert(id.to_owned());
                                    }
                                }
                                self.confirming_clean = false;
                            }
                        }
                    });
                }

                // Filter + Hide Empty + Expand/Collapse controls bar
                if !self.categories.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let filter_w = (ui.available_width() - 258.0).clamp(150.0, 320.0);
                        ui.add_sized(
                            Vec2::new(filter_w, 23.0),
                            TextEdit::singleline(&mut self.category_filter)
                                .hint_text("Filter categories or files...")
                                .font(FontId::proportional(11.5)),
                        );

                        if !self.category_filter.is_empty()
                            && theme::action_button(
                                ui,
                                "x",
                                Vec2::new(22.0, 23.0),
                                ActionStyle::Neutral,
                                true,
                            )
                            .on_hover_text("Clear filter")
                            .clicked()
                        {
                            self.category_filter.clear();
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let any_expanded = !self.expanded_categories.is_empty();
                            let exp_label = if any_expanded {
                                "Collapse Previews"
                            } else {
                                "Expand Previews"
                            };
                            if theme::action_button(
                                ui,
                                exp_label,
                                Vec2::new(112.0, 23.0),
                                ActionStyle::Neutral,
                                true,
                            )
                            .on_hover_text("Expand or collapse inline file previews")
                            .clicked()
                            {
                                if any_expanded {
                                    self.expanded_categories.clear();
                                } else {
                                    self.expanded_categories = self
                                        .categories
                                        .iter()
                                        .filter(|c| !c.top_items.is_empty())
                                        .map(|c| c.id.clone())
                                        .collect();
                                }
                            }

                            ui.add_space(4.0);
                            let empty_count = self
                                .categories
                                .iter()
                                .filter(|c| c.size_bytes == 0 && c.file_count == 0)
                                .count();
                            let hide_lbl = if self.hide_empty {
                                format!("Hiding Empty ({empty_count})")
                            } else {
                                format!("Hide Empty ({empty_count})")
                            };
                            if theme::action_button(
                                ui,
                                &hide_lbl,
                                Vec2::new(116.0, 23.0),
                                if self.hide_empty {
                                    ActionStyle::EmeraldSubtle
                                } else {
                                    ActionStyle::Neutral
                                },
                                empty_count > 0 || self.hide_empty,
                            )
                            .on_hover_text("Toggle hiding categories with 0 B reclaimable")
                            .clicked()
                            {
                                self.hide_empty = !self.hide_empty;
                            }
                        });
                    });
                }

                // Dismissible Cleanup / Dry-Run Report Card
                if let Some(report) = &self.last_clean_report {
                    ui.add_space(6.0);
                    let mut dismiss_report = false;
                    let (bg, border, title_color, title_text) = if report.dry_run {
                        (
                            theme::AUDIO_SOFT_BG,
                            theme::AUDIO_BORDER,
                            theme::AUDIO_ACCENT_LIGHT,
                            "Dry Run Simulation (no files deleted)",
                        )
                    } else {
                        (
                            theme::CLEANER_SOFT_BG,
                            theme::CLEANER_BORDER,
                            theme::CLEANER_ACCENT_LIGHT,
                            "Cleanup Complete",
                        )
                    };

                    Frame::none()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(title_text)
                                        .size(11.5)
                                        .strong()
                                        .color(title_color),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "| {} | {} dirs | {} ms",
                                        format_clean_summary(&report.result, report.dry_run),
                                        format_count(report.result.deleted_dirs),
                                        report.result.duration_ms
                                    ))
                                    .size(11.0)
                                    .color(theme::TEXT_PRIMARY),
                                );

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if theme::action_button(
                                        ui,
                                        "x",
                                        Vec2::new(20.0, 19.0),
                                        ActionStyle::Neutral,
                                        true,
                                    )
                                    .on_hover_text("Dismiss report")
                                    .clicked()
                                    {
                                        dismiss_report = true;
                                    }

                                    if !self.is_elevated && report.result.skipped_files > 0 {
                                        ui.add_space(6.0);
                                        if theme::action_button(
                                            ui,
                                            "Relaunch as Admin",
                                            Vec2::new(118.0, 20.0),
                                            ActionStyle::AmberSubtle,
                                            true,
                                        )
                                        .on_hover_text(
                                            "Elevate to Administrator to clean skipped protected Windows caches",
                                        )
                                        .clicked()
                                        {
                                            relaunch_requested = true;
                                        }
                                    }
                                });
                            });

                            if !report.result.notes.is_empty() {
                                ui.add_space(2.0);
                                let note_line = report.result.notes.join("  |  ");
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(note_line)
                                            .size(10.5)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                );
                            }
                        });

                    if dismiss_report {
                        self.last_clean_report = None;
                    }
                } else if !self.is_elevated && admin_reclaimable > 0 && !busy {
                    // Subtle non-Admin tip when protected system caches contain reclaimable space
                    ui.add_space(6.0);
                    Frame::none()
                        .fill(theme::ACCENT_SOFT_BG)
                        .stroke(Stroke::new(1.0_f32, theme::ACCENT_BORDER))
                        .rounding(Rounding::same(7.0))
                        .inner_margin(Margin::symmetric(10.0, 5.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} in Windows system caches require Administrator rights for full cleaning.",
                                        format_bytes(admin_reclaimable)
                                    ))
                                    .size(11.0)
                                    .color(theme::ACCENT_LIGHT),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if theme::action_button(
                                        ui,
                                        "Run as Admin",
                                        Vec2::new(92.0, 20.0),
                                        ActionStyle::AmberSubtle,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        relaunch_requested = true;
                                    }
                                });
                            });
                        });
                }

                // Live progress banner while scanning or cleaning
                if is_cleaning || is_scanning {
                    ui.add_space(6.0);
                    let banner_text = if is_cleaning {
                        if self.clean_job.as_ref().is_some_and(|j| j.dry_run) {
                            "Simulating dry-run across selected categories (no files modified)..."
                        } else {
                            "Cleaning selected junk safely (skipping in-use files & preserving protected roots)..."
                        }
                    } else if self.junk_scan_job.as_ref().is_some_and(|job| job.purpose == ScanPurpose::AutoClean) {
                        "Auto Clean is scanning for rebuildable caches..."
                    } else {
                        "Analyzing Windows, browser, application and developer caches..."
                    };
                    Frame::none()
                        .fill(theme::CLEANER_SOFT_BG)
                        .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
                        .rounding(Rounding::same(7.0))
                        .inner_margin(Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(banner_text)
                                        .size(11.5)
                                        .color(theme::CLEANER_ACCENT_LIGHT),
                                );
                                if is_cleaning {
                                    ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            if theme::action_button(
                                                ui,
                                                "Stop",
                                                Vec2::new(48.0, 20.0),
                                                ActionStyle::AmberSubtle,
                                                true,
                                            )
                                            .clicked()
                                            {
                                                if let Some(job) = &self.clean_job {
                                                    job.cancel.store(true, Ordering::Relaxed);
                                                }
                                            }
                                        },
                                    );
                                }
                            });
                        });
                }

                ui.add_space(7.0);

                // Grouped CCleaner+ categories list
                let list_height = (ui.available_height() - 40.0).max(140.0);
                let mut open_target: Option<(bool, PathBuf)> = None;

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
                                        "Click 'Analyze / Scan Junk' to inspect Windows, browser & app caches",
                                    )
                                    .size(12.5)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            });
                            return;
                        }

                        let filtered_cats = filter_categories(
                            &self.categories,
                            &self.category_filter,
                            self.hide_empty,
                        );
                        if filtered_cats.is_empty() && !is_scanning {
                            ui.add_space(18.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(
                                        "No categories match the current filter (try clearing the filter or showing empty categories).",
                                    )
                                    .size(12.0)
                                    .color(theme::TEXT_SECONDARY),
                                );
                            });
                            return;
                        }

                        let grouped = group_categories(&filtered_cats);
                        for (group, items) in grouped {
                            if items.is_empty() {
                                continue;
                            }

                            let group_bytes: u64 = items.iter().map(|c| c.size_bytes).sum();
                            let group_collapsed = self.collapsed_groups.contains(&group);
                            let group_accent = group_accent_color(group);
                            let all_group_selected =
                                items.iter().filter(|c| bulk_selectable(c)).all(|c| self.selected_ids.contains(&c.id));
                            let mut toggle_group_sel = false;

                            // Collapsible Group Header Strip with Group Select Toggle
                            let header_resp = Frame::none()
                                .fill(theme::SURFACE_ALT)
                                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                .rounding(Rounding::same(7.0))
                                .inner_margin(Margin::symmetric(10.0, 5.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let chev = if group_collapsed { ">" } else { "v" };
                                        ui.label(
                                            RichText::new(chev)
                                                .size(11.0)
                                                .strong()
                                                .color(group_accent),
                                        );
                                        ui.label(
                                            RichText::new(group.to_string())
                                                .size(12.0)
                                                .strong()
                                                .color(theme::TEXT_PRIMARY),
                                        );
                                        ui.label(
                                            RichText::new(format!("({} categories)", items.len()))
                                                .size(10.5)
                                                .color(theme::TEXT_MUTED),
                                        );

                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                let grp_btn_lbl = if all_group_selected {
                                                    "Clear"
                                                } else {
                                                    "Select"
                                                };
                                                if theme::action_button(
                                                    ui,
                                                    grp_btn_lbl,
                                                    Vec2::new(46.0, 19.0),
                                                    ActionStyle::Neutral,
                                                    !busy,
                                                )
                                                .on_hover_text(
                                                    "Toggle selection for all categories in this group",
                                                )
                                                .clicked()
                                                {
                                                    toggle_group_sel = true;
                                                }

                                                ui.add_space(8.0);
                                                ui.label(
                                                    RichText::new(format_bytes(group_bytes))
                                                        .size(11.5)
                                                        .strong()
                                                        .color(if group_bytes > 0 {
                                                            group_accent
                                                        } else {
                                                            theme::TEXT_MUTED
                                                        }),
                                                );
                                            },
                                        );
                                    });
                                });

                            if toggle_group_sel {
                                toggle_group_selection(&mut self.selected_ids, &items);
                                self.confirming_clean = false;
                            } else if ui.rect_contains_pointer(header_resp.response.rect) {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                if ui.input(|i| i.pointer.primary_clicked()) {
                                    toggle_group_collapsed(&mut self.collapsed_groups, group);
                                }
                            }

                            if group_collapsed {
                                continue;
                            }

                            for cat in items {
                                let mut checked = self.selected_ids.contains(&cat.id);
                                let allowed = !cat.requires_admin_hint || self.is_elevated;
                                let is_expanded = self.expanded_categories.contains(&cat.id);
                                let has_preview = !cat.top_items.is_empty();
                                let is_empty_cat = cat.size_bytes == 0 && cat.file_count == 0;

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
                                    .inner_margin(Margin::symmetric(9.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(ui.available_width(), 28.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                // Expand / collapse preview toggle ('>' / 'v')
                                                let expand_lbl = if is_expanded { "v" } else { ">" };
                                                let expand_btn = theme::action_button(
                                                    ui,
                                                    expand_lbl,
                                                    Vec2::new(20.0, 20.0),
                                                    if is_expanded {
                                                        ActionStyle::EmeraldSubtle
                                                    } else {
                                                        ActionStyle::Neutral
                                                    },
                                                    has_preview,
                                                )
                                                .on_hover_text(if has_preview {
                                                    format!(
                                                        "Preview top {} largest items before cleaning",
                                                        cat.top_items.len()
                                                    )
                                                } else {
                                                    "No preview files discovered".to_owned()
                                                });
                                                if expand_btn.clicked() {
                                                    toggle_category_expanded(
                                                        &mut self.expanded_categories,
                                                        &cat.id,
                                                    );
                                                }

                                                // Selection checkbox
                                                if !busy && allowed && theme::custom_checkbox(ui, &mut checked) {
                                                    if checked {
                                                        self.selected_ids.insert(cat.id.clone());
                                                    } else {
                                                        self.selected_ids.remove(&cat.id);
                                                    }
                                                    self.confirming_clean = false;
                                                } else if busy || !allowed {
                                                    ui.add_enabled(false, egui::Checkbox::without_text(&mut checked))
                                                        .on_disabled_hover_text(if allowed { "Cleanup is running" } else { "Administrator rights required" });
                                                }

                                                // Category name (clickable to expand!) + aligned badges & file count
                                                let mid_w =
                                                    (ui.available_width() - 140.0).max(220.0);
                                                let name_w = (mid_w - 220.0).max(120.0);
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(mid_w, 26.0),
                                                    Layout::left_to_right(Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        ui.allocate_ui_with_layout(
                                                            Vec2::new(name_w, 24.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                let name_color = if is_empty_cat {
                                                                    theme::TEXT_SECONDARY
                                                                } else {
                                                                    theme::TEXT_PRIMARY
                                                                };
                                                                let name_resp = ui
                                                                    .add(
                                                                        egui::Label::new(
                                                                            RichText::new(&cat.name)
                                                                                .size(12.5)
                                                                                .strong()
                                                                                .color(name_color),
                                                                        )
                                                                        .truncate()
                                                                        .sense(Sense::click()),
                                                                    )
                                                                    .on_hover_text(
                                                                        build_category_tooltip(
                                                                            &cat,
                                                                            self.is_elevated,
                                                                        ),
                                                                    );
                                                                if has_preview {
                                                                    let name_resp = name_resp
                                                                        .on_hover_cursor(
                                                                            CursorIcon::PointingHand,
                                                                        );
                                                                    if name_resp.clicked() {
                                                                        toggle_category_expanded(
                                                                            &mut self
                                                                                .expanded_categories,
                                                                            &cat.id,
                                                                        );
                                                                    }
                                                                }
                                                            },
                                                        );

                                                        if cat.is_advanced {
                                                            theme::draw_pill_badge(
                                                                ui,
                                                                "Advanced",
                                                                theme::ACCENT_SOFT_BG,
                                                                theme::ACCENT_BORDER,
                                                                theme::ACCENT_LIGHT,
                                                            );
                                                        } else {
                                                            theme::draw_pill_badge(
                                                                ui,
                                                                "Safe",
                                                                theme::CLEANER_SOFT_BG,
                                                                theme::CLEANER_BORDER,
                                                                theme::CLEANER_ACCENT_LIGHT,
                                                            );
                                                        }

                                                        if cat.requires_admin_hint {
                                                            if self.is_elevated {
                                                                theme::draw_pill_badge(
                                                                    ui,
                                                                    "Admin",
                                                                    theme::CONTROL_BG,
                                                                    theme::CLEANER_BORDER,
                                                                    theme::CLEANER_ACCENT_LIGHT,
                                                                );
                                                            } else {
                                                                theme::draw_pill_badge(
                                                                    ui,
                                                                    "Needs Admin",
                                                                    theme::ACCENT_SOFT_BG,
                                                                    theme::ACCENT_BORDER,
                                                                    theme::ACCENT_LIGHT,
                                                                );
                                                            }
                                                        }

                                                        let files_lbl = if cat.file_count == 1 {
                                                            "1 file".to_owned()
                                                        } else {
                                                            format!(
                                                                "{} files",
                                                                format_count(cat.file_count)
                                                            )
                                                        };
                                                        ui.label(
                                                            RichText::new(files_lbl)
                                                                .size(10.5)
                                                                .color(theme::TEXT_MUTED),
                                                        );
                                                    },
                                                );

                                                // Right side: Open + Size
                                                ui.with_layout(
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        let open_tip = if cat.is_recycle_bin {
                                                            "Open Recycle Bin in Windows Explorer"
                                                                .to_owned()
                                                        } else {
                                                            format!(
                                                                "Open {} in Windows Explorer",
                                                                cat.open_path.display()
                                                            )
                                                        };
                                                        if theme::action_button(
                                                            ui,
                                                            "Open",
                                                            Vec2::new(44.0, 21.0),
                                                            ActionStyle::Neutral,
                                                            true,
                                                        )
                                                        .on_hover_text(open_tip)
                                                        .clicked()
                                                        {
                                                            open_target = Some((
                                                                cat.is_recycle_bin,
                                                                cat.open_path.clone(),
                                                            ));
                                                        }

                                                        ui.add_space(8.0);
                                                        let share_text = if total_reclaimable > 0
                                                            && cat.size_bytes > 0
                                                        {
                                                            let pct = (cat.size_bytes as f64
                                                                / total_reclaimable as f64)
                                                                * 100.0;
                                                            if pct >= 1.0 {
                                                                format!(
                                                                    "{} ({pct:.0}%)",
                                                                    format_bytes(cat.size_bytes)
                                                                )
                                                            } else {
                                                                format_bytes(cat.size_bytes)
                                                            }
                                                        } else {
                                                            format_bytes(cat.size_bytes)
                                                        };
                                                        ui.label(
                                                            RichText::new(share_text)
                                                                .size(12.5)
                                                                .strong()
                                                                .color(if cat.size_bytes > 0 {
                                                                    theme::TEXT_PRIMARY
                                                                } else {
                                                                    theme::TEXT_MUTED
                                                                }),
                                                        );
                                                    },
                                                );
                                            },
                                        );

                                        // Subtle proportional size bar inside each non-empty category card
                                        if cat.size_bytes > 0 && total_reclaimable > 0 {
                                            ui.add_space(3.0);
                                            let frac = (cat.size_bytes as f32
                                                / total_reclaimable as f32)
                                                .clamp(0.015, 1.0);
                                            let bar_w = ui.available_width().max(40.0);
                                            let (bar_rect, _) = ui.allocate_exact_size(
                                                Vec2::new(bar_w, 3.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect_filled(
                                                bar_rect,
                                                Rounding::same(1.5),
                                                theme::TRACK_BG,
                                            );
                                            let mut fill = bar_rect;
                                            fill.max.x = fill.left() + bar_rect.width() * frac;
                                            let bar_color = if checked {
                                                theme::CLEANER_ACCENT_LIGHT
                                            } else if cat.is_advanced {
                                                theme::ACCENT
                                            } else {
                                                theme::AUDIO_ACCENT
                                            };
                                            ui.painter().rect_filled(
                                                fill,
                                                Rounding::same(1.5),
                                                bar_color,
                                            );
                                        }

                                        // Inline CCleaner-style File Preview drawer when expanded
                                        if is_expanded && has_preview {
                                            ui.add_space(5.0);
                                            Frame::none()
                                                .fill(theme::BG_DARK)
                                                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                                .rounding(Rounding::same(6.0))
                                                .inner_margin(Margin::symmetric(10.0, 6.0))
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 3.0;
                                                    ui.label(
                                                        RichText::new(&cat.description)
                                                            .size(11.0)
                                                            .color(theme::TEXT_SECONDARY),
                                                    );
                                                    if !cat.paths.is_empty() {
                                                        let shown = cat.paths.len().min(5);
                                                        let more = cat.paths.len().saturating_sub(shown);
                                                        let loc_hdr = if more > 0 {
                                                            format!("Scanned locations ({} total, showing first {shown}):", cat.paths.len())
                                                        } else {
                                                            format!("Scanned locations ({}):", cat.paths.len())
                                                        };
                                                        ui.label(
                                                            RichText::new(loc_hdr)
                                                                .size(10.0)
                                                                .color(theme::TEXT_MUTED),
                                                        );
                                                        for loc in cat.paths.iter().take(shown) {
                                                            ui.horizontal(|ui| {
                                                                if ui
                                                                    .small_button("Open")
                                                                    .on_hover_text("Open folder in Explorer")
                                                                    .clicked()
                                                                {
                                                                    feedback = Some(open_path_feedback(loc));
                                                                }
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(loc.display().to_string())
                                                                            .size(10.5)
                                                                            .color(theme::TEXT_SECONDARY),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            });
                                                        }
                                                        ui.add_space(2.0);
                                                    }
                                                    ui.horizontal(|ui| {
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "Top {} largest items in {}:",
                                                                cat.top_items.len(),
                                                                cat.name
                                                            ))
                                                            .size(10.5)
                                                            .color(theme::TEXT_MUTED),
                                                        );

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
                                                                        "Confirm?",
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

                                                                let right_reserve = if can_recycle {
                                                                    192.0
                                                                } else {
                                                                    136.0
                                                                };
                                                                let name_w =
                                                                    (ui.available_width()
                                                                        - right_reserve)
                                                                        .max(100.0);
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
                                                                            ui.add_space(4.0);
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
                                                });
                                        }
                                    });
                            }
                        }
                    });

                if let Some((is_recycle, path)) = open_target {
                    feedback = Some(if is_recycle {
                        open_recycle_bin_feedback()
                    } else {
                        open_path_feedback(&path)
                    });
                }

                ui.add_space(7.0);

                // Bottom Clean Selected bar with Dry Run + safe 2-step inline confirmation
                ui.horizontal(|ui| {
                    if self.confirming_clean && !busy {
                        ui.label(
                            RichText::new(format!(
                                "Permanently clean {} across {} selected categories?",
                                format_bytes(selected_bytes),
                                selected_count
                            ))
                            .size(12.0)
                            .strong()
                            .color(theme::ACCENT_LIGHT),
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::action_button(
                                ui,
                                "Cancel",
                                Vec2::new(66.0, 28.0),
                                ActionStyle::Neutral,
                                true,
                            )
                            .clicked()
                            {
                                self.confirming_clean = false;
                            }

                            ui.add_space(6.0);
                            if theme::action_button(
                                ui,
                                "Confirm Clean",
                                Vec2::new(112.0, 28.0),
                                ActionStyle::DangerSolid,
                                true,
                            )
                            .clicked()
                            {
                                if let Some(fb) = self.start_clean_selected(ctx, false) {
                                    feedback = Some(fb);
                                }
                            }
                        });
                    } else {
                        let summary_text = if selected_count == 0 {
                            "Select categories above to clean (click any row or '>' to preview files)"
                                .to_owned()
                        } else {
                            format!(
                                "{} selected ({} categories) | click any row or '>' to preview files",
                                format_bytes(selected_bytes),
                                selected_count
                            )
                        };
                        ui.label(
                            RichText::new(summary_text)
                                .size(11.5)
                                .color(theme::TEXT_SECONDARY),
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let can_clean = !busy && selected_count > 0;
                            let btn_label = if selected_count > 0 {
                                format!("Clean Selected ({})", format_bytes(selected_bytes))
                            } else {
                                "Clean Selected".to_owned()
                            };
                            if theme::action_button(
                                ui,
                                &btn_label,
                                Vec2::new(178.0, 28.0),
                                ActionStyle::EmeraldSolid,
                                can_clean,
                            )
                            .clicked()
                            {
                                self.confirming_clean = true;
                                self.confirm_single_clean_id = None;
                            }

                            ui.add_space(6.0);
                            if theme::action_button(
                                ui,
                                "Dry Run",
                                Vec2::new(68.0, 28.0),
                                ActionStyle::Neutral,
                                can_clean,
                            )
                            .on_hover_text(
                                "Simulate cleanup to preview exact deletable file count without removing anything",
                            )
                            .clicked()
                            {
                                if let Some(fb) = self.start_clean_selected(ctx, true) {
                                    feedback = Some(fb);
                                }
                            }
                        });
                    }
                });
            });

        if relaunch_requested {
            feedback = Some(self.trigger_relaunch_as_admin(ctx));
        } else if let Some(cat_id) = single_clean_id {
            if let Some(fb) = self.start_clean_ids(ctx, vec![cat_id], false) {
                feedback = Some(fb);
            }
        } else if let Some(path) = recycle_sample_path {
            match cleaner::move_to_recycle_bin(&path) {
                Ok(()) => {
                    feedback = Some(CleanerFeedback::Success(format!(
                        "Moved {} to Recycle Bin",
                        path.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string())
                    )));
                    self.start_drive_refresh(ctx);
                    self.start_junk_scan_internal(ctx, ScanPurpose::AfterClean);
                }
                Err(err) => {
                    feedback = Some(CleanerFeedback::Error(format!("Recycle failed: {err}")));
                }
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

fn filter_categories(
    categories: &[CleanCategory],
    query: &str,
    hide_empty: bool,
) -> Vec<CleanCategory> {
    let q = query.trim().to_ascii_lowercase();
    categories
        .iter()
        .filter(|cat| {
            if hide_empty && cat.size_bytes == 0 && cat.file_count == 0 {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            cat.name.to_ascii_lowercase().contains(&q)
                || cat.description.to_ascii_lowercase().contains(&q)
                || cat.id.to_ascii_lowercase().contains(&q)
                || cat
                    .top_items
                    .iter()
                    .any(|item| item.name.to_ascii_lowercase().contains(&q))
        })
        .cloned()
        .collect()
}

fn preserve_selection_after_rescan(
    previous: &HashSet<String>,
    categories: &[CleanCategory],
) -> HashSet<String> {
    let mut kept = HashSet::new();
    for cat in categories {
        if previous.contains(&cat.id) && (cat.size_bytes > 0 || cat.file_count > 0) {
            kept.insert(cat.id.clone());
        }
    }
    kept
}

fn bulk_selectable(category: &CleanCategory) -> bool {
    !category.is_advanced && !category.requires_admin_hint && !category.is_recycle_bin
}

fn toggle_group_selection(selected: &mut HashSet<String>, items: &[CleanCategory]) {
    let eligible = items.iter().filter(|cat| bulk_selectable(cat));
    if eligible.clone().all(|cat| selected.contains(&cat.id)) {
        for item in eligible {
            selected.remove(&item.id);
        }
    } else {
        selected.extend(eligible.map(|cat| cat.id.clone()));
    }
}

fn group_categories(categories: &[CleanCategory]) -> Vec<(CleanGroup, Vec<CleanCategory>)> {
    GROUP_ORDER
        .iter()
        .map(|&grp| {
            let items: Vec<CleanCategory> = categories
                .iter()
                .filter(|c| c.group == grp)
                .cloned()
                .collect();
            (grp, items)
        })
        .collect()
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

fn build_category_tooltip(cat: &CleanCategory, is_elevated: bool) -> String {
    let mut lines = vec![cat.description.clone()];
    if cat.is_recycle_bin {
        lines.push("Target: Windows Recycle Bin".to_owned());
    } else if !cat.open_path.as_os_str().is_empty() {
        lines.push(format!("Path: {}", cat.open_path.display()));
    }
    if cat.requires_admin_hint {
        if is_elevated {
            lines.push("Admin privileges active: full cleaning unlocked.".to_owned());
        } else {
            lines.push(
                "Needs Admin: Click 'Relaunch as Admin' to clean protected system items."
                    .to_owned(),
            );
        }
    }
    if !cat.top_items.is_empty() {
        lines.push("Click row or '>' to preview top files before cleaning.".to_owned());
    }
    lines.join("\n")
}

/// Keeps `C:\` first while sorting remaining drives alphabetically by root.
fn sort_drives_c_first(drives: &mut [DriveInfo]) {
    drives.sort_by(|a, b| {
        let a_is_c = a.root.eq_ignore_ascii_case(r"C:\");
        let b_is_c = b.root.eq_ignore_ascii_case(r"C:\");
        b_is_c.cmp(&a_is_c).then_with(|| a.root.cmp(&b.root))
    });
}

/// Default selection: all Safe (`!is_advanced`) categories that currently have reclaimable content.
fn default_safe_selection(categories: &[CleanCategory]) -> HashSet<String> {
    categories
        .iter()
        .filter(|c| bulk_selectable(c) && (c.size_bytes > 0 || c.file_count > 0))
        .map(|c| c.id.clone())
        .collect()
}

fn selected_totals(categories: &[CleanCategory], selected_ids: &HashSet<String>) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut count = 0usize;
    for cat in categories {
        if selected_ids.contains(&cat.id) {
            bytes = bytes.saturating_add(cat.size_bytes);
            count += 1;
        }
    }
    (bytes, count)
}

fn format_clean_summary(result: &CleanExecutionResult, dry_run: bool) -> String {
    let mut parts = vec![
        format!(
            "{} {}",
            if dry_run { "Estimated" } else { "Freed" },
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
        tx.send((categories, 1)).unwrap();
        tab.junk_scan_job = Some(JunkScanJob {
            cancel: Default::default(),
            rx,
            purpose: ScanPurpose::AutoClean,
        });
        let ctx = Context::default();
        tab.poll_jobs(&ctx);
        if let Some(job) = tab.clean_job.take() {
            let report = job.rx.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(report.freed_bytes, 4);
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
        assert!(default_safe_selection(&[bin]).is_empty());
        let mut tab = CleanerTab::new();
        let (tx, rx) = mpsc::channel();
        tx.send((
            vec![sample_cat("cache", CleanGroup::BrowsersApps, 50, 1, false)],
            1,
        ))
        .unwrap();
        tab.junk_scan_job = Some(JunkScanJob {
            cancel: Arc::new(AtomicBool::new(true)),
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
    fn default_safe_selection_and_grouping_work_as_expected() {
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

        let selected = default_safe_selection(&cats);
        assert!(selected.contains("user-temp"));
        assert!(selected.contains("browser-cache"));
        assert!(!selected.contains("empty-safe"));
        assert!(!selected.contains("dev-caches"));

        let (bytes, count) = selected_totals(&cats, &selected);
        assert_eq!(bytes, 2_000_000);
        assert_eq!(count, 2);

        let grouped = group_categories(&cats);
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
        };
        let summary = format_clean_summary(&res, false);
        assert!(summary.is_ascii());
        assert_eq!(summary, "Freed 2.00 MB | 1,234 files removed | 3 skipped");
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
        let non_empty = filter_categories(&cats, "", true);
        assert_eq!(non_empty.len(), 3);
        assert!(!non_empty.iter().any(|c| c.id == "empty-safe"));

        // Text filter matches category name or preview item filename
        let by_name = filter_categories(&cats, "browser", false);
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].id, "browser-cache");
        let by_sample = filter_categories(&cats, "big.tmp", true);
        assert_eq!(by_sample.len(), 3);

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
        toggle_group_selection(&mut prev, &win_group);
        assert!(prev.contains("user-temp"));
        assert!(prev.contains("empty-safe"));
        toggle_group_selection(&mut prev, &win_group);
        assert!(!prev.contains("user-temp"));
        assert!(!prev.contains("empty-safe"));
    }

    #[test]
    fn drive_usage_color_follows_thresholds() {
        assert_eq!(theme::drive_usage_color(55.0), theme::CLEANER_ACCENT_LIGHT);
        assert_eq!(theme::drive_usage_color(75.0), theme::ACCENT);
        assert_eq!(theme::drive_usage_color(92.0), theme::MUTED_FG);
    }
}
