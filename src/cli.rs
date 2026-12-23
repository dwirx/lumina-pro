use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use clap::Parser;

use crate::backend::{AudioManager, BrightnessManager};
use crate::types::{
    format_bytes, AdvisorySpaceHog, AudioError, AudioInfo, BrightnessError,
    CategoryItemInspection, CleanCategory, CleanExecutionResult, CleanGroup, CleanerError,
    DeepAnalysisSnapshot, DiskEntry, DriveInfo, ExtensionStat, FileSearchItem, MonitorInfo,
    OneClickCleanResult, OneClickOptions, ScanEngineKind,
};

/// Command-line options for `lumina-pro`.
///
/// Running with no arguments launches the desktop GUI.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "lumina-pro",
    version,
    about = "Lumina Pro — Windows Brightness, Volume, CCleaner+ Drive C: Cleaner & WizTree Disk Analyzer"
)]
pub struct CliArgs {
    /// List detected monitors and current audio output status
    #[arg(
        short,
        long,
        conflicts_with_all = [
            "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub list: bool,

    /// Show full status of all detected monitors and the active audio output device
    #[arg(
        long,
        conflicts_with_all = [
            "list", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub status: bool,

    /// Print current brightness percentage for the selected monitor (or all monitors)
    #[arg(
        short,
        long,
        conflicts_with_all = [
            "list", "status", "set", "inc", "dec", "reset",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub get: bool,

    /// Set brightness percentage (0..=100) for the selected monitor, or all monitors if omitted
    #[arg(
        short,
        long,
        value_name = "PERCENT",
        value_parser = clap::value_parser!(u8).range(0..=100),
        conflicts_with_all = [
            "list", "status", "get", "inc", "dec", "reset",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub set: Option<u8>,

    /// Increase brightness by N percentage points (1..=100)
    #[arg(
        long,
        value_name = "DELTA",
        value_parser = clap::value_parser!(u8).range(1..=100),
        conflicts_with_all = [
            "list", "status", "get", "set", "dec", "reset",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub inc: Option<u8>,

    /// Decrease brightness by N percentage points (1..=100)
    #[arg(
        long,
        value_name = "DELTA",
        value_parser = clap::value_parser!(u8).range(1..=100),
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "reset",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub dec: Option<u8>,

    /// Reset any software gamma ramps back to 100% linear identity
    #[arg(
        short,
        long,
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "monitor",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub reset: bool,

    /// Target monitor by ID (e.g. wmi-0, ddc-0) or 0-based index (e.g. 0, 1)
    #[arg(
        short,
        long,
        value_name = "ID|INDEX",
        conflicts_with_all = [
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub monitor: Option<String>,

    /// Print current master volume percentage, mute state, and active output device name
    #[arg(
        long = "volume-get",
        conflicts_with_all = [
            "list", "status", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub volume_get: bool,

    /// Set master system volume percentage (0..=100)
    #[arg(
        long = "volume-set",
        value_name = "PERCENT",
        value_parser = clap::value_parser!(u8).range(0..=100),
        conflicts_with_all = [
            "list", "status", "volume_get", "volume_inc", "volume_dec",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub volume_set: Option<u8>,

    /// Increase master system volume by N percentage points (1..=100)
    #[arg(
        long = "volume-inc",
        value_name = "DELTA",
        value_parser = clap::value_parser!(u8).range(1..=100),
        conflicts_with_all = [
            "list", "status", "volume_get", "volume_set", "volume_dec",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub volume_inc: Option<u8>,

    /// Decrease master system volume by N percentage points (1..=100)
    #[arg(
        long = "volume-dec",
        value_name = "DELTA",
        value_parser = clap::value_parser!(u8).range(1..=100),
        conflicts_with_all = [
            "list", "status", "volume_get", "volume_set", "volume_inc",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub volume_dec: Option<u8>,

    /// Mute the active audio output device
    #[arg(
        long,
        conflicts_with_all = [
            "list", "status", "volume_get", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub mute: bool,

    /// Unmute the active audio output device
    #[arg(
        long,
        conflicts_with_all = [
            "list", "status", "volume_get", "mute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub unmute: bool,

    /// Toggle mute state on the active audio output device
    #[arg(
        long = "toggle-mute",
        conflicts_with_all = [
            "list", "status", "volume_get", "mute", "unmute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub toggle_mute: bool,

    /// List all Windows logical drives with used/free/total space and usage bar
    #[arg(
        long,
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub drives: bool,

    /// Scan all Drive C: cleaner categories grouped by section and display reclaimable space
    #[arg(
        long = "clean-scan",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub clean_scan: bool,

    /// Preview complete item-level files/subfolders inside a cleanup category ID (e.g. user-temp)
    #[arg(
        long = "clean-details",
        value_name = "CATEGORY_ID",
        group = "limit_target",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub clean_details: Option<String>,

    /// Run cleanup on Safe Drive C: categories (combine with --include-dev or --dry-run)
    #[arg(
        long = "clean-run",
        group = "clean_action",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub clean_run: bool,

    /// One-Click Clean All: scan and clean all recommended Safe categories with a detailed report
    #[arg(
        long = "clean-all",
        group = "clean_action",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub clean_all: bool,

    /// Include Moderate / developer caches when running --clean-run or --clean-all
    #[arg(
        long = "include-dev",
        alias = "include-moderate",
        requires = "clean_action"
    )]
    pub include_dev: bool,

    /// Also empty the Windows Recycle Bin when running --clean-all
    #[arg(long = "include-recycle-bin", requires = "clean_all")]
    pub include_recycle_bin: bool,

    /// Preview what --clean-run or --clean-all would delete without removing any files
    #[arg(long = "dry-run", requires = "clean_action")]
    pub dry_run: bool,

    /// WizTree-style disk usage breakdown for PATH (defaults to C:\) with top folders & extensions
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "C:\\",
        value_name = "PATH",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub analyze: Option<String>,

    /// Deep disk analysis for PATH (defaults to C:\): space accounting, advisory space hogs & top entries
    #[arg(
        long = "deep-analyze",
        num_args = 0..=1,
        default_missing_value = "C:\\",
        value_name = "PATH",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "top_files", "file_types", "open"
        ]
    )]
    pub deep_analyze: Option<String>,

    /// WizTree File View: find largest files in PATH (defaults to C:\)
    #[arg(
        long = "top-files",
        num_args = 0..=1,
        default_missing_value = "C:\\",
        value_name = "PATH",
        group = "limit_target",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "file_types", "open"
        ]
    )]
    pub top_files: Option<String>,

    /// Filter --top-files results by substring or wildcard pattern (e.g. "*.mp4", "cache")
    #[arg(long, value_name = "PATTERN", requires = "top_files")]
    pub filter: Option<String>,

    /// Filter --top-files results by exact extension (e.g. "mp4" or ".log")
    #[arg(long, value_name = "EXT", requires = "top_files")]
    pub ext: Option<String>,

    /// Maximum number of items to print for --top-files or --clean-details (1..=1000)
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u16).range(1..=1000),
        requires = "limit_target"
    )]
    pub limit: Option<u16>,

    /// WizTree File Types breakdown by extension for PATH (defaults to C:\)
    #[arg(
        long = "file-types",
        num_args = 0..=1,
        default_missing_value = "C:\\",
        value_name = "PATH",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "open"
        ]
    )]
    pub file_types: Option<String>,

    /// Open a folder, file, or "recycle-bin" directly in Windows Explorer
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types"
        ]
    )]
    pub open: Option<String>,

    /// Launch a GUI tab (controls, clean, system-cleanup, project-purge, apps, startup, optimize, analyze, status, charging, network, network:applications, or storage)
    #[arg(long, value_name = "TAB")]
    pub tab: Option<String>,

    /// Launch the GUI directly hidden in the Windows system tray (background monitoring mode)
    #[arg(
        long,
        alias = "minimized",
        conflicts_with_all = [
            "list", "status", "get", "set", "inc", "dec", "reset", "monitor",
            "volume_get", "volume_set", "volume_inc", "volume_dec",
            "mute", "unmute", "toggle_mute",
            "drives", "clean_scan", "clean_details", "clean_run", "clean_all",
            "analyze", "deep_analyze", "top_files", "file_types", "open"
        ]
    )]
    pub background: bool,

    /// Internal flag forwarded by UAC Administrator relaunch so the elevated process waits for
    /// and cleanly takes over the single-instance lock instead of focusing the exiting process.
    #[arg(long = "elevated-relaunch", hide = true)]
    pub elevated_relaunch: bool,

    /// Serve Model Context Protocol on stdin/stdout. See docs/mcp.md.
    #[arg(long, exclusive = true)]
    pub mcp: bool,
}

impl CliArgs {
    /// Returns `true` when any CLI flag was supplied (as opposed to launching the GUI).
    pub fn has_cli_mode(&self) -> bool {
        self.list
            || self.status
            || self.has_brightness_action()
            || self.has_audio_action()
            || self.has_cleaner_action()
            || self.monitor.is_some()
    }

    /// Returns `true` when a brightness command flag was supplied.
    pub fn has_brightness_action(&self) -> bool {
        self.get || self.set.is_some() || self.inc.is_some() || self.dec.is_some() || self.reset
    }

    /// Returns `true` when a volume or mute command flag was supplied.
    pub fn has_audio_action(&self) -> bool {
        self.volume_get
            || self.volume_set.is_some()
            || self.volume_inc.is_some()
            || self.volume_dec.is_some()
            || self.mute
            || self.unmute
            || self.toggle_mute
    }

    /// Returns `true` when a disk/cleaner CLI flag was supplied.
    pub fn has_cleaner_action(&self) -> bool {
        self.drives
            || self.clean_scan
            || self.clean_details.is_some()
            || self.clean_run
            || self.clean_all
            || self.analyze.is_some()
            || self.deep_analyze.is_some()
            || self.top_files.is_some()
            || self.file_types.is_some()
            || self.open.is_some()
    }
}

