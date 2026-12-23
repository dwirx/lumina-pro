use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, ComboBox, Context, Frame, Layout, Margin, RichText, Rounding,
    ScrollArea, Sense, Stroke, TextEdit, Ui, Vec2,
};

use crate::backend::local_storage::{Kind, LocalStorage};
use crate::cleaner::open_in_explorer;
use crate::cleaner::project::{
    self, ProjectArtifact, ProjectEcosystem, ProjectPurgeProgress, ProjectPurgeResult,
    ProjectScan, ProjectScanEngine, ProjectScanOutput, ProjectScanProgress, ProjectScanStats,
    ProjectScanStreamEvent, ProjectStreamProgress, PurgeMode,
};
use crate::types::{format_bytes, CleanerError, SkippedItemReason};

use super::theme::{self, ActionStyle};

const DEFAULT_STALE_DAYS: u64 = 30;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StaleFilter {
    #[default]
    All,
    Days14,
    Days30,
    Days90,
}

impl StaleFilter {
    const ALL: [Self; 4] = [Self::All, Self::Days14, Self::Days30, Self::Days90];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All ages",
            Self::Days14 => "> 14 days",
            Self::Days30 => "> 30 days",
            Self::Days90 => "> 90 days",
        }
    }

    fn min_days(self) -> u64 {
        match self {
            Self::All => 0,
            Self::Days14 => 14,
            Self::Days30 => 30,
            Self::Days90 => 90,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SortMode {
    #[default]
    LargestFirst,
    OldestFirst,
    NameAsc,
}

impl SortMode {
    const ALL: [Self; 3] = [Self::LargestFirst, Self::OldestFirst, Self::NameAsc];

    fn label(self) -> &'static str {
        match self {
            Self::LargestFirst => "Largest first",
            Self::OldestFirst => "Oldest / stale",
            Self::NameAsc => "Name (A–Z)",
        }
    }
}

enum Completed {
    Folder(Option<PathBuf>),
    Scan(ProjectScanOutput),
    Purged(ProjectPurgeResult),
}

enum JobKind {
    Folder,
    Scan {
        cancel: Arc<AtomicBool>,
        progress: Arc<Mutex<ProjectStreamProgress>>,
        artifact_rx: mpsc::Receiver<ProjectArtifact>,
        multi_root: bool,
    },
    Purge {
        mode: PurgeMode,
        cancel: Arc<AtomicBool>,
        progress: Arc<Mutex<ProjectPurgeProgress>>,
    },
}

struct ActiveJob {
    rx: mpsc::Receiver<Result<Completed, CleanerError>>,
    kind: JobKind,
}

#[derive(Clone)]
struct FilteredProject {
    project_idx: usize,
    visible_artifact_indices: Vec<usize>,
    visible_bytes: u64,
    visible_files: u64,
    max_stale_days: u64,
}

#[derive(Clone)]
struct PostPurgeBanner {
    result: ProjectPurgeResult,
    expanded: bool,
}

pub struct ProjectPurge {
    pub(super) storage: Option<LocalStorage>,
    is_elevated: bool,
    path: String,
    discovered_roots: Option<Vec<PathBuf>>,
    discovered_drives: Option<Vec<PathBuf>>,
    roots_rx: Option<mpsc::Receiver<(Vec<PathBuf>, Vec<PathBuf>)>>,
    scan: Option<ProjectScan>,
    scan_roots: Vec<PathBuf>,
    scan_stats: Option<ProjectScanStats>,
    streaming_seen: HashSet<PathBuf>,
    scan_generation: u64,
    selected: HashSet<PathBuf>,
    expanded_projects: HashSet<PathBuf>,
    ecosystem_filter: Option<ProjectEcosystem>,
    stale_filter: StaleFilter,
    sort_mode: SortMode,
    search: String,
    purge_mode: PurgeMode,
    job: Option<ActiveJob>,
    confirming: bool,
    message: Option<(String, bool)>,
    last_purge: Option<PostPurgeBanner>,

    // Frame-loop caches (avoid per-frame filtering, sorting & ecosystem tallying)
    cached_view_key: (
        u64,
        usize,
        Option<ProjectEcosystem>,
        StaleFilter,
        SortMode,
    ),
    cached_search: String,
    cached_projects: Vec<FilteredProject>,
    cached_ecosystems: Vec<(ProjectEcosystem, u64, usize)>,
}

impl Default for ProjectPurge {
    fn default() -> Self {
        Self {
            storage: None,
            is_elevated: crate::cleaner::is_elevated(),
            path: String::new(),
            discovered_roots: None,
            discovered_drives: None,
            roots_rx: None,
            scan: None,
            scan_roots: Vec::new(),
            scan_stats: None,
            streaming_seen: HashSet::new(),
            scan_generation: 0,
            selected: HashSet::new(),
            expanded_projects: HashSet::new(),
            ecosystem_filter: None,
            stale_filter: StaleFilter::All,
            sort_mode: SortMode::LargestFirst,
            search: String::new(),
            purge_mode: PurgeMode::RecycleBin,
            job: None,
            confirming: false,
            message: None,
            last_purge: None,
            cached_view_key: (0, 0, None, StaleFilter::All, SortMode::LargestFirst),
            cached_search: String::new(),
            cached_projects: Vec::new(),
            cached_ecosystems: Vec::new(),
        }
    }
}

impl ProjectPurge {
    pub fn is_busy(&self) -> bool {
        self.job.is_some() || self.confirming
    }

    fn is_scanning(&self) -> bool {
        matches!(
            self.job.as_ref().map(|j| &j.kind),
            Some(JobKind::Scan { .. })
        )
    }

    pub(super) fn summary_tooltip(&self) -> String {
        if self.is_scanning() {
            let count = self.scan.as_ref().map_or(0, |s| s.artifacts.len());
            if count > 0 {
                return format!("Project Purge · Scanning… ({count} artifacts found so far)");
            }
            return "Project Purge · Scanning workspaces…".to_owned();
        }
        if let Some(scan) = &self.scan {
            let engine = self
                .scan_stats
                .map(|s| format!(" · {}", s.engine.label()))
                .unwrap_or_default();
            return format!(
                "Project Purge · {} projects · {} ({}{engine})",
                scan.projects.len(),
                format_bytes(scan.total_bytes),
                format_duration_ms(scan.duration_ms)
            );
        }
        "Scan developer workspaces for manifest-verified build & dependency caches".to_owned()
    }

    fn ensure_roots_loaded(&mut self, ctx: &Context) {
        if (self.discovered_roots.is_some() && self.discovered_drives.is_some())
            || self.roots_rx.is_some()
        {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        if thread::Builder::new()
            .name("project-roots-discover".into())
            .spawn(move || {
                let roots = project::discover_default_roots();
                let drives = project::discover_fixed_drives();
                let _ = tx.send((roots, drives));
                repaint_ctx.request_repaint();
            })
            .is_ok()
        {
            self.roots_rx = Some(rx);
        } else {
            self.discovered_roots = Some(Vec::new());
            self.discovered_drives = Some(Vec::new());
        }
    }

    fn start_folder_picker(&mut self, ctx: &Context) {
        if self.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();
        if let Err(err) = thread::Builder::new()
            .name("project-folder-picker".into())
            .spawn(move || {
                let _ = tx.send(project::pick_folder().map(Completed::Folder));
                repaint_ctx.request_repaint();
            })
        {
            self.message = Some((format!("Could not open folder picker: {err}"), true));
            return;
        }
        self.job = Some(ActiveJob {
            rx,
            kind: JobKind::Folder,
        });
    }

    pub fn start_scan(&mut self, ctx: &Context) {
        if self.is_busy() {
            return;
        }
        // If currently showing a multi-workspace scan, re-scan all those workspaces.
        if self.scan_roots.len() > 1 && self.path == all_workspaces_label(self.scan_roots.len()) {
            let roots = self.scan_roots.clone();
            self.start_multi_scan(ctx, roots);
            return;
        }
        if self.path.trim().is_empty() {
            return;
        }
        let root = PathBuf::from(self.path.trim());
        self.launch_streaming_scan(ctx, vec![root], false);
    }

    fn start_multi_scan(&mut self, ctx: &Context, roots: Vec<PathBuf>) {
        if self.is_busy() || roots.is_empty() {
            return;
        }
        if roots.len() == 1 {
            self.path = roots[0].display().to_string();
            self.launch_streaming_scan(ctx, roots, false);
        } else {
            self.path = all_workspaces_label(roots.len());
            self.launch_streaming_scan(ctx, roots, true);
        }
    }

    fn launch_streaming_scan(&mut self, ctx: &Context, roots: Vec<PathBuf>, multi_root: bool) {
        self.scan = None;
        self.scan_roots = roots.clone();
        self.scan_stats = None;
        self.streaming_seen.clear();
        self.scan_generation = self.scan_generation.wrapping_add(1);
        self.selected.clear();
        self.expanded_projects.clear();
        self.ecosystem_filter = None;
        self.message = None;
        self.last_purge = None;

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let initial_engine = if self.is_elevated {
            ProjectScanEngine::NtfsMft
        } else {
            ProjectScanEngine::Win32Parallel
        };
        let progress = Arc::new(Mutex::new(ProjectStreamProgress {
            progress: ProjectScanProgress {
                phase: "Discovering projects",
                ..Default::default()
            },
            engine: initial_engine,
            files_scanned: 0,
        }));
        let worker_progress = Arc::clone(&progress);
        let (art_tx, art_rx) = mpsc::channel::<ProjectArtifact>();
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        if let Err(err) = thread::Builder::new()
            .name("project-purge-scan".into())
            .spawn(move || {
                let started = Instant::now();
                let last_repaint_ms = AtomicU64::new(0);
                let maybe_repaint = || {
                    let now_ms = started.elapsed().as_millis() as u64;
                    let prev = last_repaint_ms.load(Ordering::Relaxed);
                    if now_ms.saturating_sub(prev) >= 60
                        && last_repaint_ms
                            .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                    {
                        repaint_ctx.request_repaint();
                    }
                };
                let handler = |event: ProjectScanStreamEvent| match event {
                    ProjectScanStreamEvent::Progress(snap) => {
                        if let Ok(mut guard) = worker_progress.lock() {
                            *guard = snap;
                        }
                        maybe_repaint();
                    }
                    ProjectScanStreamEvent::Artifact(artifact) => {
                        let _ = art_tx.send(artifact);
                        maybe_repaint();
                    }
                };
                let scanned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if multi_root || roots.len() > 1 {
                        project::scan_roots_streaming(&roots, &worker_cancel, handler)
                    } else {
                        project::scan_streaming(&roots[0], &worker_cancel, handler)
                    }
                }));
                let res = match scanned {
                    Ok(result) => result.map(Completed::Scan),
                    Err(payload) => Err(CleanerError::Io(format!(
                        "Project Purge scan failed: {}",
                        panic_message(&payload)
                    ))),
                };
                let _ = tx.send(res);
                repaint_ctx.request_repaint();
            })
        {
            self.message = Some((format!("Could not start scan: {err}"), true));
            return;
        }

        self.job = Some(ActiveJob {
            rx,
            kind: JobKind::Scan {
                cancel,
                progress,
                artifact_rx: art_rx,
                multi_root,
            },
        });
    }

    fn start_purge(&mut self, ctx: &Context) {
        let Some(scan) = &self.scan else { return };
        if self.is_busy() {
            return;
        }
        let roots: Vec<PathBuf> = if !self.scan_roots.is_empty() {
            self.scan_roots.clone()
        } else if !scan.root.as_os_str().is_empty() {
            vec![scan.root.clone()]
        } else {
            vec![PathBuf::from(self.path.trim())]
        };
        let paths: Vec<PathBuf> = scan
            .artifacts
            .iter()
            .filter(|item| self.selected.contains(&item.path))
            .map(|item| item.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }

        let mode = self.purge_mode;
        let total = paths.len();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let progress = Arc::new(Mutex::new(ProjectPurgeProgress {
            total,
            ..Default::default()
        }));
        let worker_progress = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();
        let repaint_ctx = ctx.clone();

        if let Err(err) = thread::Builder::new()
            .name("project-purge-exec".into())
            .spawn(move || {
                let result = project::purge_multi_root_with_progress(
                    &roots,
                    paths,
                    mode,
                    &worker_cancel,
                    |snap| {
                        if let Ok(mut guard) = worker_progress.lock() {
                            *guard = snap;
                        }
                    },
                );
                if result.freed_bytes > 0 {
                    crate::backend::activity::CLEANED_BYTES
                        .fetch_add(result.freed_bytes, Ordering::Relaxed);
                }
                let _ = tx.send(Ok(Completed::Purged(result)));
                repaint_ctx.request_repaint();
            })
        {
            self.message = Some((format!("Could not start purge: {err}"), true));
            return;
        }

        self.message = None;
        self.job = Some(ActiveJob {
            rx,
            kind: JobKind::Purge {
                mode,
                cancel,
                progress,
            },
        });
    }

    fn clear_scan_state(&mut self) {
        self.scan = None;
        self.scan_roots.clear();
        self.scan_stats = None;
        self.streaming_seen.clear();
        self.scan_generation = self.scan_generation.wrapping_add(1);
        self.selected.clear();
        self.expanded_projects.clear();
        self.ecosystem_filter = None;
        self.message = None;
        self.last_purge = None;
    }

    fn ensure_view_cache(&mut self) {
        let artifact_count = self.scan.as_ref().map_or(0, |s| s.artifacts.len());
        let key = (
            self.scan_generation,
            artifact_count,
            self.ecosystem_filter,
            self.stale_filter,
            self.sort_mode,
        );
        if self.cached_view_key == key && self.cached_search == self.search {
            return;
        }
        self.cached_projects.clear();
        self.cached_ecosystems.clear();

        if let Some(scan) = &self.scan {
            let mut eco_map: BTreeMap<ProjectEcosystem, (u64, usize)> = BTreeMap::new();
            for art in &scan.artifacts {
                let entry = eco_map.entry(art.ecosystem).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(art.bytes);
                entry.1 += 1;
            }
            let mut eco_list: Vec<(ProjectEcosystem, u64, usize)> = eco_map
                .into_iter()
                .map(|(eco, (bytes, count))| (eco, bytes, count))
                .collect();
            eco_list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            self.cached_ecosystems = eco_list;

            let min_days = self.stale_filter.min_days();
            let query = self.search.trim().to_ascii_lowercase();

            for (project_idx, proj) in scan.projects.iter().enumerate() {
                let proj_matches_query = query.is_empty()
                    || proj.name.to_ascii_lowercase().contains(&query)
                    || proj.ecosystem.label().to_ascii_lowercase().contains(&query)
                    || proj
                        .root
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains(&query);

                let mut visible_artifact_indices = Vec::new();
                let mut visible_bytes = 0u64;
                let mut visible_files = 0u64;
                let mut max_stale_days = 0u64;

                for &art_idx in &proj.artifact_indices {
                    let Some(art) = scan.artifacts.get(art_idx) else {
                        continue;
                    };
                    if let Some(eco) = self.ecosystem_filter {
                        if art.ecosystem != eco {
                            continue;
                        }
                    }
                    if art.stale_days < min_days {
                        continue;
                    }
                    let art_matches = proj_matches_query
                        || art.kind.to_ascii_lowercase().contains(&query)
                        || art
                            .path
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .contains(&query);
                    if !art_matches {
                        continue;
                    }
                    visible_artifact_indices.push(art_idx);
                    visible_bytes = visible_bytes.saturating_add(art.bytes);
                    visible_files = visible_files.saturating_add(art.files);
                    max_stale_days = max_stale_days.max(art.stale_days);
                }

                if !visible_artifact_indices.is_empty() {
                    self.cached_projects.push(FilteredProject {
                        project_idx,
                        visible_artifact_indices,
                        visible_bytes,
                        visible_files,
                        max_stale_days,
                    });
                }
            }

            let projects = &scan.projects;
            match self.sort_mode {
                SortMode::LargestFirst => {
                    self.cached_projects.sort_by(|a, b| {
                        b.visible_bytes
                            .cmp(&a.visible_bytes)
                            .then_with(|| projects[a.project_idx].name.cmp(&projects[b.project_idx].name))
                    });
                }
                SortMode::OldestFirst => {
                    self.cached_projects.sort_by(|a, b| {
                        b.max_stale_days
                            .cmp(&a.max_stale_days)
                            .then_with(|| b.visible_bytes.cmp(&a.visible_bytes))
                    });
                }
                SortMode::NameAsc => {
                    self.cached_projects.sort_by(|a, b| {
                        projects[a.project_idx]
                            .name
                            .to_ascii_lowercase()
                            .cmp(&projects[b.project_idx].name.to_ascii_lowercase())
                            .then_with(|| b.visible_bytes.cmp(&a.visible_bytes))
                    });
                }
            }
        }

        self.cached_view_key = key;
        self.cached_search.clear();
        self.cached_search.push_str(&self.search);
    }

    /// Polls background scan/purge/root-discovery jobs. Returns `true` when a purge finished
    /// and removed at least one folder (so the host can refresh drive free space).
    pub(super) fn poll(&mut self) -> bool {
        if let Some(rx) = &self.roots_rx {
            match rx.try_recv() {
                Ok((roots, drives)) => {
                    if self.path.trim().is_empty() {
                        if let Some(first) = roots.first().or_else(|| drives.first()) {
                            self.path = first.display().to_string();
                        }
                    }
                    self.discovered_roots = Some(roots);
                    self.discovered_drives = Some(drives);
                    self.roots_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.discovered_roots = Some(Vec::new());
                    self.discovered_drives = Some(Vec::new());
                    self.roots_rx = None;
                }
            }
        }

        // Drain newly streamed artifacts in a single batch per frame before checking job completion.
        let mut streamed_batch: Vec<ProjectArtifact> = Vec::new();
        if let Some(job) = &self.job {
            if let JobKind::Scan { artifact_rx, .. } = &job.kind {
                while let Ok(art) = artifact_rx.try_recv() {
                    if self.streaming_seen.insert(art.path.clone()) {
                        streamed_batch.push(art);
                    }
                    if streamed_batch.len() >= 128 {
                        break;
                    }
                }
            }
        }
        if !streamed_batch.is_empty() {
            let root = self
                .scan_roots
                .first()
                .cloned()
                .unwrap_or_else(|| PathBuf::from(self.path.trim()));
            let scan = self.scan.get_or_insert_with(|| ProjectScan {
                root,
                ..Default::default()
            });
            scan.artifacts.extend(streamed_batch);
            rebuild_project_groups_after_purge(scan);
            self.scan_generation = self.scan_generation.wrapping_add(1);
        }

        let Some(job) = &self.job else {
            return false;
        };
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err(CleanerError::Io(
                "Project Purge task stopped unexpectedly.".into(),
            )),
        };
        self.job = None;
        self.streaming_seen.clear();

        let mut purged_any = false;
        match result {
            Ok(Completed::Folder(Some(path))) => {
                self.path = path.display().to_string();
                self.clear_scan_state();
            }
            Ok(Completed::Folder(None)) => {}
            Ok(Completed::Scan(output)) => {
                let scan = output.scan;
                let stats = output.stats;
                if let Some(store) = &self.storage {
                    let completeness = if scan.limited {
                        " · Scan limit reached"
                    } else {
                        ""
                    };
                    store.record(
                        Kind::Scan,
                        "Project Purge",
                        Some(&scan.root),
                        format!(
                            "{} projects · {} artifacts · {} · {} ({}){completeness}",
                            scan.projects.len(),
                            scan.artifacts.len(),
                            format_bytes(scan.total_bytes),
                            format_duration_ms(stats.duration_ms),
                            stats.engine.label()
                        ),
                    );
                }
                self.expanded_projects.clear();
                // Auto-expand if there are <= 3 projects so artifacts are immediately visible.
                if scan.projects.len() <= 3 {
                    for proj in &scan.projects {
                        self.expanded_projects.insert(proj.root.clone());
                    }
                }
                self.scan = Some(scan);
                self.scan_roots = output.roots;
                self.scan_stats = Some(stats);
                self.scan_generation = self.scan_generation.wrapping_add(1);
                self.selected.clear();
                self.ecosystem_filter = None;
            }
            Ok(Completed::Purged(report)) => {
                let removed: HashSet<PathBuf> = report.purged_paths.iter().cloned().collect();
                purged_any = !removed.is_empty() || report.freed_bytes > 0;
                if let Some(scan) = &mut self.scan {
                    scan.artifacts.retain(|art| !removed.contains(&art.path));
                    if !report.partially_purged.is_empty() {
                        for partial in &report.partially_purged {
                            if let Some(art) =
                                scan.artifacts.iter_mut().find(|a| a.path == partial.path)
                            {
                                art.bytes = art.bytes.saturating_sub(partial.freed_bytes);
                                art.files = art.files.saturating_sub(partial.deleted_files);
                            }
                        }
                    }
                    rebuild_project_groups_after_purge(scan);
                    self.scan_generation = self.scan_generation.wrapping_add(1);
                }
                self.selected.retain(|path| !removed.contains(path));

                let mode_verb = match report.mode {
                    PurgeMode::RecycleBin => "moved to Recycle Bin",
                    PurgeMode::Permanent => "permanently deleted",
                };
                let summary = format!(
                    "{} freed · {} folders {mode_verb} · {} skipped · {}",
                    format_bytes(report.freed_bytes),
                    report.purged_paths.len(),
                    report.skipped.len(),
                    format_duration_ms(report.duration_ms)
                );
                if let Some(store) = &self.storage {
                    let target_root = self
                        .scan_roots
                        .first()
                        .map(PathBuf::as_path)
                        .unwrap_or_else(|| Path::new(self.path.trim()));
                    store.record(
                        Kind::Operation,
                        "Project Purge cleanup",
                        Some(target_root),
                        summary,
                    );
                }
                let has_skips = !report.skipped.is_empty();
                self.last_purge = Some(PostPurgeBanner {
                    result: report,
                    expanded: has_skips,
                });
            }
            Err(CleanerError::Cancelled) => {
                let partial = self.scan.as_ref().map_or(0, |s| s.artifacts.len());
                if partial > 0 {
                    self.message = Some((
                        format!("Scan stopped — showing {partial} artifacts found so far."),
                        false,
                    ));
                } else {
                    self.message = Some(("Scan cancelled.".into(), false));
                }
            }
            Err(error) => {
                self.message = Some((error.to_string(), true));
            }
        }
        purged_any
    }

    /// Renders the redesigned Project Purge panel inside a styled card.
    /// Returns `true` when the user clicks "Back to Clean".
    pub fn show(&mut self, ui: &mut Ui, can_purge: bool) -> bool {
        let ctx = ui.ctx().clone();
        self.ensure_roots_loaded(&ctx);
        if matches!(
            self.job.as_ref().map(|j| &j.kind),
            Some(JobKind::Scan { .. } | JobKind::Purge { .. })
        ) {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        let mut go_back = false;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(12.0, 10.0))
            .show(ui, |ui| {
                go_back = self.render_header(ui);
                ui.add_space(6.0);
                self.render_root_bar(ui, &ctx);
                self.render_live_progress(ui);

                if let Some((msg, is_err)) = self.message.clone() {
                    ui.add_space(4.0);
                    let mut dismiss_msg = false;
                    let (bg, border, fg) = if is_err {
                        (theme::MUTED_BG, theme::MUTED_BORDER, theme::STATUS_ERR)
                    } else {
                        (
                            theme::SURFACE_ALT,
                            theme::BORDER_SUBTLE,
                            theme::TEXT_SECONDARY,
                        )
                    };
                    Frame::none()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .rounding(Rounding::same(6.0))
                        .inner_margin(Margin::symmetric(8.0, 4.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let text_w = (ui.available_width() - 62.0).max(80.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(text_w, 18.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&msg).size(11.0).color(fg),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&msg);
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    dismiss_msg = ui.small_button("Dismiss").clicked();
                                });
                            });
                        });
                    if dismiss_msg {
                        self.message = None;
                    }
                }

                self.render_post_purge_report(ui);

                let scanning = self.is_scanning();
                let has_artifacts = self.scan.as_ref().is_some_and(|s| !s.artifacts.is_empty());
                if !scanning && self.scan.is_some() && !has_artifacts {
                    ui.add_space(16.0);
                    self.render_empty_scan_state(ui);
                    return;
                }
                if !has_artifacts {
                    if self.job.is_none() {
                        ui.add_space(18.0);
                        self.render_welcome_state(ui);
                    }
                    return;
                }

                ui.add_space(6.0);
                self.ensure_view_cache();
                self.render_summary_and_presets(ui);
                ui.add_space(4.0);
                self.render_filter_and_sort_bar(ui);
                ui.separator();

                let bottom_reserve = 58.0;
                let list_h = (ui.available_height() - bottom_reserve).max(76.0);
                self.render_project_list(ui, list_h);

                ui.add_space(6.0);
                ui.separator();
                self.render_bottom_bar(ui, &ctx, can_purge);
            });

        self.render_confirmation_modal(&ctx, can_purge);
        go_back
    }

    fn render_header(&mut self, ui: &mut Ui) -> bool {
        let mut go_back = false;
        ui.horizontal(|ui| {
            if theme::action_button(
                ui,
                "‹ Back to Clean",
                Vec2::new(104.0, 26.0),
                ActionStyle::Neutral,
                !self.is_busy(),
            )
            .clicked()
            {
                go_back = true;
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("Project Purge")
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            if let Some(scan) = &self.scan {
                if let Some(stats) = self.scan_stats {
                    let (bg, bdr, fg) = engine_badge_colors(stats.engine);
                    theme::draw_pill_badge(ui, stats.engine.label(), bg, bdr, fg);
                } else if self.is_scanning() {
                    theme::draw_pill_badge(
                        ui,
                        "Live",
                        theme::AUDIO_SOFT_BG,
                        theme::AUDIO_BORDER,
                        theme::AUDIO_ACCENT_LIGHT,
                    );
                }
                let duration_opt = self
                    .scan_stats
                    .map(|s| format_duration_ms(s.duration_ms))
                    .or_else(|| (scan.duration_ms > 0).then(|| format_duration_ms(scan.duration_ms)));
                let summary = if self.is_scanning() {
                    format!(
                        "{} projects · {} artifacts · {} so far",
                        scan.projects.len(),
                        scan.artifacts.len(),
                        format_bytes(scan.total_bytes),
                    )
                } else if let Some(duration_str) = &duration_opt {
                    format!(
                        "{} projects · {} artifacts · {} · {duration_str}",
                        scan.projects.len(),
                        scan.artifacts.len(),
                        format_bytes(scan.total_bytes),
                    )
                } else {
                    format!(
                        "{} projects · {} artifacts · {}",
                        scan.projects.len(),
                        scan.artifacts.len(),
                        format_bytes(scan.total_bytes),
                    )
                };
                let tooltip = if let Some(stats) = self.scan_stats {
                    let duration_str = format_duration_ms(stats.duration_ms);
                    let throughput = format_throughput(stats.files_scanned, stats.duration_ms);
                    let roots_info = if self.scan_roots.len() > 1 {
                        format!("{} workspaces scanned", self.scan_roots.len())
                    } else {
                        scan.root.display().to_string()
                    };
                    format!(
                        "{summary}\nEngine: {} ({duration_str})\nScope: {roots_info}\nScanned: {} dirs · {} files{throughput}\nGit checks: {} native .git/index · {} git CLI",
                        stats.engine.label(),
                        format_count(stats.dirs_visited as u64),
                        format_count(stats.files_scanned),
                        stats.git_native_checks,
                        stats.git_cli_calls,
                    )
                } else {
                    format!(
                        "{summary}\n{} directories scanned · {} files across {} folders",
                        format_count(scan.dirs_visited as u64),
                        format_count(scan.total_files),
                        scan.artifacts.len()
                    )
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&summary)
                            .size(11.5)
                            .color(theme::CLEANER_ACCENT_LIGHT),
                    )
                    .truncate(),
                )
                .on_hover_text(tooltip);
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new("Manifest-verified build & dependency cleanup")
                            .size(11.5)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate(),
                );
            }
        });
        go_back
    }

    fn render_root_bar(&mut self, ui: &mut Ui, ctx: &Context) {
        let busy = self.is_busy();
        let mut trigger_scan = false;
        let mut trigger_multi_roots: Option<Vec<PathBuf>> = None;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let browse_w = 76.0;
            let scan_w = 88.0;
            let input_w = (ui.available_width() - browse_w - scan_w - 24.0).max(100.0);

            let path_resp = ui.add_enabled(
                !busy,
                TextEdit::singleline(&mut self.path)
                    .desired_width(input_w)
                    .hint_text(r"Select a developer workspace or drive, e.g. E:\Projects or E:\"),
            );
            if path_resp.changed() {
                self.clear_scan_state();
            }
            let enter_pressed = !busy
                && path_resp.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));

            if theme::action_button(
                ui,
                "Browse…",
                Vec2::new(browse_w, 26.0),
                ActionStyle::Neutral,
                !busy,
            )
            .on_hover_text("Choose a local project or workspace folder")
            .clicked()
            {
                self.start_folder_picker(ctx);
            }

            if let Some(job) = &self.job {
                let cancel_flag = match &job.kind {
                    JobKind::Scan { cancel, .. } | JobKind::Purge { cancel, .. } => Some(cancel),
                    JobKind::Folder => None,
                };
                if let Some(cancel) = cancel_flag {
                    let stopping = cancel.load(Ordering::Relaxed);
                    if theme::action_button(
                        ui,
                        if stopping { "Stopping" } else { "Cancel" },
                        Vec2::new(scan_w, 26.0),
                        ActionStyle::AmberSubtle,
                        !stopping,
                    )
                    .clicked()
                    {
                        cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    theme::action_button(
                        ui,
                        "Browsing…",
                        Vec2::new(scan_w, 26.0),
                        ActionStyle::Neutral,
                        false,
                    );
                }
            } else {
                let can_scan = !self.path.trim().is_empty() && !self.confirming;
                if theme::action_button(
                    ui,
                    "Scan",
                    Vec2::new(scan_w, 26.0),
                    ActionStyle::EmeraldSolid,
                    can_scan,
                )
                .on_hover_text("Scan workspace for manifest-verified build & dependency folders")
                .clicked()
                    || (enter_pressed && can_scan)
                {
                    trigger_scan = true;
                }
            }
        });

        // Quick-pick "Scan All Workspaces", discovered workspace roots & fixed drive chips
        let roots_opt = self.discovered_roots.clone().filter(|r| !r.is_empty());
        let drives_opt = self.discovered_drives.clone().filter(|d| !d.is_empty());
        if roots_opt.is_some() || drives_opt.is_some() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                if let Some(roots) = roots_opt {
                    if theme::action_button(
                        ui,
                        "Scan All Workspaces",
                        Vec2::new(134.0, 22.0),
                        ActionStyle::AmberSubtle,
                        !busy,
                    )
                    .on_hover_text(format!(
                        "Scan all {} auto-discovered developer workspaces in one fast pass",
                        roots.len()
                    ))
                    .clicked()
                    {
                        trigger_multi_roots = Some(roots.clone());
                    }
                    let visible_roots: Vec<&PathBuf> = roots.iter().take(6).collect();
                    let labels = disambiguate_root_labels(&visible_roots);
                    for (root, short) in visible_roots.into_iter().zip(labels) {
                        let root_str = root.display().to_string();
                        let active = self.path.trim().eq_ignore_ascii_case(&root_str);
                        if ui
                            .add_enabled(
                                !busy,
                                egui::SelectableLabel::new(
                                    active,
                                    RichText::new(short).size(10.5),
                                ),
                            )
                            .on_hover_text(&root_str)
                            .clicked()
                        {
                            self.path = root_str;
                            self.clear_scan_state();
                            trigger_scan = true;
                        }
                    }
                }
                if let Some(drives) = drives_opt {
                    ui.label(
                        RichText::new("Drives:")
                            .size(10.5)
                            .color(theme::TEXT_MUTED),
                    );
                    for drive in drives.iter().take(8) {
                        let drive_str = drive.display().to_string();
                        let active = self.path.trim().eq_ignore_ascii_case(&drive_str);
                        if ui
                            .add_enabled(
                                !busy,
                                egui::SelectableLabel::new(
                                    active,
                                    RichText::new(&drive_str)
                                        .size(10.5)
                                        .color(theme::AUDIO_ACCENT_LIGHT),
                                ),
                            )
                            .on_hover_text(format!(
                                "Scan entire drive {drive_str} (OS folders safely skipped)"
                            ))
                            .clicked()
                        {
                            self.path = drive_str;
                            self.clear_scan_state();
                            trigger_scan = true;
                        }
                    }
                }
            });
        }

        // Subtle MFT acceleration tip when not elevated on wide / drive / multi-root scans
        let current_is_wide = !self.path.trim().is_empty()
            && project::is_wide_scan_root(Path::new(self.path.trim()));
        let scanned_is_wide = self.scan_roots.len() > 1
            || self
                .scan_roots
                .iter()
                .any(|r| project::is_wide_scan_root(r));
        let show_mft_tip = !self.is_elevated
            && cfg!(windows)
            && (current_is_wide
                || scanned_is_wide
                || self.scan_stats.is_some_and(|s| {
                    s.engine == ProjectScanEngine::Win32Parallel && s.duration_ms >= 500
                }));
        if show_mft_tip {
            ui.add_space(4.0);
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                .rounding(Rounding::same(6.0))
                .inner_margin(Margin::symmetric(8.0, 4.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        theme::draw_pill_badge(
                            ui,
                            "NTFS MFT",
                            theme::ACCENT_SOFT_BG,
                            theme::ACCENT_BORDER,
                            theme::ACCENT_LIGHT,
                        );
                        let tip_w = (ui.available_width() - 108.0).max(80.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(tip_w, 18.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Run as Admin for instant NTFS MFT scanning on drives & wide workspaces",
                                        )
                                        .size(10.5)
                                        .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new(RichText::new("Run as Admin").size(10.5)))
                                .on_hover_text("Relaunch Lumina Pro elevated to unlock direct NTFS $MFT scanning")
                                .clicked()
                            {
                                match crate::ui::app::relaunch_as_admin(ctx, Some("project-purge")) {
                                    Ok(()) => {}
                                    Err(CleanerError::Cancelled) => {
                                        self.message = Some((
                                            "Administrator elevation cancelled.".into(),
                                            false,
                                        ));
                                    }
                                    Err(err) => self.message = Some((err.to_string(), true)),
                                }
                            }
                        });
                    });
                });
        }

        if let Some(roots) = trigger_multi_roots {
            self.start_multi_scan(ctx, roots);
        } else if trigger_scan {
            self.start_scan(ctx);
        }
    }

    fn render_live_progress(&mut self, ui: &mut Ui) {
        let Some(job) = &self.job else { return };
        ui.add_space(6.0);
        match &job.kind {
            JobKind::Folder => {
                Frame::none()
                    .fill(theme::SURFACE_ALT)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(9.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Choose a project or workspace folder in the Windows dialog…")
                                    .size(11.5)
                                    .color(theme::TEXT_SECONDARY),
                            );
                        });
                    });
            }
            JobKind::Scan {
                cancel,
                progress,
                multi_root,
                ..
            } => {
                let snap = progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let stopping = cancel.load(Ordering::Relaxed);
                let inner = &snap.progress;
                let title = if stopping {
                    "Stopping scan…"
                } else if inner.phase.is_empty() {
                    if *multi_root {
                        "Scanning all workspaces"
                    } else {
                        "Scanning workspace"
                    }
                } else {
                    inner.phase
                };
                let throughput = format_throughput(snap.files_scanned, inner.elapsed_ms);
                let mut stats = format!(
                    "{} dirs · {} files · {} projects · {} artifacts",
                    format_count(inner.dirs_visited as u64),
                    format_count(snap.files_scanned),
                    inner.projects_found,
                    inner.artifacts_found
                );
                if inner.bytes_found > 0 {
                    stats.push_str(&format!(" · {}", format_bytes(inner.bytes_found)));
                }
                if !throughput.is_empty() {
                    stats.push_str(&throughput);
                }
                let (eng_bg, eng_bdr, eng_fg) = engine_badge_colors(snap.engine);
                Frame::none()
                    .fill(theme::SURFACE_ALT)
                    .stroke(Stroke::new(1.0_f32, theme::AUDIO_BORDER))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(9.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            theme::draw_pill_badge(ui, snap.engine.label(), eng_bg, eng_bdr, eng_fg);
                            ui.label(
                                RichText::new(title)
                                    .size(11.5)
                                    .strong()
                                    .color(theme::AUDIO_ACCENT_LIGHT),
                            );
                            let time_w = if inner.elapsed_ms > 0 { 44.0 } else { 0.0 };
                            let stats_w = (ui.available_width() - time_w).max(40.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(stats_w, 18.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&stats)
                                                .size(11.0)
                                                .color(theme::TEXT_SECONDARY),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&stats);
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if inner.elapsed_ms > 0 {
                                    ui.label(
                                        RichText::new(format_duration_ms(inner.elapsed_ms))
                                            .size(10.5)
                                            .color(theme::TEXT_MUTED),
                                    );
                                }
                            });
                        });
                        if !inner.current_path.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&inner.current_path)
                                        .size(10.0)
                                        .color(theme::TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                        ui.add_space(3.0);
                        let frac = inner.fraction().unwrap_or(0.35);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(4.0)
                                .fill(theme::AUDIO_ACCENT)
                                .animate(true),
                        );
                    });
            }
            JobKind::Purge {
                mode,
                cancel,
                progress,
            } => {
                let snap = progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let stopping = cancel.load(Ordering::Relaxed);
                let title = if stopping {
                    "Stopping purge…".to_owned()
                } else {
                    format!("Purging ({})", mode.label())
                };
                let stats = format!(
                    "{}/{} folders · {} freed",
                    snap.completed,
                    snap.total,
                    format_bytes(snap.freed_bytes_so_far)
                );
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
                            let time_w = if snap.elapsed_ms > 0 { 48.0 } else { 0.0 };
                            let stats_w = (ui.available_width() - time_w).max(40.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(stats_w, 18.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&stats)
                                                .size(11.0)
                                                .color(theme::TEXT_SECONDARY),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&stats);
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if snap.elapsed_ms > 0 {
                                    ui.label(
                                        RichText::new(format_duration_ms(snap.elapsed_ms))
                                            .size(10.5)
                                            .color(theme::TEXT_MUTED),
                                    );
                                }
                            });
                        });
                        if !snap.current_path.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&snap.current_path)
                                        .size(10.0)
                                        .color(theme::TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                        ui.add_space(3.0);
                        ui.add(
                            egui::ProgressBar::new(snap.fraction())
                                .desired_height(5.0)
                                .fill(theme::CLEANER_ACCENT)
                                .animate(true),
                        );
                    });
            }
        }
    }

    fn render_post_purge_report(&mut self, ui: &mut Ui) {
        let Some(banner) = &mut self.last_purge else {
            return;
        };
        ui.add_space(6.0);
        let mut dismiss = false;
        let has_skips = !banner.result.skipped.is_empty();
        let border = if banner.result.cancelled || has_skips {
            theme::ACCENT_BORDER
        } else {
            theme::CLEANER_BORDER
        };
        let title = if banner.result.cancelled {
            "Purge stopped"
        } else {
            match banner.result.mode {
                PurgeMode::RecycleBin => "Moved to Recycle Bin",
                PurgeMode::Permanent => "Permanently deleted",
            }
        };
        let partial_suffix = if banner.result.partially_purged.is_empty() {
            String::new()
        } else {
            format!(" · {} partial", banner.result.partially_purged.len())
        };
        let summary = format!(
            "{} freed · {} folders{partial_suffix} · {} files · {} skipped · {}",
            format_bytes(banner.result.freed_bytes),
            banner.result.purged_paths.len(),
            format_count(banner.result.deleted_files),
            banner.result.skipped.len(),
            format_duration_ms(banner.result.duration_ms)
        );

        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, border))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(title)
                            .size(12.0)
                            .strong()
                            .color(if has_skips || banner.result.cancelled {
                                theme::ACCENT_LIGHT
                            } else {
                                theme::CLEANER_ACCENT_LIGHT
                            }),
                    );
                    let right_w = if has_skips { 168.0 } else { 68.0 };
                    let summary_w = (ui.available_width() - right_w).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(summary_w, 20.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary)
                                        .size(11.0)
                                        .color(theme::TEXT_SECONDARY),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&summary);
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        dismiss = ui.small_button("Dismiss").clicked();
                        if has_skips {
                            let lbl = if banner.expanded {
                                "Hide skipped"
                            } else {
                                "Skipped details"
                            };
                            if ui.small_button(lbl).clicked() {
                                banner.expanded = !banner.expanded;
                            }
                        }
                    });
                });

                if banner.expanded && has_skips {
                    ui.add_space(4.0);
                    ui.separator();
                    ScrollArea::vertical()
                        .id_salt("project_purge_skipped_scroll")
                        .max_height(96.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for item in &banner.result.skipped {
                                let (bg, bdr, fg) = skipped_reason_colors(&item.reason);
                                ui.horizontal(|ui| {
                                    theme::draw_pill_badge(ui, item.reason.label(), bg, bdr, fg);
                                    let p = item.path.display().to_string();
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&p)
                                                .size(10.5)
                                                .color(theme::TEXT_SECONDARY),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(format!("{p}\n{}: {}", item.reason, item.detail));
                                });
                            }
                        });
                }
            });

        if dismiss {
            self.last_purge = None;
        }
    }

    fn render_summary_and_presets(&mut self, ui: &mut Ui) {
        let Some(scan) = &self.scan else { return };
        let busy = self.is_busy();

        let (stale_bytes, stale_count) = scan
            .artifacts
            .iter()
            .filter(|a| a.stale_days >= DEFAULT_STALE_DAYS)
            .fold((0u64, 0usize), |(b, c), a| (b.saturating_add(a.bytes), c + 1));

        let visible_art_count: usize = self
            .cached_projects
            .iter()
            .map(|p| p.visible_artifact_indices.len())
            .sum();

        let mut select_stale = false;
        let mut select_all_visible = false;
        let mut clear_selection = false;

        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let right_w = 252.0;
                    let left_w = (ui.available_width() - right_w).max(100.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 22.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if scan.limited {
                                theme::draw_pill_badge(
                                    ui,
                                    "Limit reached",
                                    theme::ACCENT_SOFT_BG,
                                    theme::ACCENT_BORDER,
                                    theme::ACCENT_LIGHT,
                                );
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{} reclaimable",
                                    format_bytes(scan.total_bytes)
                                ))
                                .size(11.5)
                                .strong()
                                .color(theme::CLEANER_ACCENT_LIGHT),
                            );
                            if stale_count > 0 {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "· {} stale (>{DEFAULT_STALE_DAYS}d)",
                                            format_bytes(stale_bytes)
                                        ))
                                        .size(11.0)
                                        .color(theme::ACCENT_LIGHT),
                                    )
                                    .truncate(),
                                );
                            }
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if theme::action_button(
                            ui,
                            "Clear",
                            Vec2::new(48.0, 22.0),
                            ActionStyle::Neutral,
                            !busy && !self.selected.is_empty(),
                        )
                        .clicked()
                        {
                            clear_selection = true;
                        }
                        if theme::action_button(
                            ui,
                            "Select All",
                            Vec2::new(68.0, 22.0),
                            ActionStyle::Neutral,
                            !busy && visible_art_count > 0,
                        )
                        .on_hover_text("Select all visible artifacts matching the current filters")
                        .clicked()
                        {
                            select_all_visible = true;
                        }
                        if theme::action_button(
                            ui,
                            "Select Stale (>30d)",
                            Vec2::new(120.0, 22.0),
                            ActionStyle::AmberSubtle,
                            !busy && stale_count > 0,
                        )
                        .on_hover_text(format!(
                            "Select {stale_count} artifacts untouched for at least {DEFAULT_STALE_DAYS} days ({})",
                            format_bytes(stale_bytes)
                        ))
                        .clicked()
                        {
                            select_stale = true;
                        }
                    });
                });
            });

        if clear_selection {
            self.selected.clear();
        } else if select_stale {
            if let Some(scan) = &self.scan {
                self.selected = scan
                    .artifacts
                    .iter()
                    .filter(|a| a.stale_days >= DEFAULT_STALE_DAYS)
                    .map(|a| a.path.clone())
                    .collect();
            }
        } else if select_all_visible {
            if let Some(scan) = &self.scan {
                for proj in &self.cached_projects {
                    for &art_idx in &proj.visible_artifact_indices {
                        if let Some(art) = scan.artifacts.get(art_idx) {
                            self.selected.insert(art.path.clone());
                        }
                    }
                }
            }
        }
    }

    fn render_filter_and_sort_bar(&mut self, ui: &mut Ui) {
        // Allow live filtering/sorting/searching while a scan is streaming results;
        // only lock filters while a purge or confirmation modal is active.
        let busy = self.confirming
            || matches!(
                self.job.as_ref().map(|j| &j.kind),
                Some(JobKind::Purge { .. })
            );

        // Ecosystem filter chips
        if !self.cached_ecosystems.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let all_active = self.ecosystem_filter.is_none();
                if ui
                    .add_enabled(
                        !busy,
                        egui::SelectableLabel::new(all_active, RichText::new("All").size(10.5)),
                    )
                    .clicked()
                {
                    self.ecosystem_filter = None;
                }
                for &(eco, bytes, count) in &self.cached_ecosystems {
                    let selected = self.ecosystem_filter == Some(eco);
                    let (_, _, fg) = ecosystem_colors(eco);
                    let label = format!("{} · {}", eco.short_badge(), format_bytes(bytes));
                    if ui
                        .add_enabled(
                            !busy,
                            egui::SelectableLabel::new(
                                selected,
                                RichText::new(label).size(10.5).color(fg),
                            ),
                        )
                        .on_hover_text(format!(
                            "{}: {count} artifacts ({})",
                            eco.label(),
                            format_bytes(bytes)
                        ))
                        .clicked()
                    {
                        self.ecosystem_filter = if selected { None } else { Some(eco) };
                    }
                }
            });
            ui.add_space(4.0);
        }

        // Search + Stale Age + Sort + Expand/Collapse controls
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let right_controls_w = 306.0;
            let clear_w = if self.search.is_empty() { 0.0 } else { 52.0 };
            let search_w = (ui.available_width() - right_controls_w - clear_w).clamp(100.0, 420.0);

            ui.add_enabled(
                !busy,
                TextEdit::singleline(&mut self.search)
                    .desired_width(search_w)
                    .hint_text("Filter project, artifact, or path"),
            );
            if !self.search.is_empty() && ui.small_button("Clear").clicked() {
                self.search.clear();
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let any_expanded = !self.expanded_projects.is_empty();
                if ui
                    .small_button(if any_expanded { "Collapse" } else { "Expand" })
                    .on_hover_text(if any_expanded {
                        "Collapse all project cards"
                    } else {
                        "Expand all visible project cards"
                    })
                    .clicked()
                {
                    if any_expanded {
                        self.expanded_projects.clear();
                    } else if let Some(scan) = &self.scan {
                        for fp in &self.cached_projects {
                            if let Some(proj) = scan.projects.get(fp.project_idx) {
                                self.expanded_projects.insert(proj.root.clone());
                            }
                        }
                    }
                }

                ui.add_enabled_ui(!busy, |ui| {
                    ComboBox::from_id_salt("project_purge_sort")
                        .width(104.0)
                        .selected_text(self.sort_mode.label())
                        .show_ui(ui, |ui| {
                            for mode in SortMode::ALL {
                                ui.selectable_value(&mut self.sort_mode, mode, mode.label());
                            }
                        });
                    ComboBox::from_id_salt("project_purge_stale")
                        .width(86.0)
                        .selected_text(self.stale_filter.label())
                        .show_ui(ui, |ui| {
                            for filter in StaleFilter::ALL {
                                ui.selectable_value(&mut self.stale_filter, filter, filter.label());
                            }
                        });
                });
            });
        });
    }

    fn render_project_list(&mut self, ui: &mut Ui, list_height: f32) {
        const CHEVRON_W: f32 = 24.0;
        const SIZE_W: f32 = 76.0;
        const COUNT_W: f32 = 78.0;
        const OPEN_W: f32 = 46.0;

        let busy = self.is_busy();
        let Some(scan) = &self.scan else { return };
        let mut open_path: Option<PathBuf> = None;
        let mut toggle_expand: Option<PathBuf> = None;
        let mut toggle_project_selection: Option<(Vec<PathBuf>, bool)> = None;
        let mut toggle_artifact: Option<(PathBuf, bool)> = None;

        ScrollArea::vertical()
            .id_salt("project_purge_groups_scroll")
            .max_height(list_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                if self.cached_projects.is_empty() {
                    ui.add_space(18.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No projects match the current filters.")
                                .size(12.0)
                                .color(theme::TEXT_SECONDARY),
                        );
                    });
                    return;
                }

                for fp in &self.cached_projects {
                    let Some(proj) = scan.projects.get(fp.project_idx) else {
                        continue;
                    };
                    let visible_count = fp.visible_artifact_indices.len();
                    let selected_count = fp
                        .visible_artifact_indices
                        .iter()
                        .filter_map(|&idx| scan.artifacts.get(idx))
                        .filter(|a| self.selected.contains(&a.path))
                        .count();
                    let mut all_selected = visible_count > 0 && selected_count == visible_count;
                    let partial = selected_count > 0 && !all_selected;
                    let is_expanded = self.expanded_projects.contains(&proj.root);

                    let card_bg = if selected_count > 0 {
                        theme::SURFACE_ALT
                    } else {
                        theme::CARD_BG
                    };
                    let card_border = if selected_count > 0 {
                        theme::CLEANER_BORDER
                    } else {
                        theme::BORDER_SUBTLE
                    };

                    Frame::none()
                        .fill(card_bg)
                        .stroke(Stroke::new(1.0_f32, card_border))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(9.0, 6.0))
                        .show(ui, |ui| {
                            // Project Header Row with fixed right-aligned columns
                            ui.allocate_ui_with_layout(
                                Vec2::new(ui.available_width(), 26.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    let right_w = CHEVRON_W
                                        + SIZE_W
                                        + COUNT_W
                                        + 3.0 * ui.spacing().item_spacing.x;
                                    let left_w = (ui.available_width() - right_w).max(80.0);

                                    ui.allocate_ui_with_layout(
                                        Vec2::new(left_w, 24.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let cb = egui::Checkbox::without_text(&mut all_selected)
                                                .indeterminate(partial);
                                            if ui
                                                .add_enabled(!busy, cb)
                                                .on_hover_text(
                                                    "Select or deselect all artifacts in this project",
                                                )
                                                .changed()
                                            {
                                                let paths: Vec<PathBuf> = fp
                                                    .visible_artifact_indices
                                                    .iter()
                                                    .filter_map(|&idx| scan.artifacts.get(idx))
                                                    .map(|a| a.path.clone())
                                                    .collect();
                                                toggle_project_selection =
                                                    Some((paths, all_selected));
                                            }

                                            let (eco_bg, eco_bdr, eco_fg) =
                                                ecosystem_colors(proj.ecosystem);
                                            theme::draw_pill_badge(
                                                ui,
                                                proj.ecosystem.short_badge(),
                                                eco_bg,
                                                eco_bdr,
                                                eco_fg,
                                            );

                                            let (age_label, age_col) =
                                                format_stale_badge(fp.max_stale_days);
                                            ui.label(
                                                RichText::new(age_label)
                                                    .size(10.0)
                                                    .color(age_col),
                                            );

                                            let name_resp = ui.add(
                                                egui::Label::new(
                                                    RichText::new(&proj.name)
                                                        .size(13.0)
                                                        .strong()
                                                        .color(theme::TEXT_PRIMARY),
                                                )
                                                .truncate()
                                                .sense(Sense::click()),
                                            );
                                            if name_resp
                                                .on_hover_text(format!(
                                                    "{}\n{} · {} files · Click to expand/collapse",
                                                    proj.root.display(),
                                                    proj.ecosystem.label(),
                                                    format_count(fp.visible_files)
                                                ))
                                                .clicked()
                                            {
                                                toggle_expand = Some(proj.root.clone());
                                            }
                                        },
                                    );

                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if theme::action_button(
                                            ui,
                                            if is_expanded { "v" } else { ">" },
                                            Vec2::new(CHEVRON_W, 22.0),
                                            ActionStyle::Neutral,
                                            true,
                                        )
                                        .on_hover_text(if is_expanded {
                                            "Hide artifacts"
                                        } else {
                                            "Show artifacts"
                                        })
                                        .clicked()
                                        {
                                            toggle_expand = Some(proj.root.clone());
                                        }

                                        ui.allocate_ui_with_layout(
                                            Vec2::new(SIZE_W, 22.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.set_min_width(SIZE_W);
                                                ui.label(
                                                    RichText::new(format_bytes(fp.visible_bytes))
                                                        .size(12.0)
                                                        .strong()
                                                        .color(if fp.visible_bytes > 0 {
                                                            theme::CLEANER_ACCENT_LIGHT
                                                        } else {
                                                            theme::TEXT_SECONDARY
                                                        }),
                                                );
                                            },
                                        );

                                        ui.allocate_ui_with_layout(
                                            Vec2::new(COUNT_W, 22.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.set_min_width(COUNT_W);
                                                let count_str = if visible_count == 1 {
                                                    "1 artifact".to_owned()
                                                } else {
                                                    format!("{visible_count} artifacts")
                                                };
                                                ui.label(
                                                    RichText::new(count_str)
                                                        .size(11.0)
                                                        .color(theme::TEXT_SECONDARY),
                                                );
                                            },
                                        );
                                    });
                                },
                            );

                            // Expandable Per-Artifact Breakdown Drawer
                            if is_expanded {
                                ui.add_space(5.0);
                                Frame::none()
                                    .fill(theme::BG_DARK)
                                    .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(Margin::symmetric(9.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        // Project root header inside drawer
                                        ui.horizontal(|ui| {
                                            let root_str = proj.root.display().to_string();
                                            let path_w = (ui.available_width() - 96.0).max(80.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(path_w, 18.0),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&root_str)
                                                                .size(10.5)
                                                                .color(theme::TEXT_MUTED),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(&root_str);
                                                },
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui.small_button("Open Project").clicked() {
                                                        open_path = Some(proj.root.clone());
                                                    }
                                                },
                                            );
                                        });

                                        ui.separator();

                                        for &art_idx in &fp.visible_artifact_indices {
                                            let Some(art) = scan.artifacts.get(art_idx) else {
                                                continue;
                                            };
                                            let mut art_selected = self.selected.contains(&art.path);
                                            let rel_display = art
                                                .path
                                                .strip_prefix(&proj.root)
                                                .unwrap_or(&art.path)
                                                .display()
                                                .to_string();

                                            ui.allocate_ui_with_layout(
                                                Vec2::new(ui.available_width(), 24.0),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    let art_right_w = OPEN_W
                                                        + SIZE_W
                                                        + COUNT_W
                                                        + 3.0 * ui.spacing().item_spacing.x;
                                                    let art_left_w =
                                                        (ui.available_width() - art_right_w)
                                                            .max(80.0);

                                                    ui.allocate_ui_with_layout(
                                                        Vec2::new(art_left_w, 22.0),
                                                        Layout::left_to_right(Align::Center),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x = 6.0;
                                                            if ui
                                                                .add_enabled(
                                                                    !busy,
                                                                    egui::Checkbox::without_text(
                                                                        &mut art_selected,
                                                                    ),
                                                                )
                                                                .changed()
                                                            {
                                                                toggle_artifact = Some((
                                                                    art.path.clone(),
                                                                    art_selected,
                                                                ));
                                                            }

                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&rel_display)
                                                                        .size(11.5)
                                                                        .strong()
                                                                        .color(theme::TEXT_PRIMARY),
                                                                )
                                                                .truncate(),
                                                            )
                                                            .on_hover_text(format!(
                                                                "{}\n{} · {} · {} files",
                                                                art.path.display(),
                                                                art.kind,
                                                                format_bytes(art.bytes),
                                                                format_count(art.files)
                                                            ));

                                                            theme::draw_pill_badge(
                                                                ui,
                                                                art.kind,
                                                                theme::CONTROL_BG,
                                                                theme::BORDER,
                                                                theme::TEXT_SECONDARY,
                                                            );

                                                            if art.git_verified {
                                                                theme::draw_pill_badge(
                                                                    ui,
                                                                    "Git safe",
                                                                    theme::CLEANER_SOFT_BG,
                                                                    theme::CLEANER_BORDER,
                                                                    theme::CLEANER_ACCENT_LIGHT,
                                                                );
                                                            }
                                                        },
                                                    );

                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            if theme::action_button(
                                                                ui,
                                                                "Open",
                                                                Vec2::new(OPEN_W, 20.0),
                                                                ActionStyle::Neutral,
                                                                true,
                                                            )
                                                            .on_hover_text(format!(
                                                                "Reveal {} in Windows Explorer",
                                                                art.path.display()
                                                            ))
                                                            .clicked()
                                                            {
                                                                open_path = Some(art.path.clone());
                                                            }

                                                            ui.allocate_ui_with_layout(
                                                                Vec2::new(SIZE_W, 20.0),
                                                                Layout::right_to_left(
                                                                    Align::Center,
                                                                ),
                                                                |ui| {
                                                                    ui.set_min_width(SIZE_W);
                                                                    ui.label(
                                                                        RichText::new(format_bytes(
                                                                            art.bytes,
                                                                        ))
                                                                        .size(11.0)
                                                                        .strong()
                                                                        .color(theme::TEXT_PRIMARY),
                                                                    );
                                                                },
                                                            );

                                                            ui.allocate_ui_with_layout(
                                                                Vec2::new(COUNT_W, 20.0),
                                                                Layout::right_to_left(
                                                                    Align::Center,
                                                                ),
                                                                |ui| {
                                                                    ui.set_min_width(COUNT_W);
                                                                    ui.label(
                                                                        RichText::new(format!(
                                                                            "{} files",
                                                                            format_count(art.files)
                                                                        ))
                                                                        .size(10.5)
                                                                        .color(
                                                                            theme::TEXT_SECONDARY,
                                                                        ),
                                                                    );
                                                                },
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
            });

        if let Some(root) = toggle_expand {
            if !self.expanded_projects.remove(&root) {
                self.expanded_projects.insert(root);
            }
        }
        if let Some((paths, select)) = toggle_project_selection {
            for p in paths {
                if select {
                    self.selected.insert(p);
                } else {
                    self.selected.remove(&p);
                }
            }
        }
        if let Some((path, select)) = toggle_artifact {
            if select {
                self.selected.insert(path);
            } else {
                self.selected.remove(&path);
            }
        }
        if let Some(path) = open_path {
            if let Err(err) = open_in_explorer(&path) {
                self.message = Some((err.to_string(), true));
            }
        }
    }

    fn render_bottom_bar(&mut self, ui: &mut Ui, _ctx: &Context, can_purge: bool) {
        let Some(scan) = &self.scan else { return };
        let busy = self.is_busy();
        let (selected_bytes, selected_files, selected_projects) =
            compute_selected_summary(scan, &self.selected);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let right_w = 316.0;
            let left_w = (ui.available_width() - right_w).max(100.0);

            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 28.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    let summary = if self.selected.is_empty() {
                        "Select artifacts or projects to purge".to_owned()
                    } else {
                        format!(
                            "{} · {} artifacts ({selected_projects} projects) · {} files",
                            format_bytes(selected_bytes),
                            self.selected.len(),
                            format_count(selected_files)
                        )
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(&summary)
                                .size(12.0)
                                .strong()
                                .color(if self.selected.is_empty() {
                                    theme::TEXT_SECONDARY
                                } else {
                                    theme::TEXT_PRIMARY
                                }),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&summary);
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (btn_label, btn_style, btn_w) = match self.purge_mode {
                    PurgeMode::RecycleBin => (
                        "Purge to Recycle Bin",
                        ActionStyle::EmeraldSolid,
                        144.0,
                    ),
                    PurgeMode::Permanent => (
                        "Delete Permanently…",
                        ActionStyle::DangerSolid,
                        144.0,
                    ),
                };
                if theme::action_button(
                    ui,
                    btn_label,
                    Vec2::new(btn_w, 28.0),
                    btn_style,
                    !busy && can_purge && !self.selected.is_empty(),
                )
                .on_hover_text(match self.purge_mode {
                    PurgeMode::RecycleBin => {
                        "Safely move selected build & dependency folders to the Windows Recycle Bin"
                    }
                    PurgeMode::Permanent => {
                        "Fast permanent deletion (skips Recycle Bin; cannot be undone)"
                    }
                })
                .clicked()
                {
                    self.confirming = true;
                }

                ui.add_enabled_ui(!busy, |ui| {
                    ComboBox::from_id_salt("project_purge_mode")
                        .width(134.0)
                        .selected_text(self.purge_mode.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.purge_mode,
                                PurgeMode::RecycleBin,
                                "Recycle Bin (Safe)",
                            )
                            .on_hover_text("Moves folders to Windows Recycle Bin so they can be recovered.");
                            ui.selectable_value(
                                &mut self.purge_mode,
                                PurgeMode::Permanent,
                                "Permanent Delete",
                            )
                            .on_hover_text(
                                "Faster parallel deletion for huge node_modules / target trees. Cannot be undone.",
                            );
                        });
                });
            });
        });
    }

    fn render_confirmation_modal(&mut self, ctx: &Context, can_purge: bool) {
        if !self.confirming {
            return;
        }
        let Some(scan) = &self.scan else {
            self.confirming = false;
            return;
        };
        let (selected_bytes, selected_files, selected_projects) =
            compute_selected_summary(scan, &self.selected);
        let selected_list: Vec<(PathBuf, u64)> = scan
            .artifacts
            .iter()
            .filter(|a| self.selected.contains(&a.path))
            .map(|a| (a.path.clone(), a.bytes))
            .collect();

        let is_permanent = self.purge_mode == PurgeMode::Permanent;
        let title = if is_permanent {
            "Permanently delete selected artifacts?"
        } else {
            "Move selected artifacts to Recycle Bin?"
        };

        let mut open = true;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut confirmed = false;

        egui::Window::new(title)
            .id(egui::Id::new("confirm_project_purge"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(430.0)
            .max_width((ctx.screen_rect().width() - 36.0).clamp(240.0, 480.0))
            .show(ctx, |ui| {
                Frame::none()
                    .inner_margin(Margin::same(6.0))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} across {} folders ({selected_projects} projects · {} files)",
                                format_bytes(selected_bytes),
                                selected_list.len(),
                                format_count(selected_files)
                            ))
                            .size(13.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        if is_permanent {
                            Frame::none()
                                .fill(theme::MUTED_BG)
                                .stroke(Stroke::new(1.0_f32, theme::MUTED_BORDER))
                                .rounding(Rounding::same(6.0))
                                .inner_margin(Margin::symmetric(8.0, 6.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(
                                            "Permanent Delete bypasses the Recycle Bin and cannot be undone. Source files remain untouched, but you will need to rebuild or reinstall dependencies.",
                                        )
                                        .size(11.0)
                                        .color(theme::MUTED_FG),
                                    );
                                });
                        } else {
                            ui.label(
                                RichText::new(
                                    "Folders will be moved to the Windows Recycle Bin. You can restore them or empty the Recycle Bin afterward to reclaim disk space.",
                                )
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                            );
                        }

                        ui.add_space(6.0);
                        ScrollArea::vertical()
                            .id_salt("confirm_project_purge_list")
                            .max_height(150.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (path, bytes) in &selected_list {
                                    ui.horizontal(|ui| {
                                        let path_str = path.display().to_string();
                                        let path_w = (ui.available_width() - 74.0).max(80.0);
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(path_w, 18.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&path_str)
                                                            .size(10.5)
                                                            .color(theme::TEXT_SECONDARY),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&path_str);
                                            },
                                        );
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format_bytes(*bytes))
                                                        .size(10.5)
                                                        .strong()
                                                        .color(theme::TEXT_PRIMARY),
                                                );
                                            },
                                        );
                                    });
                                }
                            });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if ui.button("Cancel").clicked() {
                                cancel = true;
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let (lbl, style) = if is_permanent {
                                    ("Delete Permanently", ActionStyle::DangerSolid)
                                } else {
                                    ("Move to Recycle Bin", ActionStyle::EmeraldSolid)
                                };
                                if theme::action_button(
                                    ui,
                                    lbl,
                                    Vec2::new(142.0, 28.0),
                                    style,
                                    can_purge && !selected_list.is_empty(),
                                )
                                .clicked()
                                {
                                    confirmed = true;
                                }
                            });
                        });
                    });
            });

        if cancel || !open {
            self.confirming = false;
        } else if confirmed {
            self.confirming = false;
            self.start_purge(ctx);
        }
    }

    fn render_welcome_state(&self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(44.0, 38.0), Sense::hover());
            theme::draw_folder_icon(
                ui.painter(),
                icon_rect.center(),
                32.0,
                theme::CLEANER_ACCENT_LIGHT,
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("Reclaim gigabytes from old builds & dependencies")
                    .size(14.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Detects Rust target, Node node_modules/.next, Python .venv/__pycache__, Gradle/Maven, .NET bin/obj, CMake, Flutter, PHP, Swift, Unity & Godot caches — strictly manifest-verified and Git-safe.",
                )
                .size(11.5)
                .color(theme::TEXT_SECONDARY),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                for eco in ProjectEcosystem::ALL {
                    let (bg, bdr, fg) = ecosystem_colors(eco);
                    theme::draw_pill_badge(ui, eco.label(), bg, bdr, fg);
                }
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new("Pick a workspace above and click Scan to begin.")
                    .size(11.0)
                    .color(theme::TEXT_MUTED),
            );
        });
    }

    fn render_empty_scan_state(&self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("No reclaimable project artifacts found")
                    .size(13.5)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "All detected projects in this workspace are already clean (or their build folders are tracked in Git).",
                )
                .size(11.5)
                .color(theme::TEXT_SECONDARY),
            );
        });
    }
}

