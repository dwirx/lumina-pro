use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{
    Align, CentralPanel, Color32, Context, Frame, Key, Layout, Margin, Pos2, RichText, Rounding,
    ScrollArea, Sense, Stroke, Ui, Vec2, ViewportBuilder, ViewportClass, ViewportCommand,
    ViewportId, WidgetInfo, WidgetType, WindowLevel,
};

use crate::backend::process_inspection::{self as process_backend, ProcessKey};
use crate::backend::charging::{PanelWindow, PowerSourceKind, SystemLoad};
use crate::backend::status::{ProcessStats, StatusSampler, StatusSnapshot};
use crate::types::format_bytes;

use super::charging_panel::ChargingPanel;
use super::status_tray::{StatusTray, TrayAction};
use super::theme;

#[path = "tray_panel.rs"]
mod tray_panel;

#[path = "clean_screen.rs"]
mod clean_screen;

#[path = "process_inspector.rs"]
mod process_inspector;

use process_inspector::{ProcessAction, ProcessInspector};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
pub const CHARGING_TAB_ARG: &str = "charging";
const HISTORY_LENGTH: usize = 60;
const COMPACT_SIZE: [f32; 2] = [365.0, 714.0];
const FLOATING_SIZE: [f32; 2] = [454.0, 38.0];
const STATUS_ACCENT: Color32 = theme::AUDIO_ACCENT_LIGHT;
const SECONDARY_RATE: Color32 = Color32::from_rgb(0xeb, 0xb0, 0x78);
const METRICS: [(&str, Color32); 6] = [
    ("CPU", STATUS_ACCENT),
    ("GPU", Color32::from_rgb(0xb6, 0xa4, 0xff)),
    ("Memory", theme::ACCENT_LIGHT),
    ("Disk I/O", theme::CLEANER_ACCENT_LIGHT),
    ("Network", STATUS_ACCENT),
    ("Battery", theme::CLEANER_ACCENT_LIGHT),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SamplingMode {
    Idle,
    Tray,
    Compact,
    Dashboard,
}

struct StatusReading {
    snapshot: StatusSnapshot,
    mode: SamplingMode,
}

struct StatusWorker {
    mode: SamplingMode,
    command: mpsc::Sender<SamplingMode>,
    latest: Arc<Mutex<Option<StatusReading>>>,
}

impl StatusWorker {
    fn new(ctx: Context, tray: Option<&StatusTray>) -> Self {
        let (command, receiver) = mpsc::channel();
        let latest = Arc::new(Mutex::new(None));
        let output = Arc::clone(&latest);
        let update_tray = tray.map(StatusTray::cpu_sink);

        let initial_mode = if tray.is_some() {
            SamplingMode::Tray
        } else {
            SamplingMode::Idle
        };

        thread::spawn(move || {
            let mut mode = initial_mode;
            let mut sampler = None;
            let mut next_sample = Instant::now();

            loop {
                let wait = next_sample.saturating_duration_since(Instant::now());
                let command = if mode == SamplingMode::Idle {
                    receiver
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                } else {
                    receiver.recv_timeout(wait)
                };

                match command {
                    Ok(new_mode) => {
                        if matches!(mode, SamplingMode::Idle | SamplingMode::Tray)
                            || new_mode == SamplingMode::Dashboard
                        {
                            next_sample = Instant::now();
                        }
                        mode = new_mode;
                        if mode == SamplingMode::Idle {
                            sampler = None;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let sampler = sampler.get_or_insert_with(StatusSampler::new);
                        if mode == SamplingMode::Tray {
                            if let Some(update) = &update_tray {
                                update(sampler.sample_cpu());
                            }
                        } else {
                            let snapshot = sampler.sample(true);
                            if let Some(update) = &update_tray {
                                update(snapshot.cpu_percent);
                            }
                            if let Ok(mut latest) = output.lock() {
                                *latest = Some(StatusReading { snapshot, mode });
                            }
                            if mode == SamplingMode::Compact {
                                ctx.request_repaint();
                            } else {
                                ctx.request_repaint_of(ViewportId::ROOT);
                            }
                        }
                        next_sample = Instant::now() + SAMPLE_INTERVAL;
                    }
                }
            }
        });

        Self {
            mode: initial_mode,
            command,
            latest,
        }
    }

    fn set_mode(&mut self, mode: SamplingMode) {
        if self.mode != mode {
            self.mode = mode;
            let _ = self.command.send(mode);
        }
    }

    fn take_sample(&self) -> Option<StatusReading> {
        self.latest.lock().ok()?.take()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessColumn {
    Name,
    Cpu,
    Memory,
    Pid,
}

impl ProcessColumn {
    const ALL: [(Self, &str); 4] = [
        (Self::Name, "Process"),
        (Self::Cpu, "CPU"),
        (Self::Memory, "Memory"),
        (Self::Pid, "PID"),
    ];
}

/// Result of polling native Windows tray events in [`StatusTab::poll_tray`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrayPollOutcome {
    /// Whether the user requested showing/restoring the main window.
    pub show_main: bool,
    /// Optional tab name to open when restoring (e.g. `"clean"`, `"status"`, `"charging"`, `"network"`).
    pub target_tab: Option<&'static str>,
    /// Whether the user toggled `Run in Background` from the tray right-click menu.
    pub toggle_run_in_background: bool,
    /// Whether the user explicitly chose Quit from the tray menu.
    pub quit_requested: bool,
}

pub struct StatusTab {
    worker: StatusWorker,
    charging: ChargingPanel,
    last_forwarded_load: Option<SystemLoad>,
    show_charging: bool,
    tray: Option<StatusTray>,
    snapshot: Option<StatusSnapshot>,
    snapshot_generation: u64,
    processes_ready: bool,
    history: VecDeque<[Option<f32>; 9]>,
    last_reading: Option<Instant>,
    process_query: String,
    sort_column: ProcessColumn,
    descending: bool,
    process_inspector: ProcessInspector,
    pinned_processes: HashSet<ProcessKey>,
    pinned_generation: u64,
    cached_process_key: (u64, usize, usize, ProcessColumn, bool, u64),
    cached_process_query: String,
    cached_process_indices: Vec<usize>,
    cached_top5_gen: u64,
    cached_top5_indices: Vec<usize>,
    compact: Option<ViewportBuilder>,
    compact_move: PanelMove,
    floating_bar: bool,
    floating_origin: Option<Pos2>,
    floating_move: PanelMove,
    clean_screen: Option<clean_screen::Session>,
    keep_screen_on: bool,
    power_error: bool,
    power_pending: bool,
}

impl StatusTab {
    pub fn new(ctx: Context, database: Option<PathBuf>, show_charging: bool) -> Self {
        clean_screen::install_font(&ctx);
        let tray = StatusTray::new(ctx.clone());
        let mut tab = Self::with_tray(ctx, tray);
        tab.charging.attach(database, tab.tray.as_ref().map(StatusTray::power_sink));
        tab.show_charging = show_charging;
        tab
    }

    fn with_tray(ctx: Context, tray: Option<StatusTray>) -> Self {
        Self {
            worker: StatusWorker::new(ctx, tray.as_ref()),
            charging: ChargingPanel::default(),
            last_forwarded_load: None,
            show_charging: false,
            tray,
            snapshot: None,
            snapshot_generation: 0,
            processes_ready: false,
            history: VecDeque::with_capacity(HISTORY_LENGTH),
            last_reading: None,
            process_query: String::new(),
            sort_column: ProcessColumn::Cpu,
            descending: true,
            process_inspector: ProcessInspector::default(),
            pinned_processes: HashSet::new(),
            pinned_generation: 0,
            cached_process_key: (0, 0, 0, ProcessColumn::Cpu, true, 0),
            cached_process_query: String::new(),
            cached_process_indices: Vec::new(),
            cached_top5_gen: 0,
            cached_top5_indices: Vec::new(),
            compact: None,
            compact_move: PanelMove::default(),
            floating_bar: false,
            floating_origin: None,
            floating_move: PanelMove::default(),
            clean_screen: None,
            keep_screen_on: false,
            power_error: false,
            power_pending: false,
        }
    }

    pub fn is_keep_screen_on(&self) -> bool {
        self.keep_screen_on
    }

    pub fn showing_charging(&self) -> bool {
        self.show_charging
    }

    pub fn is_floating_bar_open(&self) -> bool {
        self.floating_bar
    }

    pub fn has_tray(&self) -> bool {
        self.tray.is_some()
    }

    pub fn open_charging_view(&mut self, show_charging: bool) {
        self.show_charging = show_charging;
    }

    pub fn sync_main_hwnd(&self) {
        if let Some(tray) = &self.tray {
            tray.sync_main_hwnd();
        }
    }

    pub fn set_run_in_background(&self, enabled: bool) {
        if let Some(tray) = &self.tray {
            let _ = tray.set_run_in_background(enabled);
        }
    }

    pub fn is_main_window_visible(&self) -> Option<bool> {
        self.tray.as_ref().and_then(StatusTray::is_main_window_visible)
    }

    pub fn restore_main_window(&self) {
        if let Some(tray) = &self.tray {
            tray.restore_main_window();
        }
    }

    pub fn hide_main_window_async(&self) {
        if let Some(tray) = &self.tray {
            tray.hide_main_window_async();
        }
    }

    pub fn show_background_balloon(&self, title: &str, body: &str) {
        if let Some(tray) = &self.tray {
            tray.show_balloon(title, body);
        }
    }

    /// Closes all auxiliary overlay viewports (compact tray panel, floating bar, clean screen)
    /// and tears down the native tray icon cleanly prior to exiting so zero ghost icons remain.
    pub fn shutdown_for_exit(&mut self, ctx: &Context) {
        if self.compact.take().is_some() {
            ctx.send_viewport_cmd_to(compact_id(), ViewportCommand::Close);
        }
        if self.floating_bar {
            self.floating_bar = false;
            ctx.send_viewport_cmd_to(floating_bar_id(), ViewportCommand::Close);
        }
        if self.clean_screen.take().is_some() {
            ctx.send_viewport_cmd_to(
                ViewportId::from_hash_of("clean_screen"),
                ViewportCommand::Close,
            );
        }
        self.tray = None;
    }

    pub fn toggle_floating_bar(&mut self, ctx: &Context) {
        self.floating_bar = !self.floating_bar;
        if self.floating_bar {
            self.floating_move = PanelMove::default();
            self.floating_origin = self.charging.snapshot().positions.floating
                .map(|position| visible_position(ctx, position, Vec2::from(FLOATING_SIZE)));
            ctx.send_viewport_cmd_to(floating_bar_id(), ViewportCommand::Minimized(false));
        }
        ctx.request_repaint();
    }

    #[expect(
        dead_code,
        reason = "accessor kept for external callers inspecting the latest status snapshot"
    )]
    pub fn latest_snapshot(&self) -> Option<&StatusSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn poll_tray(&mut self, ctx: &Context) -> TrayPollOutcome {
        let actions = self
            .tray
            .as_ref()
            .map(|tray| tray.events().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut outcome = TrayPollOutcome::default();

        for action in actions {
            match action {
                TrayAction::OpenCompact(location) => {
                    self.open_panel(ctx, location);
                }
                TrayAction::ShowMain(tab) => {
                    self.compact = None;
                    outcome.show_main = true;
                    if let Some(tab_name) = tab {
                        outcome.target_tab = Some(tab_name);
                    }
                    focus_main_window(ctx);
                }
                TrayAction::ToggleRunInBackground => {
                    outcome.toggle_run_in_background = true;
                }
                TrayAction::ToggleKeepScreenOn => {
                    let _ = self.toggle_keep_screen_on();
                }
                TrayAction::KeepScreenOnChanged { enabled, succeeded } => {
                    self.keep_screen_on = enabled;
                    self.power_pending = false;
                    self.power_error = !succeeded;
                }
                TrayAction::CleanScreen => self.start_clean_screen(),
                TrayAction::Quit => {
                    outcome.quit_requested = true;
                }
            }
        }

        outcome
    }

    fn open_panel(&mut self, ctx: &Context, anchor: Option<[i32; 2]>) {
        let mut builder = ViewportBuilder::default()
            .with_title("Lumina Status")
            .with_inner_size(COMPACT_SIZE)
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_taskbar(false);
        let saved = self.charging.snapshot().positions.tray;
        if let Some((position, size)) = compact_position(ctx, anchor, saved) {
            builder = builder.with_position(position).with_inner_size(size);
        }
        self.compact_move = PanelMove::default();
        self.compact = Some(builder);
        ctx.send_viewport_cmd_to(compact_id(), ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(compact_id(), ViewportCommand::Focus);
    }

    pub fn update(&mut self, dashboard: bool, brightness_percent: Option<u8>) {
        let mode = if dashboard && !self.show_charging {
            SamplingMode::Dashboard
        } else if self.compact.is_some() || self.floating_bar {
            SamplingMode::Compact
        } else if self.tray.is_some() {
            SamplingMode::Tray
        } else {
            SamplingMode::Idle
        };
        if self.worker.mode != mode {
            self.processes_ready = false;
            let stale_history = self
                .last_reading
                .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
            if !matches!(
                self.worker.mode,
                SamplingMode::Compact | SamplingMode::Dashboard
            ) && stale_history
            {
                self.history.clear();
                self.snapshot = None;
                self.last_reading = None;
                self.worker.take_sample();
            } else if matches!(mode, SamplingMode::Compact | SamplingMode::Dashboard)
                && self
                    .last_reading
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(3))
                && !self.history.is_empty()
            {
                // Insert a clean break marker instead of erasing recent history on quick tab switches.
                if self.history.len() == HISTORY_LENGTH {
                    self.history.pop_front();
                }
                self.history.push_back([None; 9]);
            }
        }
        self.worker.set_mode(mode);

        if let Some(StatusReading {
            snapshot,
            mode: sampled_mode,
        }) = self
            .worker
            .take_sample()
            .filter(|reading| reading.mode == mode)
        {
            self.last_reading = Some(Instant::now());
            self.processes_ready = matches!(
                sampled_mode,
                SamplingMode::Dashboard | SamplingMode::Compact
            );
            if self.processes_ready
                && !snapshot.processes.is_empty()
                && !self.pinned_processes.is_empty()
            {
                let before = self.pinned_processes.len();
                self.pinned_processes.retain(|id| {
                    snapshot
                        .processes
                        .iter()
                        .any(|process| process_backend::key(process) == *id)
                });
                if self.pinned_processes.len() != before {
                    self.pinned_generation = self.pinned_generation.wrapping_add(1);
                }
            }
            if self.history.len() == HISTORY_LENGTH {
                self.history.pop_front();
            }
            self.history.push_back([
                sanitize_percent(snapshot.cpu_percent),
                sanitize_percent(snapshot.gpu_percent),
                sanitize_percent(memory_percent(&snapshot)),
                snapshot.disk_read_per_sec.map(|value| value as f32),
                snapshot.network_down_per_sec.map(|value| value as f32),
                snapshot
                    .battery
                    .as_ref()
                    .map(|battery| f32::from(battery.percent.min(100))),
                snapshot.disk_write_per_sec.map(|value| value as f32),
                snapshot.network_up_per_sec.map(|value| value as f32),
                sanitize_percent(snapshot.disk_busy),
            ]);
            self.snapshot = Some(snapshot);
            self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
        }

        // Forward live CPU/GPU/screen load to the charging monitor without any extra polling loop.
        let load = SystemLoad {
            cpu_percent: self.snapshot.as_ref().and_then(|s| s.cpu_percent),
            gpu_percent: self.snapshot.as_ref().and_then(|s| s.gpu_percent),
            gpu_power_watts: self.snapshot.as_ref().and_then(|s| s.sensors.gpu_watts),
            brightness_percent,
        };
        if self.last_forwarded_load != Some(load) {
            self.last_forwarded_load = Some(load);
            self.charging.update_system_load(load);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if self.show_charging {
            ui.horizontal(|ui| {
                ui.heading("Power Cost & Electricity");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("‹ System status").clicked() {
                        self.show_charging = false;
                    }
                });
            });
            ui.add_space(5.0);
            self.charging.show(ui);
            return;
        }
        ui.add_enabled_ui(!self.process_inspector.modal_open(), |ui| {
            self.show_dashboard(ui);
        });
        let processes = self
            .snapshot
            .as_ref()
            .filter(|_| self.processes_ready)
            .map(|sample| sample.processes.as_slice());
        self.process_inspector.show(ui.ctx(), processes);
    }

    fn show_dashboard(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("System status");
            self.show_freshness(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(RichText::new("Power cost").color(theme::CLEANER_ACCENT_LIGHT)).clicked() {
                    self.show_charging = true;
                }
                if ui.button("Tray panel").clicked() {
                    self.open_panel(ui.ctx(), None);
                }
                if ui.button("Clean Screen").clicked() {
                    self.start_clean_screen();
                }
                if self.tray.is_some() && self.power_button(ui) {
                    let _ = self.toggle_keep_screen_on();
                }
            });
        });
        if self.power_error {
            ui.label(
                RichText::new("Windows could not change the display power request")
                    .color(theme::STATUS_ERR),
            );
        }
        ui.add_space(5.0);
        self.render_power_cost_strip(ui);
        ui.add_space(5.0);
        for row in [[6, 0, 1, 2], [5, 7, 4, 8]] {
            let width = ((ui.available_width() - 3.0 * ui.spacing().item_spacing.x) / 4.0).max(80.0);
            ui.horizontal(|ui| {
                for index in row {
                    if index < 6 {
                        self.metric_card(ui, index, width);
                    } else {
                        self.overview_card(ui, index, width);
                    }
                }
            });
        }

        ui.add_space(6.0);
        self.show_processes(ui);
    }

    fn render_power_cost_strip(&mut self, ui: &mut Ui) {
        let charging = self.charging.cached_snapshot().clone();
        let breakdown = charging.power_breakdown();
        let on_ac = charging.battery.plugged_in == Some(true);
        let border = if on_ac {
            theme::CLEANER_BORDER
        } else {
            theme::BORDER
        };
        let mut open_details = false;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, border))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(10.0, 6.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                    ui.painter().circle_filled(
                        dot.center(),
                        3.2,
                        if on_ac {
                            theme::CLEANER_ACCENT_LIGHT
                        } else {
                            theme::AUDIO_ACCENT_LIGHT
                        },
                    );
                    ui.label(
                        RichText::new("Power Cost")
                            .size(12.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    if let Some(b) = breakdown {
                        let (bg, bdr, fg) = super::charging_panel::power_source_colors(b.source);
                        theme::draw_pill_badge(ui, b.source.label(), bg, bdr, fg);
                    }

                    let summary = if let Some(b) = breakdown {
                        let live_part = if b.source == PowerSourceKind::OnBattery {
                            if b.battery_discharge_watts > 0.05 {
                                format!("DC {:.1} W", b.battery_discharge_watts)
                            } else {
                                "On battery".to_owned()
                            }
                        } else {
                            let hr = if charging.live_cost_per_hour > 0.0 {
                                charging.live_cost_per_hour
                            } else {
                                b.hourly_cost(charging.settings.rate())
                            };
                            format!(
                                "{:.1} W · {}/hr",
                                b.wall_watts,
                                super::charging_panel::compact_rupiah(hr)
                            )
                        };
                        let today_part = format!(
                            "Today {} ({})",
                            super::charging_panel::compact_rupiah(charging.today.rupiah),
                            super::charging_panel::energy(charging.today.kwh()),
                        );
                        if charging.projected_monthly_cost > 0.0 {
                            format!(
                                "{live_part}  ·  {today_part}  ·  Est. {}/mo",
                                super::charging_panel::compact_rupiah(
                                    charging.projected_monthly_cost
                                )
                            )
                        } else {
                            format!("{live_part}  ·  {today_part}")
                        }
                    } else if charging.ready {
                        format!(
                            "Today {} ({})",
                            super::charging_panel::compact_rupiah(charging.today.rupiah),
                            super::charging_panel::energy(charging.today.kwh()),
                        )
                    } else {
                        "Reading laptop power telemetry…".to_owned()
                    };

                    let btn_reserve = 78.0;
                    let text_w = (ui.available_width() - btn_reserve).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_w, 18.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary)
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&summary);
                        },
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Details ›").clicked() {
                            open_details = true;
                        }
                    });
                });
            });

        if open_details {
            self.show_charging = true;
        }
    }

    fn overview_card(&self, ui: &mut Ui, index: usize, width: f32) {
        let sample = self.snapshot.as_ref();
        let frame = Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(theme::CARD_ROUNDING)
            .inner_margin(Margin::same(10.0));
        frame.show(ui, |ui| ui.vertical(|ui| {
            ui.set_width((width - 22.0).max(40.0));
            ui.set_min_height(98.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            let title = match index {6 => "Health", 7 => "Free space", _ => "Thermal"};
            ui.label(RichText::new(title).size(12.0).strong().color(theme::ACCENT_LIGHT));
            match index {
                6 => {
                    let score = sample.and_then(tray_panel::headroom);
                    ui.horizontal(|ui| {
                        super::planet::show(ui, 31.0, true);
                        let value = score.map_or_else(|| "—".into(), |n| format!("{n}%"));
                        ui.label(RichText::new(value).size(21.0).strong());
                    }).response.on_hover_text("Headroom is the mean of free CPU and memory percentages.");
                    let msg = match sample {
                        Some(s) if memory_percent(s).is_some_and(|v| v >= 85.0) => "High memory use",
                        Some(s) if s.cpu_percent.is_some_and(|v| v >= 80.0) => "High CPU load",
                        _ => "CPU / memory headroom",
                    };
                    ui.label(RichText::new(msg).small());
                    if let Some(s) = sample {
                        let uptime = format!("Up {}d {}h", s.uptime_secs / 86400, (s.uptime_secs / 3600) % 24);
                        ui.label(RichText::new(uptime).small()).on_hover_text(&s.cpu_name);
                    }
                }
                7 => {
                    let space = sample.and_then(|s| s.system_drive);
                    let value = space.map_or_else(|| "—".into(), |(free, _)| format_bytes(free));
                    ui.label(RichText::new(value).strong().size(21.0));
                    if let Some((free, total)) = space {
                        let used = if total > 0 {
                            (1.0 - free as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        ui.add(egui::ProgressBar::new(used).desired_height(5.0))
                            .on_hover_text(format!("{} total", format_bytes(total)));
                    }
                    if let Some(s) = sample {
                        let io = format!("Read {} · Write {}", rate(s.disk_read_per_sec), rate(s.disk_write_per_sec));
                        ui.add(egui::Label::new(RichText::new(&io).small()).truncate()).on_hover_text(io);
                    }
                }
                _ => {
                    let rows = [("System", sample.and_then(|s| s.sensors.system_c)), ("GPU", sample.and_then(|s| s.sensors.gpu_c))];
                    for (label, value) in rows {
                        let reading = value.map_or_else(|| "—".into(), |v| format!("{v:.0} °C"));
                        ui.label(format!("{label}   {reading}"));
                    }
                    ui.label(RichText::new("Hardware sensors").small()).on_hover_text(
                        "System uses a thermal zone. GPU uses a supported hardware provider or NVIDIA driver. A dash indicates no reading."
                    );
                }
            }
        }));
    }

    fn metric_card(&self, ui: &mut Ui, index: usize, width: f32) {
        let (label, color) = METRICS[index];
        let (value, mut detail) = metric_text(self.snapshot.as_ref(), index);
        if let Some(s) = &self.snapshot {
            if index == 5 && s.battery.is_some() {
                detail = match s.sensors.battery_state.as_deref() {
                    Some("Charging") => "Charging".into(),
                    Some("Idle") if s.battery.is_some_and(|b| b.plugged_in == Some(true)) => {
                        "Plugged in, not charging".into()
                    }
                    _ => detail,
                };
            }
            detail = match index {
                0 => format!(
                    "{} threads · {:.2} GHz",
                    s.cpu_count,
                    s.cpu_mhz as f64 / 1000.0
                ),
                1 if !s.display_adapter.is_empty() => s.display_adapter.clone(),
                2 => format!(
                    "{} · {} swap",
                    detail,
                    s.swap_used.map_or_else(|| "—".into(), format_bytes)
                ),
                4 if !s.network_label.is_empty() => s.network_label.clone(),
                5 => match (s.sensors.full_mwh, s.sensors.design_mwh) {
                    (Some(f), Some(d)) if d > 0 => format!(
                        "{} · {:.0}% health · {:.1} Wh",
                        detail,
                        (100.0 * f as f64 / d as f64).min(100.0),
                        f as f64 / 1000.0
                    ),
                    _ => detail,
                },
                _ => detail,
            };
        }
        let margin = 10.0;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::same(margin))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width((width - 2.0 * (margin + 1.0)).max(40.0));
                    ui.set_min_height(98.0);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).size(12.0).strong().color(color));
                        let tag = self.snapshot.as_ref().and_then(|s| match index {
                            0 if s.cpu_mhz > 0 => {
                                Some(format!("{:.2} GHz", s.cpu_mhz as f64 / 1000.0))
                            }
                            1 => s.sensors.gpu_c.map(|v| format!("{v:.0} °C")),
                            2 => memory_percent(s).map(|p| {
                                if p >= 85.0 {
                                    "High use".into()
                                } else {
                                    "Normal use".into()
                                }
                            }),
                            5 => s
                                .sensors
                                .full_mwh
                                .zip(s.sensors.design_mwh)
                                .filter(|(_, d)| *d > 0)
                                .map(|(f, d)| {
                                    format!(
                                        "{:.0}% health",
                                        (100.0 * f as f64 / d as f64).min(100.0)
                                    )
                                }),
                            _ => None,
                        });
                        if let Some(tag) = tag {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(tag).size(10.0).color(theme::TEXT_SECONDARY),
                                );
                            });
                        }
                    });
                    match self
                        .snapshot
                        .as_ref()
                        .and_then(|sample| rate_pair(sample, index))
                    {
                        Some((primary, secondary)) => {
                            ui.columns(2, |cols| {
                                rate_value(&mut cols[0], primary, color);
                                rate_value(&mut cols[1], secondary, SECONDARY_RATE);
                            });
                        }
                        None => {
                            ui.label(
                                RichText::new(value)
                                    .size(23.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                        }
                    }
                    self.draw_history(ui, index, color);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&detail)
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&detail);
                });
            });
    }

    fn show_freshness(&self, ui: &mut Ui) {
        let (label, color) = match self.last_reading {
            Some(time) if time.elapsed() < Duration::from_secs(4) => {
                let wait = Duration::from_secs(4)
                    .saturating_sub(time.elapsed())
                    .max(Duration::from_millis(250));
                ui.ctx().request_repaint_after(wait);
                ("Live", theme::STATUS_OK)
            }
            Some(_) => ("Updates delayed", theme::ACCENT_LIGHT),
            None => ("Sampling…", theme::TEXT_SECONDARY),
        };
        let (dot, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.0, color);
        ui.label(RichText::new(label).small().color(color));
    }

    fn draw_history(&self, ui: &mut Ui, index: usize, color: Color32) {
        let avail_w = ui.available_width().max(40.0);
        let chart_h = if avail_w >= 150.0 { 36.0 } else { 28.0 };
        let (rect, response) = ui.allocate_exact_size(Vec2::new(avail_w, chart_h), Sense::hover());
        let painter = ui.painter_at(rect);

        // Styled dark plot surface
        painter.rect_filled(rect, Rounding::same(5.0), theme::SURFACE_ALT);
        painter.rect_stroke(
            rect,
            Rounding::same(5.0),
            Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
        );

        let secondary = match index {
            3 => Some(6),
            4 => Some(7),
            _ => None,
        };
        let ceiling = if let Some(second) = secondary {
            let raw_max = self
                .history
                .iter()
                .flat_map(|sample| [sample[index], sample[second]])
                .flatten()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .fold(0.0_f32, f32::max);
            nice_rate_ceiling(raw_max)
        } else {
            100.0
        };

        let plot = rect.shrink2(Vec2::new(3.0, 3.0));
        if plot.width() <= 2.0 || plot.height() <= 2.0 {
            return;
        }
        let baseline = plot.bottom();
        let height = plot.height();
        let count = self.history.len();
        let offset = HISTORY_LENGTH.saturating_sub(count);
        let slot_x = |slot: usize| -> f32 {
            if HISTORY_LENGTH <= 1 {
                plot.center().x
            } else {
                plot.left() + (slot as f32 / (HISTORY_LENGTH - 1) as f32) * plot.width()
            }
        };
        let val_y = |value: f32| -> f32 {
            let ratio = if ceiling > 0.0 && value.is_finite() {
                (value / ceiling).clamp(0.0, 1.0)
            } else {
                0.0
            };
            baseline - ratio * height
        };

        // Subtle horizontal gridlines (0%, 50%, 100%)
        let grid_color = theme::BORDER_SUBTLE.gamma_multiply(0.6);
        for fraction in [0.0_f32, 0.5, 1.0] {
            let y = baseline - height * fraction;
            painter.hline(plot.x_range(), y, Stroke::new(1.0_f32, grid_color));
        }

        // Draw secondary series first (behind primary), then primary with translucent area fill
        let series_list: [(usize, Color32, f32, f32); 2] = if let Some(second) = secondary {
            [(second, SECONDARY_RATE, 1.25, 0.08), (index, color, 1.6, 0.22)]
        } else {
            [(index, color, 1.6, 0.24), (index, color, 0.0, 0.0)]
        };
        let iter_len = if secondary.is_some() { 2 } else { 1 };

        for &(series, tint, stroke_w, fill_alpha) in &series_list[..iter_len] {
            let mut run: Vec<Pos2> = Vec::with_capacity(count);
            let mut last_pt: Option<Pos2> = None;

            let flush_run = |pts: &mut Vec<Pos2>| {
                if pts.len() >= 2 {
                    paint_area_fill(&painter, pts, baseline, tint, fill_alpha);
                    painter.add(egui::Shape::line(
                        std::mem::take(pts),
                        Stroke::new(stroke_w, tint),
                    ));
                } else {
                    pts.clear();
                }
            };

            for (i, sample) in self.history.iter().enumerate() {
                let slot = offset + i;
                match sample[series].filter(|v| v.is_finite() && *v >= 0.0) {
                    Some(v) => {
                        let pt = Pos2::new(slot_x(slot), val_y(v));
                        run.push(pt);
                        last_pt = Some(pt);
                    }
                    None => flush_run(&mut run),
                }
            }
            flush_run(&mut run);

            if let Some(tip) = last_pt {
                painter.circle_filled(tip, 3.4, tint.gamma_multiply(0.28));
                painter.circle_filled(tip, 1.9, tint);
            }
        }

        // Subtle top-right scale label
        let scale_label = if secondary.is_some() {
            rate(Some(ceiling.round() as u64))
        } else {
            "100%".to_owned()
        };
        painter.text(
            Pos2::new(plot.right() - 1.0, plot.top()),
            egui::Align2::RIGHT_TOP,
            &scale_label,
            egui::FontId::proportional(8.5),
            theme::TEXT_MUTED.gamma_multiply(0.85),
        );

        // Interactive hover crosshair + exact sample inspection
        let mut hovered_sample: Option<(usize, [Option<f32>; 9])> = None;
        if response.hovered() {
            if let Some(pointer) = ui.ctx().pointer_hover_pos() {
                if rect.contains(pointer) && count > 0 {
                    let frac = ((pointer.x - plot.left()) / plot.width()).clamp(0.0, 1.0);
                    let target_slot = (frac * (HISTORY_LENGTH - 1) as f32).round() as usize;
                    let clamped_slot = target_slot.clamp(offset, HISTORY_LENGTH - 1);
                    let hist_idx = clamped_slot - offset;
                    if let Some(&sample) = self.history.get(hist_idx) {
                        let cx = slot_x(clamped_slot);
                        painter.vline(
                            cx,
                            plot.y_range(),
                            Stroke::new(1.0_f32, theme::TEXT_MUTED.gamma_multiply(0.7)),
                        );
                        if let Some(v) = sample[index].filter(|v| v.is_finite() && *v >= 0.0) {
                            let pt = Pos2::new(cx, val_y(v));
                            painter.circle_filled(pt, 4.5, color.gamma_multiply(0.32));
                            painter.circle_filled(pt, 2.4, color);
                        }
                        if let Some(second) = secondary {
                            if let Some(v) = sample[second].filter(|v| v.is_finite() && *v >= 0.0) {
                                let pt = Pos2::new(cx, val_y(v));
                                painter.circle_filled(pt, 4.0, SECONDARY_RATE.gamma_multiply(0.32));
                                painter.circle_filled(pt, 2.2, SECONDARY_RATE);
                            }
                        }
                        let samples_ago = count.saturating_sub(1 + hist_idx);
                        hovered_sample = Some((samples_ago, sample));
                    }
                }
            }
        }

        if let Some((ago, sample)) = hovered_sample {
            let age_label = if ago == 0 {
                "Latest sample".to_owned()
            } else {
                format!("{ago}s ago")
            };
            let tip = match index {
                3 => format!(
                    "Disk I/O ({age_label})\nRead: {} · Write: {}\nScale: 0–{scale_label}",
                    rate(sample[3].map(|v| v.max(0.0) as u64)),
                    rate(sample[6].map(|v| v.max(0.0) as u64)),
                ),
                4 => format!(
                    "Network ({age_label})\nDown: {} · Up: {}\nScale: 0–{scale_label}",
                    rate(sample[4].map(|v| v.max(0.0) as u64)),
                    rate(sample[7].map(|v| v.max(0.0) as u64)),
                ),
                8 => format!(
                    "Disk activity ({age_label}): {}\nScale: 0–100%",
                    percent(sample[8]),
                ),
                _ => {
                    let name = METRICS.get(index).map_or("Metric", |(n, _)| *n);
                    format!(
                        "{name} ({age_label}): {}\nScale: 0–100%",
                        percent(sample[index]),
                    )
                }
            };
            response.on_hover_text(tip);
        } else {
            response.on_hover_text(match index {
                3 => format!(
                    "Last {HISTORY_LENGTH}s · Read & write · Scale 0–{scale_label}\nHover chart to inspect values"
                ),
                4 => format!(
                    "Last {HISTORY_LENGTH}s · Download & upload · Scale 0–{scale_label}\nHover chart to inspect values"
                ),
                _ => format!(
                    "Last {HISTORY_LENGTH}s · Scale 0–100%\nHover chart to inspect values"
                ),
            });
        }
    }

    fn show_processes(&mut self, ui: &mut Ui) {
        let process_sample = self.snapshot.as_ref().filter(|_| self.processes_ready);
        let count = process_sample.map_or(0, |sample| sample.processes.len());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Processes").size(15.0).strong());
            if count > 0 {
                ui.label(RichText::new(count.to_string()).color(theme::TEXT_SECONDARY));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.process_query)
                        .hint_text("Search name, PID, or path")
                        .desired_width(190.0),
                );
            });
        });

        if let Some((message, color)) = &self.process_inspector.notice {
            ui.label(RichText::new(message).color(*color));
        }
        let row_height = 24.0;
        let action_width = 24.0;
        let gap = ui.spacing().item_spacing.x;
        let scrollbar = ui.spacing().scroll.allocated_width();
        let mut widths = [0.0, 80.0, 104.0, 65.0];
        let name_width =
            ui.available_width() - widths.iter().sum::<f32>() - action_width - 4.0 * gap - scrollbar;
        widths[0] = name_width.max(120.0);
        ui.horizontal(|ui| {
            for ((column, label), width) in ProcessColumn::ALL.into_iter().zip(widths) {
                let selected = self.sort_column == column;
                let response =
                    ui.add_sized([width, 24.0], egui::Button::new(label).selected(selected));
                if selected {
                    let tip = response.rect.right_center() - Vec2::new(9.0, 0.0);
                    let direction = if self.descending { 2.0 } else { -2.0 };
                    ui.painter().add(egui::Shape::line(
                        vec![
                            tip + Vec2::new(-3.0, -direction),
                            tip + Vec2::new(0.0, direction),
                            tip + Vec2::new(3.0, -direction),
                        ],
                        Stroke::new(1.2_f32, STATUS_ACCENT),
                    ));
                }
                if response.clicked() {
                    if selected {
                        self.descending = !self.descending;
                    } else {
                        self.sort_column = column;
                        self.descending =
                            matches!(column, ProcessColumn::Cpu | ProcessColumn::Memory);
                    }
                }
            }
        });

        let Some(sample) = process_sample else {
            ui.label("Waiting for process data…");
            return;
        };
        if sample.processes.is_empty() {
            ui.label("Process data is unavailable");
            return;
        }

        let cache_key = (
            self.snapshot_generation,
            sample.processes.as_ptr() as usize,
            sample.processes.len(),
            self.sort_column,
            self.descending,
            self.pinned_generation,
        );
        if self.cached_process_key != cache_key || self.cached_process_query != self.process_query {
            let query = self.process_query.trim().to_lowercase();
            let mut indices: Vec<usize> = sample
                .processes
                .iter()
                .enumerate()
                .filter(|(_, process)| {
                    query.is_empty()
                        || process.name.to_lowercase().contains(&query)
                        || process.pid.to_string().contains(&query)
                        || process
                            .executable
                            .as_ref()
                            .is_some_and(|path| path.to_string_lossy().to_lowercase().contains(&query))
                })
                .map(|(index, _)| index)
                .collect();
            let sort_column = self.sort_column;
            let descending = self.descending;
            let pinned = &self.pinned_processes;
            indices.sort_unstable_by(|&left_idx, &right_idx| {
                let left = &sample.processes[left_idx];
                let right = &sample.processes[right_idx];
                let pin_order = pinned
                    .contains(&process_backend::key(right))
                    .cmp(&pinned.contains(&process_backend::key(left)));
                if !pin_order.is_eq() {
                    return pin_order;
                }
                let order = match sort_column {
                    ProcessColumn::Name => left.name.cmp(&right.name),
                    ProcessColumn::Cpu => match (left.cpu_percent, right.cpu_percent) {
                        (Some(left), Some(right)) => left.total_cmp(&right),
                        (None, Some(_)) => return std::cmp::Ordering::Greater,
                        (Some(_), None) => return std::cmp::Ordering::Less,
                        (None, None) => std::cmp::Ordering::Equal,
                    },
                    ProcessColumn::Memory => left.memory_bytes.cmp(&right.memory_bytes),
                    ProcessColumn::Pid => left.pid.cmp(&right.pid),
                };
                let order = if descending { order.reverse() } else { order };
                order.then_with(|| left.pid.cmp(&right.pid))
            });
            self.cached_process_indices = indices;
            self.cached_process_key = cache_key;
            self.cached_process_query.clear();
            self.cached_process_query.push_str(&self.process_query);
        }
        if self.cached_process_indices.is_empty() {
            ui.label("No matching processes");
            return;
        }

        let mut picked = None;
        let process_indices = &self.cached_process_indices;
        ScrollArea::vertical()
            .id_salt("status_processes")
            .auto_shrink([false, false])
            .show_rows(ui, row_height, process_indices.len(), |ui, range| {
                for &idx in &process_indices[range] {
                    let Some(process) = sample.processes.get(idx) else {
                        continue;
                    };
                    let identity = process_backend::key(process);
                    let pinned = self.pinned_processes.contains(&identity);
                    ui.push_id(identity, |ui| {
                        ui.horizontal(|ui| {
                            let row = process_row(
                                ui,
                                process,
                                widths,
                                self.process_inspector.selected() == Some(identity),
                                pinned,
                            );
                            if row.clicked() {
                                picked = Some((process, ProcessAction::Inspect));
                            }
                            row.context_menu(|ui| {
                                if let Some(action) = process_inspector::menu(ui, process, pinned) {
                                    picked = Some((process, action));
                                }
                            });
                            ui.allocate_ui(Vec2::new(action_width, row_height), |ui| {
                                ui.spacing_mut().interact_size.x = action_width;
                                ui.menu_button("⋯", |ui| {
                                    if let Some(action) = process_inspector::menu(ui, process, pinned) {
                                        picked = Some((process, action));
                                    }
                                })
                                .response
                                .on_hover_text("Process actions");
                            });
                        });
                    });
                }
            });
        if let Some((process, action)) = picked {
            if matches!(action, ProcessAction::Pin) {
                let identity = process_backend::key(process);
                if !self.pinned_processes.remove(&identity) {
                    self.pinned_processes.insert(identity);
                }
                self.pinned_generation = self.pinned_generation.wrapping_add(1);
            } else {
                self.process_inspector.handle(ui.ctx(), process.clone(), action);
            }
        }
    }

    fn power_button(&self, ui: &mut Ui) -> bool {
        let label = if self.power_pending {
            "Applying…"
        } else if self.keep_screen_on {
            "Keep Screen On: On"
        } else {
            "Keep Screen On"
        };
        ui.add_enabled(
            !self.power_pending,
            egui::Button::new(label).selected(self.keep_screen_on),
        )
        .clicked()
    }

    pub fn toggle_keep_screen_on(&mut self) -> Option<bool> {
        if self.power_pending {
            return None;
        }
        let target = !self.keep_screen_on;
        if let Some(tray) = &self.tray {
            self.power_pending = tray.set_keep_screen_on(target);
            self.power_error = !self.power_pending;
            if self.power_pending {
                return Some(target);
            }
        }
        None
    }

    pub fn start_clean_screen(&mut self) {
        self.compact = None;
        self.clean_screen = Some(clean_screen::Session::new());
    }

    pub fn render_auxiliary(&mut self, ctx: &Context) -> bool {
        self.render_clean_screen(ctx);
        let mut open_status = self.render_floating_bar(ctx);
        let Some(builder) = self.compact.clone() else {
            return open_status;
        };
        let (close, expand, toggle, screen, position) =
            ctx.show_viewport_immediate(compact_id(), builder, |ctx, class| {
                let mut close = ctx.input(|input| input.key_pressed(Key::Escape));
                let mut expand = false;
                let mut toggle = false;
                let mut screen = false;
                let content = |ui: &mut Ui| {
                    ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.tray_contents(
                                ui,
                                &mut close,
                                &mut expand,
                                &mut toggle,
                                &mut screen,
                            );
                        });
                };
                if class == ViewportClass::Embedded {
                    let mut open = true;
                    egui::Window::new("Lumina Status")
                        .open(&mut open)
                        .show(ctx, content);
                    close |= !open;
                } else {
                    CentralPanel::default()
                        .frame(
                            Frame::none()
                                .fill(theme::BG_DARK)
                                .inner_margin(Margin::same(12.0)),
                        )
                        .show(ctx, content);
                    close |= ctx.input(|input| input.viewport().close_requested());
                }
                (close, expand, toggle, screen, panel_position(ctx, class))
            });

        self.compact_move.save(ctx, &self.charging, PanelWindow::Tray, compact_id(), position, close || expand || screen);
        if screen {
            self.start_clean_screen();
        }
        if close || expand {
            self.compact = None;
            ctx.request_repaint();
        }
        if toggle {
            let _ = self.toggle_keep_screen_on();
        }
        if expand {
            self.restore_main_window();
            focus_main_window(ctx);
            open_status = true;
        }
        open_status
    }

    fn render_floating_bar(&mut self, ctx: &Context) -> bool {
        if !self.floating_bar {
            return false;
        }
        let cpu_str = self
            .snapshot
            .as_ref()
            .and_then(|s| s.cpu_percent)
            .map_or_else(|| "—".into(), |v| format!("{v:.0}%"));
        let ram_str = self
            .snapshot
            .as_ref()
            .and_then(memory_percent)
            .map_or_else(|| "—".into(), |v| format!("{v:.0}%"));
        let net_down = self
            .snapshot
            .as_ref()
            .and_then(|s| s.network_down_per_sec)
            .map_or_else(|| "—".into(), |v| format!("{}/s", format_bytes(v)));
        let net_up = self
            .snapshot
            .as_ref()
            .and_then(|s| s.network_up_per_sec)
            .map_or_else(|| "—".into(), |v| format!("{}/s", format_bytes(v)));
        let power_chip = self.charging.cached_snapshot().power_breakdown().map(|b| {
            if b.source == PowerSourceKind::OnBattery {
                ("BAT", format!("{:.0}W", b.battery_discharge_watts), STATUS_ACCENT)
            } else {
                ("PWR", format!("{:.0}W", b.wall_watts), theme::CLEANER_ACCENT_LIGHT)
            }
        });

        let mut builder = ViewportBuilder::default()
            .with_title("Lumina Floating Bar")
            .with_inner_size(FLOATING_SIZE)
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_taskbar(false);
        if let Some(position) = self.floating_origin {
            builder = builder.with_position(position);
        }

        let (close, expand, position) =
            ctx.show_viewport_immediate(floating_bar_id(), builder, |ctx, class| {
                let mut close = ctx.input(|input| {
                    input.key_pressed(Key::Escape) || input.viewport().close_requested()
                });
                let mut expand = false;
                let content = |ui: &mut Ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        panel_grip(ui, floating_bar_id(), "Drag to move Floating Bar");
                        ui.label(
                            RichText::new("CPU")
                                .size(10.5)
                                .strong()
                                .color(STATUS_ACCENT),
                        );
                        ui.label(
                            RichText::new(&cpu_str)
                                .size(12.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.label(RichText::new("·").color(theme::TEXT_MUTED));
                        ui.label(
                            RichText::new("RAM")
                                .size(10.5)
                                .strong()
                                .color(theme::ACCENT_LIGHT),
                        );
                        ui.label(
                            RichText::new(&ram_str)
                                .size(12.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.label(RichText::new("·").color(theme::TEXT_MUTED));
                        ui.label(
                            RichText::new(format!("↓ {net_down}  ↑ {net_up}"))
                                .size(11.0)
                                .color(theme::CLEANER_ACCENT_LIGHT),
                        );
                        if let Some((tag, val, col)) = &power_chip {
                            ui.label(RichText::new("·").color(theme::TEXT_MUTED));
                            ui.label(RichText::new(*tag).size(10.0).strong().color(*col));
                            ui.label(
                                RichText::new(val)
                                    .size(11.5)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .small_button("×")
                                .on_hover_text("Hide Floating Bar")
                                .clicked()
                            {
                                close = true;
                            }
                            if ui
                                .small_button("↗")
                                .on_hover_text("Open Status Dashboard")
                                .clicked()
                            {
                                expand = true;
                            }
                        });
                    });
                };

                if class == ViewportClass::Embedded {
                    let mut open = true;
                    egui::Window::new("Lumina Floating Bar")
                        .open(&mut open)
                        .show(ctx, content);
                    close |= !open;
                } else {
                    CentralPanel::default()
                        .frame(
                            Frame::none()
                                .fill(Color32::from_rgb(0x18, 0x1B, 0x22))
                                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                                .rounding(Rounding::same(10.0))
                                .inner_margin(Margin::symmetric(12.0, 6.0)),
                        )
                        .show(ctx, content);
                }
                (close, expand, panel_position(ctx, class))
            });

        self.floating_move.save(ctx, &self.charging, PanelWindow::Floating, floating_bar_id(), position, close);
        if close {
            self.floating_bar = false;
            ctx.request_repaint();
        }
        if expand {
            self.restore_main_window();
            focus_main_window(ctx);
        }
        expand
    }

    fn render_clean_screen(&mut self, ctx: &Context) {
        let Some(session) = self.clean_screen.as_mut() else {
            return;
        };
        let builder = ViewportBuilder::default()
            .with_title("Clean Screen")
            .with_fullscreen(true)
            .with_decorations(false)
            .with_taskbar(false)
            .with_window_level(WindowLevel::AlwaysOnTop);
        let close = ctx.show_viewport_immediate(
            ViewportId::from_hash_of("clean_screen"),
            builder,
            |ctx, class| {
                if class == ViewportClass::Embedded {
                    return true;
                }
                let finished = CentralPanel::default()
                    .frame(Frame::none().fill(Color32::from_rgb(12, 13, 12)))
                    .show(ctx, |ui| session.show(ui, Instant::now()))
                    .inner;
                finished
                    || ctx.input(|input| {
                        input.key_pressed(Key::Escape) || input.viewport().close_requested()
                    })
            },
        );
        if close {
            self.clean_screen = None;
            ctx.request_repaint();
        }
    }
}