/// Internal abstraction over [`BrightnessManager`] to make CLI behavior unit-testable.
pub trait BrightnessBackend {
    fn monitors(&mut self) -> &[MonitorInfo];
    fn set_brightness(&mut self, monitor_id: &str, percent: u8) -> Result<u8, BrightnessError>;
    fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)>;
    fn adjust_brightness(&mut self, monitor_id: &str, delta: i16) -> Result<u8, BrightnessError>;
    fn reset_software_gamma(&mut self) -> Result<(), BrightnessError>;
}

impl BrightnessBackend for BrightnessManager {
    fn monitors(&mut self) -> &[MonitorInfo] {
        BrightnessManager::monitors(self)
    }

    fn set_brightness(&mut self, monitor_id: &str, percent: u8) -> Result<u8, BrightnessError> {
        BrightnessManager::set_brightness(self, monitor_id, percent)
    }

    fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)> {
        BrightnessManager::set_all_brightness(self, percent)
    }

    fn adjust_brightness(&mut self, monitor_id: &str, delta: i16) -> Result<u8, BrightnessError> {
        BrightnessManager::adjust_brightness(self, monitor_id, delta)
    }

    fn reset_software_gamma(&mut self) -> Result<(), BrightnessError> {
        BrightnessManager::reset_software_gamma(self)
    }
}

/// Internal abstraction over [`AudioManager`] to make CLI volume behavior unit-testable.
pub trait AudioBackend {
    fn info(&mut self) -> Option<&AudioInfo>;
    fn refresh(&mut self) -> Result<AudioInfo, AudioError>;
    fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError>;
    fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError>;
    fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError>;
    fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError>;
}

impl AudioBackend for AudioManager {
    fn info(&mut self) -> Option<&AudioInfo> {
        AudioManager::info(self)
    }

    fn refresh(&mut self) -> Result<AudioInfo, AudioError> {
        AudioManager::refresh(self)
    }

    fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError> {
        AudioManager::set_volume(self, percent)
    }

    fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError> {
        AudioManager::adjust_volume(self, delta)
    }

    fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError> {
        AudioManager::set_muted(self, muted)
    }

    fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError> {
        AudioManager::toggle_mute(self)
    }
}

/// Summary of a completed `--analyze` / `--file-types` scan for CLI output & unit testing.
#[derive(Debug, Clone)]
pub struct AnalyzeSummary {
    pub root: PathBuf,
    pub engine: ScanEngineKind,
    pub total_bytes: u64,
    pub total_allocated_bytes: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub duration_ms: u64,
    pub entries: Vec<DiskEntry>,
    pub extension_stats: Vec<ExtensionStat>,
}

/// Summary of a completed `--top-files` scan for CLI output & unit testing.
#[derive(Debug, Clone)]
pub struct TopFilesSummary {
    pub root: PathBuf,
    pub engine: ScanEngineKind,
    pub total_files: u64,
    pub duration_ms: u64,
    pub items: Vec<FileSearchItem>,
}

/// Internal abstraction over `crate::cleaner` to make disk/cleaner CLI behavior unit-testable.
pub trait CleanerBackend {
    fn list_drives(&mut self) -> Vec<DriveInfo>;
    fn scan_clean_categories(&mut self) -> Vec<CleanCategory>;
    fn inspect_category_items(
        &mut self,
        category: &CleanCategory,
        limit: Option<usize>,
    ) -> CategoryItemInspection;
    fn scan_advisory_space_hogs(&mut self) -> Vec<AdvisorySpaceHog>;
    fn deep_analysis(
        &mut self,
        root: &Path,
        scanned_bytes: u64,
        scanned_allocated_bytes: u64,
    ) -> DeepAnalysisSnapshot;
    fn clean_categories(
        &mut self,
        categories: &[CleanCategory],
        selected_ids: &[String],
        dry_run: bool,
    ) -> CleanExecutionResult;
    fn one_click_clean(&mut self, options: OneClickOptions) -> OneClickCleanResult;
    fn analyze_path(&mut self, path: &Path) -> Result<AnalyzeSummary, CleanerError>;
    fn top_files_in_path(
        &mut self,
        path: &Path,
        query: &str,
        ext_filter: Option<&str>,
        limit: usize,
    ) -> Result<TopFilesSummary, CleanerError>;
    fn open_in_explorer(&mut self, path: &Path) -> Result<(), CleanerError>;
    fn open_recycle_bin(&mut self) -> Result<(), CleanerError>;
}

/// Resolve a `--monitor <id|index>` selector against the current monitor list.
pub fn resolve_monitor<'a>(
    monitors: &'a [MonitorInfo],
    selector: &str,
) -> Result<&'a MonitorInfo, BrightnessError> {
    let query = selector.trim();
    if query.is_empty() {
        return Err(BrightnessError::NotFound(selector.to_string()));
    }

    // 1. Exact ID match (case-insensitive)
    if let Some(m) = monitors.iter().find(|m| m.id.eq_ignore_ascii_case(query)) {
        return Ok(m);
    }

    // 2. 0-based index match
    if let Ok(index) = query.parse::<usize>() {
        if let Some(m) = monitors.get(index) {
            return Ok(m);
        }
    }

    // 3. Exact GDI device name match (case-insensitive)
    if let Some(m) = monitors
        .iter()
        .find(|m| m.device_name.eq_ignore_ascii_case(query))
    {
        return Ok(m);
    }

    Err(BrightnessError::NotFound(selector.to_string()))
}

/// Execute the requested CLI command(s) using `stdout` and `stderr` writers.
pub fn execute_cli<B, A, C, WOut, WErr>(
    args: &CliArgs,
    brightness: &mut B,
    audio: &mut A,
    cleaner: &mut C,
    out: &mut WOut,
    err: &mut WErr,
) -> Result<()>
where
    B: BrightnessBackend,
    A: AudioBackend,
    C: CleanerBackend,
    WOut: Write,
    WErr: Write,
{
    if args.list || args.status {
        handle_list(brightness.monitors(), audio.info(), out)?;
        return Ok(());
    }

    if args.drives {
        return handle_drives(&cleaner.list_drives(), out);
    }

    if args.clean_scan {
        let categories = cleaner.scan_clean_categories();
        let hogs = cleaner.scan_advisory_space_hogs();
        return handle_clean_scan(&categories, &hogs, out);
    }

    if let Some(category_id) = args.clean_details.as_deref() {
        let categories = cleaner.scan_clean_categories();
        let limit = args.limit.map(usize::from).or(Some(100));
        return handle_clean_details(cleaner, &categories, category_id, limit, out);
    }

    if args.clean_run {
        return handle_clean_run(cleaner, args.include_dev, args.dry_run, out);
    }

    if args.clean_all {
        return handle_clean_all(
            cleaner,
            OneClickOptions {
                include_moderate: args.include_dev,
                include_recycle_bin: args.include_recycle_bin,
                dry_run: args.dry_run,
                existing_categories: None,
            },
            out,
        );
    }

    if let Some(path) = args.analyze.as_deref() {
        return handle_analyze(cleaner, Path::new(path), out);
    }

    if let Some(path) = args.deep_analyze.as_deref() {
        return handle_deep_analyze(cleaner, Path::new(path), out);
    }

    if let Some(path) = args.top_files.as_deref() {
        let query = args.filter.as_deref().unwrap_or("");
        let limit = usize::from(args.limit.unwrap_or(30));
        return handle_top_files(cleaner, Path::new(path), query, args.ext.as_deref(), limit, out);
    }

    if let Some(path) = args.file_types.as_deref() {
        return handle_file_types(cleaner, Path::new(path), out);
    }

    if let Some(target) = args.open.as_deref() {
        return handle_open(cleaner, target, out);
    }

    if args.monitor.is_some() && !args.has_brightness_action() {
        bail!("--monitor must be combined with --get, --set, --inc, or --dec");
    }

    if args.get {
        handle_get(brightness.monitors(), args.monitor.as_deref(), out)?;
    } else if let Some(percent) = args.set {
        handle_set(brightness, args.monitor.as_deref(), percent, out, err)?;
    } else if let Some(delta) = args.inc {
        handle_adjust(brightness, args.monitor.as_deref(), delta as i16, out, err)?;
    } else if let Some(delta) = args.dec {
        handle_adjust(brightness, args.monitor.as_deref(), -(delta as i16), out, err)?;
    } else if args.reset {
        brightness.reset_software_gamma()?;
        writeln!(out, "Software gamma ramps reset to 100%.")?;
    }

    if args.has_audio_action() {
        handle_audio(args, audio, out)?;
    }

    Ok(())
}

fn format_audio_line(info: &AudioInfo) -> String {
    let mute_label = if info.muted { " [Muted]" } else { "" };
    format!("{}%{} ({})", info.volume, mute_label, info.device_name)
}

fn format_ascii_bar(percent: f32, width: usize) -> String {
    let clamped = percent.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f32).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    format!("[{}{}]", "#".repeat(filled), "-".repeat(empty))
}

fn format_files_per_sec(files: u64, duration_ms: u64) -> String {
    let secs = (duration_ms.max(1) as f64) / 1000.0;
    let rate = (files as f64 / secs).round() as u64;
    format!("{rate} files/s")
}

fn handle_list<W: Write>(
    monitors: &[MonitorInfo],
    audio: Option<&AudioInfo>,
    out: &mut W,
) -> Result<()> {
    if monitors.is_empty() {
        writeln!(out, "No monitors detected.")?;
    } else {
        writeln!(out, "IDX  ID           METHOD     BRIGHTNESS  NAME")?;
        for (idx, m) in monitors.iter().enumerate() {
            let primary_tag = if m.is_primary { " [Primary]" } else { "" };
            writeln!(
                out,
                "{:<4} {:<12} {:<10} {:>3}%        {}{}",
                idx, m.id, m.method, m.brightness, m.name, primary_tag
            )?;
        }
    }

    match audio {
        Some(info) => writeln!(out, "\nAudio: {}", format_audio_line(info))?,
        None => writeln!(out, "\nAudio: No output device detected")?,
    }

    Ok(())
}