impl Drop for ProjectPurge {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            match &job.kind {
                JobKind::Scan { cancel, .. } | JobKind::Purge { cancel, .. } => {
                    cancel.store(true, Ordering::Relaxed);
                }
                JobKind::Folder => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Helpers
// ---------------------------------------------------------------------------

fn rebuild_project_groups_after_purge(scan: &mut ProjectScan) {
    let mut grouped: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    for (idx, art) in scan.artifacts.iter().enumerate() {
        total_bytes = total_bytes.saturating_add(art.bytes);
        total_files = total_files.saturating_add(art.files);
        grouped
            .entry(art.project_root.clone())
            .or_default()
            .push(idx);
    }
    let mut projects = Vec::with_capacity(grouped.len());
    for (root, mut indices) in grouped {
        indices.sort_by(|&a, &b| {
            scan.artifacts[b]
                .bytes
                .cmp(&scan.artifacts[a].bytes)
                .then_with(|| scan.artifacts[a].path.cmp(&scan.artifacts[b].path))
        });
        let first = &scan.artifacts[indices[0]];
        let proj_bytes = indices
            .iter()
            .fold(0u64, |acc, &i| acc.saturating_add(scan.artifacts[i].bytes));
        let proj_files = indices
            .iter()
            .fold(0u64, |acc, &i| acc.saturating_add(scan.artifacts[i].files));
        let last_modified_unix = indices
            .iter()
            .map(|&i| scan.artifacts[i].modified_unix)
            .max()
            .unwrap_or(0);
        let stale_days = indices
            .iter()
            .map(|&i| scan.artifacts[i].stale_days)
            .min()
            .unwrap_or(0);
        projects.push(project::ProjectGroup {
            name: first.project_name.clone(),
            root,
            ecosystem: first.ecosystem,
            total_bytes: proj_bytes,
            total_files: proj_files,
            last_modified_unix,
            stale_days,
            artifact_indices: indices,
        });
    }
    projects.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });
    scan.projects = projects;
    scan.total_bytes = total_bytes;
    scan.total_files = total_files;
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .copied()
        .map(str::to_owned)
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

#[inline]
fn cmp_ascii_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn compute_selected_summary(
    scan: &ProjectScan,
    selected: &HashSet<PathBuf>,
) -> (u64, u64, usize) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut projects = HashSet::new();
    for art in &scan.artifacts {
        if selected.contains(&art.path) {
            bytes = bytes.saturating_add(art.bytes);
            files = files.saturating_add(art.files);
            projects.insert(&art.project_root);
        }
    }
    (bytes, files, projects.len())
}