fn compact_id() -> ViewportId {
    ViewportId::from_hash_of("status_compact")
}

fn floating_bar_id() -> ViewportId {
    ViewportId::from_hash_of("status_floating_bar")
}

#[derive(Default)]
struct PanelMove {
    initial: Option<Pos2>,
    candidate: Option<(Pos2, Instant)>,
    saved: Option<Pos2>,
}

impl PanelMove {
    fn save(
        &mut self,
        ctx: &Context,
        charging: &ChargingPanel,
        panel: PanelWindow,
        viewport: ViewportId,
        observed: Option<Pos2>,
        closing: bool,
    ) {
        let Some(observed) = observed.filter(|p| p.x.is_finite() && p.y.is_finite()) else {
            return;
        };
        let position = Pos2::new(observed.x.round(), observed.y.round());
        let first = *self.initial.get_or_insert(position);
        if self.saved.unwrap_or(first) == position {
            self.candidate = None;
            return;
        }
        let now = Instant::now();
        if self.candidate.is_none_or(|(candidate, _)| candidate != position) {
            self.candidate = Some((position, now));
        }
        let settle = Duration::from_millis(300);
        let elapsed = self.candidate.map_or(Duration::ZERO, |(_, since)| now.duration_since(since));
        if !closing && elapsed < settle {
            ctx.request_repaint_after_for(settle - elapsed, viewport);
        } else if charging.save_position(panel, [position.x, position.y]) {
            self.saved = Some(position);
            self.candidate = None;
        }
    }
}