fn handle_drives<W: Write>(drives: &[DriveInfo], out: &mut W) -> Result<()> {
    if drives.is_empty() {
        writeln!(out, "No drives detected.")?;
        return Ok(());
    }

    writeln!(
        out,
        "DRIVE  TYPE        USED        FREE        TOTAL       USAGE                 LABEL"
    )?;
    for d in drives {
        let pct = d.used_percent();
        let bar = format_ascii_bar(pct, 12);
        let label = if d.label.is_empty() {
            "Local Disk"
        } else {
            d.label.as_str()
        };
        writeln!(
            out,
            "{:<6} {:<11} {:>10}  {:>10}  {:>10}  {} {:>5.1}%  {}",
            d.root,
            d.drive_type,
            format_bytes(d.used_bytes),
            format_bytes(d.free_bytes),
            format_bytes(d.total_bytes),
            bar,
            pct,
            label
        )?;
    }

    Ok(())
}

fn handle_clean_scan<W: Write>(
    categories: &[CleanCategory],
    advisory_hogs: &[AdvisorySpaceHog],
    out: &mut W,
) -> Result<()> {
    if categories.is_empty() {
        writeln!(out, "No cleanup categories found.")?;
        return Ok(());
    }

    let groups = [
        CleanGroup::WindowsSystem,
        CleanGroup::BrowsersApps,
        CleanGroup::GpuDev,
    ];

    let mut safe_bytes: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_files: u64 = 0;
    let mut printed_any_group = false;

    for group in groups {
        let group_cats: Vec<&CleanCategory> =
            categories.iter().filter(|c| c.group == group).collect();
        if group_cats.is_empty() {
            continue;
        }
        if printed_any_group {
            writeln!(out)?;
        }
        printed_any_group = true;

        let group_bytes: u64 = group_cats
            .iter()
            .fold(0u64, |acc, c| acc.saturating_add(c.size_bytes));
        writeln!(out, "== {} ({}) ==", group, format_bytes(group_bytes))?;
        writeln!(
            out,
            "ID                 TIER      FILES      SIZE        NAME"
        )?;

        for cat in group_cats {
            let tier = if cat.is_advanced { "Advanced" } else { "Safe" };
            let admin_note = if cat.requires_admin_hint {
                " [Admin]"
            } else {
                ""
            };
            writeln!(
                out,
                "{:<18} {:<9} {:>9}  {:>10}  {}{}",
                cat.id,
                tier,
                cat.file_count,
                format_bytes(cat.size_bytes),
                cat.name,
                admin_note
            )?;
            total_bytes = total_bytes.saturating_add(cat.size_bytes);
            total_files = total_files.saturating_add(cat.file_count);
            if !cat.is_advanced {
                safe_bytes = safe_bytes.saturating_add(cat.size_bytes);
            }
        }
    }

    writeln!(
        out,
        "\nReclaimable: {} safe ({} total across {} files)",
        format_bytes(safe_bytes),
        format_bytes(total_bytes),
        total_files
    )?;
    let (volumes, unassigned) = crate::cleaner::volume_estimates(categories);
    if !volumes.is_empty() || unassigned > 0 {
        writeln!(out, "Estimated by drive (categories may overlap):")?;
        for (root, bytes) in volumes {
            writeln!(out, "  {root}: {}", format_bytes(bytes))?;
        }
        if unassigned > 0 {
            writeln!(out, "  Drive not determined: {}", format_bytes(unassigned))?;
        }
    }
    for category in categories {
        if let Some(note) = &category.scan_note {
            writeln!(out, "  Scan note for {}: {note}", category.id)?;
        }
    }
    if !advisory_hogs.is_empty() {
        let advisory_total: u64 = advisory_hogs
            .iter()
            .fold(0u64, |acc, hog| acc.saturating_add(hog.size_bytes));
        writeln!(
            out,
            "\n== Deep Advisory Space Hogs ({}, read-only — never auto-deleted) ==",
            format_bytes(advisory_total)
        )?;
        writeln!(out, "KIND                    SIZE        NAME / PATH")?;
        for hog in advisory_hogs {
            writeln!(
                out,
                "{:<23} {:>10}  {} ({})",
                hog.kind.label(),
                format_bytes(hog.size_bytes),
                hog.name,
                hog.path.display()
            )?;
            writeln!(out, "    guidance: {}", hog.guidance)?;
        }
    }
    writeln!(
        out,
        "Tip: run `--clean-details <category-id>` for full item inspection or `--deep-analyze` for space accounting."
    )?;
    Ok(())
}

fn handle_clean_details<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    categories: &[CleanCategory],
    category_id: &str,
    limit: Option<usize>,
    out: &mut W,
) -> Result<()> {
    let query = category_id.trim();
    let cat = categories
        .iter()
        .find(|c| c.id.eq_ignore_ascii_case(query))
        .ok_or_else(|| {
            let available: Vec<&str> = categories.iter().map(|c| c.id.as_str()).collect();
            anyhow!(
                "unknown cleanup category '{}'. Available IDs: {}",
                category_id,
                available.join(", ")
            )
        })?;

    let tier = if cat.is_advanced { "Advanced" } else { "Safe" };
    writeln!(out, "{} ({}) [{} | {}]", cat.name, cat.id, cat.group, tier)?;
    writeln!(out, "  Description: {}", cat.description)?;
    writeln!(
        out,
        "  Summary:     {} across {} files",
        format_bytes(cat.size_bytes),
        cat.file_count
    )?;
    if !cat.open_path.as_os_str().is_empty() {
        writeln!(out, "  Location:    {}", cat.open_path.display())?;
    }
    for (root, bytes) in &cat.volume_bytes {
        writeln!(out, "  {root} estimate: {}", format_bytes(*bytes))?;
    }
    if let Some(note) = &cat.scan_note {
        writeln!(out, "  Scan note: {note}")?;
    }

    let inspection = cleaner.inspect_category_items(cat, limit);
    if !inspection.items.is_empty() {
        writeln!(
            out,
            "  Inspected:   {} item(s) ({} logical, {} allocated) in {} ms",
            inspection.total_items,
            format_bytes(inspection.total_bytes),
            format_bytes(inspection.total_allocated_bytes),
            inspection.duration_ms
        )?;
        if let Some(note) = &inspection.note {
            writeln!(out, "  Inspection note: {note}")?;
        }
        writeln!(
            out,
            "\nRANK  TYPE  SIZE        ALLOC       FILES    AGE   NAME / PATH"
        )?;
        for (idx, item) in inspection.items.iter().enumerate() {
            let kind = if item.is_dir { "DIR " } else { "FILE" };
            writeln!(
                out,
                "{:>4}  {}  {:>10}  {:>10}  {:>7}  {:>3}d  {} ({})",
                idx + 1,
                kind,
                format_bytes(item.size_bytes),
                format_bytes(item.allocated_bytes),
                item.file_count,
                item.age_days,
                item.name,
                item.path.display()
            )?;
            if let Some(safety) = &item.safety_note {
                writeln!(out, "      note: {safety}")?;
            }
        }
        if inspection.truncated {
            writeln!(
                out,
                "... showing {} of {} total item(s) (pass --limit <N> to show more).",
                inspection.items.len(),
                inspection.total_items
            )?;
        }
        return Ok(());
    }

    if cat.top_items.is_empty() {
        writeln!(out, "\nNo preview items found for this category.")?;
        return Ok(());
    }

    writeln!(out, "\nRANK  TYPE  SIZE        NAME / PATH")?;
    for (idx, item) in cat.top_items.iter().enumerate() {
        let kind = if item.is_dir { "DIR " } else { "FILE" };
        writeln!(
            out,
            "{:>4}  {}  {:>10}  {} ({})",
            idx + 1,
            kind,
            format_bytes(item.size_bytes),
            item.name,
            item.path.display()
        )?;
    }

    Ok(())
}

fn handle_clean_run<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    include_dev: bool,
    dry_run: bool,
    out: &mut W,
) -> Result<()> {
    let categories = cleaner.scan_clean_categories();
    let selected_ids: Vec<String> = categories
        .iter()
        .filter(|cat| {
            !cat.requires_admin_hint
                && !cat.is_recycle_bin
                && (!cat.is_advanced || (include_dev && cat.group == CleanGroup::GpuDev))
        })
        .map(|cat| cat.id.clone())
        .collect();

    if selected_ids.is_empty() {
        writeln!(out, "No matching cleanup categories to clean.")?;
        return Ok(());
    }

    let res = cleaner.clean_categories(&categories, &selected_ids, dry_run);
    let mode = if dry_run {
        "Dry run (no files deleted)"
    } else {
        "Cleanup complete"
    };
    let scope = if include_dev {
        "Safe + Developer"
    } else {
        "Safe only"
    };

    writeln!(
        out,
        "{mode} ({scope}, {} categories) in {} ms:",
        selected_ids.len(),
        res.duration_ms
    )?;
    writeln!(
        out,
        "  {}: {}  |  Files: {}  |  Dirs: {}  |  Skipped: {}",
        if dry_run { "Estimated" } else { "Data removed" },
        format_bytes(res.freed_bytes),
        res.deleted_files,
        res.deleted_dirs,
        res.skipped_files
    )?;
    for note in &res.notes {
        writeln!(out, "  Note: {note}")?;
    }
    if let Some(change) = &res.system_space {
        writeln!(out, "  {} free: {} -> {} (observed change {})", change.root,
            format_bytes(change.before), format_bytes(change.after), change.free_space_change())?;
    }
    Ok(())
}

