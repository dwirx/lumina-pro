use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, CentralPanel, Color32, Context, CursorIcon, FontId, Frame, Key, Layout, Margin,
    Pos2, RichText, Rounding, ScrollArea, Sense, Stroke, TopBottomPanel, Ui, Vec2,
};

use crate::backend::tools::DoctorAction;
use crate::backend::local_storage::{LocalStorage, Preferences};
use crate::backend::{AudioManager, BrightnessManager};
use crate::types::{AudioError, AudioInfo, ControlMethod, MonitorInfo};
use crate::ui::brand_menu::{BrandMenuEvent, BrandMenuState};
use crate::ui::cleaner_tab::{CleanerFeedback, CleanerSubView, CleanerTab};
use crate::ui::theme::{self, SliderTone};
use crate::ui::{apps_tab::AppsTab, optimize_tab::OptimizeTab, status_tab::StatusTab};
use super::storage_tab::{Navigate as StorageNavigate, StorageTab};

/// Relaunches Lumina Pro with Windows Administrator elevation on `target_tab`, immediately
/// releasing the single-instance lock and signaling a clean non-tray-intercepted exit ONLY
/// when elevation succeeds (leaving the app open and unaffected on UAC cancel or error).
pub(crate) fn relaunch_as_admin(
    ctx: &Context,
    target_tab: Option<&str>,
) -> Result<(), crate::types::CleanerError> {
    crate::cleaner::relaunch_as_admin_for_tab(target_tab)?;
    ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
    ctx.request_repaint_of(egui::ViewportId::ROOT);
    Ok(())
}

// ---------------------------------------------------------------------------
// Constants & Presets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Controls,
    DiskCleaner,
    Apps,
    Optimize,
    Analyze,
    Status,
    Network,
    Storage,
}

impl ActiveTab {
    const NAVIGATION: [(Self, &str, f32); 8] = [
        (Self::Controls, "Controls", 85.0),
        (Self::DiskCleaner, "Clean", 67.0),
        (Self::Apps, "Apps", 63.0),
        (Self::Optimize, "Optimize", 88.0),
        (Self::Analyze, "Analyze", 79.0),
        (Self::Status, "Status", 71.0),
        (Self::Network, "Network", 85.0),
        (Self::Storage, "Storage", 82.0),
    ];

    fn palette(self) -> (Color32, Color32, Color32) {
        match self {
            Self::Controls | Self::Optimize => (
                theme::ACCENT_SOFT_BG,
                theme::ACCENT_BORDER,
                theme::ACCENT_LIGHT,
            ),
            Self::DiskCleaner | Self::Analyze | Self::Storage => (
                theme::CLEANER_SOFT_BG,
                theme::CLEANER_BORDER,
                theme::CLEANER_ACCENT_LIGHT,
            ),
            Self::Apps | Self::Status | Self::Network => (
                theme::AUDIO_SOFT_BG,
                theme::AUDIO_BORDER,
                theme::AUDIO_ACCENT_LIGHT,
            ),
        }
    }

    fn draw_icon(self, painter: &egui::Painter, center: Pos2, color: Color32) {
        match self {
            Self::Controls => theme::draw_sliders_icon(painter, center, 14.0, color),
            Self::DiskCleaner => theme::draw_drive_icon(painter, center, 14.0, color),
            Self::Apps => theme::draw_folder_icon(painter, center, 14.0, color),
            Self::Optimize => theme::draw_refresh_icon(painter, center, 5.5, color, 0.0),
            Self::Analyze => theme::draw_file_icon(painter, center, 13.0, color),
            Self::Status => draw_status_icon(painter, center, color),
            Self::Network => super::network_tab::draw_network_icon(painter, center, color),
            Self::Storage => theme::draw_drive_icon(painter, center, 14.0, color),
        }
    }
}

struct Preset {
    label: &'static str,
    shortcut: &'static str,
    percent: u8,
}

const PRESETS: [Preset; 4] = [
    Preset {
        label: "Night",
        shortcut: "1",
        percent: 20,
    },
    Preset {
        label: "Dim",
        shortcut: "2",
        percent: 45,
    },
    Preset {
        label: "Normal",
        shortcut: "3",
        percent: 75,
    },
    Preset {
        label: "Full",
        shortcut: "4",
        percent: 100,
    },
];

const KEYBOARD_STEP: i16 = 5;
const TOAST_DURATION: Duration = Duration::from_secs(4);
const EXTERNAL_SYNC_INTERVAL: Duration = Duration::from_secs(2);
const WRITE_COOLDOWN_BEFORE_SYNC: Duration = Duration::from_millis(1500);

// ---------------------------------------------------------------------------
// Background Worker Coalescing Queue & Events
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq, Eq)]
struct PendingCommands {
    per_monitor: HashMap<String, (u8, u64)>,
    set_all: Option<(u8, u64)>,
    reset_gamma: bool,
    set_volume: Option<(u8, bool, u64)>,
    set_muted: Option<(bool, u64)>,
    refresh_all: bool,
    silent_sync: Option<u64>,
    shutdown: bool,
}

struct TakenCommands {
    per_monitor: Vec<(String, u8, u64)>,
    set_all: Option<(u8, u64)>,
    reset_gamma: bool,
    set_volume: Option<(u8, bool, u64)>,
    set_muted: Option<(bool, u64)>,
    refresh_all: bool,
    silent_sync: Option<u64>,
}

impl PendingCommands {
    fn has_work(&self) -> bool {
        self.shutdown
            || self.refresh_all
            || self.reset_gamma
            || self.set_all.is_some()
            || !self.per_monitor.is_empty()
            || self.set_volume.is_some()
            || self.set_muted.is_some()
            || self.silent_sync.is_some()
    }

    fn queue_monitor(&mut self, monitor_id: String, percent: u8, revision: u64) {
        self.set_all = None;
        self.silent_sync = None;
        self.per_monitor.insert(monitor_id, (percent, revision));
    }

    fn queue_all_monitors(&mut self, percent: u8, revision: u64) {
        self.per_monitor.clear();
        self.silent_sync = None;
        self.set_all = Some((percent, revision));
    }

    fn queue_reset_gamma(&mut self) {
        self.per_monitor.clear();
        self.set_all = None;
        self.silent_sync = None;
        self.reset_gamma = true;
    }

    fn queue_volume(&mut self, percent: u8, auto_unmute: bool, revision: u64) {
        self.silent_sync = None;
        if auto_unmute {
            self.set_muted = None;
        }
        self.set_volume = Some((percent, auto_unmute, revision));
    }

    fn queue_muted(&mut self, muted: bool, revision: u64) {
        self.silent_sync = None;
        if let Some((vol, _, _)) = self.set_volume {
            self.set_volume = Some((vol, false, revision));
        }
        self.set_muted = Some((muted, revision));
    }

    fn queue_refresh_all(&mut self) {
        self.per_monitor.clear();
        self.set_all = None;
        self.set_volume = None;
        self.set_muted = None;
        self.silent_sync = None;
        self.refresh_all = true;
    }

    fn queue_silent_sync(&mut self, sync_revision: u64) {
        if !self.refresh_all
            && !self.reset_gamma
            && self.set_all.is_none()
            && self.per_monitor.is_empty()
            && self.set_volume.is_none()
            && self.set_muted.is_none()
        {
            self.silent_sync = Some(sync_revision);
        }
    }

    fn take_batch(&mut self) -> TakenCommands {
        TakenCommands {
            refresh_all: std::mem::take(&mut self.refresh_all),
            reset_gamma: std::mem::take(&mut self.reset_gamma),
            set_all: self.set_all.take(),
            per_monitor: self
                .per_monitor
                .drain()
                .map(|(id, (val, rev))| (id, val, rev))
                .collect(),
            set_volume: self.set_volume.take(),
            set_muted: self.set_muted.take(),
            silent_sync: self.silent_sync.take(),
        }
    }
}

enum WorkerEvent {
    InitialReady {
        monitors: Vec<MonitorInfo>,
        audio: Option<AudioInfo>,
    },
    RefreshedAll {
        monitors: Result<Vec<MonitorInfo>, String>,
        audio: Result<AudioInfo, AudioError>,
        silent_sync_rev: Option<u64>,
    },
    MonitorSet {
        monitor_id: String,
        revision: u64,
        result: Result<u8, String>,
    },
    AllSet {
        revision: u64,
        results: Vec<(String, Result<u8, String>)>,
    },
    GammaReset(Result<Vec<MonitorInfo>, String>),
    AudioUpdated {
        revision: u64,
        result: Result<AudioInfo, AudioError>,
    },
}

struct ControlWorker {
    pending: Arc<(Mutex<PendingCommands>, Condvar)>,
    events_rx: Receiver<WorkerEvent>,
    handle: Option<JoinHandle<()>>,
}

impl ControlWorker {
    fn spawn(brightness: BrightnessManager, audio: AudioManager, ctx: Context) -> Self {
        let pending = Arc::new((Mutex::new(PendingCommands::default()), Condvar::new()));
        let worker_pending = Arc::clone(&pending);
        let (events_tx, events_rx) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("control-worker".to_owned())
            .spawn(move || {
                run_control_loop(brightness, audio, worker_pending, events_tx, ctx);
            })
            .ok();

        Self {
            pending,
            events_rx,
            handle,
        }
    }

    fn spawn_deferred(ctx: Context) -> Self {
        let pending = Arc::new((Mutex::new(PendingCommands::default()), Condvar::new()));
        let worker_pending = Arc::clone(&pending);
        let (events_tx, events_rx) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("control-worker".to_owned())
            .spawn(move || {
                let (brightness, audio) = thread::scope(|s| {
                    let audio_handle = s.spawn(AudioManager::new);
                    let brightness = BrightnessManager::new();
                    let audio = audio_handle.join().unwrap_or_else(|_| AudioManager::new());
                    (brightness, audio)
                });
                let _ = events_tx.send(WorkerEvent::InitialReady {
                    monitors: brightness.monitors().to_vec(),
                    audio: audio.info().cloned(),
                });
                ctx.request_repaint();
                run_control_loop(brightness, audio, worker_pending, events_tx, ctx);
            })
            .ok();

        Self {
            pending,
            events_rx,
            handle,
        }
    }

    fn with_pending<F: FnOnce(&mut PendingCommands)>(&self, f: F) {
        let (lock, cvar) = &*self.pending;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard);
        cvar.notify_one();
    }

    fn set_monitor(&self, monitor_id: String, percent: u8, revision: u64) {
        self.with_pending(|p| p.queue_monitor(monitor_id, percent, revision));
    }

    fn set_all_monitors(&self, percent: u8, revision: u64) {
        self.with_pending(|p| p.queue_all_monitors(percent, revision));
    }

    fn request_reset_gamma(&self) {
        self.with_pending(|p| p.queue_reset_gamma());
    }

    fn set_volume(&self, percent: u8, auto_unmute: bool, revision: u64) {
        self.with_pending(|p| p.queue_volume(percent, auto_unmute, revision));
    }

    fn set_muted(&self, muted: bool, revision: u64) {
        self.with_pending(|p| p.queue_muted(muted, revision));
    }

    fn request_refresh_all(&self) {
        self.with_pending(|p| p.queue_refresh_all());
    }

    fn request_silent_sync(&self, sync_revision: u64) {
        self.with_pending(|p| p.queue_silent_sync(sync_revision));
    }
}