fn panel_position(ctx: &Context, class: ViewportClass) -> Option<Pos2> {
    if class == ViewportClass::Embedded {
        return None;
    }
    ctx.input(|input| input.viewport().outer_rect.map(|rect| rect.min))
}

fn panel_grip(ui: &mut Ui, id: ViewportId, hint: &str) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(15.0, 19.0), Sense::drag());
    let response = response.on_hover_text(hint);
    if ui.ctx().viewport_id() == id {
        move_panel_with_pointer(ui, rect, response.id);
    }
    let active = response.hovered() || response.dragged();
    let cursor = if response.dragged() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab };
    response.on_hover_cursor(cursor);
    let color = if active { theme::TEXT_PRIMARY } else { theme::TEXT_SECONDARY };
    for x in [-2.5, 2.5] {
        for y in [-5.0, 0.0, 5.0] {
            ui.painter().circle_filled(rect.center() + Vec2::new(x, y), 1.1, color);
        }
    }
}

#[cfg(windows)]
fn move_panel_with_pointer(ui: &Ui, grip: egui::Rect, id: egui::Id) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    #[derive(Clone, Copy)]
    struct Drag {
        origin: Pos2,
        offset: Vec2,
        moved: bool,
    }

    let (inner, outer, press, down, released) = ui.input(|input| {
        let press = input.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                ..
            } if grip.contains(*pos) => Some(*pos),
            _ => None,
        });
        (
            input.viewport().inner_rect,
            input.viewport().outer_rect,
            press,
            input.pointer.primary_down(),
            input.pointer.primary_released(),
        )
    });
    let mut drag = ui.ctx().data(|data| data.get_temp::<Drag>(id));
    if let (Some(press), Some(inner), Some(outer)) = (press, inner, outer) {
        drag = Some(Drag {
            origin: outer.min,
            offset: inner.min - outer.min + press.to_vec2(),
            moved: false,
        });
    }
    if let Some(mut drag) = drag {
        if down || released || press.is_some() {
            let mut pointer = POINT::default();
            // SAFETY: `pointer` is a valid stack-allocated `POINT` out-parameter.
            if unsafe { GetCursorPos(&mut pointer) }.is_ok() {
                let scale = ui.ctx().pixels_per_point();
                let position = Pos2::new(pointer.x as f32 / scale, pointer.y as f32 / scale) - drag.offset;
                drag.moved |= position.distance(drag.origin) >= 3.0;
                if drag.moved && outer.is_none_or(|actual| position.distance(actual.min) >= 1.0) {
                    ui.ctx().send_viewport_cmd(ViewportCommand::OuterPosition(position));
                }
            }
        }
        if down {
            ui.ctx().data_mut(|data| data.insert_temp(id, drag));
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        } else {
            ui.ctx().data_mut(|data| data.remove::<Drag>(id));
        }
    }
}