fn short_root_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

fn disambiguate_root_labels(roots: &[&PathBuf]) -> Vec<String> {
    let base: Vec<String> = roots.iter().map(|r| short_root_label(r)).collect();
    let mut counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(base.len());
    for lbl in &base {
        *counts.entry(lbl.to_ascii_lowercase()).or_insert(0) += 1;
    }

    let mut out: Vec<String> = roots
        .iter()
        .zip(&base)
        .map(|(path, lbl)| {
            if counts
                .get(&lbl.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
            {
                if let Some(hint) = root_disambiguator(path) {
                    return format!("{lbl} ({hint})");
                }
            }
            lbl.clone()
        })
        .collect();

    // If two paths share both folder name and drive letter (e.g. `C:\Users\dev\Projects` and
    // `C:\Work\Projects`), fall back to parent folder name for remaining duplicates.
    let mut out_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(out.len());
    for lbl in &out {
        *out_counts.entry(lbl.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for (idx, path) in roots.iter().enumerate() {
        if out_counts
            .get(&out[idx].to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
            > 1
        {
            if let Some(parent) = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy())
                .filter(|s| !s.is_empty())
            {
                out[idx] = format!("{} ({parent})", base[idx]);
            }
        }
    }
    out
}

fn root_disambiguator(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        path.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
    }
}

fn format_stale_badge(stale_days: u64) -> (String, Color32) {
    if stale_days == 0 {
        ("Today".to_owned(), theme::TEXT_MUTED)
    } else if stale_days >= 90 {
        (format!("{stale_days}d stale"), theme::MUTED_FG)
    } else if stale_days >= 30 {
        (format!("{stale_days}d stale"), theme::ACCENT_LIGHT)
    } else {
        (format!("{stale_days}d ago"), theme::TEXT_MUTED)
    }
}

fn ecosystem_colors(eco: ProjectEcosystem) -> (Color32, Color32, Color32) {
    match eco {
        ProjectEcosystem::Rust => (
            Color32::from_rgb(0x36, 0x20, 0x16),
            Color32::from_rgb(0x9A, 0x4A, 0x24),
            Color32::from_rgb(0xFB, 0x92, 0x3C),
        ),
        ProjectEcosystem::JavaScript => (
            Color32::from_rgb(0x34, 0x2B, 0x0D),
            Color32::from_rgb(0xA1, 0x7A, 0x1A),
            Color32::from_rgb(0xFA, 0xCC, 0x15),
        ),
        ProjectEcosystem::Python => (
            Color32::from_rgb(0x13, 0x29, 0x3A),
            Color32::from_rgb(0x25, 0x63, 0x8F),
            Color32::from_rgb(0x60, 0xA5, 0xFA),
        ),
        ProjectEcosystem::JavaGradleMaven => (
            Color32::from_rgb(0x30, 0x1B, 0x24),
            Color32::from_rgb(0x88, 0x34, 0x4D),
            Color32::from_rgb(0xFB, 0x71, 0x85),
        ),
        ProjectEcosystem::DotNet => (
            Color32::from_rgb(0x24, 0x1B, 0x38),
            Color32::from_rgb(0x5E, 0x43, 0x9E),
            Color32::from_rgb(0xC0, 0x84, 0xFC),
        ),
        ProjectEcosystem::CppCMake => (
            Color32::from_rgb(0x14, 0x2C, 0x30),
            Color32::from_rgb(0x22, 0x6A, 0x74),
            Color32::from_rgb(0x2D, 0xD4, 0xBF),
        ),
        ProjectEcosystem::FlutterDart => (
            theme::AUDIO_SOFT_BG,
            theme::AUDIO_BORDER,
            theme::AUDIO_ACCENT_LIGHT,
        ),
        ProjectEcosystem::Php => (
            Color32::from_rgb(0x1F, 0x22, 0x38),
            Color32::from_rgb(0x4F, 0x56, 0x94),
            Color32::from_rgb(0xA5, 0xB4, 0xFC),
        ),
        ProjectEcosystem::Swift => (
            Color32::from_rgb(0x36, 0x1E, 0x1B),
            Color32::from_rgb(0x9C, 0x42, 0x34),
            Color32::from_rgb(0xFC, 0xA5, 0xA5),
        ),
        ProjectEcosystem::Go => (
            Color32::from_rgb(0x10, 0x2C, 0x2E),
            Color32::from_rgb(0x1F, 0x74, 0x7A),
            Color32::from_rgb(0x5E, 0xEA, 0xD4),
        ),
        ProjectEcosystem::GameEngine => (
            theme::CLEANER_SOFT_BG,
            theme::CLEANER_BORDER,
            theme::CLEANER_ACCENT_LIGHT,
        ),
        ProjectEcosystem::Other => (theme::CONTROL_BG, theme::BORDER, theme::TEXT_SECONDARY),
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

fn all_workspaces_label(count: usize) -> String {
    format!("All workspaces ({count} folders)")
}

fn engine_badge_colors(engine: ProjectScanEngine) -> (Color32, Color32, Color32) {
    match engine {
        ProjectScanEngine::NtfsMft => (
            theme::CLEANER_SOFT_BG,
            theme::CLEANER_BORDER,
            theme::CLEANER_ACCENT_LIGHT,
        ),
        ProjectScanEngine::Win32Parallel => (
            theme::AUDIO_SOFT_BG,
            theme::AUDIO_BORDER,
            theme::AUDIO_ACCENT_LIGHT,
        ),
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format!("{:.2}s", ms as f64 / 1000.0)
    }
}

fn format_throughput(files_scanned: u64, duration_ms: u64) -> String {
    if files_scanned == 0 || duration_ms < 50 {
        return String::new();
    }
    let per_sec = (files_scanned as f64) / (duration_ms as f64 / 1000.0);
    if !per_sec.is_finite() || per_sec < 1.0 {
        return String::new();
    }
    if per_sec >= 1_000_000.0 {
        format!(" · {:.1}M files/s", per_sec / 1_000_000.0)
    } else if per_sec >= 1_000.0 {
        format!(" · {:.1}k files/s", per_sec / 1_000.0)
    } else {
        format!(" · {:.0} files/s", per_sec)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaner::project::{ProjectArtifact, ProjectGroup, PurgeSkippedItem};

    fn fixture_scan() -> ProjectScan {
        let root = PathBuf::from(r"E:\Projects");
        let rust_root = root.join("lumina-pro");
        let js_root = root.join("web-dashboard");
        let py_root = root.join("ml-lab");

        let artifacts = vec![
            ProjectArtifact {
                path: rust_root.join("target"),
                project_root: rust_root.clone(),
                project_name: "lumina-pro".into(),
                ecosystem: ProjectEcosystem::Rust,
                kind: "Cargo build",
                bytes: 2_500_000_000,
                files: 18_420,
                modified_unix: 1_700_000_000,
                stale_days: 5,
                git_verified: true,
            },
            ProjectArtifact {
                path: js_root.join("node_modules"),
                project_root: js_root.clone(),
                project_name: "web-dashboard".into(),
                ecosystem: ProjectEcosystem::JavaScript,
                kind: "JS dependencies",
                bytes: 840_000_000,
                files: 42_100,
                modified_unix: 1_690_000_000,
                stale_days: 65,
                git_verified: true,
            },
            ProjectArtifact {
                path: js_root.join(".next"),
                project_root: js_root.clone(),
                project_name: "web-dashboard".into(),
                ecosystem: ProjectEcosystem::JavaScript,
                kind: "Next.js build",
                bytes: 160_000_000,
                files: 1_240,
                modified_unix: 1_690_000_000,
                stale_days: 65,
                git_verified: true,
            },
            ProjectArtifact {
                path: py_root.join(".venv"),
                project_root: py_root.clone(),
                project_name: "ml-lab".into(),
                ecosystem: ProjectEcosystem::Python,
                kind: "Python venv",
                bytes: 420_000_000,
                files: 9_800,
                modified_unix: 1_680_000_000,
                stale_days: 120,
                git_verified: false,
            },
        ];

        let projects = vec![
            ProjectGroup {
                name: "lumina-pro".into(),
                root: rust_root,
                ecosystem: ProjectEcosystem::Rust,
                total_bytes: 2_500_000_000,
                total_files: 18_420,
                last_modified_unix: 1_700_000_000,
                stale_days: 5,
                artifact_indices: vec![0],
            },
            ProjectGroup {
                name: "web-dashboard".into(),
                root: js_root,
                ecosystem: ProjectEcosystem::JavaScript,
                total_bytes: 1_000_000_000,
                total_files: 43_340,
                last_modified_unix: 1_690_000_000,
                stale_days: 65,
                artifact_indices: vec![1, 2],
            },
            ProjectGroup {
                name: "ml-lab".into(),
                root: py_root,
                ecosystem: ProjectEcosystem::Python,
                total_bytes: 420_000_000,
                total_files: 9_800,
                last_modified_unix: 1_680_000_000,
                stale_days: 120,
                artifact_indices: vec![3],
            },
        ];

        ProjectScan {
            root,
            artifacts,
            projects,
            total_bytes: 3_920_000_000,
            total_files: 71_560,
            dirs_visited: 320,
            duration_ms: 145,
            limited: false,
        }
    }

    #[test]
    fn project_purge_layout_and_columns_align_at_supported_widths() {
        let mut purge = ProjectPurge::default();
        purge.path = r"E:\Projects".into();
        purge.discovered_roots = Some(vec![
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ]);
        purge.discovered_drives = Some(vec![PathBuf::from(r"C:\"), PathBuf::from(r"E:\")]);
        let scan = fixture_scan();
        purge.selected.insert(scan.artifacts[1].path.clone());
        purge.scan = Some(scan);
        purge.scan_stats = Some(ProjectScanStats {
            engine: ProjectScanEngine::NtfsMft,
            duration_ms: 145,
            dirs_visited: 320,
            files_scanned: 71_560,
            git_native_checks: 4,
            git_cli_calls: 0,
        });
        purge.scan_generation = 1;

        let ctx = Context::default();
        theme::apply_theme(&ctx);

        // Verify duplicate workspace folder names (`D:\Dev`, `E:\Dev`) get disambiguated chips.
        let dup_roots = [
            PathBuf::from(r"C:\Users\dev\GitHub"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ];
        let dup_refs: Vec<&PathBuf> = dup_roots.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&dup_refs),
            vec!["GitHub", "Dev (D:)", "Dev (E:)"]
        );

        let same_drive_dups = [
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"C:\Work\Projects"),
        ];
        let same_refs: Vec<&PathBuf> = same_drive_dups.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&same_refs),
            vec!["Projects (dev)", "Projects (Work)"]
        );

        for (width, height) in [(720.0, 560.0), (960.0, 680.0), (1200.0, 760.0)] {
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
                        purge.show(ui, true);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "Project Purge overflowed at {width}: min={:?}, avail={available}",
                            ui.min_rect()
                        );
                    });
                },
            );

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
                    .unwrap_or_else(|| panic!("missing label {label:?} at {width}x{height}"))
                    .0
            };

            // Verify key chrome & project rows render inside bounds
            let purge_btn = rect("Purge to Recycle Bin");
            assert!(
                purge_btn.bottom() <= height + 1.0,
                "Purge button clipped at {width}x{height}: {:?}",
                purge_btn
            );
            assert!(rect("Scan").right() <= width + 1.0);
            assert!(rect("lumina-pro").left() < rect("2.33 GB").left());

            // Verify right-aligned numeric columns align across project cards
            let r1 = rect("2.33 GB").right();
            let r2 = rect("954 MB").right();
            let r3 = rect("401 MB").right();
            assert!(
                (r1 - r2).abs() <= 1.5 && (r2 - r3).abs() <= 1.5,
                "size column misaligned at {width}: {r1}, {r2}, {r3}"
            );
        }
    }

    #[test]
    fn filters_stale_age_and_sorting_work_accurately() {
        let mut purge = ProjectPurge::default();
        purge.discovered_roots = Some(Vec::new());
        purge.discovered_drives = Some(Vec::new());
        purge.scan = Some(fixture_scan());
        purge.scan_generation = 1;

        // Default: Largest first -> lumina-pro (2.5G), web-dashboard (1.0G), ml-lab (420M)
        purge.ensure_view_cache();
        assert_eq!(purge.cached_projects.len(), 3);
        let scan = purge.scan.as_ref().unwrap();
        assert_eq!(scan.projects[purge.cached_projects[0].project_idx].name, "lumina-pro");
        assert_eq!(scan.projects[purge.cached_projects[1].project_idx].name, "web-dashboard");
        assert_eq!(scan.projects[purge.cached_projects[2].project_idx].name, "ml-lab");

        // Sort by oldest/stale first -> ml-lab (120d), web-dashboard (65d), lumina-pro (5d)
        purge.sort_mode = SortMode::OldestFirst;
        purge.ensure_view_cache();
        let scan = purge.scan.as_ref().unwrap();
        assert_eq!(scan.projects[purge.cached_projects[0].project_idx].name, "ml-lab");
        assert_eq!(scan.projects[purge.cached_projects[1].project_idx].name, "web-dashboard");
        assert_eq!(scan.projects[purge.cached_projects[2].project_idx].name, "lumina-pro");

        // Stale filter > 30 days excludes lumina-pro (5d)
        purge.stale_filter = StaleFilter::Days30;
        purge.ensure_view_cache();
        assert_eq!(purge.cached_projects.len(), 2);

        // Stale filter > 90 days keeps only ml-lab (120d)
        purge.stale_filter = StaleFilter::Days90;
        purge.ensure_view_cache();
        assert_eq!(purge.cached_projects.len(), 1);
        assert_eq!(
            purge.scan.as_ref().unwrap().projects[purge.cached_projects[0].project_idx].name,
            "ml-lab"
        );

        // Ecosystem filter + search
        purge.stale_filter = StaleFilter::All;
        purge.ecosystem_filter = Some(ProjectEcosystem::JavaScript);
        purge.search = ".next".into();
        purge.ensure_view_cache();
        assert_eq!(purge.cached_projects.len(), 1);
        assert_eq!(purge.cached_projects[0].visible_artifact_indices.len(), 1);
        assert_eq!(purge.cached_projects[0].visible_bytes, 160_000_000);
    }

    #[test]
    fn expanded_project_artifacts_and_post_purge_report_render_cleanly() {
        let mut purge = ProjectPurge::default();
        purge.path = r"E:\Projects".into();
        purge.discovered_roots = Some(Vec::new());
        purge.discovered_drives = Some(Vec::new());
        let scan = fixture_scan();
        purge.expanded_projects.insert(scan.projects[1].root.clone());
        purge.scan = Some(scan);
        purge.scan_generation = 1;
        purge.last_purge = Some(PostPurgeBanner {
            result: ProjectPurgeResult {
                mode: PurgeMode::Permanent,
                freed_bytes: 512 * 1024 * 1024,
                purged_paths: vec![PathBuf::from(r"E:\Projects\old\target")],
                partially_purged: Vec::new(),
                deleted_files: 4_200,
                deleted_dirs: 85,
                skipped: vec![PurgeSkippedItem {
                    path: PathBuf::from(r"E:\Projects\old\target\lock.pid"),
                    reason: SkippedItemReason::InUseLocked,
                    detail: "File is open in cargo.exe".into(),
                }],
                duration_ms: 95,
                cancelled: false,
            },
            expanded: true,
        });

        let ctx = Context::default();
        theme::apply_theme(&ctx);

        // Verify duplicate workspace folder names (`D:\Dev`, `E:\Dev`) get disambiguated chips.
        let dup_roots = [
            PathBuf::from(r"C:\Users\dev\GitHub"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ];
        let dup_refs: Vec<&PathBuf> = dup_roots.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&dup_refs),
            vec!["GitHub", "Dev (D:)", "Dev (E:)"]
        );

        let same_drive_dups = [
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"C:\Work\Projects"),
        ];
        let same_refs: Vec<&PathBuf> = same_drive_dups.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&same_refs),
            vec!["Projects (dev)", "Projects (Work)"]
        );
        for (width, height) in [(720.0, 680.0), (960.0, 720.0)] {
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
                        purge.show(ui, true);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "expanded Project Purge overflowed at {width}"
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
                texts.iter().any(|t| t.contains("Permanently deleted")),
                "missing purge report heading at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("In use / locked")),
                "missing skipped reason badge at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("node_modules")),
                "missing expanded artifact row at {width}"
            );
            assert!(
                texts.iter().any(|t| t.contains("JS dependencies")),
                "missing artifact kind badge at {width}"
            );
        }
    }

    #[test]
    fn streaming_scan_updates_projects_live_and_completes_with_telemetry() {
        let scan = fixture_scan();
        let (done_tx, done_rx) = mpsc::channel();
        let (art_tx, art_rx) = mpsc::channel();
        let progress = Arc::new(Mutex::new(ProjectStreamProgress {
            progress: ProjectScanProgress {
                phase: "Measuring artifacts",
                dirs_visited: 180,
                projects_found: 2,
                artifacts_found: 4,
                artifacts_measured: 2,
                bytes_found: 3_340_000_000,
                current_path: r"E:\Projects\web-dashboard\node_modules".into(),
                elapsed_ms: 210,
            },
            engine: ProjectScanEngine::NtfsMft,
            files_scanned: 60_520,
        }));

        let mut purge = ProjectPurge::default();
        purge.path = r"E:\Projects".into();
        purge.discovered_roots = Some(vec![
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ]);
        purge.discovered_drives = Some(vec![PathBuf::from(r"C:\"), PathBuf::from(r"E:\")]);
        purge.scan_roots = vec![PathBuf::from(r"E:\Projects")];
        purge.job = Some(ActiveJob {
            rx: done_rx,
            kind: JobKind::Scan {
                cancel: Arc::new(AtomicBool::new(false)),
                progress,
                artifact_rx: art_rx,
                multi_root: false,
            },
        });

        // Stream 2 artifacts while scan is still running (including a duplicate to verify dedup)
        art_tx.send(scan.artifacts[0].clone()).unwrap();
        art_tx.send(scan.artifacts[0].clone()).unwrap();
        art_tx.send(scan.artifacts[1].clone()).unwrap();
        assert!(!purge.poll());
        assert!(purge.is_scanning());
        assert_eq!(purge.scan.as_ref().unwrap().artifacts.len(), 2);
        assert_eq!(purge.scan.as_ref().unwrap().projects.len(), 2);

        let ctx = Context::default();
        theme::apply_theme(&ctx);

        // Verify duplicate workspace folder names (`D:\Dev`, `E:\Dev`) get disambiguated chips.
        let dup_roots = [
            PathBuf::from(r"C:\Users\dev\GitHub"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ];
        let dup_refs: Vec<&PathBuf> = dup_roots.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&dup_refs),
            vec!["GitHub", "Dev (D:)", "Dev (E:)"]
        );

        let same_drive_dups = [
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"C:\Work\Projects"),
        ];
        let same_refs: Vec<&PathBuf> = same_drive_dups.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&same_refs),
            vec!["Projects (dev)", "Projects (Work)"]
        );
        for (width, height) in [(720.0, 620.0), (960.0, 680.0)] {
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
                        purge.show(ui, true);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "streaming Project Purge overflowed at {width}"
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
                texts.contains(&"NTFS MFT"),
                "missing live engine pill at {width}"
            );
            assert!(
                texts.contains(&"lumina-pro"),
                "missing streamed project card while scanning at {width}"
            );
            assert!(
                texts.contains(&"Cancel"),
                "missing cancel button while scanning at {width}"
            );
        }

        // Complete the scan with full telemetry
        let final_stats = ProjectScanStats {
            engine: ProjectScanEngine::NtfsMft,
            duration_ms: 340,
            dirs_visited: 320,
            files_scanned: 71_560,
            git_native_checks: 4,
            git_cli_calls: 0,
        };
        done_tx
            .send(Ok(Completed::Scan(ProjectScanOutput {
                scan: scan.clone(),
                roots: vec![PathBuf::from(r"E:\Projects")],
                stats: final_stats,
            })))
            .unwrap();
        assert!(!purge.poll());
        assert!(!purge.is_scanning());
        assert_eq!(purge.scan_stats, Some(final_stats));
        assert_eq!(purge.scan.as_ref().unwrap().artifacts.len(), 4);
    }

    #[test]
    fn multi_workspace_drive_chips_and_admin_mft_tip_fit_without_overflow() {
        let mut purge = ProjectPurge::default();
        purge.is_elevated = false;
        purge.path = r"E:\".into();
        purge.discovered_roots = Some(vec![
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"D:\Workspaces\frontend"),
            PathBuf::from(r"E:\projectAgy2026"),
        ]);
        purge.discovered_drives = Some(vec![
            PathBuf::from(r"C:\"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"E:\"),
        ]);
        purge.scan = Some(fixture_scan());
        purge.scan_roots = vec![PathBuf::from(r"E:\")];
        purge.scan_stats = Some(ProjectScanStats {
            engine: ProjectScanEngine::Win32Parallel,
            duration_ms: 820,
            dirs_visited: 4_200,
            files_scanned: 145_000,
            git_native_checks: 12,
            git_cli_calls: 1,
        });
        purge.scan_generation = 1;

        let ctx = Context::default();
        theme::apply_theme(&ctx);

        // Verify duplicate workspace folder names (`D:\Dev`, `E:\Dev`) get disambiguated chips.
        let dup_roots = [
            PathBuf::from(r"C:\Users\dev\GitHub"),
            PathBuf::from(r"D:\Dev"),
            PathBuf::from(r"E:\Dev"),
        ];
        let dup_refs: Vec<&PathBuf> = dup_roots.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&dup_refs),
            vec!["GitHub", "Dev (D:)", "Dev (E:)"]
        );

        let same_drive_dups = [
            PathBuf::from(r"C:\Users\dev\Projects"),
            PathBuf::from(r"C:\Work\Projects"),
        ];
        let same_refs: Vec<&PathBuf> = same_drive_dups.iter().collect();
        assert_eq!(
            disambiguate_root_labels(&same_refs),
            vec!["Projects (dev)", "Projects (Work)"]
        );
        for (width, height) in [(720.0, 640.0), (960.0, 700.0), (1200.0, 760.0)] {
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
                        purge.show(ui, true);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "multi-workspace/drive chips overflowed at {width}: min={:?}, avail={available}",
                            ui.min_rect()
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
                texts.contains(&"Scan All Workspaces"),
                "missing Scan All Workspaces button at {width}"
            );
            assert!(
                texts.contains(&"Win32 Parallel"),
                "missing Win32 Parallel telemetry pill at {width}"
            );
            assert!(
                texts.contains(&"Run as Admin"),
                "missing Run as Admin MFT tip button at {width}"
            );
        }
    }

    #[test]
    fn cancelling_scan_preserves_streamed_artifacts_and_clears_busy_state() {
        let scan = fixture_scan();
        let (done_tx, done_rx) = mpsc::channel();
        let (art_tx, art_rx) = mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(ProjectStreamProgress::default()));

        let mut purge = ProjectPurge::default();
        purge.path = r"E:\Projects".into();
        purge.scan_roots = vec![PathBuf::from(r"E:\Projects")];
        purge.job = Some(ActiveJob {
            rx: done_rx,
            kind: JobKind::Scan {
                cancel: Arc::clone(&cancel_flag),
                progress,
                artifact_rx: art_rx,
                multi_root: false,
            },
        });

        art_tx.send(scan.artifacts[0].clone()).unwrap();
        assert!(!purge.poll());
        assert_eq!(purge.scan.as_ref().unwrap().artifacts.len(), 1);

        cancel_flag.store(true, Ordering::Relaxed);
        done_tx.send(Err(CleanerError::Cancelled)).unwrap();
        assert!(!purge.poll());
        assert!(!purge.is_busy());
        let (msg, is_err) = purge.message.as_ref().expect("cancel message");
        assert!(!is_err);
        assert!(msg.contains("1 artifacts"));
        assert_eq!(purge.scan.as_ref().unwrap().artifacts.len(), 1);
    }

    #[test]
    fn partial_permanent_purge_updates_remaining_artifact_size_and_triggers_refresh() {
        let mut purge = ProjectPurge::default();
        let scan = fixture_scan();
        let target_path = scan.artifacts[1].path.clone(); // web-dashboard/node_modules: 840 MB, 42_100 files
        purge.scan = Some(scan);
        purge.selected.insert(target_path.clone());

        let (tx, rx) = mpsc::channel();
        purge.job = Some(ActiveJob {
            rx,
            kind: JobKind::Purge {
                mode: PurgeMode::Permanent,
                cancel: Arc::new(AtomicBool::new(false)),
                progress: Arc::new(Mutex::new(ProjectPurgeProgress::default())),
            },
        });

        tx.send(Ok(Completed::Purged(ProjectPurgeResult {
            mode: PurgeMode::Permanent,
            freed_bytes: 800_000_000,
            purged_paths: Vec::new(),
            partially_purged: vec![project::PurgePartialItem {
                path: target_path.clone(),
                freed_bytes: 800_000_000,
                deleted_files: 42_000,
            }],
            deleted_files: 42_000,
            deleted_dirs: 120,
            skipped: vec![PurgeSkippedItem {
                path: target_path.join("busy.node"),
                reason: SkippedItemReason::InUseLocked,
                detail: "Locked".into(),
            }],
            duration_ms: 120,
            cancelled: false,
        })))
        .unwrap();

        let refreshed = purge.poll();
        assert!(
            refreshed,
            "partial purge that freed bytes must signal host to refresh drive free space"
        );
        let updated_scan = purge.scan.as_ref().unwrap();
        let remaining = updated_scan
            .artifacts
            .iter()
            .find(|a| a.path == target_path)
            .expect("partially purged folder remains listed");
        assert_eq!(remaining.bytes, 40_000_000);
        assert_eq!(remaining.files, 100);
        assert_eq!(updated_scan.total_bytes, 3_920_000_000 - 800_000_000);
    }
}