impl Drop for ControlWorker {
    fn drop(&mut self) {
        self.with_pending(|p| p.shutdown = true);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_control_loop(
    mut brightness: BrightnessManager,
    mut audio: AudioManager,
    worker_pending: Arc<(Mutex<PendingCommands>, Condvar)>,
    events_tx: mpsc::Sender<WorkerEvent>,
    ctx: Context,
) {
    loop {
        let batch = {
            let (lock, cvar) = &*worker_pending;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };

            while !guard.has_work() {
                guard = match cvar.wait(guard) {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }

            if guard.shutdown {
                break;
            }

            guard.take_batch()
        };

        if batch.refresh_all {
            let monitors = brightness.refresh().map_err(|e| e.to_string());
            let audio_res = audio.refresh();
            let _ = events_tx.send(WorkerEvent::RefreshedAll {
                monitors,
                audio: audio_res,
                silent_sync_rev: None,
            });
            ctx.request_repaint();
            continue;
        }

        let mut handled_user_action = false;

        if batch.reset_gamma {
            handled_user_action = true;
            let res = brightness
                .reset_software_gamma()
                .map(|()| brightness.monitors().to_vec())
                .map_err(|e| e.to_string());
            let _ = events_tx.send(WorkerEvent::GammaReset(res));
            ctx.request_repaint();
        }

        if let Some((percent, revision)) = batch.set_all {
            handled_user_action = true;
            let results = brightness
                .set_all_brightness(percent)
                .into_iter()
                .map(|(id, r)| (id, r.map_err(|e| e.to_string())))
                .collect();
            let _ = events_tx.send(WorkerEvent::AllSet { revision, results });
            ctx.request_repaint();
        }

        for (monitor_id, percent, revision) in batch.per_monitor {
            handled_user_action = true;
            let result = brightness
                .set_brightness(&monitor_id, percent)
                .map_err(|e| e.to_string());
            let _ = events_tx.send(WorkerEvent::MonitorSet {
                monitor_id,
                revision,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((percent, auto_unmute, revision)) = batch.set_volume {
            handled_user_action = true;
            let result = match audio.set_volume(percent) {
                Ok(info) if auto_unmute && info.muted => audio.set_muted(false),
                other => other,
            };
            let _ = events_tx.send(WorkerEvent::AudioUpdated { revision, result });
            ctx.request_repaint();
        }

        if let Some((muted, revision)) = batch.set_muted {
            handled_user_action = true;
            let result = audio.set_muted(muted);
            let _ = events_tx.send(WorkerEvent::AudioUpdated { revision, result });
            ctx.request_repaint();
        }

        if !handled_user_action {
            if let Some(sync_rev) = batch.silent_sync {
                let monitors = brightness.refresh().map_err(|e| e.to_string());
                let audio_res = audio.refresh();
                let _ = events_tx.send(WorkerEvent::RefreshedAll {
                    monitors,
                    audio: audio_res,
                    silent_sync_rev: Some(sync_rev),
                });
                ctx.request_repaint();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Toast State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Success,
    Error,
}

struct StatusToast {
    message: String,
    kind: ToastKind,
    expires_at: Instant,
}

// ---------------------------------------------------------------------------
// Main Application State
// ---------------------------------------------------------------------------

pub struct BrightnessApp {
    active_tab: ActiveTab,
    worker: ControlWorker,
    cleaner_tab: CleanerTab,
    apps_tab: AppsTab,
    optimize_tab: OptimizeTab,
    status_tab: StatusTab,
    network_tab: super::network_tab::NetworkTab,
    storage_tab: StorageTab,
    storage: Option<LocalStorage>,
    run_in_background: bool,
    start_minimized: bool,
    hidden_in_background: bool,
    startup_hide_pending: bool,
    startup_hide_frames: u8,
    hide_pending_since: Option<Instant>,
    allow_exit: bool,
    background_balloon_shown: bool,
    main_hwnd_synced: bool,
    pref_save_rx: Option<Receiver<Result<Preferences, String>>>,
    monitors: Vec<MonitorInfo>,
    audio: Option<AudioInfo>,
    monitor_revisions: HashMap<String, u64>,
    audio_revision: u64,
    next_revision: u64,
    sync_all: bool,
    master_brightness: u8,
    selected_monitor_id: Option<String>,
    is_initial_loading: bool,
    is_refreshing: bool,
    refresh_started_at: Option<Instant>,
    sync_in_flight: bool,
    last_sync_at: Instant,
    last_user_write_at: Option<Instant>,
    any_slider_dragging: bool,
    toast: Option<StatusToast>,
    brand_menu: BrandMenuState,
    brand_button_rect: egui::Rect,
}

impl BrightnessApp {
    #[expect(
        dead_code,
        reason = "convenience constructor kept alongside new_with_options for callers without an initial tab"
    )]
    pub fn new(brightness: BrightnessManager, audio_mgr: AudioManager, ctx: Context) -> Self {
        Self::new_with_options(
            brightness,
            audio_mgr,
            ctx,
            super::GuiLaunchOptions::default(),
        )
    }

    #[expect(
        dead_code,
        reason = "backward-compatible constructor delegating to new_with_options"
    )]
    pub fn new_with_tab(
        brightness: BrightnessManager,
        audio_mgr: AudioManager,
        ctx: Context,
        initial_tab_arg: Option<&str>,
    ) -> Self {
        Self::new_with_options(
            brightness,
            audio_mgr,
            ctx,
            super::GuiLaunchOptions {
                initial_tab: initial_tab_arg.map(str::to_owned),
                start_hidden: false,
            },
        )
    }

    pub fn new_with_options(
        brightness: BrightnessManager,
        audio_mgr: AudioManager,
        ctx: Context,
        launch: super::GuiLaunchOptions,
    ) -> Self {
        let monitors = brightness.monitors().to_vec();
        let audio = audio_mgr.info().cloned();
        let worker = ControlWorker::spawn(brightness, audio_mgr, ctx.clone());
        Self::build(monitors, audio, worker, false, ctx, launch)
    }

    /// Creates the app immediately while display & audio hardware enumerate in the background.
    pub fn new_deferred(ctx: Context, launch: super::GuiLaunchOptions) -> Self {
        let worker = ControlWorker::spawn_deferred(ctx.clone());
        Self::build(Vec::new(), None, worker, true, ctx, launch)
    }

    fn build(
        monitors: Vec<MonitorInfo>,
        audio: Option<AudioInfo>,
        worker: ControlWorker,
        is_initial_loading: bool,
        ctx: Context,
        launch: super::GuiLaunchOptions,
    ) -> Self {
        let master_brightness = compute_average_brightness(&monitors);
        let selected_monitor_id = default_selected_id(&monitors);
        let sync_all = initial_sync_all(&monitors);

        let (storage, preferences, storage_error) = match LocalStorage::open() {
            Ok((storage, preferences)) => (Some(storage), preferences, None),
            Err(error) => (None, Preferences::default(), Some(format!("{error:#}"))),
        };
        let run_in_background = preferences.run_in_background;
        let start_minimized = preferences.start_minimized;
        let initial_env = std::env::var("LUMINA_INITIAL_TAB").ok();
        let chosen_tab = launch
            .initial_tab
            .as_deref()
            .or(initial_env.as_deref())
            .or(Some(&preferences.start_page));
        let (active_tab, initial_sub_view, initial_scan_path) = parse_initial_tab(chosen_tab);
        let mut apps_tab = AppsTab::default();
        if chosen_tab.is_some_and(is_startup_tab) {
            apps_tab.open_startup();
        }
        let mut cleaner_tab = CleanerTab::new();
        cleaner_tab.attach_storage(storage.clone());
        cleaner_tab.apply_space_settings(&preferences.space_explorer);
        cleaner_tab.set_space_history_policy(preferences.scans, preferences.keep_days);
        apps_tab.storage = storage.clone();
        cleaner_tab.set_initial_view(initial_sub_view, initial_scan_path);
        if chosen_tab.is_some_and(|tab| tab.trim().eq_ignore_ascii_case("system-cleanup")) {
            cleaner_tab.open_system_cleanup();
        } else if chosen_tab.is_some_and(is_project_purge_tab) {
            cleaner_tab.open_project_purge();
        }
        let network_applications = chosen_tab.is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case(super::network_tab::APPLICATIONS_TAB_ARG)
        });
        let show_charging = chosen_tab.is_some_and(is_charging_tab);
        let charging_database = storage.as_ref().map(|storage| storage.path().to_owned());
        let status_tab = StatusTab::new(ctx.clone(), charging_database, show_charging);
        status_tab.set_run_in_background(run_in_background);
        let hidden_in_background = launch.start_hidden && status_tab.has_tray();
        if hidden_in_background {
            status_tab.sync_main_hwnd();
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        Self {
            active_tab,
            worker,
            cleaner_tab,
            apps_tab,
            optimize_tab: OptimizeTab::new(storage.clone()),
            network_tab: super::network_tab::NetworkTab::new(ctx, network_applications),
            storage_tab: StorageTab::new(storage.clone(), preferences, storage_error),
            storage,
            run_in_background,
            start_minimized,
            hidden_in_background,
            startup_hide_pending: hidden_in_background,
            startup_hide_frames: 0,
            hide_pending_since: hidden_in_background.then(Instant::now),
            allow_exit: false,
            background_balloon_shown: false,
            main_hwnd_synced: false,
            pref_save_rx: None,
            status_tab,
            monitors,
            audio,
            monitor_revisions: HashMap::new(),
            audio_revision: 0,
            next_revision: 1,
            sync_all,
            master_brightness,
            selected_monitor_id,
            is_initial_loading,
            is_refreshing: false,
            refresh_started_at: None,
            sync_in_flight: false,
            last_sync_at: Instant::now(),
            last_user_write_at: None,
            any_slider_dragging: false,
            toast: None,
            brand_menu: BrandMenuState::new(),
            brand_button_rect: egui::Rect::NOTHING,
        }
    }

    fn alloc_revision(&mut self) -> u64 {
        let rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        rev
    }

    fn mark_user_write(&mut self) {
        self.last_user_write_at = Some(Instant::now());
    }

    fn show_toast(&mut self, message: impl Into<String>, kind: ToastKind) {
        self.toast = Some(StatusToast {
            message: message.into(),
            kind,
            expires_at: Instant::now() + TOAST_DURATION,
        });
    }

    fn apply_cleaner_feedback(&mut self, ctx: &egui::Context, feedback: CleanerFeedback) {
        match feedback {
            CleanerFeedback::Info(msg) => self.show_toast(msg, ToastKind::Info),
            CleanerFeedback::Success(msg) => self.show_toast(msg, ToastKind::Success),
            CleanerFeedback::Error(msg) => self.show_toast(msg, ToastKind::Error),
            CleanerFeedback::OpenLeftovers => {
                self.apps_tab.open_leftovers(ctx);
                self.activate_tab(ActiveTab::Apps);
            }
        }
    }

    fn poll_worker_events(&mut self) {
        while let Ok(event) = self.worker.events_rx.try_recv() {
            match event {
                WorkerEvent::InitialReady { monitors, audio } => {
                    self.is_initial_loading = false;
                    self.last_sync_at = Instant::now();
                    self.apply_refreshed_monitors(monitors);
                    self.sync_all = initial_sync_all(&self.monitors);
                    self.audio = audio;
                }
                WorkerEvent::RefreshedAll {
                    monitors,
                    audio,
                    silent_sync_rev,
                } => {
                    if let Some(sync_rev) = silent_sync_rev {
                        self.sync_in_flight = false;
                        self.last_sync_at = Instant::now();
                        if self.any_slider_dragging || sync_rev != self.next_revision {
                            continue;
                        }
                        if let Ok(list) = monitors {
                            self.apply_refreshed_monitors(list);
                        }
                        match audio {
                            Ok(info) => self.audio = Some(info),
                            Err(AudioError::NoDevice) => self.audio = None,
                            Err(_) => {}
                        }
                        continue;
                    }

                    self.is_refreshing = false;
                    self.refresh_started_at = None;
                    self.sync_in_flight = false;
                    self.last_sync_at = Instant::now();

                    let mut err_msg: Option<String> = None;
                    match monitors {
                        Ok(list) => self.apply_refreshed_monitors(list),
                        Err(err) => err_msg = Some(format!("Display scan failed: {err}")),
                    }

                    match audio {
                        Ok(info) => self.audio = Some(info),
                        Err(AudioError::NoDevice) => self.audio = None,
                        Err(err) => {
                            if err_msg.is_none() {
                                err_msg = Some(format!("Audio scan failed: {err}"));
                            }
                        }
                    }

                    if let Some(err) = err_msg {
                        self.show_toast(err, ToastKind::Error);
                    } else {
                        let count = self.monitors.len();
                        let label = if count == 1 { "display" } else { "displays" };
                        let audio_suffix = if self.audio.is_some() {
                            " & audio ready"
                        } else {
                            ""
                        };
                        self.show_toast(
                            format!("Detected {count} {label}{audio_suffix}"),
                            ToastKind::Success,
                        );
                    }
                }
                WorkerEvent::MonitorSet {
                    monitor_id,
                    revision,
                    result,
                } => match result {
                    Ok(actual) => {
                        if self.monitor_revisions.get(&monitor_id).copied() == Some(revision) {
                            if let Some(m) = self.monitors.iter_mut().find(|m| m.id == monitor_id) {
                                m.brightness = actual;
                            }
                            self.master_brightness = compute_average_brightness(&self.monitors);
                        }
                    }
                    Err(err) => {
                        let name = self
                            .monitors
                            .iter()
                            .find(|m| m.id == monitor_id)
                            .map(|m| m.name.as_str())
                            .unwrap_or(&monitor_id);
                        self.show_toast(format!("{name}: {err}"), ToastKind::Error);
                    }
                },
                WorkerEvent::AllSet { revision, results } => {
                    let mut first_error: Option<String> = None;
                    for (monitor_id, res) in results {
                        match res {
                            Ok(actual) => {
                                if self.monitor_revisions.get(&monitor_id).copied()
                                    == Some(revision)
                                {
                                    if let Some(m) =
                                        self.monitors.iter_mut().find(|m| m.id == monitor_id)
                                    {
                                        m.brightness = actual;
                                    }
                                }
                            }
                            Err(err) => {
                                if first_error.is_none() {
                                    let name = self
                                        .monitors
                                        .iter()
                                        .find(|m| m.id == monitor_id)
                                        .map(|m| m.name.clone())
                                        .unwrap_or(monitor_id);
                                    first_error = Some(format!("{name}: {err}"));
                                }
                            }
                        }
                    }
                    self.master_brightness = compute_average_brightness(&self.monitors);
                    if let Some(err) = first_error {
                        self.show_toast(err, ToastKind::Error);
                    }
                }
                WorkerEvent::GammaReset(Ok(list)) => {
                    self.apply_refreshed_monitors(list);
                    self.show_toast("Software gamma reset to 100%", ToastKind::Success);
                }
                WorkerEvent::GammaReset(Err(err)) => {
                    self.show_toast(format!("Gamma reset failed: {err}"), ToastKind::Error);
                }
                WorkerEvent::AudioUpdated { revision, result } => match result {
                    Ok(info) => {
                        if self.audio_revision == revision {
                            self.audio = Some(info);
                        }
                    }
                    Err(AudioError::NoDevice) => {
                        self.audio = None;
                        self.show_toast("No audio output device detected", ToastKind::Error);
                    }
                    Err(err) => {
                        self.show_toast(format!("Audio: {err}"), ToastKind::Error);
                    }
                },
            }
        }

        if let Some(toast) = &self.toast {
            if Instant::now() >= toast.expires_at {
                self.toast = None;
            }
        }
    }

    fn apply_refreshed_monitors(&mut self, list: Vec<MonitorInfo>) {
        self.monitors = list;
        self.monitor_revisions.clear();
        self.master_brightness = compute_average_brightness(&self.monitors);
        if self
            .selected_monitor_id
            .as_ref()
            .is_none_or(|id| !self.monitors.iter().any(|m| &m.id == id))
        {
            self.selected_monitor_id = default_selected_id(&self.monitors);
        }
        if self.monitors.len() < 2 || (self.sync_all && !all_same_brightness(&self.monitors)) {
            self.sync_all = false;
        }
    }

    fn maybe_schedule_external_sync(&mut self, ctx: &Context, window_visible: bool) {
        if !should_run_external_sync(
            window_visible,
            self.active_tab == ActiveTab::Controls,
            self.brand_menu.external_sync_enabled,
        ) {
            return;
        }

        let now = Instant::now();
        let recently_wrote = self
            .last_user_write_at
            .is_some_and(|t| now.duration_since(t) < WRITE_COOLDOWN_BEFORE_SYNC);

        if !self.is_initial_loading
            && !self.is_refreshing
            && !self.sync_in_flight
            && !self.any_slider_dragging
            && !recently_wrote
            && now.duration_since(self.last_sync_at) >= EXTERNAL_SYNC_INTERVAL
        {
            self.sync_in_flight = true;
            self.last_sync_at = now;
            self.worker.request_silent_sync(self.next_revision);
        }

        let next_due = self.last_sync_at + EXTERNAL_SYNC_INTERVAL;
        let wait = next_due
            .saturating_duration_since(now)
            .max(Duration::from_millis(250));
        ctx.request_repaint_after(wait);
    }

    // -----------------------------------------------------------------------
    // Brightness & Audio Actions
    // -----------------------------------------------------------------------

    fn apply_monitor_brightness(&mut self, monitor_id: &str, percent: u8) {
        let rev = self.alloc_revision();
        let mut clamped_val = percent.min(100);

        if let Some(m) = self.monitors.iter_mut().find(|m| m.id == monitor_id) {
            clamped_val = percent.clamp(m.min, m.max);
            m.brightness = clamped_val;
        }
        self.monitor_revisions.insert(monitor_id.to_owned(), rev);
        self.selected_monitor_id = Some(monitor_id.to_owned());
        self.master_brightness = compute_average_brightness(&self.monitors);
        self.mark_user_write();

        if self.monitors.len() >= 2 && self.sync_all {
            self.sync_all = false;
        }

        self.worker
            .set_monitor(monitor_id.to_owned(), clamped_val, rev);
    }

    fn apply_all_brightness(&mut self, percent: u8) {
        if self.monitors.is_empty() {
            return;
        }
        let clamped = percent.min(100);
        let rev = self.alloc_revision();
        self.master_brightness = clamped;

        for m in &mut self.monitors {
            m.brightness = clamped.clamp(m.min, m.max);
            self.monitor_revisions.insert(m.id.clone(), rev);
        }
        self.mark_user_write();
        self.worker.set_all_monitors(clamped, rev);
    }

    fn nudge_brightness(&mut self, delta: i16) {
        if self.monitors.is_empty() {
            return;
        }

        if self.monitors.len() == 1 || self.sync_all {
            let next = ((self.master_brightness as i16) + delta).clamp(0, 100) as u8;
            self.apply_all_brightness(next);
            return;
        }

        let target_id = self
            .selected_monitor_id
            .clone()
            .or_else(|| default_selected_id(&self.monitors));

        if let Some(id) = target_id {
            if let Some(m) = self.monitors.iter().find(|m| m.id == id) {
                let next = ((m.brightness as i16) + delta).clamp(m.min as i16, m.max as i16) as u8;
                self.apply_monitor_brightness(&id, next);
            }
        }
    }

    fn apply_volume(&mut self, percent: u8, allow_auto_unmute: bool) {
        let Some(current) = self.audio.as_mut() else {
            return;
        };
        let (clamped, auto_unmute) =
            resolve_volume_change(current.muted, percent, allow_auto_unmute);
        current.volume = clamped;
        if auto_unmute {
            current.muted = false;
        }
        let rev = self.alloc_revision();
        self.audio_revision = rev;
        self.mark_user_write();
        self.worker.set_volume(clamped, auto_unmute, rev);
    }

    fn nudge_volume(&mut self, delta: i16) {
        let Some(current) = &self.audio else {
            return;
        };
        let next = ((current.volume as i16) + delta).clamp(0, 100) as u8;
        self.apply_volume(next, delta > 0);
    }

    fn toggle_mute(&mut self) {
        let Some(current) = self.audio.as_mut() else {
            return;
        };
        let next_muted = !current.muted;
        current.muted = next_muted;
        let rev = self.alloc_revision();
        self.audio_revision = rev;
        self.mark_user_write();
        self.worker.set_muted(next_muted, rev);
    }

    fn activate_tab(&mut self, tab: ActiveTab) {
        match tab {
            ActiveTab::DiskCleaner => self.cleaner_tab.set_view(CleanerSubView::JunkCleaner),
            ActiveTab::Analyze => self.cleaner_tab.set_view(CleanerSubView::DiskExplorer),
            ActiveTab::Storage if self.active_tab != tab => self.storage_tab.reload_summary(),
            _ => {}
        }
        self.active_tab = tab;
    }

    fn navigate_to_named_tab(&mut self, tab_name: &str) {
        let (tab, sub_view, _scan_path) = parse_initial_tab(Some(tab_name));
        if tab_name.trim().eq_ignore_ascii_case("system-cleanup") {
            self.cleaner_tab.open_system_cleanup();
        } else if is_project_purge_tab(tab_name) {
            self.cleaner_tab.open_project_purge();
        } else if is_startup_tab(tab_name) {
            self.apps_tab.open_startup();
        } else if tab == ActiveTab::Status {
            self.status_tab.open_charging_view(is_charging_tab(tab_name));
        } else if tab == ActiveTab::Network {
            if tab_name
                .trim()
                .eq_ignore_ascii_case(super::network_tab::APPLICATIONS_TAB_ARG)
            {
                self.network_tab.open_applications();
            } else {
                self.network_tab.open_overview();
            }
        } else if matches!(tab, ActiveTab::DiskCleaner | ActiveTab::Analyze) {
            self.cleaner_tab.set_view(sub_view);
        }
        self.activate_tab(tab);
    }

    fn current_relaunch_tab(&self) -> String {
        match self.active_tab {
            ActiveTab::Controls => "controls".to_owned(),
            ActiveTab::DiskCleaner | ActiveTab::Analyze => self.cleaner_tab.active_relaunch_tab(),
            ActiveTab::Apps => "apps".to_owned(),
            ActiveTab::Optimize => "optimize".to_owned(),
            ActiveTab::Status => {
                if self.status_tab.showing_charging() {
                    super::status_tab::CHARGING_TAB_ARG.to_owned()
                } else {
                    "status".to_owned()
                }
            }
            ActiveTab::Network => {
                if self.network_tab.is_applications_open() {
                    super::network_tab::APPLICATIONS_TAB_ARG.to_owned()
                } else {
                    "network".to_owned()
                }
            }
            ActiveTab::Storage => "storage".to_owned(),
        }
    }

    fn hide_to_tray(&mut self, ctx: &Context, notify_if_first: bool) {
        self.status_tab.sync_main_hwnd();
        self.hidden_in_background = true;
        self.hide_pending_since = Some(Instant::now());
        self.brand_menu.menu_open = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if notify_if_first && !self.background_balloon_shown {
            self.background_balloon_shown = true;
            self.status_tab.show_background_balloon(
                "Lumina Pro is running in the background",
                "Power Cost, Network, and Status continue monitoring in the system tray.",
            );
        }
    }

    fn restore_from_tray(&mut self, ctx: &Context, target_tab: Option<&str>) {
        self.hidden_in_background = false;
        self.startup_hide_pending = false;
        self.hide_pending_since = None;
        if let Some(tab_name) = target_tab {
            self.navigate_to_named_tab(tab_name);
        }
        self.status_tab.restore_main_window();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn set_run_in_background(&mut self, ctx: &Context, enabled: bool, restore_if_hidden: bool) {
        self.run_in_background = enabled;
        self.status_tab.set_run_in_background(enabled);
        self.persist_background_preferences();
        if restore_if_hidden && !enabled && self.hidden_in_background {
            self.restore_from_tray(ctx, None);
        }
        self.show_toast(
            if enabled {
                "Run in Background ON — closing window hides to system tray"
            } else {
                "Run in Background OFF — closing window exits Lumina Pro"
            },
            ToastKind::Info,
        );
    }

    fn request_clean_exit(&mut self, ctx: &Context) {
        self.allow_exit = true;
        self.hidden_in_background = false;
        self.startup_hide_pending = false;
        self.hide_pending_since = None;
        self.status_tab.shutdown_for_exit(ctx);
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    fn persist_background_preferences(&mut self) {
        self.storage_tab
            .sync_background_preferences(self.run_in_background, self.start_minimized);
        if let Some(store) = &self.storage {
            let prefs = self.storage_tab.current_preferences();
            self.pref_save_rx = Some(store.save_preferences(prefs));
        }
    }

    /// The Space explorer follows Local Storage (history on/off, retention) and its view settings
    /// are saved with the other preferences.
    fn sync_space_explorer_preferences(&mut self) {
        let prefs = self.storage_tab.preferences();
        self.cleaner_tab
            .set_space_history_policy(prefs.scans, prefs.keep_days);
        if let Some(settings) = self.cleaner_tab.take_space_settings_change() {
            self.storage_tab.set_space_explorer(settings);
            if let Some(store) = &self.storage {
                self.pref_save_rx =
                    Some(store.save_preferences(self.storage_tab.current_preferences()));
            }
        }
    }

    fn poll_preference_save(&mut self) {
        if let Some(rx) = &self.pref_save_rx {
            match rx.try_recv() {
                Ok(Ok(_)) => {
                    self.pref_save_rx = None;
                }
                Ok(Err(err)) => {
                    self.pref_save_rx = None;
                    self.show_toast(format!("Could not save preference: {err}"), ToastKind::Error);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pref_save_rx = None;
                }
            }
        }
    }

    fn trigger_refresh(&mut self, ctx: &Context) {
        match self.active_tab {
            ActiveTab::Controls => {
                if self.is_refreshing {
                    return;
                }
                self.is_refreshing = true;
                self.refresh_started_at = Some(Instant::now());
                self.show_toast("Scanning displays & audio...", ToastKind::Info);
                self.worker.request_refresh_all();
            }
            ActiveTab::DiskCleaner | ActiveTab::Analyze => {
                self.cleaner_tab.refresh_active(ctx);
                self.show_toast("Refreshing drives & disk data...", ToastKind::Info);
            }
            ActiveTab::Apps => self.apps_tab.refresh(ctx),
            ActiveTab::Optimize => self.optimize_tab.refresh(ctx),
            ActiveTab::Status => {}
            ActiveTab::Network => self.network_tab.refresh(ctx),
            ActiveTab::Storage => self.storage_tab.refresh(ctx),
        }
    }

    fn trigger_reset_gamma(&mut self) {
        let rev = self.alloc_revision();
        optimistic_reset_gamma(&mut self.monitors, &mut self.monitor_revisions, rev);
        self.master_brightness = compute_average_brightness(&self.monitors);
        self.mark_user_write();
        self.show_toast("Resetting software gamma...", ToastKind::Info);
        self.worker.request_reset_gamma();
    }

    /// Handles global keyboard shortcuts. Returns `true` when `Ctrl+Q` requested a clean exit.
    fn handle_shortcuts(&mut self, ctx: &Context) -> bool {
        let mut switch_tab: Option<ActiveTab> = None;
        let mut bright_delta: i16 = 0;
        let mut vol_delta: i16 = 0;
        let mut preset: Option<u8> = None;
        let mut do_mute = false;
        let mut do_refresh = false;
        let mut do_up_folder = false;
        let mut do_quit = false;

        let active_tab = self.active_tab;
        let typing = ctx.wants_keyboard_input();

        ctx.input(|i| {
            // On Windows/Linux egui sets `command == ctrl`.
            if (i.modifiers.ctrl || i.modifiers.command) && !i.modifiers.alt {
                if i.key_pressed(Key::Q) {
                    do_quit = true;
                } else if i.key_pressed(Key::Num1) {
                    switch_tab = Some(ActiveTab::Controls);
                } else if i.key_pressed(Key::Num2) {
                    switch_tab = Some(ActiveTab::DiskCleaner);
                } else if i.key_pressed(Key::Num3) {
                    switch_tab = Some(ActiveTab::Status);
                } else if i.key_pressed(Key::Num4) {
                    switch_tab = Some(ActiveTab::Apps);
                } else if i.key_pressed(Key::Num5) {
                    switch_tab = Some(ActiveTab::Optimize);
                } else if i.key_pressed(Key::Num6) {
                    switch_tab = Some(ActiveTab::Analyze);
                } else if i.key_pressed(Key::Num7) {
                    switch_tab = Some(ActiveTab::Network);
                } else if i.key_pressed(Key::Num8) {
                    switch_tab = Some(ActiveTab::Storage);
                }
                return;
            }

            if typing || i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command {
                return;
            }

            if i.key_pressed(Key::R) {
                do_refresh = true;
                return;
            }

            match active_tab {
                ActiveTab::Controls => {
                    if i.modifiers.shift {
                        if i.key_pressed(Key::ArrowUp) || i.key_pressed(Key::ArrowRight) {
                            vol_delta += KEYBOARD_STEP;
                        }
                        if i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::ArrowLeft) {
                            vol_delta -= KEYBOARD_STEP;
                        }
                    } else {
                        if i.key_pressed(Key::ArrowUp) || i.key_pressed(Key::ArrowRight) {
                            bright_delta += KEYBOARD_STEP;
                        }
                        if i.key_pressed(Key::ArrowDown) || i.key_pressed(Key::ArrowLeft) {
                            bright_delta -= KEYBOARD_STEP;
                        }
                    }

                    if i.key_pressed(Key::PageUp) {
                        vol_delta += KEYBOARD_STEP;
                    }
                    if i.key_pressed(Key::PageDown) {
                        vol_delta -= KEYBOARD_STEP;
                    }
                    if i.key_pressed(Key::M) {
                        do_mute = true;
                    }
                    if i.key_pressed(Key::Num1) {
                        preset = Some(PRESETS[0].percent);
                    } else if i.key_pressed(Key::Num2) {
                        preset = Some(PRESETS[1].percent);
                    } else if i.key_pressed(Key::Num3) {
                        preset = Some(PRESETS[2].percent);
                    } else if i.key_pressed(Key::Num4) {
                        preset = Some(PRESETS[3].percent);
                    }
                }
                ActiveTab::DiskCleaner | ActiveTab::Analyze => {
                    if i.key_pressed(Key::Backspace) {
                        do_up_folder = true;
                    }
                }
                ActiveTab::Apps | ActiveTab::Optimize | ActiveTab::Status | ActiveTab::Network | ActiveTab::Storage => {}
            }
        });

        if do_quit {
            self.request_clean_exit(ctx);
            return true;
        }
        if let Some(tab) = switch_tab {
            self.activate_tab(tab);
        } else if do_refresh {
            self.trigger_refresh(ctx);
        } else if do_up_folder {
            self.cleaner_tab.navigate_up_if_explorer();
        } else if do_mute {
            self.toggle_mute();
        } else if vol_delta != 0 {
            self.nudge_volume(vol_delta);
        } else if let Some(val) = preset {
            self.apply_all_brightness(val);
        } else if bright_delta != 0 {
            self.nudge_brightness(bright_delta);
        }
        false
    }

    fn has_software_gamma(&self) -> bool {
        self.monitors
            .iter()
            .any(|m| m.method == ControlMethod::SoftwareGamma)
    }

    // -----------------------------------------------------------------------
    // UI Sections — Header & Segmented Tab Switcher
    // -----------------------------------------------------------------------

    fn render_header(&mut self, ctx: &Context) {
        let refresh_busy = match self.active_tab {
            ActiveTab::Controls => Some(self.is_refreshing),
            ActiveTab::DiskCleaner | ActiveTab::Analyze => Some(self.cleaner_tab.is_busy()),
            ActiveTab::Apps | ActiveTab::Optimize | ActiveTab::Status | ActiveTab::Network | ActiveTab::Storage => None,
        };
        TopBottomPanel::top("header_panel")
            .frame(
                Frame::none()
                    .fill(theme::BG_DARK)
                    .inner_margin(Margin::symmetric(16.0, 10.0)),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (brand, brand_resp) =
                        ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                    self.brand_button_rect = brand;
                    let brand_resp = brand_resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Lumina Pro Menu");
                    let brand_bg = if self.brand_menu.menu_open {
                        Color32::from_rgb(0x46, 0x31, 0x10)
                    } else if brand_resp.hovered() {
                        Color32::from_rgb(0x3D, 0x2B, 0x0E)
                    } else {
                        theme::ACCENT_SOFT_BG
                    };
                    ui.painter()
                        .rect_filled(brand, Rounding::same(9.0), brand_bg);
                    if self.brand_menu.menu_open || brand_resp.hovered() {
                        ui.painter().rect_stroke(
                            brand,
                            Rounding::same(9.0),
                            Stroke::new(1.0_f32, theme::ACCENT_BORDER),
                        );
                    }
                    theme::draw_sun_icon(
                        ui.painter(),
                        brand.center(),
                        11.0,
                        f32::from(self.master_brightness) / 100.0,
                    );
                    if brand_resp.clicked() {
                        self.brand_menu.toggle_menu();
                    }
                    if ui.available_width() >= 805.0 {
                        ui.label(
                            RichText::new("Lumina Pro")
                                .size(15.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    }
                    ui.add_space(4.0);
                    let refresh_width = if refresh_busy.is_some() { 68.0 } else { 0.0 };
                    let nav_width: f32 = ActiveTab::NAVIGATION.iter().map(|(_, _, width)| width).sum();
                    let width_scale = ((ui.available_width() - refresh_width - 24.0) / nav_width)
                        .clamp(0.87, 1.0);
                    Frame::none()
                        .fill(theme::SURFACE_ALT)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER))
                        .rounding(Rounding::same(9.0))
                        .inner_margin(Margin::same(3.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                for (tab, label, width) in ActiveTab::NAVIGATION {
                                    self.render_tab_button(ui, tab, label, width * width_scale);
                                }
                            });
                        });
                    if let Some(busy) = refresh_busy {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if busy {
                                ui.spinner();
                            } else if ui
                                .button("Refresh")
                                .on_hover_text("Refresh active view (R)")
                                .clicked()
                            {
                                self.trigger_refresh(ctx);
                            }
                        });
                    }
                });
            });
    }

    fn render_tab_button(&mut self, ui: &mut Ui, tab: ActiveTab, label: &str, width: f32) {
        let selected = self.active_tab == tab;
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 28.0), Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
        });
        let painter = ui.painter();
        let foreground = if selected {
            let (fill, border, text) = tab.palette();
            painter.rect_filled(rect, Rounding::same(7.0), fill);
            painter.rect_stroke(rect, Rounding::same(7.0), Stroke::new(1.0_f32, border));
            text
        } else if response.hovered() || response.has_focus() {
            painter.rect_filled(rect, Rounding::same(7.0), theme::CARD_BG_HOVER);
            theme::TEXT_PRIMARY
        } else {
            theme::TEXT_SECONDARY
        };
        let galley =
            painter.layout_no_wrap(label.to_owned(), FontId::proportional(12.5), foreground);
        let start = rect.center().x - (20.0 + galley.size().x) / 2.0;
        tab.draw_icon(painter, Pos2::new(start + 7.0, rect.center().y), foreground);
        let text_top = rect.center().y - galley.size().y / 2.0;
        painter.galley(Pos2::new(start + 20.0, text_top), galley, foreground);
        if response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.activate_tab(tab);
        }
    }

    // -----------------------------------------------------------------------
    // Controls Tab Sections (Brightness & Volume — Preserved & Polished)
    // -----------------------------------------------------------------------

    fn render_volume_card(&mut self, ui: &mut Ui) {
        let audio_snapshot = self.audio.clone();

        let (card_border, icon_bg, icon_border, icon_fg) = match &audio_snapshot {
            Some(info) if info.muted => (
                theme::BORDER,
                theme::MUTED_BG,
                theme::MUTED_BORDER,
                theme::MUTED_FG,
            ),
            Some(_) => (
                theme::AUDIO_BORDER,
                theme::AUDIO_SOFT_BG,
                theme::AUDIO_BORDER,
                theme::AUDIO_ACCENT,
            ),
            None => (
                theme::BORDER,
                theme::CONTROL_BG,
                theme::BORDER,
                theme::TEXT_MUTED,
            ),
        };

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, card_border))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(14.0, 10.0))
            .show(ui, |ui| {
                let Some(info) = audio_snapshot else {
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 34.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(Vec2::new(30.0, 30.0), Sense::hover());
                            ui.painter()
                                .rect_filled(icon_rect, Rounding::same(8.0), icon_bg);
                            ui.painter().rect_stroke(
                                icon_rect,
                                Rounding::same(8.0),
                                Stroke::new(1.0_f32, icon_border),
                            );
                            theme::draw_speaker_icon(
                                ui.painter(),
                                icon_rect.center(),
                                18.0,
                                0,
                                true,
                                icon_fg,
                            );

                            ui.add_space(4.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("System Volume")
                                        .size(13.5)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                );
                                ui.label(
                                    RichText::new(if self.is_initial_loading {
                                        "Detecting audio output device…"
                                    } else {
                                        "No audio output device detected"
                                    })
                                    .size(11.5)
                                    .color(theme::TEXT_MUTED),
                                );
                            });
                        },
                    );
                    return;
                };

                let mut toggle_mute_clicked = false;
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 34.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let (icon_rect, icon_resp) =
                            ui.allocate_exact_size(Vec2::new(30.0, 30.0), Sense::click());
                        let icon_resp = icon_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(if info.muted {
                                "Unmute audio (M)"
                            } else {
                                "Mute audio (M)"
                            });
                        ui.painter()
                            .rect_filled(icon_rect, Rounding::same(8.0), icon_bg);
                        ui.painter().rect_stroke(
                            icon_rect,
                            Rounding::same(8.0),
                            Stroke::new(1.0_f32, icon_border),
                        );
                        theme::draw_speaker_icon(
                            ui.painter(),
                            icon_rect.center(),
                            18.0,
                            info.volume,
                            info.muted,
                            icon_fg,
                        );
                        if icon_resp.clicked() {
                            toggle_mute_clicked = true;
                        }

                        let left_w = (ui.available_width() - 128.0).max(110.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 34.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(
                                    RichText::new("System Volume")
                                        .size(13.5)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                );
                                let dev_text = if info.device_name.is_empty() {
                                    "Default Output"
                                } else {
                                    info.device_name.as_str()
                                };
                                let dev_label = ui.add(
                                    egui::Label::new(
                                        RichText::new(dev_text)
                                            .size(11.5)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                );
                                dev_label.on_hover_text(dev_text);
                            },
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{}%", info.volume))
                                    .size(20.0)
                                    .strong()
                                    .color(if info.muted {
                                        theme::TEXT_MUTED
                                    } else {
                                        theme::AUDIO_ACCENT_LIGHT
                                    }),
                            );

                            ui.add_space(6.0);

                            let mute_label = if info.muted { "Muted" } else { "Mute" };
                            let mute_size = Vec2::new(54.0, 24.0);
                            let (m_rect, m_resp) =
                                ui.allocate_exact_size(mute_size, Sense::click());
                            let m_resp = m_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Toggle mute (M)");

                            let (m_bg, m_bdr, m_fg) = if info.muted {
                                (
                                    theme::MUTED_BG,
                                    if m_resp.hovered() {
                                        theme::MUTED_FG
                                    } else {
                                        theme::MUTED_BORDER
                                    },
                                    theme::MUTED_FG,
                                )
                            } else if m_resp.hovered() {
                                (
                                    theme::CONTROL_BG_HOVER,
                                    theme::AUDIO_BORDER,
                                    theme::AUDIO_ACCENT_LIGHT,
                                )
                            } else {
                                (theme::CONTROL_BG, theme::BORDER, theme::TEXT_SECONDARY)
                            };

                            ui.painter().rect_filled(m_rect, Rounding::same(6.0), m_bg);
                            ui.painter().rect_stroke(
                                m_rect,
                                Rounding::same(6.0),
                                Stroke::new(1.0_f32, m_bdr),
                            );
                            ui.painter().text(
                                m_rect.center(),
                                Align2::CENTER_CENTER,
                                mute_label,
                                FontId::proportional(11.0),
                                m_fg,
                            );
                            if m_resp.clicked() {
                                toggle_mute_clicked = true;
                            }
                        });
                    },
                );

                ui.add_space(6.0);

                let mut val = info.volume;
                let mut changed = false;
                let mut allow_auto_unmute = false;

                ui.horizontal(|ui| {
                    if theme::step_button(ui, "-5", SliderTone::Cyan).clicked() {
                        val = val.saturating_sub(5);
                        changed = true;
                    }

                    let slider_w = (ui.available_width() - 42.0).max(80.0);
                    ui.allocate_ui(Vec2::new(slider_w, 26.0), |ui| {
                        let outcome = theme::volume_slider(ui, &mut val, info.muted);
                        if outcome.dragging {
                            self.any_slider_dragging = true;
                        }
                        if outcome.changed {
                            changed = true;
                            allow_auto_unmute = true;
                        }
                    });

                    if theme::step_button(ui, "+5", SliderTone::Cyan).clicked() {
                        val = val.saturating_add(5).min(100);
                        changed = true;
                        allow_auto_unmute = true;
                    }
                });

                if toggle_mute_clicked {
                    self.toggle_mute();
                } else if changed {
                    self.apply_volume(val, allow_auto_unmute);
                }
            });
    }

    fn render_presets_bar(&mut self, ui: &mut Ui) {
        let active_all_percent = if self.monitors.is_empty() {
            None
        } else {
            let first = self.monitors[0].brightness;
            if self.monitors.iter().all(|m| m.brightness == first) {
                Some(first)
            } else {
                None
            }
        };

        let avail = ui.available_width();
        let gap = 8.0;
        let btn_w = ((avail - gap * 3.0) / 4.0).max(62.0);
        let btn_h = 42.0;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for preset in &PRESETS {
                let is_active = active_all_percent == Some(preset.percent);
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(btn_w, btn_h), Sense::click());
                let response = response
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "Set all displays to {}% (Key {})",
                        preset.percent, preset.shortcut
                    ));

                let (bg, border, title_color, pct_color) = if is_active {
                    (
                        theme::ACCENT_SOFT_BG,
                        theme::ACCENT,
                        theme::ACCENT_LIGHT,
                        theme::ACCENT,
                    )
                } else if response.hovered() {
                    (
                        theme::CARD_BG_HOVER,
                        theme::ACCENT_BORDER,
                        theme::TEXT_PRIMARY,
                        theme::ACCENT_LIGHT,
                    )
                } else {
                    (
                        theme::CARD_BG,
                        theme::BORDER,
                        theme::TEXT_PRIMARY,
                        theme::TEXT_SECONDARY,
                    )
                };

                let painter = ui.painter();
                painter.rect_filled(rect, Rounding::same(10.0), bg);
                painter.rect_stroke(rect, Rounding::same(10.0), Stroke::new(1.0_f32, border));

                painter.text(
                    Pos2::new(rect.center().x, rect.top() + 14.0),
                    Align2::CENTER_CENTER,
                    preset.label,
                    FontId::proportional(12.5),
                    title_color,
                );
                painter.text(
                    Pos2::new(rect.center().x, rect.bottom() - 12.0),
                    Align2::CENTER_CENTER,
                    format!("{}%", preset.percent),
                    FontId::proportional(10.5),
                    pct_color,
                );

                painter.text(
                    Pos2::new(rect.right() - 7.0, rect.top() + 8.0),
                    Align2::RIGHT_CENTER,
                    preset.shortcut,
                    FontId::proportional(9.5),
                    if is_active {
                        theme::ACCENT_BORDER
                    } else {
                        theme::TEXT_MUTED
                    },
                );

                if response.clicked() {
                    self.apply_all_brightness(preset.percent);
                }
            }
        });
    }

    fn render_master_sync_card(&mut self, ui: &mut Ui) {
        let card_border = if self.sync_all {
            theme::ACCENT_BORDER
        } else {
            theme::BORDER
        };

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, card_border))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(14.0, 9.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let left_w = (ui.available_width() - 112.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.label(
                                RichText::new("Sync All Monitors")
                                    .size(13.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                            let sub = if self.sync_all {
                                format!("{} displays linked", self.monitors.len())
                            } else {
                                format!(
                                    "{} displays | avg {}%",
                                    self.monitors.len(),
                                    self.master_brightness
                                )
                            };
                            ui.label(RichText::new(sub).size(11.0).color(theme::TEXT_SECONDARY));
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut sync_flag = self.sync_all;
                        if theme::toggle_switch(ui, &mut sync_flag) {
                            self.sync_all = sync_flag;
                            self.master_brightness = compute_average_brightness(&self.monitors);
                            if self.sync_all {
                                self.apply_all_brightness(self.master_brightness);
                            }
                        }

                        if self.sync_all {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("{}%", self.master_brightness))
                                    .size(18.0)
                                    .strong()
                                    .color(theme::ACCENT_LIGHT),
                            );
                        }
                    });
                });

                if self.sync_all {
                    ui.add_space(6.0);
                    let mut master_val = self.master_brightness;
                    let mut changed = false;

                    ui.horizontal(|ui| {
                        if theme::step_button(ui, "-5", SliderTone::Amber).clicked() {
                            master_val = master_val.saturating_sub(5);
                            changed = true;
                        }

                        let slider_w = (ui.available_width() - 42.0).max(80.0);
                        ui.allocate_ui(Vec2::new(slider_w, 26.0), |ui| {
                            let outcome =
                                theme::brightness_slider(ui, &mut master_val, 0, 100, true);
                            if outcome.dragging {
                                self.any_slider_dragging = true;
                            }
                            if outcome.changed {
                                changed = true;
                            }
                        });

                        if theme::step_button(ui, "+5", SliderTone::Amber).clicked() {
                            master_val = master_val.saturating_add(5).min(100);
                            changed = true;
                        }
                    });

                    if changed {
                        self.apply_all_brightness(master_val);
                    }
                }
            });
    }

    fn render_monitor_card(&mut self, ui: &mut Ui, index: usize) {
        let monitor = self.monitors[index].clone();
        let is_selected = self.monitors.len() >= 2
            && !self.sync_all
            && self.selected_monitor_id.as_deref() == Some(monitor.id.as_str());

        let border_color = if is_selected {
            theme::ACCENT_BORDER
        } else {
            theme::BORDER
        };

        let frame_resp = Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, border_color))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(14.0, 9.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let left_w = (ui.available_width() - 68.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;

                            let name_label = ui.add(
                                egui::Label::new(
                                    RichText::new(&monitor.name)
                                        .size(13.5)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                )
                                .truncate(),
                            );
                            if !monitor.device_name.is_empty() {
                                name_label.on_hover_text(format!(
                                    "{}\nDevice: {}",
                                    monitor.name, monitor.device_name
                                ));
                            }

                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (bg, bdr, fg) = theme::method_badge_colors(monitor.method);
                                theme::draw_pill_badge(
                                    ui,
                                    &monitor.method.to_string(),
                                    bg,
                                    bdr,
                                    fg,
                                );

                                if monitor.is_primary {
                                    theme::draw_pill_badge(
                                        ui,
                                        "Primary",
                                        theme::ACCENT_SOFT_BG,
                                        theme::ACCENT_BORDER,
                                        theme::ACCENT_LIGHT,
                                    );
                                }
                            });
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{}%", monitor.brightness))
                                .size(21.0)
                                .strong()
                                .color(if self.sync_all {
                                    theme::TEXT_SECONDARY
                                } else {
                                    theme::TEXT_PRIMARY
                                }),
                        );
                    });
                });

                ui.add_space(6.0);

                let mut val = monitor.brightness;
                let mut changed = false;

                ui.horizontal(|ui| {
                    if theme::step_button(ui, "-5", SliderTone::Amber).clicked() {
                        val = val.saturating_sub(5).max(monitor.min);
                        changed = true;
                    }

                    let slider_w = (ui.available_width() - 42.0).max(80.0);
                    ui.allocate_ui(Vec2::new(slider_w, 26.0), |ui| {
                        let outcome = theme::brightness_slider(
                            ui,
                            &mut val,
                            monitor.min,
                            monitor.max,
                            !self.sync_all,
                        );
                        if outcome.dragging {
                            self.any_slider_dragging = true;
                        }
                        if outcome.changed {
                            changed = true;
                        }
                    });

                    if theme::step_button(ui, "+5", SliderTone::Amber).clicked() {
                        val = val.saturating_add(5).min(monitor.max);
                        changed = true;
                    }
                });

                if changed {
                    self.apply_monitor_brightness(&monitor.id, val);
                }
            });

        if ui.rect_contains_pointer(frame_resp.response.rect)
            && ui.input(|i| i.pointer.primary_pressed())
        {
            self.selected_monitor_id = Some(monitor.id);
        }
    }

    fn render_empty_displays_state(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.add_space(12.0);
        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::symmetric(24.0, 28.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let (icon_rect, _) =
                        ui.allocate_exact_size(Vec2::new(52.0, 52.0), Sense::hover());
                    theme::draw_monitor_icon(
                        ui.painter(),
                        icon_rect.center(),
                        36.0,
                        theme::TEXT_MUTED,
                    );

                    ui.add_space(8.0);
                    if self.is_initial_loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Detecting displays & audio…")
                                    .size(14.5)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Reading WMI and DDC/CI display capabilities in the background.",
                            )
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                        return;
                    }
                    ui.label(
                        RichText::new("No controllable displays detected")
                            .size(14.5)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Ensure your monitor is connected and awake, then try rescanning displays.",
                        )
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                    );

                    ui.add_space(14.0);
                    let btn_size = Vec2::new(148.0, 32.0);
                    let (btn_rect, response) = ui.allocate_exact_size(btn_size, Sense::click());
                    let response = response.on_hover_cursor(CursorIcon::PointingHand);
                    let bg = if response.hovered() {
                        theme::ACCENT_LIGHT
                    } else {
                        theme::ACCENT
                    };
                    ui.painter()
                        .rect_filled(btn_rect, Rounding::same(8.0), bg);
                    ui.painter().text(
                        btn_rect.center(),
                        Align2::CENTER_CENTER,
                        if self.is_refreshing {
                            "Scanning..."
                        } else {
                            "Refresh Displays"
                        },
                        FontId::proportional(12.5),
                        Color32::from_rgb(0x12, 0x14, 0x18),
                    );
                    if response.clicked() {
                        self.trigger_refresh(ctx);
                    }
                });
            });
    }

    fn render_footer(&mut self, ctx: &Context) {
        let show_reset_gamma = self.active_tab == ActiveTab::Controls && self.has_software_gamma();

        TopBottomPanel::bottom("footer_panel")
            .frame(
                Frame::none()
                    .fill(theme::SURFACE_ALT)
                    .inner_margin(Margin::symmetric(14.0, 8.0)),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                let panel_rect = ui.max_rect().expand2(Vec2::new(14.0, 8.0));
                ui.painter().line_segment(
                    [
                        Pos2::new(panel_rect.left(), panel_rect.top()),
                        Pos2::new(panel_rect.right(), panel_rect.top()),
                    ],
                    Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
                );

                ui.horizontal(|ui| {
                    let reserved_right = if show_reset_gamma { 98.0 } else { 0.0 };
                    let left_w = (ui.available_width() - reserved_right).max(80.0);

                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 24.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            if let Some(toast) = &self.toast {
                                let color = match toast.kind {
                                    ToastKind::Info => theme::TEXT_SECONDARY,
                                    ToastKind::Success => theme::STATUS_OK,
                                    ToastKind::Error => theme::STATUS_ERR,
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&toast.message).size(11.5).color(color),
                                    )
                                    .truncate(),
                                );
                            } else {
                                let (hint, tooltip) = match self.active_tab {
                                    ActiveTab::Controls => (
                                        "Arrows Bright | PgUp/Dn Vol | M Mute | 1-4 | R Refresh",
                                        "Shortcuts:\n- Arrows: Brightness +/-5%\n- Shift+Up/Down or PageUp/PageDown: Volume +/-5%\n- M: Mute/Unmute\n- 1-4: Brightness Presets\n- Ctrl+1 / Ctrl+2 / Ctrl+3: Switch Tabs\n- R: Refresh",
                                    ),
                                    ActiveTab::DiskCleaner => (
                                        "Review selected caches before running cleanup",
                                        "Ctrl+2 opens Clean. R refreshes cache discovery.",
                                    ),
                                    ActiveTab::Analyze if self.cleaner_tab.finder_visible() => (
                                        "Review matches in Explorer · R refreshes the file index",
                                        "Ctrl+6 opens Analyze.",
                                    ),
                                    ActiveTab::Analyze => (
                                        "Select items with checkboxes · Backspace opens the parent folder",
                                        "Ctrl+6 opens Analyze. R rescans the current drive.",
                                    ),
                                    ActiveTab::Apps => ("Review the app and its leftovers before removal", "Ctrl+4 opens Apps."),
                                    ActiveTab::Optimize => ("Review maintenance actions before running them", "Ctrl+5 opens Optimize."),
                                    ActiveTab::Status if self.status_tab.showing_charging() => (
                                        "AC checked every second · power sampled every 5 seconds",
                                        "AC usage is recorded while Lumina is running and recording is enabled.",
                                    ),
                                    ActiveTab::Status => (
                                        "Live sampling every second · Select a process for details",
                                        "Click a column to sort. Use Ctrl+1, Ctrl+2 or Ctrl+3 to switch tabs.",
                                    ),
                                    ActiveTab::Network => (
                                        "Traffic history is recorded while Lumina is running",
                                        "Ctrl+7 opens Network. R refreshes local connection details.",
                                    ),
                                    ActiveTab::Storage => (
                                        "Manage local records and review files before recycling",
                                        "Ctrl+8 opens Storage. R refreshes the current section.",
                                    ),
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(hint)
                                            .size(10.5)
                                            .color(theme::TEXT_MUTED),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(tooltip);
                            }
                        },
                    );

                    if show_reset_gamma {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let btn_size = Vec2::new(90.0, 24.0);
                            let (rect, response) =
                                ui.allocate_exact_size(btn_size, Sense::click());
                            let response = response
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Restore default linear gamma ramp on software-controlled displays",
                                );

                            let (bg, border, fg) = if response.hovered() {
                                (
                                    theme::CONTROL_BG_HOVER,
                                    theme::ACCENT_BORDER,
                                    theme::ACCENT_LIGHT,
                                )
                            } else {
                                (theme::CONTROL_BG, theme::BORDER, theme::TEXT_SECONDARY)
                            };

                            ui.painter()
                                .rect_filled(rect, Rounding::same(6.0), bg);
                            ui.painter().rect_stroke(
                                rect,
                                Rounding::same(6.0),
                                Stroke::new(1.0_f32, border),
                            );
                            ui.painter().text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "Reset Gamma",
                                FontId::proportional(11.0),
                                fg,
                            );

                            if response.clicked() {
                                self.trigger_reset_gamma();
                            }
                        });
                    }
                });
            });
    }
}