#[cfg(not(windows))]
fn move_panel_with_pointer(ui: &Ui, _: egui::Rect, id: egui::Id) {
    if ui.input(|input| input.pointer.primary_pressed() && input.pointer.interact_pos().is_some())
        && ui.memory(|memory| memory.is_being_dragged(id))
    {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }
}

fn process_row(
    ui: &mut Ui,
    process: &ProcessStats,
    widths: [f32; 4],
    selected: bool,
    pinned: bool,
) -> egui::Response {
    let gap = ui.spacing().item_spacing.x;
    let width = widths.iter().sum::<f32>() + 3.0 * gap;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    response.widget_info(|| {
        WidgetInfo::selected(
            WidgetType::SelectableLabel,
            true,
            selected,
            format!(
                "{}, PID {}, CPU {}, memory {}",
                process.name,
                process.pid,
                percent(process.cpu_percent),
                format_bytes(process.memory_bytes)
            ),
        )
    });

    let fill = if selected {
        theme::AUDIO_SOFT_BG
    } else if response.hovered() || response.has_focus() {
        theme::CARD_BG_HOVER
    } else {
        theme::CARD_BG
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, Rounding::same(5.0), fill);
    if pinned {
        painter.circle_filled(Pos2::new(rect.left() + 4.0, rect.center().y), 2.0, STATUS_ACCENT);
    }

    let icon = process
        .executable
        .as_ref()
        .map(|path| crate::backend::apps::IconSource::File(path.clone(), 0));
    let icon_rect = egui::Rect::from_center_size(
        Pos2::new(rect.left() + 17.0, rect.center().y),
        Vec2::splat(18.0),
    );
    super::app_icons::paint(ui, icon_rect, &process.name, icon.as_ref());

    let cpu_text = percent(process.cpu_percent);
    let mem_text = format_bytes(process.memory_bytes);
    let pid_text = process.pid.to_string();
    let values = [
        process.name.as_str(),
        cpu_text.as_str(),
        mem_text.as_str(),
        pid_text.as_str(),
    ];
    let mut left = rect.left();
    for (index, (value, width)) in values.into_iter().zip(widths).enumerate() {
        if index == 1 {
            if let Some(load) = process.cpu_percent.filter(|v| v.is_finite()) {
                let track = egui::Rect::from_min_size(
                    Pos2::new(left + 8.0, rect.bottom() - 3.0),
                    Vec2::new((width - 16.0).max(1.0), 2.0),
                );
                painter.rect_filled(track, 1.0, theme::BORDER);
                let mut bar = track;
                bar.set_width(track.width() * load.clamp(0.0, 100.0) / 100.0);
                painter.rect_filled(bar, 1.0, STATUS_ACCENT);
            }
        }
        let galley = egui::WidgetText::from(value).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (width - if index == 0 { 40.0 } else { 16.0 }).max(1.0),
            egui::TextStyle::Body,
        );
        let size = galley.size();
        let x = if index == 0 {
            left + 34.0
        } else {
            left + (width - size.x) / 2.0
        };
        painter.galley(
            Pos2::new(x, rect.center().y - size.y / 2.0),
            galley,
            theme::TEXT_PRIMARY,
        );
        left += width + gap;
    }

    if response.hovered() {
        if pinned {
            response.on_hover_text(format!("{} · Pinned", process.name))
        } else {
            response.on_hover_text(&process.name)
        }
    } else {
        response
    }
}