fn handle_clean_all<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    options: OneClickOptions,
    out: &mut W,
) -> Result<()> {
    let dry_run = options.dry_run;
    let include_moderate = options.include_moderate;
    let include_recycle_bin = options.include_recycle_bin;
    let result = cleaner.one_click_clean(options);

    let mut scope_parts = vec!["Safe"];
    if include_moderate {
        scope_parts.push("Moderate");
    }
    if include_recycle_bin {
        scope_parts.push("Recycle Bin");
    }
    let scope = scope_parts.join(" + ");

    if result.selected_ids.is_empty() && result.execution.categories.is_empty() {
        writeln!(
            out,
            "One-Click Clean All ({scope}): nothing reclaimable found (scanned in {} ms).",
            result.scan_duration_ms
        )?;
        return Ok(());
    }

    let exec = &result.execution;
    let summary = &exec.summary;
    let mode = if dry_run {
        "One-Click Clean All — Dry run (no files deleted)"
    } else {
        "One-Click Clean All — Complete"
    };

    writeln!(
        out,
        "{mode} ({scope}, {}/{} categories, scan {} ms, clean {} ms):",
        exec.categories_cleaned,
        exec.total_categories_attempted,
        result.scan_duration_ms,
        summary.duration_ms
    )?;
    writeln!(
        out,
        "  {}: {}  |  Files: {}  |  Dirs: {}  |  Skipped: {}",
        if dry_run { "Estimated" } else { "Freed" },
        format_bytes(summary.freed_bytes),
        summary.deleted_files,
        summary.deleted_dirs,
        summary.skipped_files
    )?;

    if !exec.categories.is_empty() {
        writeln!(
            out,
            "\nCATEGORY           TIER      STATUS             FILES     SKIPPED   {}",
            if dry_run { "ESTIMATED" } else { "FREED" }
        )?;
        for cat in &exec.categories {
            writeln!(
                out,
                "{:<18} {:<9} {:<18} {:>8}  {:>8}  {:>10}",
                cat.id,
                cat.safety_tier.label(),
                cat.status.label(),
                cat.deleted_files,
                cat.skipped_files,
                format_bytes(cat.freed_bytes)
            )?;
            for skipped in cat.skipped_items.iter().take(5) {
                writeln!(
                    out,
                    "    skipped [{}]: {}",
                    skipped.reason.label(),
                    skipped.path.display()
                )?;
            }
            if cat.skipped_items.len() > 5 {
                writeln!(
                    out,
                    "    ... and {} more skipped item(s)",
                    cat.skipped_items.len() - 5
                )?;
            }
            if let Some(note) = &cat.note {
                writeln!(out, "    note: {note}")?;
            }
        }
    }

    for note in &summary.notes {
        writeln!(out, "  Note: {note}")?;
    }
    if let Some(change) = &summary.system_space {
        writeln!(
            out,
            "  {} free: {} -> {} (observed change {})",
            change.root,
            format_bytes(change.before),
            format_bytes(change.after),
            change.free_space_change()
        )?;
    }
    Ok(())
}

fn handle_analyze<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    path: &Path,
    out: &mut W,
) -> Result<()> {
    let summary = cleaner.analyze_path(path)?;

    writeln!(
        out,
        "Disk usage for {} [{}]",
        summary.root.display(),
        summary.engine
    )?;
    writeln!(
        out,
        "  Total: {} (Allocated: {}) | {} files, {} folders | {} ms ({})",
        format_bytes(summary.total_bytes),
        format_bytes(summary.total_allocated_bytes),
        summary.total_files,
        summary.total_dirs,
        summary.duration_ms,
        format_files_per_sec(summary.total_files, summary.duration_ms)
    )?;

    if summary.entries.is_empty() {
        writeln!(out, "\nNo entries found.")?;
    } else {
        writeln!(out, "\nTop Entries:")?;
        writeln!(out, "RANK  TYPE  SIZE        SHARE   NAME")?;
        for (idx, entry) in summary.entries.iter().take(20).enumerate() {
            let kind = if entry.is_dir { "DIR " } else { "FILE" };
            let pct = if summary.total_bytes == 0 {
                0.0
            } else {
                (entry.size_bytes as f64 / summary.total_bytes as f64) * 100.0
            };
            writeln!(
                out,
                "{:>4}  {}  {:>10}  {:>5.1}%  {}",
                idx + 1,
                kind,
                format_bytes(entry.size_bytes),
                pct,
                entry.name
            )?;
        }
    }

    if !summary.extension_stats.is_empty() {
        writeln!(out, "\nTop File Extensions:")?;
        writeln!(out, "RANK  EXT          CATEGORY    FILES      SIZE        SHARE")?;
        for (idx, stat) in summary.extension_stats.iter().take(10).enumerate() {
            let pct = if summary.total_bytes == 0 {
                0.0
            } else {
                (stat.size_bytes as f64 / summary.total_bytes as f64) * 100.0
            };
            writeln!(
                out,
                "{:>4}  {:<12} {:<11} {:>8}  {:>10}  {:>5.1}%",
                idx + 1,
                stat.ext,
                stat.category,
                stat.file_count,
                format_bytes(stat.size_bytes),
                pct
            )?;
        }
    }

    Ok(())
}

fn handle_deep_analyze<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    path: &Path,
    out: &mut W,
) -> Result<()> {
    let summary = cleaner.analyze_path(path)?;
    let deep = cleaner.deep_analysis(
        &summary.root,
        summary.total_bytes,
        summary.total_allocated_bytes,
    );

    writeln!(
        out,
        "Deep Disk Analysis for {} [{}]",
        summary.root.display(),
        summary.engine
    )?;
    writeln!(
        out,
        "  Scanned: {} (Allocated: {}) | {} files, {} folders | {} ms ({})",
        format_bytes(summary.total_bytes),
        format_bytes(summary.total_allocated_bytes),
        summary.total_files,
        summary.total_dirs,
        summary.duration_ms,
        format_files_per_sec(summary.total_files, summary.duration_ms)
    )?;

    if let Some(acc) = &deep.accounting {
        let privilege = if acc.elevated {
            "Administrator"
        } else {
            "Standard user"
        };
        writeln!(out, "\nDisk Space Accounting ({} · {}):", acc.volume_root, privilege)?;
        writeln!(
            out,
            "  Volume:      {} used / {} total ({} free)",
            format_bytes(acc.volume_used_bytes),
            format_bytes(acc.volume_total_bytes),
            format_bytes(acc.volume_free_bytes)
        )?;
        writeln!(
            out,
            "  Accounted:   {} logical ({} allocated)",
            format_bytes(acc.scanned_bytes),
            format_bytes(acc.scanned_allocated_bytes)
        )?;
        writeln!(
            out,
            "  Unaccounted: {} (protected/system/shadow copies)",
            format_bytes(acc.unaccounted_system_bytes)
        )?;
        if !acc.explanation.is_empty() {
            writeln!(out, "  Note:        {}", acc.explanation)?;
        }
    }

    if !deep.advisory_hogs.is_empty() {
        writeln!(
            out,
            "\nDeep Advisory Space Hogs ({} total, read-only — never auto-deleted):",
            format_bytes(deep.total_advisory_bytes)
        )?;
        writeln!(out, "KIND                    SIZE        NAME / PATH")?;
        for hog in &deep.advisory_hogs {
            writeln!(
                out,
                "{:<23} {:>10}  {} ({})",
                hog.kind.label(),
                format_bytes(hog.size_bytes),
                hog.name,
                hog.path.display()
            )?;
            writeln!(out, "    guidance: {}", hog.guidance)?;
        }
    }

    if !summary.entries.is_empty() {
        writeln!(out, "\nTop Entries:")?;
        writeln!(out, "RANK  TYPE  SIZE        SHARE   NAME")?;
        for (idx, entry) in summary.entries.iter().take(20).enumerate() {
            let kind = if entry.is_dir { "DIR " } else { "FILE" };
            let pct = if summary.total_bytes == 0 {
                0.0
            } else {
                (entry.size_bytes as f64 / summary.total_bytes as f64) * 100.0
            };
            writeln!(
                out,
                "{:>4}  {}  {:>10}  {:>5.1}%  {}",
                idx + 1,
                kind,
                format_bytes(entry.size_bytes),
                pct,
                entry.name
            )?;
        }
    }

    if !summary.extension_stats.is_empty() {
        writeln!(out, "\nTop File Extensions:")?;
        writeln!(out, "RANK  EXT          CATEGORY    FILES      SIZE        SHARE")?;
        for (idx, stat) in summary.extension_stats.iter().take(10).enumerate() {
            let pct = if summary.total_bytes == 0 {
                0.0
            } else {
                (stat.size_bytes as f64 / summary.total_bytes as f64) * 100.0
            };
            writeln!(
                out,
                "{:>4}  {:<12} {:<11} {:>8}  {:>10}  {:>5.1}%",
                idx + 1,
                stat.ext,
                stat.category,
                stat.file_count,
                format_bytes(stat.size_bytes),
                pct
            )?;
        }
    }

    Ok(())
}

fn handle_top_files<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    path: &Path,
    query: &str,
    ext_filter: Option<&str>,
    limit: usize,
    out: &mut W,
) -> Result<()> {
    let summary = cleaner.top_files_in_path(path, query, ext_filter, limit)?;

    writeln!(
        out,
        "Top files in {} [{}] ({} ms, {})",
        summary.root.display(),
        summary.engine,
        summary.duration_ms,
        format_files_per_sec(summary.total_files, summary.duration_ms)
    )?;

    if !query.is_empty() || ext_filter.is_some() {
        writeln!(
            out,
            "  Filters: query={:?}, ext={:?}, limit={}",
            query,
            ext_filter.unwrap_or("*"),
            limit
        )?;
    }

    if summary.items.is_empty() {
        writeln!(out, "No matching files found.")?;
        return Ok(());
    }

    writeln!(out, "\nRANK  SIZE        ALLOCATED   CATEGORY    PATH")?;
    for (idx, item) in summary.items.iter().enumerate() {
        writeln!(
            out,
            "{:>4}  {:>10}  {:>10}  {:<11} {}",
            idx + 1,
            format_bytes(item.size_bytes),
            format_bytes(item.allocated_bytes),
            item.category,
            item.path.display()
        )?;
    }

    Ok(())
}