impl eframe::App for BrightnessApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        if !self.main_hwnd_synced {
            self.status_tab.sync_main_hwnd();
            self.main_hwnd_synced = true;
        }
        self.poll_preference_save();

        // 0. If an elevated Administrator relaunch succeeded, bypass close-to-tray immediately
        //    and tear down the tray + window cleanly.
        if crate::backend::background::is_relaunch_exit_requested() && !self.allow_exit {
            self.request_clean_exit(ctx);
            return;
        }

        // 1. Poll native system tray events FIRST so explicit Tray Quit sets `allow_exit`
        //    before we evaluate `close_requested()`.
        let tray_outcome = self.status_tab.poll_tray(ctx);
        if tray_outcome.quit_requested {
            self.request_clean_exit(ctx);
            return;
        }
        if tray_outcome.toggle_run_in_background {
            self.set_run_in_background(ctx, !self.run_in_background, true);
        }
        if tray_outcome.show_main {
            self.restore_from_tray(ctx, tray_outcome.target_tab);
        }

        // 1b. Enforce `--background` startup hide (suppresses eframe 0.29's post-Frame-1 auto-show)
        //     and self-heal visibility if the Win32 main window was restored externally afterwards.
        if self.hidden_in_background {
            let win32_visible = self.status_tab.is_main_window_visible();
            if self.startup_hide_pending {
                self.startup_hide_frames = self.startup_hide_frames.saturating_add(1);
                if win32_visible == Some(true) || self.startup_hide_frames <= 2 {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    self.status_tab.hide_main_window_async();
                    self.hide_pending_since = Some(Instant::now());
                    if self.startup_hide_frames <= 6 {
                        ctx.request_repaint_after(Duration::from_millis(120));
                    }
                }
                if (self.startup_hide_frames >= 2 && win32_visible == Some(false))
                    || self.startup_hide_frames > 6
                {
                    self.startup_hide_pending = false;
                    self.hide_pending_since = None;
                }
            } else {
                if self.hide_pending_since.is_some() && win32_visible == Some(false) {
                    self.hide_pending_since = None;
                }
                if should_self_heal_visibility(
                    self.hidden_in_background,
                    self.startup_hide_pending,
                    win32_visible,
                    self.hide_pending_since.map(|started| started.elapsed()),
                ) {
                    self.hidden_in_background = false;
                    self.hide_pending_since = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
            }
        }

        // 2. Intercept window close (`X` / Alt+F4) when Run in Background is enabled.
        if ctx.input(|input| input.viewport().close_requested()) {
            match resolve_close_action(
                self.allow_exit,
                crate::backend::background::is_relaunch_exit_requested(),
                self.run_in_background,
                self.status_tab.has_tray(),
            ) {
                CloseAction::Exit => {
                    self.status_tab.shutdown_for_exit(ctx);
                    return;
                }
                CloseAction::HideToTray => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.hide_to_tray(ctx, true);
                }
            }
        }

        self.poll_worker_events();
        self.apps_tab.poll(ctx);
        self.optimize_tab.poll(ctx);
        self.storage_tab.poll(ctx);
        if let Some(feedback) = self.cleaner_tab.poll_jobs(ctx) {
            self.apply_cleaner_feedback(ctx, feedback);
        }
        self.sync_space_explorer_preferences();

        let main_visible = !self.hidden_in_background
            && ctx.input(|input| input.viewport().minimized != Some(true));
        let brightness_pct = (!self.monitors.is_empty()).then_some(self.master_brightness);
        // StatusWorker (tray CPU), Power Cost (charging::Monitor), and NetworkMonitor stay active
        // in low-CPU background mode while the main window is hidden.
        self.status_tab.update(
            self.active_tab == ActiveTab::Status && main_visible,
            brightness_pct,
        );
        self.network_tab
            .set_visible(self.active_tab == ActiveTab::Network && main_visible);

        // Always service auxiliary overlays (Compact Tray Panel, Floating Bar, Clean Screen)
        // even when the main window is hidden in the system tray.
        if self.hidden_in_background {
            if self.status_tab.render_auxiliary(ctx) {
                self.restore_from_tray(ctx, Some("status"));
            }
            return;
        }

        if self.handle_shortcuts(ctx) {
            return;
        }
        self.any_slider_dragging = false;

        self.render_header(ctx);
        self.render_footer(ctx);
        CentralPanel::default()
            .frame(Frame::none().fill(theme::BG_DARK).inner_margin(Margin {
                left: 16.0,
                right: 16.0,
                top: 2.0,
                bottom: 10.0,
            }))
            .show(ctx, |ui| match self.active_tab {
                ActiveTab::Controls => {
                    let avail_w = ui.available_width();
                    if avail_w >= 680.0 {
                        // Spacious 2-Column Pro Dashboard:
                        // Left = System Volume + Quick Presets + Sync All
                        // Right = Scrollable Per-Monitor Cards
                        let gap = 14.0;
                        let left_w = ((avail_w - gap) * 0.46).floor().clamp(300.0, 420.0);
                        let right_w = (avail_w - gap - left_w).max(300.0);

                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;

                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, ui.available_height()),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.set_min_width(left_w);
                                    ui.set_max_width(left_w);

                                    self.render_volume_card(ui);
                                    ui.add_space(10.0);

                                    if !self.monitors.is_empty() {
                                        ui.label(
                                            RichText::new("QUICK BRIGHTNESS PRESETS")
                                                .size(10.5)
                                                .strong()
                                                .color(theme::TEXT_MUTED),
                                        );
                                        ui.add_space(4.0);
                                        self.render_presets_bar(ui);

                                        if self.monitors.len() >= 2 {
                                            ui.add_space(10.0);
                                            self.render_master_sync_card(ui);
                                        }
                                    }
                                },
                            );

                            ui.allocate_ui_with_layout(
                                Vec2::new(right_w, ui.available_height()),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.set_min_width(right_w);
                                    ui.set_max_width(right_w);

                                    if self.monitors.is_empty() {
                                        self.render_empty_displays_state(ui, ctx);
                                        return;
                                    }

                                    ui.label(
                                        RichText::new(format!(
                                            "CONNECTED DISPLAYS ({})",
                                            self.monitors.len()
                                        ))
                                        .size(10.5)
                                        .strong()
                                        .color(theme::TEXT_MUTED),
                                    );
                                    ui.add_space(4.0);

                                    ScrollArea::vertical()
                                        .id_salt("controls_monitors_scroll")
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 9.0;
                                            for idx in 0..self.monitors.len() {
                                                self.render_monitor_card(ui, idx);
                                            }
                                        });
                                },
                            );
                        });
                    } else {
                        self.render_volume_card(ui);
                        ui.add_space(8.0);

                        if self.monitors.is_empty() {
                            self.render_empty_displays_state(ui, ctx);
                            return;
                        }

                        self.render_presets_bar(ui);
                        ui.add_space(8.0);

                        ScrollArea::vertical()
                            .id_salt("controls_monitors_scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 8.0;

                                if self.monitors.len() >= 2 {
                                    self.render_master_sync_card(ui);
                                }

                                for idx in 0..self.monitors.len() {
                                    self.render_monitor_card(ui, idx);
                                }
                            });
                    }
                }
                ActiveTab::DiskCleaner | ActiveTab::Analyze => {
                    if let Some(feedback) = self.cleaner_tab.ui(ui, ctx) {
                        self.apply_cleaner_feedback(ui.ctx(), feedback);
                    }
                    if matches!(self.active_tab, ActiveTab::DiskCleaner | ActiveTab::Analyze) {
                        self.active_tab = match self.cleaner_tab.view() {
                            CleanerSubView::JunkCleaner => ActiveTab::DiskCleaner,
                            CleanerSubView::DiskExplorer => ActiveTab::Analyze,
                        };
                    }
                }
                ActiveTab::Apps => self.apps_tab.show(ui),
                ActiveTab::Optimize => self.optimize_tab.show(ui),
                ActiveTab::Status => self.status_tab.show(ui),
                ActiveTab::Network => self.network_tab.show(ui),
                ActiveTab::Storage => {
                    match self.storage_tab.show(ui) {
                        Some(StorageNavigate::Analyze(root)) => {
                            if let Some(root) = root {
                                if let Err(message) = self.cleaner_tab.open_analysis(root, ctx) {
                                    self.show_toast(message, ToastKind::Error);
                                    return;
                                }
                            }
                            self.activate_tab(ActiveTab::Analyze);
                        }
                        Some(StorageNavigate::Developer(category)) => {
                            self.cleaner_tab.open_developer(category);
                            self.activate_tab(ActiveTab::DiskCleaner);
                        }
                        Some(StorageNavigate::Leftovers) => {
                            self.apps_tab.open_leftovers(ctx);
                            self.activate_tab(ActiveTab::Apps);
                        }
                        Some(StorageNavigate::Clean) => {
                            self.cleaner_tab.open_all_categories();
                            self.activate_tab(ActiveTab::DiskCleaner);
                        }
                        Some(StorageNavigate::DeepClean) => {
                            self.cleaner_tab.open_deep_clean();
                            self.activate_tab(ActiveTab::DiskCleaner);
                        }
                        None => {}
                    }
                }
            });

        if self.status_tab.render_auxiliary(ctx) {
            self.restore_from_tray(ctx, Some("status"));
        }

        let menu_events = self.brand_menu.show(
            ctx,
            self.brand_button_rect,
            self.status_tab.is_keep_screen_on(),
            self.status_tab.is_floating_bar_open(),
            self.run_in_background,
            self.start_minimized,
            &self.monitors,
            self.audio.as_ref(),
        );
        for event in menu_events {
            match event {
                BrandMenuEvent::ToggleKeepScreenOn => {
                    if let Some(next) = self.status_tab.toggle_keep_screen_on() {
                        self.show_toast(
                            if next {
                                "Keep Screen On enabled"
                            } else {
                                "Keep Screen On disabled"
                            },
                            ToastKind::Info,
                        );
                    }
                }
                BrandMenuEvent::StartCleanScreen => {
                    self.status_tab.start_clean_screen();
                }
                BrandMenuEvent::ToggleFloatingBar => {
                    self.status_tab.toggle_floating_bar(ctx);
                }
                BrandMenuEvent::OpenNetwork => {
                    self.network_tab.open_overview();
                    self.activate_tab(ActiveTab::Network);
                }
                BrandMenuEvent::MinimizeToTray => {
                    if self.status_tab.has_tray() {
                        self.hide_to_tray(ctx, true);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                }
                BrandMenuEvent::QuitApp => {
                    self.request_clean_exit(ctx);
                    return;
                }
                BrandMenuEvent::SetRunInBackground(enabled) => {
                    self.set_run_in_background(ctx, enabled, true);
                }
                BrandMenuEvent::SetStartMinimized(enabled) => {
                    self.start_minimized = enabled;
                    self.persist_background_preferences();
                    self.show_toast(
                        if enabled {
                            "Windows startup will launch minimized in the system tray"
                        } else {
                            "Windows startup will open the Lumina Pro window"
                        },
                        ToastKind::Info,
                    );
                }
                BrandMenuEvent::DoctorAction(action) => match action {
                    DoctorAction::OpenClean => self.activate_tab(ActiveTab::DiskCleaner),
                    DoctorAction::OpenOptimize => self.activate_tab(ActiveTab::Optimize),
                    DoctorAction::OpenApps => {
                        self.apps_tab.open_startup();
                        self.activate_tab(ActiveTab::Apps);
                    }
                    DoctorAction::OpenControls => self.activate_tab(ActiveTab::Controls),
                    DoctorAction::ElevateAdmin => {
                        let tab_arg = self.current_relaunch_tab();
                        match relaunch_as_admin(ctx, Some(&tab_arg)) {
                            Ok(()) => {
                                self.request_clean_exit(ctx);
                                return;
                            }
                            Err(crate::types::CleanerError::Cancelled) => {
                                self.show_toast(
                                    "Administrator elevation cancelled",
                                    ToastKind::Info,
                                );
                            }
                            Err(err) => self.show_toast(err.to_string(), ToastKind::Error),
                        }
                    }
                },
                BrandMenuEvent::ToastInfo(msg) => self.show_toast(msg, ToastKind::Info),
                BrandMenuEvent::ToastSuccess(msg) => self.show_toast(msg, ToastKind::Success),
                BrandMenuEvent::ToastError(msg) => self.show_toast(msg, ToastKind::Error),
            }
        }

        // If any child tab triggered an Administrator elevation relaunch during this frame,
        // tear down the tray and initiate a clean exit immediately on the same frame.
        if crate::backend::background::is_relaunch_exit_requested() && !self.allow_exit {
            self.request_clean_exit(ctx);
            return;
        }

        if self.is_refreshing {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else {
            if let Some(toast) = &self.toast {
                let remaining = toast.expires_at.saturating_duration_since(Instant::now());
                ctx.request_repaint_after(remaining.max(Duration::from_millis(50)));
            }
            self.maybe_schedule_external_sync(ctx, main_visible);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    HideToTray,
    Exit,
}

fn resolve_close_action(
    allow_exit: bool,
    relaunch_exit_requested: bool,
    run_in_background: bool,
    has_tray: bool,
) -> CloseAction {
    if !allow_exit && !relaunch_exit_requested && run_in_background && has_tray {
        CloseAction::HideToTray
    } else {
        CloseAction::Exit
    }
}

const HIDE_SETTLE_GRACE: Duration = Duration::from_millis(400);

fn should_self_heal_visibility(
    hidden_in_background: bool,
    startup_hide_pending: bool,
    win32_visible: Option<bool>,
    hide_pending_elapsed: Option<Duration>,
) -> bool {
    if !hidden_in_background || startup_hide_pending || win32_visible != Some(true) {
        return false;
    }
    match hide_pending_elapsed {
        None => true,
        Some(elapsed) => elapsed >= HIDE_SETTLE_GRACE,
    }
}

fn should_run_external_sync(
    window_visible: bool,
    on_controls_tab: bool,
    external_sync_enabled: bool,
) -> bool {
    window_visible && on_controls_tab && external_sync_enabled
}

// ---------------------------------------------------------------------------
// Pure Helpers (Unit-Tested)
// ---------------------------------------------------------------------------

fn draw_status_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let points = [
        (-7.0, 0.0),
        (-4.0, 0.0),
        (-2.0, -4.0),
        (1.0, 4.0),
        (3.0, 0.0),
        (7.0, 0.0),
    ];
    painter.add(egui::Shape::line(
        points
            .into_iter()
            .map(|(x, y)| center + Vec2::new(x, y))
            .collect(),
        Stroke::new(1.5_f32, color),
    ));
}

fn is_project_purge_tab(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("project-purge")
        || trimmed.eq_ignore_ascii_case("purge")
        || trimmed.eq_ignore_ascii_case("clean:project-purge")
}

fn is_startup_tab(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("startup") || trimmed.eq_ignore_ascii_case("apps:startup")
}

fn is_charging_tab(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case(super::status_tab::CHARGING_TAB_ARG)
        || trimmed.eq_ignore_ascii_case("power")
}

fn parse_initial_tab(raw: Option<&str>) -> (ActiveTab, CleanerSubView, Option<PathBuf>) {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (ActiveTab::Controls, CleanerSubView::JunkCleaner, None);
    };

    if val.eq_ignore_ascii_case("status") || is_charging_tab(val) {
        (ActiveTab::Status, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("network")
        || val.eq_ignore_ascii_case(super::network_tab::APPLICATIONS_TAB_ARG)
    {
        (ActiveTab::Network, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("storage") {
        (ActiveTab::Storage, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("apps") || is_startup_tab(val) {
        (ActiveTab::Apps, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("optimize") {
        (ActiveTab::Optimize, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("cleaner")
        || val.eq_ignore_ascii_case("clean")
        || val.eq_ignore_ascii_case("system-cleanup")
        || is_project_purge_tab(val)
    {
        (ActiveTab::DiskCleaner, CleanerSubView::JunkCleaner, None)
    } else if val.eq_ignore_ascii_case("explorer")
        || val.eq_ignore_ascii_case("wiztree")
        || val.eq_ignore_ascii_case("analyze")
    {
        (ActiveTab::Analyze, CleanerSubView::DiskExplorer, None)
    } else if let Some((prefix, path_str)) = val.split_once(':') {
        if (prefix.eq_ignore_ascii_case("explorer")
            || prefix.eq_ignore_ascii_case("wiztree")
            || prefix.eq_ignore_ascii_case("analyze"))
            && !path_str.trim().is_empty()
        {
            (
                ActiveTab::Analyze,
                CleanerSubView::DiskExplorer,
                Some(PathBuf::from(path_str.trim())),
            )
        } else {
            (ActiveTab::Controls, CleanerSubView::JunkCleaner, None)
        }
    } else {
        (ActiveTab::Controls, CleanerSubView::JunkCleaner, None)
    }
}

fn compute_average_brightness(monitors: &[MonitorInfo]) -> u8 {
    if monitors.is_empty() {
        return 75;
    }
    let sum: u32 = monitors.iter().map(|m| m.brightness as u32).sum();
    ((sum + (monitors.len() as u32) / 2) / monitors.len() as u32).min(100) as u8
}

fn all_same_brightness(monitors: &[MonitorInfo]) -> bool {
    let Some(first) = monitors.first() else {
        return false;
    };
    monitors.iter().all(|m| m.brightness == first.brightness)
}

fn initial_sync_all(monitors: &[MonitorInfo]) -> bool {
    monitors.len() >= 2 && all_same_brightness(monitors)
}

fn default_selected_id(monitors: &[MonitorInfo]) -> Option<String> {
    monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .map(|m| m.id.clone())
}

fn resolve_volume_change(
    currently_muted: bool,
    requested_percent: u8,
    allow_auto_unmute: bool,
) -> (u8, bool) {
    let clamped = requested_percent.min(100);
    let auto_unmute = currently_muted && allow_auto_unmute && clamped > 0;
    (clamped, auto_unmute)
}

fn optimistic_reset_gamma(
    monitors: &mut [MonitorInfo],
    revisions: &mut HashMap<String, u64>,
    revision: u64,
) {
    for m in monitors.iter_mut() {
        if m.method == ControlMethod::SoftwareGamma {
            m.brightness = 100;
            revisions.insert(m.id.clone(), revision);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor(
        id: &str,
        brightness: u8,
        method: ControlMethod,
        is_primary: bool,
    ) -> MonitorInfo {
        MonitorInfo {
            id: id.to_owned(),
            name: format!("Monitor {id}"),
            brightness,
            min: 0,
            max: 100,
            method,
            is_primary,
            device_name: r"\\.\DISPLAY1".to_owned(),
        }
    }

    #[test]
    fn average_brightness_rounds_correctly() {
        assert_eq!(compute_average_brightness(&[]), 75);
        assert_eq!(
            compute_average_brightness(&[sample_monitor("a", 60, ControlMethod::DdcCi, true)]),
            60
        );
        assert_eq!(
            compute_average_brightness(&[
                sample_monitor("a", 50, ControlMethod::DdcCi, true),
                sample_monitor("b", 100, ControlMethod::Wmi, false),
            ]),
            75
        );
    }

    #[test]
    fn default_selected_prefers_primary() {
        let list = vec![
            sample_monitor("ext", 80, ControlMethod::DdcCi, false),
            sample_monitor("main", 70, ControlMethod::Wmi, true),
        ];
        assert_eq!(default_selected_id(&list).as_deref(), Some("main"));
    }

    #[test]
    fn initial_sync_all_requires_matching_multi_monitors() {
        let single = vec![sample_monitor("a", 70, ControlMethod::Wmi, true)];
        assert!(!initial_sync_all(&single));

        let diverged = vec![
            sample_monitor("a", 100, ControlMethod::SoftwareGamma, true),
            sample_monitor("b", 41, ControlMethod::Wmi, false),
        ];
        assert!(!initial_sync_all(&diverged));

        let aligned = vec![
            sample_monitor("a", 75, ControlMethod::SoftwareGamma, true),
            sample_monitor("b", 75, ControlMethod::Wmi, false),
        ];
        assert!(initial_sync_all(&aligned));
    }

    #[test]
    fn resolve_volume_change_clamps_and_auto_unmutes() {
        assert_eq!(resolve_volume_change(true, 45, true), (45, true));
        assert_eq!(resolve_volume_change(true, 0, true), (0, false));
        assert_eq!(resolve_volume_change(true, 30, false), (30, false));
        assert_eq!(resolve_volume_change(false, 140, true), (100, false));
    }

    #[test]
    fn optimistic_reset_gamma_updates_only_software_monitors() {
        let mut monitors = vec![
            sample_monitor("gamma-0", 40, ControlMethod::SoftwareGamma, true),
            sample_monitor("wmi-0", 55, ControlMethod::Wmi, false),
        ];
        let mut revisions = HashMap::new();

        optimistic_reset_gamma(&mut monitors, &mut revisions, 9);

        assert_eq!(monitors[0].brightness, 100);
        assert_eq!(monitors[1].brightness, 55);
        assert_eq!(revisions.get("gamma-0").copied(), Some(9));
        assert!(!revisions.contains_key("wmi-0"));
    }

    #[test]
    fn pending_commands_coalesce_rapid_brightness_and_volume_updates() {
        let mut pending = PendingCommands::default();

        pending.queue_monitor("wmi-0".into(), 42, 1);
        pending.queue_monitor("wmi-0".into(), 68, 2);
        assert_eq!(pending.per_monitor.get("wmi-0"), Some(&(68, 2)));

        pending.queue_all_monitors(75, 3);
        assert!(pending.per_monitor.is_empty());
        assert_eq!(pending.set_all, Some((75, 3)));

        pending.queue_muted(true, 4);
        pending.queue_volume(35, true, 5);
        pending.queue_volume(52, true, 6);
        assert_eq!(pending.set_volume, Some((52, true, 6)));
        assert_eq!(pending.set_muted, None);

        pending.queue_muted(true, 7);
        assert_eq!(pending.set_volume, Some((52, false, 7)));
        assert_eq!(pending.set_muted, Some((true, 7)));

        pending.queue_silent_sync(8);
        assert_eq!(pending.silent_sync, None);

        pending.queue_refresh_all();
        assert!(pending.refresh_all);
        assert!(pending.per_monitor.is_empty());
        assert_eq!(pending.set_all, None);
        assert_eq!(pending.set_volume, None);
        assert_eq!(pending.set_muted, None);
    }

    #[test]
    fn parse_initial_tab_supports_workspaces_and_legacy_aliases() {
        for (name, tab) in [
            ("Clean", ActiveTab::DiskCleaner),
            ("System-Cleanup", ActiveTab::DiskCleaner),
            ("Project-Purge", ActiveTab::DiskCleaner),
            ("purge", ActiveTab::DiskCleaner),
            ("clean:project-purge", ActiveTab::DiskCleaner),
            ("Apps", ActiveTab::Apps),
            ("Startup", ActiveTab::Apps),
            ("apps:startup", ActiveTab::Apps),
            ("Optimize", ActiveTab::Optimize),
            ("Analyze", ActiveTab::Analyze),
            ("Status", ActiveTab::Status),
            ("charging", ActiveTab::Status),
            ("power", ActiveTab::Status),
            ("Network", ActiveTab::Network),
            ("Network:Applications", ActiveTab::Network),
            ("Storage", ActiveTab::Storage),
        ] {
            assert_eq!(parse_initial_tab(Some(name)).0, tab, "tab {name}");
        }
        assert!(is_project_purge_tab("project-purge"));
        assert!(is_project_purge_tab("PURGE"));
        assert!(is_project_purge_tab("clean:project-purge"));
        assert!(!is_project_purge_tab("clean"));
        assert!(is_startup_tab("startup"));
        assert!(is_startup_tab("apps:startup"));
        assert!(is_charging_tab("charging"));
        assert!(is_charging_tab("power"));
        assert_eq!(
            parse_initial_tab(None),
            (ActiveTab::Controls, CleanerSubView::JunkCleaner, None)
        );
        assert_eq!(
            parse_initial_tab(Some("cleaner")),
            (ActiveTab::DiskCleaner, CleanerSubView::JunkCleaner, None)
        );
        assert_eq!(
            parse_initial_tab(Some("STATUS")),
            (ActiveTab::Status, CleanerSubView::JunkCleaner, None)
        );
        assert_eq!(
            parse_initial_tab(Some("EXPLORER")),
            (ActiveTab::Analyze, CleanerSubView::DiskExplorer, None)
        );
        assert_eq!(
            parse_initial_tab(Some(r"explorer:C:\Windows\Logs")),
            (
                ActiveTab::Analyze,
                CleanerSubView::DiskExplorer,
                Some(PathBuf::from(r"C:\Windows\Logs"))
            )
        );
        assert_eq!(
            parse_initial_tab(Some(r"analyze:D:\My Projects\")),
            (
                ActiveTab::Analyze,
                CleanerSubView::DiskExplorer,
                Some(PathBuf::from(r"D:\My Projects\"))
            )
        );
    }

    #[test]
    fn app_icon_has_expected_dimensions_and_visible_pixels() {
        let icon = theme::build_app_icon();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.rgba.len(), 32 * 32 * 4);
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 200));
    }

    #[test]
    fn close_action_intercepts_to_tray_only_when_allowed_and_tray_available() {
        assert_eq!(
            resolve_close_action(false, false, true, true),
            CloseAction::HideToTray
        );
        // Explicit quit always exits even when run_in_background is true.
        assert_eq!(
            resolve_close_action(true, false, true, true),
            CloseAction::Exit
        );
        // Elevated Administrator relaunch ALWAYS exits cleanly, bypassing close-to-tray.
        assert_eq!(
            resolve_close_action(false, true, true, true),
            CloseAction::Exit
        );
        // User disabled run_in_background -> exits on X.
        assert_eq!(
            resolve_close_action(false, false, false, true),
            CloseAction::Exit
        );
        // Safety rail: never hide invisibly if native tray failed to initialize.
        assert_eq!(
            resolve_close_action(false, false, true, false),
            CloseAction::Exit
        );
    }

    #[test]
    fn hidden_background_mode_pauses_external_display_sync() {
        assert!(should_run_external_sync(true, true, true));
        assert!(!should_run_external_sync(false, true, true));
        assert!(!should_run_external_sync(true, false, true));
        assert!(!should_run_external_sync(true, true, false));
    }

    #[test]
    fn self_heal_visibility_recovers_externally_shown_window() {
        // Startup `--background` hide pending: must NEVER self-heal open prematurely, even if
        // eframe's Frame 1 took longer than HIDE_SETTLE_GRACE before auto-showing.
        assert!(!should_self_heal_visibility(
            true,
            true,
            Some(true),
            Some(Duration::from_secs(3))
        ));
        assert!(!should_self_heal_visibility(true, true, Some(true), None));
        // Still settling right after hide_to_tray was issued: do not bounce back immediately.
        assert!(!should_self_heal_visibility(
            true,
            false,
            Some(true),
            Some(Duration::from_millis(50))
        ));
        // Once hide settled (None) and Win32 reports visible again: must self-heal immediately.
        assert!(should_self_heal_visibility(true, false, Some(true), None));
        // If hide failed to hide after grace period: self-heal so UI never stays blank.
        assert!(should_self_heal_visibility(
            true,
            false,
            Some(true),
            Some(Duration::from_millis(500))
        ));
        // Properly hidden on Win32 or already visible in app state: no self-heal needed.
        assert!(!should_self_heal_visibility(true, false, Some(false), None));
        assert!(!should_self_heal_visibility(true, false, None, None));
        assert!(!should_self_heal_visibility(false, false, Some(true), None));
    }
}