#[cfg(windows)]
fn monitor_work_area(ctx: &Context, [x, y]: [i32; 2]) -> Option<egui::Rect> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    // SAFETY: `MonitorFromPoint` takes a value `POINT` and returns a monitor handle (or null).
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is initialized to `size_of::<MONITORINFO>()` and `GetMonitorInfoW` handles invalid/null handles safely.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }

    let scale = ctx.pixels_per_point();
    let work = info.rcWork;
    Some(egui::Rect::from_min_max(
        Pos2::new(work.left as f32 / scale, work.top as f32 / scale),
        Pos2::new(work.right as f32 / scale, work.bottom as f32 / scale),
    ))
}

#[cfg(windows)]
fn visible_position(ctx: &Context, [x, y]: [f32; 2], size: Vec2) -> Pos2 {
    let scale = ctx.pixels_per_point();
    let anchor = [(x * scale) as i32, (y * scale) as i32];
    let position = Pos2::new(x, y);
    monitor_work_area(ctx, anchor).map_or(position, |work| clamp_panel(position, work, size))
}

#[cfg(not(windows))]
fn visible_position(_: &Context, [x, y]: [f32; 2], _: Vec2) -> Pos2 {
    Pos2::new(x, y)
}

#[cfg(windows)]
fn clamp_panel(position: Pos2, work: egui::Rect, size: Vec2) -> Pos2 {
    Pos2::new(
        position.x.clamp(work.left(), (work.right() - size.x).max(work.left())),
        position.y.clamp(work.top(), (work.bottom() - size.y).max(work.top())),
    )
}

