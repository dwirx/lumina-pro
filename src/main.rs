mod backend;
mod cleaner;
mod cli;
mod mcp;
mod types;
mod ui;

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use clap::Parser;

use crate::backend::{AudioManager, BrightnessManager};
use crate::cli::{
    execute_cli, AnalyzeSummary, AudioBackend, BrightnessBackend, CleanerBackend, CliArgs,
    TopFilesSummary,
};
use crate::types::{
    AdvisorySpaceHog, AudioError, AudioInfo, BrightnessError, CategoryItemInspection,
    CleanCategory, CleanExecutionResult, CleanerError, DeepAnalysisSnapshot, DriveInfo,
    MonitorInfo, OneClickCleanResult, OneClickOptions, ScanProgress,
};

/// Lazily initializes [`BrightnessManager`] only when a CLI command actually touches displays.
struct LazyBrightness(Option<BrightnessManager>);

impl LazyBrightness {
    fn new() -> Self {
        Self(None)
    }

    fn get_mut(&mut self) -> &mut BrightnessManager {
        self.0.get_or_insert_with(BrightnessManager::new)
    }
}

impl BrightnessBackend for LazyBrightness {
    fn monitors(&mut self) -> &[MonitorInfo] {
        self.get_mut().monitors()
    }

    fn set_brightness(&mut self, monitor_id: &str, percent: u8) -> Result<u8, BrightnessError> {
        self.get_mut().set_brightness(monitor_id, percent)
    }

    fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)> {
        self.get_mut().set_all_brightness(percent)
    }

    fn adjust_brightness(&mut self, monitor_id: &str, delta: i16) -> Result<u8, BrightnessError> {
        self.get_mut().adjust_brightness(monitor_id, delta)
    }

    fn reset_software_gamma(&mut self) -> Result<(), BrightnessError> {
        self.get_mut().reset_software_gamma()
    }
}

/// Lazily initializes [`AudioManager`] only when a CLI command actually touches audio.
struct LazyAudio(Option<AudioManager>);

impl LazyAudio {
    fn new() -> Self {
        Self(None)
    }

    fn get_mut(&mut self) -> &mut AudioManager {
        self.0.get_or_insert_with(AudioManager::new)
    }
}

impl AudioBackend for LazyAudio {
    fn info(&mut self) -> Option<&AudioInfo> {
        self.get_mut().info()
    }

    fn refresh(&mut self) -> Result<AudioInfo, AudioError> {
        self.get_mut().refresh()
    }

    fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError> {
        self.get_mut().set_volume(percent)
    }

    fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError> {
        self.get_mut().adjust_volume(delta)
    }

    fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError> {
        self.get_mut().set_muted(muted)
    }

    fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError> {
        self.get_mut().toggle_mute()
    }
}

/// Live Windows implementation of [`CleanerBackend`] delegating to `crate::cleaner`.
struct RealCleaner;

impl CleanerBackend for RealCleaner {
    fn list_drives(&mut self) -> Vec<DriveInfo> {
        cleaner::list_drives()
    }

    fn scan_clean_categories(&mut self) -> Vec<CleanCategory> {
        cleaner::scan_clean_categories(None)
    }

    fn inspect_category_items(
        &mut self,
        category: &CleanCategory,
        limit: Option<usize>,
    ) -> CategoryItemInspection {
        cleaner::inspect_category_items(category, limit, None)
    }

    fn scan_advisory_space_hogs(&mut self) -> Vec<AdvisorySpaceHog> {
        cleaner::scan_advisory_space_hogs(None)
    }

    fn deep_analysis(
        &mut self,
        root: &Path,
        scanned_bytes: u64,
        scanned_allocated_bytes: u64,
    ) -> DeepAnalysisSnapshot {
        cleaner::scan_deep_analysis(
            Some(root),
            Some(scanned_bytes),
            Some(scanned_allocated_bytes),
            None,
        )
    }

    fn clean_categories(
        &mut self,
        categories: &[CleanCategory],
        selected_ids: &[String],
        dry_run: bool,
    ) -> CleanExecutionResult {
        cleaner::clean_categories(categories, selected_ids, dry_run, None)
    }

    fn one_click_clean(&mut self, options: OneClickOptions) -> OneClickCleanResult {
        cleaner::run_one_click_clean(options, None, |_| {})
    }

    fn analyze_path(&mut self, path: &Path) -> Result<AnalyzeSummary, CleanerError> {
        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = cleaner::scan_disk_tree(path, progress, cancel)?;
        let root = tree.root().to_path_buf();
        let entries = tree.children_of(&root);
        Ok(AnalyzeSummary {
            root,
            engine: tree.engine(),
            total_bytes: tree.total_bytes(),
            total_allocated_bytes: tree.total_allocated_bytes(),
            total_files: tree.total_files(),
            total_dirs: tree.total_dirs(),
            duration_ms: tree.duration_ms(),
            entries,
            extension_stats: tree.extension_stats().to_vec(),
        })
    }

    fn top_files_in_path(
        &mut self,
        path: &Path,
        query: &str,
        ext_filter: Option<&str>,
        limit: usize,
    ) -> Result<TopFilesSummary, CleanerError> {
        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = cleaner::scan_disk_tree(path, progress, cancel)?;
        let root = tree.root().to_path_buf();
        let items = tree.top_files(query, ext_filter, limit);
        Ok(TopFilesSummary {
            root,
            engine: tree.engine(),
            total_files: tree.total_files(),
            duration_ms: tree.duration_ms(),
            items,
        })
    }

    fn open_in_explorer(&mut self, path: &Path) -> Result<(), CleanerError> {
        cleaner::open_in_explorer(path)
    }