fn handle_file_types<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    path: &Path,
    out: &mut W,
) -> Result<()> {
    let summary = cleaner.analyze_path(path)?;

    writeln!(
        out,
        "File types in {} [{}]",
        summary.root.display(),
        summary.engine
    )?;
    writeln!(
        out,
        "  Total: {} across {} files | {} ms ({})",
        format_bytes(summary.total_bytes),
        summary.total_files,
        summary.duration_ms,
        format_files_per_sec(summary.total_files, summary.duration_ms)
    )?;

    if summary.extension_stats.is_empty() {
        writeln!(out, "\nNo files found.")?;
        return Ok(());
    }

    writeln!(out, "\nRANK  EXT          CATEGORY    FILES      SIZE        SHARE")?;
    for (idx, stat) in summary.extension_stats.iter().take(25).enumerate() {
        let pct = if summary.total_bytes == 0 {
            0.0
        } else {
            (stat.size_bytes as f64 / summary.total_bytes as f64) * 100.0
        };
        writeln!(
            out,
            "{:>4}  {:<12} {:<11} {:>8}  {:>10}  {:>5.1}%",
            idx + 1,
            stat.ext,
            stat.category,
            stat.file_count,
            format_bytes(stat.size_bytes),
            pct
        )?;
    }

    Ok(())
}

fn handle_open<C: CleanerBackend, W: Write>(
    cleaner: &mut C,
    target: &str,
    out: &mut W,
) -> Result<()> {
    let trimmed = target.trim();
    if trimmed.eq_ignore_ascii_case("recycle-bin")
        || trimmed.eq_ignore_ascii_case("shell:RecycleBinFolder")
    {
        cleaner.open_recycle_bin()?;
        writeln!(out, "Opened Recycle Bin in Windows Explorer.")?;
        return Ok(());
    }

    let path = Path::new(trimmed);
    cleaner.open_in_explorer(path)?;
    writeln!(out, "Opened {} in Windows Explorer.", path.display())?;
    Ok(())
}

fn handle_get<W: Write>(
    monitors: &[MonitorInfo],
    selector: Option<&str>,
    out: &mut W,
) -> Result<()> {
    if monitors.is_empty() {
        bail!("no monitors detected");
    }

    if let Some(sel) = selector {
        let m = resolve_monitor(monitors, sel)?;
        writeln!(out, "{}%", m.brightness)?;
        return Ok(());
    }

    if monitors.len() == 1 {
        writeln!(out, "{}%", monitors[0].brightness)?;
    } else {
        for m in monitors {
            writeln!(out, "{} ({}): {}%", m.id, m.name, m.brightness)?;
        }
    }
    Ok(())
}

fn handle_set<B, WOut, WErr>(
    backend: &mut B,
    selector: Option<&str>,
    percent: u8,
    out: &mut WOut,
    err: &mut WErr,
) -> Result<()>
where
    B: BrightnessBackend,
    WOut: Write,
    WErr: Write,
{
    if let Some(sel) = selector {
        let target = resolve_monitor(backend.monitors(), sel)?.clone();
        let applied = backend.set_brightness(&target.id, percent)?;
        writeln!(out, "{} ({}): {}%", target.id, target.name, applied)?;
        return Ok(());
    }

    let names: std::collections::HashMap<String, String> = backend
        .monitors()
        .iter()
        .map(|m| (m.id.clone(), m.name.clone()))
        .collect();

    if names.is_empty() {
        bail!("no monitors detected");
    }

    let results = backend.set_all_brightness(percent);
    let mut failures = 0usize;

    for (id, res) in results {
        let display_name = names.get(&id).map(String::as_str).unwrap_or("Monitor");
        match res {
            Ok(applied) => writeln!(out, "{} ({}): {}%", id, display_name, applied)?,
            Err(e) => {
                failures += 1;
                writeln!(
                    err,
                    "Failed to set brightness for {} ({}): {}",
                    id, display_name, e
                )?;
            }
        }
    }

    if failures > 0 {
        return Err(anyhow!("failed to update {} monitor(s)", failures));
    }

    Ok(())
}

fn handle_adjust<B, WOut, WErr>(
    backend: &mut B,
    selector: Option<&str>,
    delta: i16,
    out: &mut WOut,
    err: &mut WErr,
) -> Result<()>
where
    B: BrightnessBackend,
    WOut: Write,
    WErr: Write,
{
    if let Some(sel) = selector {
        let target = resolve_monitor(backend.monitors(), sel)?.clone();
        let applied = backend.adjust_brightness(&target.id, delta)?;
        writeln!(out, "{} ({}): {}%", target.id, target.name, applied)?;
        return Ok(());
    }

    let targets: Vec<(String, String)> = backend
        .monitors()
        .iter()
        .map(|m| (m.id.clone(), m.name.clone()))
        .collect();

    if targets.is_empty() {
        bail!("no monitors detected");
    }

    let mut failures = 0usize;
    for (id, name) in targets {
        match backend.adjust_brightness(&id, delta) {
            Ok(applied) => writeln!(out, "{} ({}): {}%", id, name, applied)?,
            Err(e) => {
                failures += 1;
                writeln!(
                    err,
                    "Failed to adjust brightness for {} ({}): {}",
                    id, name, e
                )?;
            }
        }
    }

    if failures > 0 {
        return Err(anyhow!("failed to adjust {} monitor(s)", failures));
    }

    Ok(())
}