#[cfg(windows)]
fn compact_position(
    ctx: &Context,
    anchor: Option<[i32; 2]>,
    saved: Option<[f32; 2]>,
) -> Option<(Pos2, Vec2)> {
    use windows::Win32::Foundation::POINT;
    let scale = ctx.pixels_per_point();
    let [x, y] = saved.map(|[x, y]| [(x * scale) as i32, (y * scale) as i32]).or(anchor).unwrap_or_else(|| {
        let mut pt = POINT::default();
        // SAFETY: `pt` is a valid stack-allocated `POINT` out-parameter.
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
        [pt.x, pt.y]
    });
    let work = monitor_work_area(ctx, [x, y])?;
    let size = Vec2::new(
        COMPACT_SIZE[0].min((work.width() - 12.0).max(1.0)),
        COMPACT_SIZE[1].min((work.height() - 12.0).max(1.0)),
    );
    let position = if let Some([x, y]) = saved {
        Pos2::new(x, y)
    } else if anchor.is_some() {
        let py = if y as f32 / scale < work.center().y {
            y as f32 / scale + 7.0
        } else {
            y as f32 / scale - size.y - 7.0
        };
        Pos2::new(x as f32 / scale - size.x * 0.5, py)
    } else {
        work.right_bottom() - size - Vec2::splat(6.0)
    };
    Some((clamp_panel(position, work, size), size))
}