    fn open_recycle_bin(&mut self) -> Result<(), CleanerError> {
        cleaner::open_recycle_bin()
    }
}

/// When launched in GUI mode directly (e.g. double-clicked from Explorer),
/// Windows creates a dedicated console owned solely by this process.
/// Detach it via `FreeConsole` so no stray console window stays open behind the GUI,
/// while preserving standard synchronous console I/O for CLI invocations.
#[cfg(windows)]
fn detach_console_if_sole_owner() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    let mut pids = [0u32; 2];
    // SAFETY: `pids` is a valid writable 2-element u32 slice passed to Win32 `GetConsoleProcessList`.
    let count = unsafe { GetConsoleProcessList(&mut pids) };
    if count == 1 {
        // SAFETY: This process is the sole owner of the attached console; detaching it is safe
        // and followed immediately by re-pointing std handles to NUL.
        unsafe {
            let _ = FreeConsole();
        }
        reset_std_handles_to_nul();
    }
}

/// After `FreeConsole` the process std handles still point at the destroyed
/// console, so every later `std::process::Command::spawn` that inherits them
/// fails with `ERROR_NOT_SUPPORTED` / `ERROR_INVALID_HANDLE`
/// (rust-lang/rust#100884). That broke opening Explorer/Recycle Bin, launching
/// uninstallers, and helper tools (cleanmgr, dism, powershell) in GUI mode.
/// Re-pointing the handles at the NUL device makes spawns work again.
#[cfg(windows)]
fn reset_std_handles_to_nul() {
    use std::fs::OpenOptions;
    use std::mem::forget;
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        SetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // Leak the wrappers on purpose: the OS handles must stay valid for the
    // lifetime of the process and are closed by the OS at exit.
    let input = OpenOptions::new().read(true).open("NUL").ok().map(|file| {
        let handle = HANDLE(file.as_raw_handle());
        forget(file);
        handle
    });
    let output = OpenOptions::new().write(true).open("NUL").ok().map(|file| {
        let handle = HANDLE(file.as_raw_handle());
        forget(file);
        handle
    });

    // SAFETY: `input` and `output` are valid, intentionally leaked OS file handles to NUL
    // that remain open for the lifetime of the process.
    unsafe {
        if let Some(handle) = input {
            let _ = SetStdHandle(STD_INPUT_HANDLE, handle);
        }
        if let Some(handle) = output {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
        }
    }
}

#[cfg(not(windows))]
fn detach_console_if_sole_owner() {}

fn run_mcp_tool(flags: &[String]) -> Result<String, String> {
    let mut argv = Vec::with_capacity(flags.len() + 1);
    argv.push("lumina-pro".to_string());
    argv.extend(flags.iter().cloned());
    let args = CliArgs::try_parse_from(&argv).map_err(|err| err.to_string())?;
    let mut brightness = LazyBrightness::new();
    let mut audio = LazyAudio::new();
    let mut cleaner = RealCleaner;
    let mut out = Vec::new();
    let mut err = Vec::new();
    match execute_cli(
        &args,
        &mut brightness,
        &mut audio,
        &mut cleaner,
        &mut out,
        &mut err,
    ) {
        Ok(()) => {
            let mut text = String::from_utf8_lossy(&out).into_owned();
            if !err.is_empty() {
                text.push_str(&String::from_utf8_lossy(&err));
            }
            Ok(text)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn run() -> anyhow::Result<()> {
    let args = CliArgs::parse();

    if args.mcp {
        return crate::mcp::serve(run_mcp_tool);
    }

    if args.has_cli_mode() {
        let mut brightness = LazyBrightness::new();
        let mut audio = LazyAudio::new();
        let mut cleaner_backend = RealCleaner;
        let mut stdout = io::stdout().lock();
        let mut stderr = io::stderr().lock();
        execute_cli(
            &args,
            &mut brightness,
            &mut audio,
            &mut cleaner_backend,
            &mut stdout,
            &mut stderr,
        )
    } else {
        detach_console_if_sole_owner();
        let start_hidden = args.background && !args.elevated_relaunch;
        let lock = if args.elevated_relaunch {
            backend::background::acquire_gui_instance_for_elevated_relaunch()
        } else {
            backend::background::acquire_gui_instance(args.tab.as_deref(), !start_hidden)
        };
        let _instance_guard = match lock {
            backend::background::InstanceLock::Primary(guard) => Some(guard),
            backend::background::InstanceLock::AlreadyRunning { activated_existing } => {
                match backend::background::resolve_existing_instance_action(
                    activated_existing,
                    start_hidden,
                    args.elevated_relaunch,
                ) {
                    backend::background::ExistingInstanceAction::ExitSilently => return Ok(()),
                    backend::background::ExistingInstanceAction::LaunchAnyway => None,
                    backend::background::ExistingInstanceAction::RetryThenFallbackLaunch => {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                        match backend::background::acquire_gui_instance(args.tab.as_deref(), true) {
                            backend::background::InstanceLock::Primary(guard) => Some(guard),
                            backend::background::InstanceLock::AlreadyRunning {
                                activated_existing: true,
                            } => return Ok(()),
                            backend::background::InstanceLock::AlreadyRunning {
                                activated_existing: false,
                            } => {
                                // No other Lumina Pro tray or main window could be found after
                                // retries; proceed so a stale/non-GUI mutex holder never prevents
                                // the user from opening the app.
                                None
                            }
                        }
                    }
                }
            }
        };
        ui::run_gui_deferred(ui::GuiLaunchOptions {
            initial_tab: args.tab,
            start_hidden,
        })
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