fn handle_audio<A, W>(args: &CliArgs, audio: &mut A, out: &mut W) -> Result<()>
where
    A: AudioBackend,
    W: Write,
{
    if args.volume_get {
        let info = audio.refresh()?;
        writeln!(out, "{}", format_audio_line(&info))?;
        return Ok(());
    }

    let mut latest: Option<AudioInfo> = None;

    if let Some(percent) = args.volume_set {
        latest = Some(audio.set_volume(percent)?);
    } else if let Some(delta) = args.volume_inc {
        latest = Some(audio.adjust_volume(delta as i16)?);
    } else if let Some(delta) = args.volume_dec {
        latest = Some(audio.adjust_volume(-(delta as i16))?);
    }

    if args.mute {
        latest = Some(audio.set_muted(true)?);
    } else if args.unmute {
        latest = Some(audio.set_muted(false)?);
    } else if args.toggle_mute {
        latest = Some(audio.toggle_mute()?);
    }

    if let Some(info) = latest {
        writeln!(out, "Volume: {}", format_audio_line(&info))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        CategoryCleanReport, CategoryCleanStatus, CleanFileSample, CleanSafetyTier, ControlMethod,
        DetailedCleanResult, FileCategory, SkippedItemDetail, SkippedItemReason,
    };

    struct MockBrightness {
        monitors: Vec<MonitorInfo>,
        reset_called: bool,
    }

    impl MockBrightness {
        fn sample() -> Self {
            Self {
                monitors: vec![
                    MonitorInfo {
                        id: "wmi-0".to_string(),
                        name: "Built-in Display".to_string(),
                        brightness: 70,
                        min: 0,
                        max: 100,
                        method: ControlMethod::Wmi,
                        is_primary: true,
                        device_name: r"\\.\DISPLAY1".to_string(),
                    },
                    MonitorInfo {
                        id: "ddc-0".to_string(),
                        name: "Dell U2723QE".to_string(),
                        brightness: 50,
                        min: 0,
                        max: 100,
                        method: ControlMethod::DdcCi,
                        is_primary: false,
                        device_name: r"\\.\DISPLAY2".to_string(),
                    },
                ],
                reset_called: false,
            }
        }
    }

    impl BrightnessBackend for MockBrightness {
        fn monitors(&mut self) -> &[MonitorInfo] {
            &self.monitors
        }

        fn set_brightness(&mut self, monitor_id: &str, percent: u8) -> Result<u8, BrightnessError> {
            if percent > 100 {
                return Err(BrightnessError::InvalidValue(percent));
            }
            let mon = self
                .monitors
                .iter_mut()
                .find(|m| m.id == monitor_id)
                .ok_or_else(|| BrightnessError::NotFound(monitor_id.to_string()))?;
            mon.brightness = percent;
            Ok(percent)
        }

        fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)> {
            let ids: Vec<String> = self.monitors.iter().map(|m| m.id.clone()).collect();
            ids.into_iter()
                .map(|id| {
                    let res = self.set_brightness(&id, percent);
                    (id, res)
                })
                .collect()
        }

        fn adjust_brightness(
            &mut self,
            monitor_id: &str,
            delta: i16,
        ) -> Result<u8, BrightnessError> {
            let mon = self
                .monitors
                .iter_mut()
                .find(|m| m.id == monitor_id)
                .ok_or_else(|| BrightnessError::NotFound(monitor_id.to_string()))?;
            let next = (mon.brightness as i16 + delta).clamp(0, 100) as u8;
            mon.brightness = next;
            Ok(next)
        }

        fn reset_software_gamma(&mut self) -> Result<(), BrightnessError> {
            self.reset_called = true;
            Ok(())
        }
    }

    struct MockAudio {
        info: Option<AudioInfo>,
    }

    impl MockAudio {
        fn sample() -> Self {
            Self {
                info: Some(AudioInfo {
                    device_name: "Speakers (Realtek Audio)".to_string(),
                    volume: 60,
                    muted: false,
                }),
            }
        }

        fn empty() -> Self {
            Self { info: None }
        }
    }

    impl AudioBackend for MockAudio {
        fn info(&mut self) -> Option<&AudioInfo> {
            self.info.as_ref()
        }

        fn refresh(&mut self) -> Result<AudioInfo, AudioError> {
            self.info.clone().ok_or(AudioError::NoDevice)
        }

        fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError> {
            if percent > 100 {
                return Err(AudioError::InvalidValue(percent));
            }
            let info = self.info.as_mut().ok_or(AudioError::NoDevice)?;
            info.volume = percent;
            Ok(info.clone())
        }

        fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError> {
            let info = self.info.as_mut().ok_or(AudioError::NoDevice)?;
            info.volume = (info.volume as i16 + delta).clamp(0, 100) as u8;
            Ok(info.clone())
        }

        fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError> {
            let info = self.info.as_mut().ok_or(AudioError::NoDevice)?;
            info.muted = muted;
            Ok(info.clone())
        }

        fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError> {
            let info = self.info.as_mut().ok_or(AudioError::NoDevice)?;
            info.muted = !info.muted;
            Ok(info.clone())
        }
    }

    struct MockCleaner {
        drives: Vec<DriveInfo>,
        categories: Vec<CleanCategory>,
        last_cleaned_ids: Vec<String>,
        last_dry_run: Option<bool>,
        last_one_click: Option<OneClickOptions>,
        last_opened_path: Option<PathBuf>,
        recycle_bin_opened: bool,
        last_top_files_query: Option<(String, Option<String>, usize)>,
    }

    impl MockCleaner {
        fn sample() -> Self {
            Self {
                drives: vec![
                    DriveInfo {
                        root: "C:\\".into(),
                        label: "Windows".into(),
                        drive_type: "Fixed".into(),
                        total_bytes: 500 * 1024u64.pow(3),
                        free_bytes: 150 * 1024u64.pow(3),
                        used_bytes: 350 * 1024u64.pow(3),
                    },
                    DriveInfo {
                        root: "E:\\".into(),
                        label: "Projects".into(),
                        drive_type: "Fixed".into(),
                        total_bytes: 1000 * 1024u64.pow(3),
                        free_bytes: 600 * 1024u64.pow(3),
                        used_bytes: 400 * 1024u64.pow(3),
                    },
                ],
                categories: vec![
                    CleanCategory {
                        id: "user-temp".into(),
                        name: "User Temporary Files".into(),
                        description: "Temporary files in %TEMP%".into(),
                        group: CleanGroup::WindowsSystem,
                        open_path: PathBuf::from(r"C:\Users\test\AppData\Local\Temp"),
                        paths: vec![PathBuf::from(r"C:\Users\test\AppData\Local\Temp")],
                        size_bytes: 512 * 1024 * 1024,
                        file_count: 120,
                        volume_bytes: Vec::new(),
                        scan_note: None,
                        top_items: vec![
                            CleanFileSample {
                                name: "installer_bundle.tmp".into(),
                                path: PathBuf::from(
                                    r"C:\Users\test\AppData\Local\Temp\installer_bundle.tmp",
                                ),
                                size_bytes: 300 * 1024 * 1024,
                                is_dir: false,
                            },
                            CleanFileSample {
                                name: "extract_dir".into(),
                                path: PathBuf::from(
                                    r"C:\Users\test\AppData\Local\Temp\extract_dir",
                                ),
                                size_bytes: 150 * 1024 * 1024,
                                is_dir: true,
                            },
                        ],
                        is_advanced: false,
                        is_recycle_bin: false,
                        requires_admin_hint: false,
                    },
                    CleanCategory {
                        id: "dev-cache".into(),
                        name: "Developer Package Caches".into(),
                        description: "npm, pip, cargo caches".into(),
                        group: CleanGroup::GpuDev,
                        open_path: PathBuf::from(r"C:\Users\test\.cargo"),
                        paths: vec![PathBuf::from(r"C:\Users\test\.cargo")],
                        size_bytes: 2 * 1024u64.pow(3),
                        file_count: 900,
                        volume_bytes: Vec::new(),
                        scan_note: None,
                        top_items: vec![],
                        is_advanced: true,
                        is_recycle_bin: false,
                        requires_admin_hint: false,
                    },
                ],
                last_cleaned_ids: Vec::new(),
                last_dry_run: None,
                last_one_click: None,
                last_opened_path: None,
                recycle_bin_opened: false,
                last_top_files_query: None,
            }
        }
    }

    impl CleanerBackend for MockCleaner {
        fn list_drives(&mut self) -> Vec<DriveInfo> {
            self.drives.clone()
        }

        fn scan_clean_categories(&mut self) -> Vec<CleanCategory> {
            self.categories.clone()
        }

        fn inspect_category_items(
            &mut self,
            category: &CleanCategory,
            limit: Option<usize>,
        ) -> CategoryItemInspection {
            use crate::types::CategoryItemDetail;

            let all_items = vec![
                CategoryItemDetail {
                    name: "installer_bundle.tmp".into(),
                    path: PathBuf::from(r"C:\Users\test\AppData\Local\Temp\installer_bundle.tmp"),
                    size_bytes: 300 * 1024 * 1024,
                    allocated_bytes: 300 * 1024 * 1024,
                    file_count: 1,
                    is_dir: false,
                    modified_unix: 1_760_000_000,
                    age_days: 14,
                    safety_note: None,
                },
                CategoryItemDetail {
                    name: "extract_dir".into(),
                    path: PathBuf::from(r"C:\Users\test\AppData\Local\Temp\extract_dir"),
                    size_bytes: 150 * 1024 * 1024,
                    allocated_bytes: 152 * 1024 * 1024,
                    file_count: 42,
                    is_dir: true,
                    modified_unix: 1_760_100_000,
                    age_days: 7,
                    safety_note: Some("Contains active lockfile".into()),
                },
            ];
            let total_items = all_items.len();
            let cap = limit.unwrap_or(total_items);
            let truncated = total_items > cap;
            let items: Vec<_> = all_items.into_iter().take(cap).collect();
            CategoryItemInspection {
                category_id: category.id.clone(),
                category_name: category.name.clone(),
                items,
                total_items,
                total_bytes: 450 * 1024 * 1024,
                total_allocated_bytes: 452 * 1024 * 1024,
                truncated,
                cancelled: false,
                duration_ms: 8,
                note: None,
            }
        }

        fn scan_advisory_space_hogs(&mut self) -> Vec<AdvisorySpaceHog> {
            use crate::types::AdvisoryHogKind;

            vec![
                AdvisorySpaceHog {
                    kind: AdvisoryHogKind::WindowsSystemFile,
                    name: "hiberfil.sys".into(),
                    path: PathBuf::from(r"C:\hiberfil.sys"),
                    size_bytes: 12 * 1024u64.pow(3),
                    is_dir: false,
                    guidance: "Run `powercfg /h off` as Administrator to disable hibernation."
                        .into(),
                },
                AdvisorySpaceHog {
                    kind: AdvisoryHogKind::WslVirtualDisk,
                    name: "Ubuntu (ext4.vhdx)".into(),
                    path: PathBuf::from(r"C:\Users\test\AppData\Local\Packages\Ubuntu\ext4.vhdx"),
                    size_bytes: 28 * 1024u64.pow(3),
                    is_dir: false,
                    guidance: "Compact with `wsl --shutdown` and `Optimize-VHD`.".into(),
                },
            ]
        }

        fn deep_analysis(
            &mut self,
            root: &Path,
            scanned_bytes: u64,
            scanned_allocated_bytes: u64,
        ) -> DeepAnalysisSnapshot {
            use crate::types::DiskSpaceAccounting;

            let hogs = self.scan_advisory_space_hogs();
            let total_advisory_bytes = hogs.iter().map(|h| h.size_bytes).sum();
            let volume_used = 350 * 1024u64.pow(3);
            let unaccounted = volume_used.saturating_sub(scanned_allocated_bytes.max(scanned_bytes));
            DeepAnalysisSnapshot {
                advisory_hogs: hogs,
                total_advisory_bytes,
                accounting: Some(DiskSpaceAccounting {
                    volume_root: root.display().to_string(),
                    volume_total_bytes: 500 * 1024u64.pow(3),
                    volume_used_bytes: volume_used,
                    volume_free_bytes: 150 * 1024u64.pow(3),
                    scanned_bytes,
                    scanned_allocated_bytes,
                    unaccounted_system_bytes: unaccounted,
                    elevated: false,
                    explanation: "Includes protected System Volume Information / Shadow Copies."
                        .into(),
                }),
                duration_ms: 19,
                cancelled: false,
            }
        }

        fn clean_categories(
            &mut self,
            categories: &[CleanCategory],
            selected_ids: &[String],
            dry_run: bool,
        ) -> CleanExecutionResult {
            self.last_cleaned_ids = selected_ids.to_vec();
            self.last_dry_run = Some(dry_run);
            let freed_bytes = categories
                .iter()
                .filter(|c| selected_ids.contains(&c.id))
                .map(|c| c.size_bytes)
                .sum();
            let deleted_files = categories
                .iter()
                .filter(|c| selected_ids.contains(&c.id))
                .map(|c| c.file_count)
                .sum();
            CleanExecutionResult {
                freed_bytes,
                deleted_files,
                deleted_dirs: 5,
                skipped_files: 1,
                duration_ms: 42,
                notes: vec![],
                system_space: None,
            }
        }

        fn one_click_clean(&mut self, options: OneClickOptions) -> OneClickCleanResult {
            let dry_run = options.dry_run;
            let include_moderate = options.include_moderate;
            self.last_one_click = Some(options);
            let mut reports = vec![CategoryCleanReport {
                id: "aged-user-temp".into(),
                name: "Aged Temp Files".into(),
                group: CleanGroup::WindowsSystem,
                safety_tier: CleanSafetyTier::Safe,
                freed_bytes: 512 * 1024 * 1024,
                deleted_files: 120,
                deleted_dirs: 4,
                skipped_files: 1,
                skipped_items: vec![SkippedItemDetail {
                    path: PathBuf::from(r"C:\Users\test\AppData\Local\Temp\locked.tmp"),
                    reason: SkippedItemReason::InUseLocked,
                    detail: "in use".into(),
                }],
                duration_ms: 15,
                status: CategoryCleanStatus::PartiallyCleaned,
                note: None,
            }];
            let mut selected_ids = vec!["aged-user-temp".to_string()];
            if include_moderate {
                selected_ids.push("dev-cache".to_string());
                reports.push(CategoryCleanReport {
                    id: "dev-cache".into(),
                    name: "Developer Package Caches".into(),
                    group: CleanGroup::GpuDev,
                    safety_tier: CleanSafetyTier::Moderate,
                    freed_bytes: 2 * 1024u64.pow(3),
                    deleted_files: 900,
                    deleted_dirs: 10,
                    skipped_files: 0,
                    skipped_items: vec![],
                    duration_ms: 25,
                    status: CategoryCleanStatus::Cleaned,
                    note: None,
                });
            }
            let freed_bytes: u64 = reports.iter().map(|r| r.freed_bytes).sum();
            let deleted_files: u64 = reports.iter().map(|r| r.deleted_files).sum();
            let deleted_dirs: u64 = reports.iter().map(|r| r.deleted_dirs).sum();
            let skipped_files: u64 = reports.iter().map(|r| r.skipped_files).sum();
            let total_categories_attempted = reports.len();
            OneClickCleanResult {
                scan_duration_ms: 12,
                scan_report: None,
                selected_ids,
                execution: DetailedCleanResult {
                    summary: CleanExecutionResult {
                        freed_bytes,
                        deleted_files,
                        deleted_dirs,
                        skipped_files,
                        duration_ms: 40,
                        notes: vec![],
                        system_space: None,
                    },
                    categories: reports,
                    dry_run,
                    cancelled: false,
                    total_categories_attempted,
                    categories_cleaned: total_categories_attempted,
                    categories_with_skips: 1,
                },
            }
        }

        fn analyze_path(&mut self, path: &Path) -> Result<AnalyzeSummary, CleanerError> {
            if path.as_os_str().is_empty() {
                return Err(CleanerError::InvalidPath("empty path".into()));
            }
            Ok(AnalyzeSummary {
                root: path.to_path_buf(),
                engine: ScanEngineKind::NtfsMft,
                total_bytes: 10 * 1024u64.pow(3),
                total_allocated_bytes: 10 * 1024u64.pow(3) + 4096,
                total_files: 5000,
                total_dirs: 320,
                duration_ms: 145,
                entries: vec![
                    DiskEntry {
                        name: "Users".into(),
                        path: path.join("Users"),
                        size_bytes: 6 * 1024u64.pow(3),
                        allocated_bytes: 6 * 1024u64.pow(3),
                        file_count: 3000,
                        dir_count: 200,
                        is_dir: true,
                        modified_unix: 1_700_000_000,
                        category: FileCategory::Other,
                    },
                    DiskEntry {
                        name: "pagefile.sys".into(),
                        path: path.join("pagefile.sys"),
                        size_bytes: 4 * 1024u64.pow(3),
                        allocated_bytes: 4 * 1024u64.pow(3),
                        file_count: 1,
                        dir_count: 0,
                        is_dir: false,
                        modified_unix: 1_700_000_000,
                        category: FileCategory::System,
                    },
                ],
                extension_stats: vec![
                    ExtensionStat {
                        ext: "sys".into(),
                        size_bytes: 4 * 1024u64.pow(3),
                        file_count: 12,
                        category: FileCategory::System,
                    },
                    ExtensionStat {
                        ext: "mp4".into(),
                        size_bytes: 3 * 1024u64.pow(3),
                        file_count: 8,
                        category: FileCategory::Video,
                    },
                ],
            })
        }

        fn top_files_in_path(
            &mut self,
            path: &Path,
            query: &str,
            ext_filter: Option<&str>,
            limit: usize,
        ) -> Result<TopFilesSummary, CleanerError> {
            self.last_top_files_query = Some((
                query.to_string(),
                ext_filter.map(str::to_string),
                limit,
            ));
            Ok(TopFilesSummary {
                root: path.to_path_buf(),
                engine: ScanEngineKind::NtfsMft,
                total_files: 5000,
                duration_ms: 120,
                items: vec![FileSearchItem {
                    name: "demo.mp4".into(),
                    path: path.join("Videos").join("demo.mp4"),
                    size_bytes: 2 * 1024u64.pow(3),
                    allocated_bytes: 2 * 1024u64.pow(3),
                    ext: "mp4".into(),
                    category: FileCategory::Video,
                    modified_unix: 1_700_000_000,
                }],
            })
        }

        fn open_in_explorer(&mut self, path: &Path) -> Result<(), CleanerError> {
            self.last_opened_path = Some(path.to_path_buf());
            Ok(())
        }

        fn open_recycle_bin(&mut self) -> Result<(), CleanerError> {
            self.recycle_bin_opened = true;
            Ok(())
        }
    }

    #[test]
    fn no_args_launches_gui() {
        let args = CliArgs::try_parse_from(["lumina-pro"]).unwrap();
        assert!(!args.has_cli_mode());
    }

    #[test]
    fn list_and_status_format_monitors_and_audio() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        for flag in ["--list", "--status"] {
            let args = CliArgs::try_parse_from(["lumina-pro", flag]).unwrap();
            let mut out = Vec::new();
            let mut err = Vec::new();

            execute_cli(
                &args,
                &mut brightness,
                &mut audio,
                &mut cleaner,
                &mut out,
                &mut err,
            )
            .unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("wmi-0"));
            assert!(text.contains("WMI       "));
            assert!(text.contains("70%"));
            assert!(text.contains("[Primary]"));
            assert!(text.contains("ddc-0"));
            assert!(text.contains("DDC/CI    "));
            assert!(text.contains("Dell U2723QE"));
            assert!(text.contains("Audio: 60% (Speakers (Realtek Audio))"));
            assert!(err.is_empty());
        }
    }

    #[test]
    fn list_handles_missing_audio_device_gracefully() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::empty();
        let mut cleaner = MockCleaner::sample();
        let args = CliArgs::try_parse_from(["lumina-pro", "--list"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();

        execute_cli(
            &args,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Audio: No output device detected"));
    }

    #[test]
    fn get_by_index_and_by_id() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_idx =
            CliArgs::try_parse_from(["lumina-pro", "--get", "--monitor", "1"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_idx,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), "50%");

        let args_id =
            CliArgs::try_parse_from(["lumina-pro", "--get", "--monitor", "WMI-0"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_id,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), "70%");
    }

    #[test]
    fn set_all_and_single_monitor() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_all = CliArgs::try_parse_from(["lumina-pro", "--set", "80"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_all,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(brightness.monitors[0].brightness, 80);
        assert_eq!(brightness.monitors[1].brightness, 80);

        let args_one =
            CliArgs::try_parse_from(["lumina-pro", "--set", "35", "--monitor", "ddc-0"])
                .unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_one,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(brightness.monitors[0].brightness, 80);
        assert_eq!(brightness.monitors[1].brightness, 35);
    }

    #[test]
    fn inc_and_dec_adjust_and_clamp() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_inc =
            CliArgs::try_parse_from(["lumina-pro", "--inc", "40", "--monitor", "0"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_inc,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(brightness.monitors[0].brightness, 100);

        let args_dec = CliArgs::try_parse_from(["lumina-pro", "--dec", "60"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_dec,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(brightness.monitors[0].brightness, 40);
        assert_eq!(brightness.monitors[1].brightness, 0);
    }

    #[test]
    fn reset_invokes_gamma_reset() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();
        let args = CliArgs::try_parse_from(["lumina-pro", "--reset"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();

        execute_cli(
            &args,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(brightness.reset_called);
        assert!(String::from_utf8(out).unwrap().contains("100%"));
    }

    #[test]
    fn volume_get_set_inc_dec_and_mute_controls() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_get = CliArgs::try_parse_from(["lumina-pro", "--volume-get"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_get,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "60% (Speakers (Realtek Audio))"
        );

        let args_set = CliArgs::try_parse_from(["lumina-pro", "--volume-set", "85"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_set,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(audio.info.as_ref().unwrap().volume, 85);

        let args_inc = CliArgs::try_parse_from(["lumina-pro", "--volume-inc", "30"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_inc,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(audio.info.as_ref().unwrap().volume, 100);

        let args_dec = CliArgs::try_parse_from(["lumina-pro", "--volume-dec", "45"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_dec,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(audio.info.as_ref().unwrap().volume, 55);

        let args_mute = CliArgs::try_parse_from(["lumina-pro", "--mute"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_mute,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(audio.info.as_ref().unwrap().muted);
        assert!(String::from_utf8(out).unwrap().contains("[Muted]"));

        let args_toggle = CliArgs::try_parse_from(["lumina-pro", "--toggle-mute"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_toggle,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(!audio.info.as_ref().unwrap().muted);

        let args_unmute =
            CliArgs::try_parse_from(["lumina-pro", "--volume-set", "40", "--unmute"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_unmute,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(audio.info.as_ref().unwrap().volume, 40);
        assert!(!audio.info.as_ref().unwrap().muted);
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "Volume: 40% (Speakers (Realtek Audio))"
        );
    }

    #[test]
    fn volume_commands_return_error_when_no_device() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::empty();
        let mut cleaner = MockCleaner::sample();
        let args = CliArgs::try_parse_from(["lumina-pro", "--volume-get"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = execute_cli(
            &args,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        );
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("no audio output device"));
    }

    #[test]
    fn drives_clean_scan_grouped_and_clean_details() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_drives = CliArgs::try_parse_from(["lumina-pro", "--drives"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_drives,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("C:\\"));
        assert!(text.contains("70.0%"));
        assert!(text.contains("Windows"));
        assert!(text.contains("E:\\"));
        assert!(text.contains("Projects"));

        let args_scan = CliArgs::try_parse_from(["lumina-pro", "--clean-scan"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_scan,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("== Windows System"));
        assert!(text.contains("== GPU & Developer"));
        assert!(text.contains("user-temp"));
        assert!(text.contains("Safe"));
        assert!(text.contains("dev-cache"));
        assert!(text.contains("Advanced"));
        assert!(text.contains("512 MB safe"));

        let args_details =
            CliArgs::try_parse_from(["lumina-pro", "--clean-details", "USER-TEMP"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_details,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("User Temporary Files"));
        assert!(text.contains("installer_bundle.tmp"));
        assert!(text.contains("300 MB"));
        assert!(text.contains("extract_dir"));

        let args_missing =
            CliArgs::try_parse_from(["lumina-pro", "--clean-details", "nonexistent"]).unwrap();
        let mut out = Vec::new();
        assert!(execute_cli(
            &args_missing,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err
        )
        .is_err());
    }

    #[test]
    fn clean_run_respects_safe_only_include_dev_and_dry_run() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_safe =
            CliArgs::try_parse_from(["lumina-pro", "--clean-run", "--dry-run"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_safe,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(cleaner.last_cleaned_ids, vec!["user-temp".to_string()]);
        assert_eq!(cleaner.last_dry_run, Some(true));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Dry run"));
        assert!(text.contains("512 MB"));

        let args_dev = CliArgs::try_parse_from([
            "lumina-pro",
            "--clean-run",
            "--include-dev",
            "--dry-run",
        ])
        .unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_dev,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            cleaner.last_cleaned_ids,
            vec!["user-temp".to_string(), "dev-cache".to_string()]
        );
        assert_eq!(cleaner.last_dry_run, Some(true));
        assert!(String::from_utf8(out).unwrap().contains("Safe + Developer"));
    }

    #[test]
    fn clean_all_runs_one_click_with_detailed_report_and_options() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args = CliArgs::try_parse_from(["lumina-pro", "--clean-all", "--dry-run"]).unwrap();
        assert!(args.has_cli_mode());
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let opts = cleaner.last_one_click.as_ref().unwrap();
        assert!(opts.dry_run);
        assert!(!opts.include_moderate);
        assert!(!opts.include_recycle_bin);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("One-Click Clean All — Dry run"));
        assert!(text.contains("aged-user-temp"));
        assert!(text.contains("In use / locked"));
        assert!(text.contains("locked.tmp"));
        assert!(err.is_empty());

        let args_mod = CliArgs::try_parse_from([
            "lumina-pro",
            "--clean-all",
            "--include-moderate",
            "--include-recycle-bin",
        ])
        .unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_mod,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let opts = cleaner.last_one_click.as_ref().unwrap();
        assert!(!opts.dry_run);
        assert!(opts.include_moderate);
        assert!(opts.include_recycle_bin);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("One-Click Clean All — Complete"));
        assert!(text.contains("Safe + Moderate + Recycle Bin"));
        assert!(text.contains("dev-cache"));
    }

    #[test]
    fn analyze_top_files_and_file_types_work_end_to_end() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_analyze = CliArgs::try_parse_from(["lumina-pro", "--analyze"]).unwrap();
        assert_eq!(args_analyze.analyze.as_deref(), Some("C:\\"));
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_analyze,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("NTFS MFT Turbo"));
        assert!(text.contains("files/s"));
        assert!(text.contains("Users"));
        assert!(text.contains("pagefile.sys"));
        assert!(text.contains("Top File Extensions:"));
        assert!(text.contains("mp4"));

        let args_top = CliArgs::try_parse_from([
            "lumina-pro",
            "--top-files",
            r"E:\Media",
            "--filter",
            "*.mp4",
            "--ext",
            "mp4",
            "--limit",
            "15",
        ])
        .unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_top,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            cleaner.last_top_files_query,
            Some(("*.mp4".to_string(), Some("mp4".to_string()), 15))
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("demo.mp4"));
        assert!(text.contains("Video"));

        let args_types = CliArgs::try_parse_from(["lumina-pro", "--file-types"]).unwrap();
        assert_eq!(args_types.file_types.as_deref(), Some("C:\\"));
        let mut out = Vec::new();
        execute_cli(
            &args_types,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("File types in C:\\"));
        assert!(text.contains("sys"));
        assert!(text.contains("mp4"));
    }

    #[test]
    fn open_handles_paths_and_recycle_bin() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_path = CliArgs::try_parse_from(["lumina-pro", "--open", r"C:\Temp"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_path,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(cleaner.last_opened_path, Some(PathBuf::from(r"C:\Temp")));

        let args_rb =
            CliArgs::try_parse_from(["lumina-pro", "--open", "recycle-bin"]).unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_rb,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert!(cleaner.recycle_bin_opened);
    }

    #[test]
    fn rejects_out_of_range_and_conflicting_flags() {
        assert!(CliArgs::try_parse_from(["lumina-pro", "--set", "101"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--inc", "0"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--dec", "101"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--list", "--get"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--list", "--status"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--volume-set", "101"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--volume-inc", "0"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--volume-dec", "101"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--mute", "--unmute"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--mute", "--toggle-mute"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--volume-get", "--mute"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--list", "--volume-get"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--reset", "--monitor", "0"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--dry-run"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--include-dev"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--include-recycle-bin"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--clean-run", "--clean-all"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--list", "--clean-all"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--filter", "*.mp4"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--ext", "mp4"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--limit", "10"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--top-files", "--limit", "0"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--drives", "--clean-scan"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--drives", "--list"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--analyze", "--file-types"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--deep-analyze", "--analyze"]).is_err());
        assert!(
            CliArgs::try_parse_from(["lumina-pro", "--deep-analyze", "--clean-scan"]).is_err()
        );
        assert!(CliArgs::try_parse_from(["lumina-pro", "--deep-analyze", "--list"]).is_err());
        assert!(
            CliArgs::try_parse_from(["lumina-pro", "--clean-scan", "--clean-details", "x"])
                .is_err()
        );
    }

    #[test]
    fn deep_analyze_and_clean_details_expose_space_accounting_advisory_hogs_and_item_limits() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        // --clean-scan includes Deep Advisory Space Hogs
        let args_scan = CliArgs::try_parse_from(["lumina-pro", "--clean-scan"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        execute_cli(
            &args_scan,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let scan_text = String::from_utf8(out).unwrap();
        assert!(scan_text.contains("Deep Advisory Space Hogs"));
        assert!(scan_text.contains("hiberfil.sys"));
        assert!(scan_text.contains("WSL2 Virtual Disk"));

        // --clean-details with --limit 1 prints detailed item inspection & truncation notice
        let args_details = CliArgs::try_parse_from([
            "lumina-pro",
            "--clean-details",
            "user-temp",
            "--limit",
            "1",
        ])
        .unwrap();
        let mut out = Vec::new();
        execute_cli(
            &args_details,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let details_text = String::from_utf8(out).unwrap();
        assert!(details_text.contains("Inspected:"));
        assert!(details_text.contains("installer_bundle.tmp"));
        assert!(details_text.contains("14d"));
        assert!(details_text.contains("showing 1 of 2 total item(s)"));

        // --deep-analyze defaults to C:\ and prints accounting + advisory hogs + top entries
        let args_deep = CliArgs::try_parse_from(["lumina-pro", "--deep-analyze"]).unwrap();
        assert_eq!(args_deep.deep_analyze.as_deref(), Some("C:\\"));
        let mut out = Vec::new();
        execute_cli(
            &args_deep,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err,
        )
        .unwrap();
        let deep_text = String::from_utf8(out).unwrap();
        assert!(deep_text.contains("Deep Disk Analysis for C:\\"));
        assert!(deep_text.contains("Disk Space Accounting"));
        assert!(deep_text.contains("Unaccounted:"));
        assert!(deep_text.contains("Deep Advisory Space Hogs"));
        assert!(deep_text.contains("hiberfil.sys"));
        assert!(deep_text.contains("Ubuntu (ext4.vhdx)"));
        assert!(deep_text.contains("Top Entries:"));
    }

    #[test]
    fn background_flag_launches_gui_mode_and_conflicts_with_cli_actions() {
        let bg = CliArgs::try_parse_from(["lumina-pro", "--background"]).unwrap();
        assert!(bg.background);
        assert!(!bg.has_cli_mode());

        let min_with_tab =
            CliArgs::try_parse_from(["lumina-pro", "--minimized", "--tab", "status"]).unwrap();
        assert!(min_with_tab.background);
        assert_eq!(min_with_tab.tab.as_deref(), Some("status"));
        assert!(!min_with_tab.has_cli_mode());

        assert!(CliArgs::try_parse_from(["lumina-pro", "--background", "--status"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--background", "--clean-scan"]).is_err());
        assert!(CliArgs::try_parse_from(["lumina-pro", "--background", "--deep-analyze"]).is_err());
    }

    #[test]
    fn elevated_relaunch_flag_launches_gui_mode_with_target_tab() {
        let args = CliArgs::try_parse_from([
            "lumina-pro",
            "--tab",
            "project-purge",
            "--elevated-relaunch",
        ])
        .unwrap();
        assert!(args.elevated_relaunch);
        assert!(!args.background);
        assert_eq!(args.tab.as_deref(), Some("project-purge"));
        assert!(!args.has_cli_mode());
    }

    #[test]
    fn monitor_without_brightness_action_returns_error() {
        let mut brightness = MockBrightness::sample();
        let mut audio = MockAudio::sample();
        let mut cleaner = MockCleaner::sample();

        let args_alone = CliArgs::try_parse_from(["lumina-pro", "--monitor", "0"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(execute_cli(
            &args_alone,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err
        )
        .is_err());

        let args_with_vol =
            CliArgs::try_parse_from(["lumina-pro", "--monitor", "0", "--volume-get"]).unwrap();
        assert!(execute_cli(
            &args_with_vol,
            &mut brightness,
            &mut audio,
            &mut cleaner,
            &mut out,
            &mut err
        )
        .is_err());
    }
}