#[cfg(not(windows))]
fn compact_position(_: &Context, _: Option<[i32; 2]>, _: Option<[f32; 2]>) -> Option<(Pos2, Vec2)> {
    None
}

fn focus_main_window(ctx: &Context) {
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
}

fn sanitize_percent(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite()).map(|v| v.clamp(0.0, 100.0))
}

fn nice_rate_ceiling(raw_max: f32) -> f32 {
    if !raw_max.is_finite() || raw_max <= 0.0 {
        return 1024.0;
    }
    let target = (raw_max * 1.15).max(1024.0);
    // Clean binary/decimal steps from 1 KB/s up to 100 GB/s
    const STEPS: [f32; 22] = [
        1_024.0,
        4_096.0,
        16_384.0,
        65_536.0,
        262_144.0,
        524_288.0,
        1_048_576.0,
        2_097_152.0,
        5_242_880.0,
        10_485_760.0,
        26_214_400.0,
        52_428_800.0,
        104_857_600.0,
        262_144_000.0,
        524_288_000.0,
        1_073_741_824.0,
        2_147_483_648.0,
        5_368_709_120.0,
        10_737_418_240.0,
        26_843_545_600.0,
        53_687_091_200.0,
        107_374_182_400.0,
    ];
    for step in STEPS {
        if target <= step {
            return step;
        }
    }
    target
}

fn paint_area_fill(
    painter: &egui::Painter,
    points: &[Pos2],
    baseline: f32,
    tint: Color32,
    top_alpha: f32,
) {
    if points.len() < 2 || top_alpha <= 0.0 {
        return;
    }
    let top_col = tint.gamma_multiply(top_alpha);
    let bot_col = tint.gamma_multiply(0.02);
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(points.len() * 2);
    mesh.indices.reserve((points.len() - 1) * 6);
    for (i, &pt) in points.iter().enumerate() {
        let base_idx = (i * 2) as u32;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: pt,
            uv: egui::epaint::WHITE_UV,
            color: top_col,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(pt.x, baseline),
            uv: egui::epaint::WHITE_UV,
            color: bot_col,
        });
        if i + 1 < points.len() {
            mesh.indices.extend_from_slice(&[
                base_idx,
                base_idx + 1,
                base_idx + 2,
                base_idx + 1,
                base_idx + 3,
                base_idx + 2,
            ]);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn memory_percent(sample: &StatusSnapshot) -> Option<f32> {
    let total = sample.memory_total.filter(|total| *total > 0)?;
    Some((100.0 * sample.memory_used? as f32 / total as f32).clamp(0.0, 100.0))
}

type RateValue = (&'static str, Option<u64>);

fn rate_pair(sample: &StatusSnapshot, index: usize) -> Option<(RateValue, RateValue)> {
    match index {
        3 => Some((
            ("Read", sample.disk_read_per_sec),
            ("Write", sample.disk_write_per_sec),
        )),
        4 => Some((
            ("Download", sample.network_down_per_sec),
            ("Upload", sample.network_up_per_sec),
        )),
        _ => None,
    }
}

fn rate_value(ui: &mut Ui, (label, bytes): RateValue, color: Color32) {
    ui.label(RichText::new(label).small().color(color));
    ui.add(
        egui::Label::new(
            RichText::new(rate(bytes))
                .size(16.0)
                .strong()
                .color(theme::TEXT_PRIMARY),
        )
        .truncate(),
    );
}

fn percent(value: Option<f32>) -> String {
    value
        .filter(|v| v.is_finite())
        .map_or_else(|| "—".into(), |value| format!("{value:.1}%"))
}

fn rate(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{}/s", format_bytes(value)))
}

fn metric_text(sample: Option<&StatusSnapshot>, index: usize) -> (String, String) {
    let Some(sample) = sample else {
        return ("—".into(), "Sampling Windows…".into());
    };
    let detail = |available, label: &str| {
        if available {
            label.to_owned()
        } else {
            "Unavailable".into()
        }
    };
    match index {
        0 => (
            percent(sample.cpu_percent),
            detail(sample.cpu_percent.is_some(), "Total processor usage"),
        ),
        1 => (
            percent(sample.gpu_percent),
            detail(sample.gpu_percent.is_some(), "Busiest GPU engine"),
        ),
        2 => (
            percent(memory_percent(sample)),
            match (sample.memory_used, sample.memory_total) {
                (Some(used), Some(total)) => {
                    format!("{} / {} used", format_bytes(used), format_bytes(total))
                }
                _ => "Unavailable".into(),
            },
        ),
        3 => (
            rate(sample.disk_read_per_sec),
            "Physical disk activity".into(),
        ),
        4 => (
            rate(sample.network_down_per_sec),
            "Traffic on active network interfaces".into(),
        ),
        _ => match &sample.battery {
            Some(battery) if battery.remaining_seconds.is_some() => {
                let minutes = battery.remaining_seconds.unwrap_or_default() / 60;
                (
                    format!("{}%", battery.percent),
                    format!(
                        "On battery · About {} h {} min remaining",
                        minutes / 60,
                        minutes % 60
                    ),
                )
            }
            Some(battery) => (
                format!("{}%", battery.percent),
                match battery.plugged_in {
                    Some(true) => "Plugged in",
                    Some(false) => "On battery",
                    None => "Power source unavailable",
                }
                .into(),
            ),
            None => ("—".into(), "Battery unavailable".into()),
        },
    }
}

fn process_age(started_at: u64) -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let elapsed = now.checked_sub(started_at)?;
    Some(if elapsed >= 3600 {
        format!("{} h {} min", elapsed / 3600, elapsed % 3600 / 60)
    } else if elapsed >= 60 {
        format!("{} min", elapsed / 60)
    } else {
        format!("{elapsed} s")
    })
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn dashboard_fits_supported_window_widths_with_live_data() {
        let ctx = Context::default();
        let mut tab = StatusTab::with_tray(ctx.clone(), None);
        tab.snapshot = Some(StatusSnapshot {
            memory_used: Some(13_000_000_000),
            memory_total: Some(16_000_000_000),
            cpu_percent: Some(66.0),
            cpu_mhz: 2160,
            disk_read_per_sec: Some(123_456_789),
            network_down_per_sec: Some(123_456_789),
            network_up_per_sec: Some(234_567_890),
            system_drive: Some((70_000_000_000, 251_000_000_000)),
            display_adapter: "Discrete laptop graphics adapter".into(),
            processes: vec![ProcessStats {
                pid: 10_111,
                parent_pid: None,
                name: "a_sample_process_with_a_long_executable_name.exe".into(),
                cpu_percent: Some(27.0),
                memory_bytes: 2_345_678_901,
                executable: None,
                started_at: Some(1),
            }],
            ..Default::default()
        });
        tab.processes_ready = true;
        for width in [720.0, 900.0, 1200.0] {
            let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 650.0));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        tab.show(ui);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "dashboard exceeds {width}: {:?}",
                            ui.min_rect()
                        );
                    });
                },
            );
        }
    }

    #[test]
    fn process_rows_open_details_and_context_menu() {
        use egui::{Event, FullOutput, Modifiers, PointerButton, Shape};

        fn text_center(output: &FullOutput, label: &str) -> Option<Pos2> {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                _ => None,
            })
        }

        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut tab = StatusTab::with_tray(ctx.clone(), None);
        tab.processes_ready = true;
        tab.snapshot = Some(StatusSnapshot {
            processes: vec![ProcessStats {
                pid: 123_456,
                parent_pid: None,
                name: "sample_process.exe".into(),
                cpu_percent: Some(20.0),
                memory_bytes: 12_345_678,
                executable: None,
                started_at: Some(1),
            }],
            ..Default::default()
        });
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 560.0));
        let mut render = |events| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| tab.show(ui));
                },
            )
        };
        let pos = text_center(&render(Vec::new()), "sample_process.exe").unwrap();
        let button = |pos, button, pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        render(vec![
            Event::PointerMoved(pos),
            button(pos, PointerButton::Secondary, true),
        ]);
        render(vec![button(pos, PointerButton::Secondary, false)]);
        let menu = render(Vec::new());
        let pin = text_center(&menu, "Pin row").expect("right-click opens process actions");
        render(vec![
            Event::PointerMoved(pin),
            button(pin, PointerButton::Primary, true),
        ]);
        render(vec![button(pin, PointerButton::Primary, false)]);
        let pos = text_center(
            &render(vec![Event::PointerMoved(pos)]),
            "sample_process.exe",
        )
        .unwrap();
        render(vec![
            Event::PointerMoved(pos),
            button(pos, PointerButton::Primary, true),
        ]);
        render(vec![button(pos, PointerButton::Primary, false)]);
        let modal = (0..4).map(|_| render(Vec::new())).last().unwrap();
        assert!(tab.pinned_processes.contains(&(123_456, Some(1))));
        assert_eq!(tab.process_inspector.selected(), Some((123_456, Some(1))));
        let labels: Vec<_> = modal
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Parent chain"), "{labels:?}");
        assert!(labels.contains(&"Copy summary"), "{labels:?}");
    }

    #[test]
    fn history_chart_scales_cleanly_and_handles_nan_gaps_and_hover() {
        assert_eq!(sanitize_percent(Some(f32::NAN)), None);
        assert_eq!(sanitize_percent(Some(f32::INFINITY)), None);
        assert_eq!(sanitize_percent(Some(-12.0)), Some(0.0));
        assert_eq!(sanitize_percent(Some(135.0)), Some(100.0));
        assert_eq!(sanitize_percent(Some(42.5)), Some(42.5));

        assert_eq!(nice_rate_ceiling(0.0), 1024.0);
        assert_eq!(nice_rate_ceiling(f32::NAN), 1024.0);
        assert_eq!(nice_rate_ceiling(f32::INFINITY), 1024.0);
        assert!(nice_rate_ceiling(10_000_000.0) >= 10_000_000.0 * 1.15);

        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut tab = StatusTab::with_tray(ctx.clone(), None);
        tab.snapshot = Some(StatusSnapshot {
            cpu_percent: Some(54.2),
            gpu_percent: Some(31.0),
            memory_used: Some(10_000_000_000),
            memory_total: Some(16_000_000_000),
            disk_read_per_sec: Some(22_000_000),
            disk_write_per_sec: Some(4_500_000),
            network_down_per_sec: Some(12_500_000),
            network_up_per_sec: Some(1_800_000),
            ..Default::default()
        });
        for i in 0..40 {
            if i == 15 {
                tab.history.push_back([None; 9]);
                continue;
            }
            let cpu = if i == 10 {
                Some(f32::NAN)
            } else {
                Some((20.0 + (i as f32) * 1.5).min(100.0))
            };
            tab.history.push_back([
                cpu,
                Some(25.0),
                Some(62.5),
                Some((i as f32) * 600_000.0),
                Some((i as f32) * 350_000.0),
                Some(88.0),
                Some((i as f32) * 120_000.0),
                Some((i as f32) * 50_000.0),
                Some(18.0),
            ]);
        }

        for width in [720.0, 960.0, 1200.0] {
            let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 650.0));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::PointerMoved(Pos2::new(width * 0.4, 105.0))],
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        tab.show(ui);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "status dashboard with history overflowed {width}: {:?}",
                            ui.min_rect()
                        );
                    });
                },
            );
            let _ = &tab;
        }

        // Verify Power Cost strip renders cleanly inside Status dashboard
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 650.0));
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                CentralPanel::default().show(ctx, |ui| tab.show(ui));
            },
        );
        let has_power_cost = out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(t) => t.galley.text() == "Power Cost",
            _ => false,
        });
        assert!(has_power_cost, "missing Power Cost strip on Status");
    }
}
