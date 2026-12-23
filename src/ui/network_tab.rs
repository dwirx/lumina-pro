use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    vec2, Align, Color32, Context, FontFamily, Frame, Layout, Margin, RichText, ScrollArea, Stroke,
    Ui,
};

use crate::backend::network::{HistoryView, NetworkMonitor, MAX_HISTORY_MINUTES};
#[cfg(windows)]
use crate::backend::network::{ProcessRow, ProcessTraffic};
use crate::backend::speed_test::{self, Measurement, Phase, ServerChoice, SpeedTestProgress};
use crate::backend::tools::{self, NetworkInfo, PublicNetwork};
use crate::types::format_bytes;

use super::theme;

#[cfg(windows)]
#[path = "network_process_table.rs"]
mod process_table;
#[cfg(windows)]
use process_table::{show_process_table_sortable, ProcessSort};
#[cfg(all(test, windows))]
use process_table::{show_process_table, ProcessSortColumn};

#[path = "network_visuals.rs"]
mod visuals;
use visuals::{
    action, card, chart_with_model, duration, nice_rate_scale, rate, section, sparkline, speed_bar,
    status_dot, ChartModel, ChartRange, Icon, DOWN, LATENCY, UP,
};
#[cfg(test)]
use visuals::chart;

const WINDOWS: [(&str, ChartRange); 6] = [
    ("Live", ChartRange::Live),
    ("1h", ChartRange::History(60)),
    ("6h", ChartRange::History(360)),
    ("24h", ChartRange::History(1440)),
    ("7d", ChartRange::History(10_080)),
    ("30d", ChartRange::History(MAX_HISTORY_MINUTES)),
];
const GAP: f32 = 10.0;
const TOOL_COLUMNS_WIDTH: f32 = 660.0;
const TOOL_CARD_HEIGHT: f32 = 282.0;
const SPARKLINE_POINTS: usize = 30;
pub(super) const APPLICATIONS_TAB_ARG: &str = "network:applications";

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
enum Page {
    #[default]
    Overview,
    Applications,
}

struct SpeedJob {
    updates: mpsc::Receiver<SpeedTestProgress>,
    cancel: Arc<AtomicBool>,
}

impl Drop for SpeedJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct CachedChart {
    range: usize,
    generation: u64,
    fetched_at: Instant,
    history: HistoryView,
    model: ChartModel,
}

struct LiveSparkCache {
    generation: u64,
    fetched_at: Instant,
    down: Vec<Option<u64>>,
    up: Vec<Option<u64>>,
    down_scale: f64,
    up_scale: f64,
    peak_down: u64,
    peak_up: u64,
}

impl LiveSparkCache {
    fn from_model(model: &ChartModel, generation: u64, fetched_at: Instant) -> Self {
        let start = model.rates.len().saturating_sub(SPARKLINE_POINTS);
        let slice = &model.rates[start..];
        let mut down = Vec::with_capacity(slice.len());
        let mut up = Vec::with_capacity(slice.len());
        for entry in slice {
            down.push(entry.map(|t| t.down));
            up.push(entry.map(|t| t.up));
        }
        Self {
            generation,
            fetched_at,
            down,
            up,
            down_scale: nice_rate_scale(model.peak_down),
            up_scale: nice_rate_scale(model.peak_up),
            peak_down: model.peak_down,
            peak_up: model.peak_up,
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct CachedAppView {
    generation: u64,
    filter: String,
    sort: ProcessSort,
    indices: Vec<usize>,
}

pub struct NetworkTab {
    monitor: NetworkMonitor,
    page: Page,
    range: usize,
    local: Option<NetworkInfo>,
    local_task: Option<mpsc::Receiver<NetworkInfo>>,
    public: Option<Result<PublicNetwork, String>>,
    public_task: Option<mpsc::Receiver<Result<PublicNetwork, String>>>,
    speed: SpeedTestProgress,
    speed_choice: ServerChoice,
    speed_task: Option<SpeedJob>,
    #[cfg(windows)]
    capture: Option<ProcessTraffic>,
    #[cfg(windows)]
    applications: Vec<ProcessRow>,
    #[cfg(windows)]
    app_generation: u64,
    #[cfg(windows)]
    app_sort: ProcessSort,
    #[cfg(windows)]
    cached_app_view: CachedAppView,
    capture_error: Option<String>,
    elevation_notice: Option<String>,
    application_filter: String,
    is_elevated: bool,
    cached_history: Option<CachedChart>,
    cached_live_spark: Option<LiveSparkCache>,
}

impl NetworkTab {
    pub fn new(ctx: Context, applications: bool) -> Self {
        let mut tab = Self::with_monitor(NetworkMonitor::new(ctx));
        if applications {
            tab.page = Page::Applications;
        }
        tab
    }

    fn with_monitor(monitor: NetworkMonitor) -> Self {
        Self {
            monitor,
            page: Page::Overview,
            range: 0,
            local: None,
            local_task: None,
            public: None,
            public_task: None,
            speed: SpeedTestProgress::default(),
            speed_choice: ServerChoice::Auto,
            speed_task: None,
            #[cfg(windows)]
            capture: None,
            #[cfg(windows)]
            applications: Vec::new(),
            #[cfg(windows)]
            app_generation: 0,
            #[cfg(windows)]
            app_sort: ProcessSort::default(),
            #[cfg(windows)]
            cached_app_view: CachedAppView::default(),
            capture_error: None,
            elevation_notice: None,
            application_filter: String::new(),
            is_elevated: crate::cleaner::is_elevated(),
            cached_history: None,
            cached_live_spark: None,
        }
    }

    pub fn set_visible(&self, visible: bool) {
        self.monitor.set_visible(visible);
    }

    pub fn open_overview(&mut self) {
        self.page = Page::Overview;
    }

    pub fn open_applications(&mut self) {
        self.page = Page::Applications;
    }

    pub fn is_applications_open(&self) -> bool {
        self.page == Page::Applications
    }

    pub fn refresh(&mut self, ctx: &Context) {
        if self.local_task.is_none() {
            self.local_task = Some(run(ctx, tools::fetch_network_info));
        }
    }

    fn start_speed_test(&mut self, ctx: &Context) {
        let (sender, updates) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let choice = self.speed_choice;
        let ctx = ctx.clone();
        self.speed = SpeedTestProgress::default();
        self.speed_task = Some(SpeedJob { updates, cancel });
        thread::spawn(move || {
            speed_test::run(choice, &worker_cancel, sender);
            ctx.request_repaint();
        });
    }

    fn ensure_history(&mut self) {
        let range_idx = self.range.min(WINDOWS.len() - 1);
        let range = WINDOWS[range_idx].1;
        let generation = self.monitor.generation();
        let ttl = match range {
            ChartRange::Live => Duration::from_millis(900),
            ChartRange::History(_) => Duration::from_secs(5),
        };
        let now = Instant::now();
        let needs_refresh = self.cached_history.as_ref().is_none_or(|cached| {
            cached.range != range_idx
                || cached.generation != generation
                || now.saturating_duration_since(cached.fetched_at) >= ttl
        });
        if needs_refresh {
            let fresh = match range {
                ChartRange::Live => self.monitor.live_history(),
                ChartRange::History(minutes) => {
                    self.monitor.history(minutes, minutes.min(100) as usize)
                }
            };
            let model = ChartModel::from_history(&fresh);
            if matches!(range, ChartRange::Live) {
                self.cached_live_spark = Some(LiveSparkCache::from_model(&model, generation, now));
            }
            self.cached_history = Some(CachedChart {
                range: range_idx,
                generation,
                fetched_at: now,
                history: fresh,
                model,
            });
        }

        // Keep live tile sparklines fresh even while browsing historical ranges.
        if !matches!(range, ChartRange::Live) {
            let spark_stale = self.cached_live_spark.as_ref().is_none_or(|spark| {
                spark.generation != generation
                    || now.saturating_duration_since(spark.fetched_at) >= Duration::from_secs(2)
            });
            if spark_stale {
                let live_hist = self.monitor.live_history();
                let live_model = ChartModel::from_history(&live_hist);
                self.cached_live_spark =
                    Some(LiveSparkCache::from_model(&live_model, generation, now));
            }
        }
    }

    fn poll(&mut self, ctx: &Context) {
        if let Some(task) = &self.local_task {
            match task.try_recv() {
                Ok(info) => {
                    self.local = Some(info);
                    self.local_task = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.local = Some(NetworkInfo::default());
                    self.local_task = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(task) = &self.public_task {
            match task.try_recv() {
                Ok(info) => {
                    self.public = Some(info);
                    self.public_task = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.public = Some(Err("Public lookup stopped unexpectedly.".into()));
                    self.public_task = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(task) = &self.speed_task {
            loop {
                match task.updates.try_recv() {
                    Ok(progress) => {
                        let finished = progress.phase.is_terminal();
                        self.speed = progress;
                        if finished {
                            self.speed_task = None;
                            if matches!(self.speed.phase, Phase::Finished)
                                && self.public.is_none()
                                && self.public_task.is_none()
                            {
                                self.public_task = Some(run(ctx, tools::lookup_public_network));
                            }
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.speed.phase = Phase::Error("Speed test stopped unexpectedly.".into());
                        self.speed_task = None;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(200));
                        break;
                    }
                }
            }
        }
        #[cfg(windows)]
        if self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.stopped())
        {
            self.capture = None;
            self.capture_error = Some("Windows stopped per-app capture.".into());
        } else if let Some(rows) = self.capture.as_mut().and_then(ProcessTraffic::sample) {
            self.applications = rows;
            self.app_generation = self.app_generation.wrapping_add(1);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if self.local.is_none() && self.local_task.is_none() {
            self.refresh(ui.ctx());
        }
        self.poll(ui.ctx());
        let (interfaces, live, storage_error) = self.monitor.live();
        self.show_header(ui, &interfaces, live.is_some());
        ui.add_space(9.0);

        match self.page {
            Page::Overview => {
                self.ensure_history();
                ScrollArea::vertical()
                    .id_salt("network-overview")
                    .show(ui, |ui| {
                        let down_spark = self.cached_live_spark.as_ref().map(|s| {
                            (s.down.as_slice(), s.down_scale, s.peak_down)
                        });
                        let up_spark = self.cached_live_spark.as_ref().map(|s| {
                            (s.up.as_slice(), s.up_scale, s.peak_up)
                        });
                        ui.columns(2, |columns| {
                            live_tile(
                                &mut columns[0],
                                Icon::Download,
                                "Download",
                                live.map(|value| value.down),
                                down_spark,
                                DOWN,
                            );
                            live_tile(
                                &mut columns[1],
                                Icon::Upload,
                                "Upload",
                                live.map(|value| value.up),
                                up_spark,
                                UP,
                            );
                        });
                        ui.add_space(GAP);
                        self.show_history(ui, storage_error.as_deref());
                        ui.add_space(GAP);
                        if ui.available_width() >= TOOL_COLUMNS_WIDTH {
                            ui.columns(2, |columns| {
                                self.show_speed_test(&mut columns[0], TOOL_CARD_HEIGHT);
                                self.show_connection(&mut columns[1], TOOL_CARD_HEIGHT);
                            });
                        } else {
                            self.show_speed_test(ui, 0.0);
                            ui.add_space(GAP);
                            self.show_connection(ui, 0.0);
                        }
                    });
            }
            Page::Applications => self.show_applications(ui),
        }
    }

    fn show_header(&mut self, ui: &mut Ui, interfaces: &str, live: bool) {
        ui.horizontal(|ui| {
            Icon::Network.badge(ui, 44.0, DOWN, theme::AUDIO_SOFT_BG);
            let width = (ui.available_width() - 210.0).max(100.0);
            ui.allocate_ui_with_layout(
                vec2(width, 45.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new("Network Monitor").size(23.0).strong());
                    ui.horizontal(|ui| {
                        let (label, color) = if live {
                            ("Live", theme::STATUS_OK)
                        } else {
                            ("Waiting for samples", theme::TEXT_SECONDARY)
                        };
                        status_dot(ui, label, color);
                        if !interfaces.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(interfaces)
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                )
                                .truncate(),
                            )
                            .on_hover_ui(|ui| {
                                ui.label(interfaces);
                            });
                        }
                    });
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                Frame::none()
                    .fill(theme::SURFACE_ALT)
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .rounding(9.0)
                    .inner_margin(Margin::same(3.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            for (page, label) in [
                                (Page::Applications, "Applications"),
                                (Page::Overview, "Overview"),
                            ] {
                                if segment(ui, label, self.page == page, 26.0).clicked() {
                                    self.page = page;
                                }
                            }
                        });
                    });
            });
        });
    }

    fn show_history(&mut self, ui: &mut Ui, storage_error: Option<&str>) {
        card(ui, |ui| {
            let mut range_changed = false;
            ui.horizontal(|ui| {
                section(ui, Icon::History, "Usage history", DOWN);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        for (index, (label, range)) in WINDOWS.iter().enumerate().rev() {
                            let range_button = segment(ui, label, self.range == index, 24.0);
                            let range_button = if matches!(range, ChartRange::Live) {
                                range_button
                                    .on_hover_text("Last 60 seconds · one-second samples")
                            } else {
                                range_button
                            };
                            if range_button.clicked() && self.range != index {
                                self.range = index;
                                range_changed = true;
                            }
                        }
                    });
                });
            });
            if range_changed {
                self.ensure_history();
            }
            ui.add_space(6.0);
            let range_idx = self.range.min(WINDOWS.len() - 1);
            let range = WINDOWS[range_idx].1;
            if let Some(cached) = &self.cached_history {
                chart_with_model(ui, &cached.history, &cached.model, range);
                ui.add_space(5.0);
                ui.horizontal_wrapped(|ui| {
                    let totals = cached.history.totals;
                    history_total(ui, "Downloaded", totals.traffic.down, DOWN);
                    ui.add_space(10.0);
                    history_total(ui, "Uploaded", totals.traffic.up, UP);
                    if let Some(peak) = cached.model.peak.filter(|&p| p > 0) {
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!("Peak {}", rate(Some(peak))))
                                .size(11.0)
                                .color(theme::TEXT_MUTED),
                        );
                    }
                    if totals.monitored_seconds > 0.0 && cached.model.has_gaps {
                        ui.add_space(10.0);
                        status_dot(ui, "No recording", theme::TEXT_SECONDARY);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if totals.monitored_seconds.is_finite() && totals.monitored_seconds > 0.0 {
                            let seconds = totals.monitored_seconds.round().max(1.0) as u64;
                            let coverage = if matches!(range, ChartRange::Live) || seconds < 60 {
                                format!("{seconds}s recorded")
                            } else {
                                format!("{} recorded", duration(seconds / 60))
                            };
                            ui.label(
                                RichText::new(coverage)
                                    .size(11.0)
                                    .color(theme::TEXT_SECONDARY),
                            );
                        }
                    });
                });
            }
            if let Some(error) = storage_error {
                ui.colored_label(LATENCY, error);
            }
        });
    }

    fn show_speed_test(&mut self, ui: &mut Ui, minimum_height: f32) {
        card(ui, |ui| {
            ui.set_min_height(minimum_height);
            let running = self.speed_task.is_some();
            ui.horizontal(|ui| {
                section(ui, Icon::Gauge, "Internet speed test", LATENCY);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(job) = &self.speed_task {
                        let stopping = job.cancel.load(Ordering::Relaxed);
                        let label = if stopping { "Stopping…" } else { "Cancel" };
                        if action(ui, label, false, !stopping).clicked() {
                            job.cancel.store(true, Ordering::Relaxed);
                        }
                    } else if action(ui, "Run test", true, true).clicked() {
                        self.start_speed_test(ui.ctx());
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Server").size(11.5).color(theme::TEXT_SECONDARY));
                ui.add_enabled_ui(!running, |ui| {
                    egui::ComboBox::from_id_salt("speed_test_server")
                        .width(172.0)
                        .selected_text(self.speed_choice.label())
                        .show_ui(ui, |ui| {
                            for choice in ServerChoice::OPTIONS {
                                let response = ui.selectable_value(
                                    &mut self.speed_choice,
                                    choice,
                                    choice.label(),
                                );
                                match choice {
                                    ServerChoice::Auto => response.on_hover_text(
                                        "Tries Cloudflare, LibreSpeed Prague and LibreSpeed London for each missing metric.",
                                    ),
                                    ServerChoice::Manual(server) => {
                                        response.on_hover_text(server.host())
                                    }
                                };
                            }
                        });
                });
            });
            ui.add_space(4.0);
            ui.columns(2, |columns| {
                speed_metric(
                    &mut columns[0],
                    Icon::Download,
                    "Download",
                    self.speed.download,
                    "Mbps",
                    DOWN,
                    SpeedBarKind::Throughput,
                );
                speed_metric(
                    &mut columns[1],
                    Icon::Upload,
                    "Upload",
                    self.speed.upload,
                    "Mbps",
                    UP,
                    SpeedBarKind::Throughput,
                );
            });
            ui.add_space(3.0);
            ui.columns(2, |columns| {
                speed_metric(
                    &mut columns[0],
                    Icon::Latency,
                    "Latency",
                    self.speed.latency,
                    "ms",
                    LATENCY,
                    SpeedBarKind::Latency,
                );
                speed_metric(
                    &mut columns[1],
                    Icon::Jitter,
                    "Jitter",
                    self.speed.jitter,
                    "ms",
                    theme::TEXT_SECONDARY,
                    SpeedBarKind::Jitter,
                );
            });
            ui.add_space(4.0);
            self.show_speed_status(ui, running);
        });
    }

    fn show_speed_status(&self, ui: &mut Ui, running: bool) {
        let results = self.speed.result_count();
        match &self.speed.phase {
            Phase::Idle if running => status_dot(ui, "Connecting…", DOWN),
            Phase::Idle => {
                ui.label(
                    RichText::new("HTTPS estimates · up to 20 MB payload")
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
            }
            Phase::Finished => {
                let (label, color) = match results {
                    4 => ("Test complete", theme::STATUS_OK),
                    0 => ("No measurements available", theme::STATUS_ERR),
                    _ => ("Partial results", LATENCY),
                };
                status_dot(ui, label, color);
            }
            Phase::Cancelled => status_dot(ui, "Test cancelled", theme::TEXT_SECONDARY),
            Phase::Error(error) => {
                ui.colored_label(theme::STATUS_ERR, error);
            }
            Phase::Running { stage, server } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("{} of 3 · {}", stage.number(), stage.label()))
                            .size(11.5)
                            .color(DOWN),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(server.label())
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    )
                    .on_hover_text(server.host());
                });
                let progress = (stage.number() as f32 / 3.2).clamp(0.1, 0.95);
                ui.add(
                    egui::ProgressBar::new(progress)
                        .fill(DOWN)
                        .desired_height(4.0)
                        .animate(true),
                );
            }
        }
        if !self.speed.failures.is_empty() {
            egui::CollapsingHeader::new("Server diagnostics")
                .default_open(!running && results < 4)
                .show(ui, |ui| {
                    for failed in &self.speed.failures {
                        ui.label(
                            RichText::new(format!(
                                "{} · {} — {}",
                                failed.stage.label(),
                                failed.server.label(),
                                failed.reason
                            ))
                            .size(11.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                    }
                });
        }
    }

    fn show_connection(&mut self, ui: &mut Ui, minimum_height: f32) {
        card(ui, |ui| {
            ui.set_min_height(minimum_height);
            ui.horizontal(|ui| {
                section(ui, Icon::Globe, "Connection", UP);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if action(ui, "Refresh", false, self.local_task.is_none()).clicked() {
                        self.refresh(ui.ctx());
                    }
                    if self.local_task.is_some() {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(5.0);
            let local = self.local.as_ref();
            info_row(ui, "Local IPv4", local.map(|info| info.ipv4.as_str()), true);
            info_row(ui, "Local IPv6", local.map(|info| info.ipv6.as_str()), true);
            let public = self.public.as_ref().and_then(|info| info.as_ref().ok());
            info_row(ui, "Public IP", public.map(|info| info.ip.as_str()), true);
            info_row(
                ui,
                "ISP",
                public.and_then(|info| info.isp.as_deref()),
                false,
            );

            ui.horizontal(|ui| {
                if action(ui, "Look up IP & ISP", false, self.public_task.is_none())
                    .on_hover_text("Queries IPWho for the public connection details.")
                    .clicked()
                {
                    self.public_task = Some(run(ui.ctx(), tools::lookup_public_network));
                }
                if self.public_task.is_some() {
                    ui.spinner();
                } else if let Some(location) = public.and_then(|info| info.location.as_deref()) {
                    ui.add(
                        egui::Label::new(
                            RichText::new(location)
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    )
                    .on_hover_ui(|ui| {
                        ui.label(location);
                    });
                }
            });
            if let Some(Err(error)) = &self.public {
                ui.colored_label(theme::STATUS_ERR, error);
            }
            if let Some(local) = local {
                ui.separator();
                ui.horizontal(|ui| {
                    Icon::Proxy.badge(ui, 23.0, UP, theme::CLEANER_SOFT_BG);
                    ui.label(RichText::new("Proxy settings").strong().size(12.0));
                });
                ui.label(
                    RichText::new(value_or_dash(Some(&local.proxy)))
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.collapsing("Adapter details", |ui| {
                    for (label, value) in [
                        ("Adapter", &local.adapter_name),
                        ("Link speed", &local.link_speed),
                        ("Gateway", &local.gateway),
                        ("DNS", &local.dns_servers),
                    ] {
                        info_row(ui, label, Some(value), false);
                    }
                });
            }
        });
    }

    fn show_applications(&mut self, ui: &mut Ui) {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                section(ui, Icon::Apps, "Application traffic", DOWN);
                #[cfg(windows)]
                {
                    if self.capture.is_some() {
                        status_dot(ui, "Capturing", theme::STATUS_OK);
                    } else if !self.applications.is_empty() {
                        status_dot(ui, "Capture stopped", theme::TEXT_SECONDARY);
                    }
                    self.show_capture_controls(ui);
                }
            });
            #[cfg(windows)]
            self.show_application_list(ui);
            #[cfg(not(windows))]
            ui.small("Per-application capture is available on Windows.");
        });
    }

    #[cfg(windows)]
    fn show_capture_controls(&mut self, ui: &mut Ui) {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let running = self.capture.is_some();
            let button = if running {
                "Stop capture"
            } else {
                "Start capture"
            };
            if action(ui, button, !running, true).clicked() {
                if running {
                    self.capture = None;
                } else {
                    self.capture_error = None;
                    self.elevation_notice = None;
                    match ProcessTraffic::start() {
                        Ok(capture) => {
                            self.applications.clear();
                            self.app_generation = self.app_generation.wrapping_add(1);
                            self.capture = Some(capture);
                        }
                        Err(error) => self.capture_error = Some(error),
                    }
                }
            }
        });
    }

    #[cfg(windows)]
    fn refresh_app_view(&mut self) {
        let needs_rebuild = self.cached_app_view.generation != self.app_generation
            || self.cached_app_view.filter != self.application_filter
            || self.cached_app_view.sort != self.app_sort
            || (self.cached_app_view.indices.is_empty()
                && !self.applications.is_empty()
                && self.application_filter.trim().is_empty());

        if !needs_rebuild {
            return;
        }

        let filter = self.application_filter.trim().to_lowercase();
        let mut indices: Vec<usize> = self
            .applications
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                let matches = filter.is_empty()
                    || row.name.to_lowercase().contains(&filter)
                    || row.pid.to_string().contains(&filter);
                matches.then_some(idx)
            })
            .collect();
        let sort = self.app_sort;
        indices.sort_by(|&a, &b| sort.compare(&self.applications[a], &self.applications[b]));

        self.cached_app_view = CachedAppView {
            generation: self.app_generation,
            filter: self.application_filter.clone(),
            sort,
            indices,
        };
    }

    #[cfg(windows)]
    fn show_application_list(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.capture_error {
            ui.add_space(6.0);
            ui.colored_label(theme::STATUS_ERR, error);
            if !self.is_elevated
                && action(ui, "Run as Administrator", false, true).clicked()
            {
                self.elevation_notice = None;
                match super::app::relaunch_as_admin(ui.ctx(), Some(APPLICATIONS_TAB_ARG)) {
                    Ok(()) => {
                        self.elevation_notice = Some("Launching elevated Lumina Pro…".into());
                    }
                    Err(crate::types::CleanerError::Cancelled) => {
                        self.elevation_notice =
                            Some("Administrator elevation cancelled.".into());
                    }
                    Err(error) => self.capture_error = Some(error.to_string()),
                }
            }
        }
        if let Some(notice) = &self.elevation_notice {
            ui.add_space(4.0);
            ui.colored_label(theme::TEXT_SECONDARY, notice);
        }
        let running = self.capture.is_some();
        ui.add_space(6.0);
        if self.applications.is_empty() {
            let (caption, detail) = if running {
                (
                    "Waiting for traffic",
                    "Processes appear as Windows reports TCP and UDP activity.",
                )
            } else {
                (
                    "No capture yet",
                    "Start capture to see download and upload rates for each application.",
                )
            };
            empty_apps(ui, caption, detail);
            return;
        }

        ui.horizontal(|ui| {
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(8.0)
                .inner_margin(Margin::symmetric(8.0, 5.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (icon, _) = ui
                            .allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
                        Icon::Search.draw(
                            ui.painter(),
                            icon.center(),
                            16.0,
                            theme::TEXT_SECONDARY,
                        );
                        let width = (ui.available_width() / 2.8).clamp(160.0, 260.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.application_filter)
                                .desired_width(width)
                                .frame(false)
                                .hint_text("Search app name or PID"),
                        );
                        if !self.application_filter.is_empty()
                            && ui.small_button("×").on_hover_text("Clear search").clicked()
                        {
                            self.application_filter.clear();
                        }
                    });
                });

            self.refresh_app_view();
            let matched = self.cached_app_view.indices.len();
            let total = self.applications.len();
            let filter_empty = self.application_filter.trim().is_empty();

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let count = if filter_empty || matched == total {
                    if total == 1 {
                        "1 process".to_owned()
                    } else {
                        format!("{total} processes")
                    }
                } else {
                    format!("{matched} of {total} processes")
                };
                ui.label(RichText::new(count).size(11.5).color(theme::TEXT_SECONDARY));
            });
        });

        if self.cached_app_view.indices.is_empty() {
            empty_apps(
                ui,
                "No matching processes",
                "Try another application name or PID.",
            );
            return;
        }

        ui.add_space(4.0);
        let rows: Vec<&ProcessRow> = self
            .cached_app_view
            .indices
            .iter()
            .filter_map(|&idx| self.applications.get(idx))
            .collect();
        let prev_sort = self.app_sort;
        show_process_table_sortable(ui, &rows, running, 0.0, Some(&mut self.app_sort));
        if self.app_sort != prev_sort {
            ui.ctx().request_repaint();
        }
    }
}

fn run<T: Send + 'static>(
    ctx: &Context,
    work: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    let ctx = ctx.clone();
    thread::spawn(move || {
        let _ = sender.send(work());
        ctx.request_repaint();
    });
    receiver
}

fn live_tile(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    value: Option<u64>,
    spark: Option<(&[Option<u64>], f64, u64)>,
    color: Color32,
) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            icon.badge(ui, 43.0, color, color.gamma_multiply(0.12));
            ui.add_space(3.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(
                    RichText::new(format!("{label} rate"))
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                let formatted = rate(value);
                let (number, unit) = formatted.split_once(' ').unwrap_or((&formatted, ""));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(number).size(24.0).strong().color(color));
                    ui.label(RichText::new(unit).size(12.0).color(theme::TEXT_SECONDARY));
                });
            });

            if let Some((samples, scale, peak)) = spark {
                if ui.available_width() >= 78.0 {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let spark_w = ui.available_width().clamp(64.0, 92.0);
                            sparkline(ui, samples, scale, color, vec2(spark_w, 24.0));
                            if peak > 0 {
                                ui.label(
                                    RichText::new(format!("Peak {}", rate(Some(peak))))
                                        .size(10.0)
                                        .color(theme::TEXT_MUTED),
                                );
                            }
                        });
                    });
                }
            }
        });
    });
}

fn history_total(ui: &mut Ui, label: &str, bytes: u64, color: Color32) {
    status_dot(ui, label, color);
    ui.label(RichText::new(format_bytes(bytes)).size(11.5).strong());
}

#[derive(Clone, Copy)]
enum SpeedBarKind {
    Throughput,
    Latency,
    Jitter,
}

fn speed_bar_metrics(value: Option<Measurement>, default_color: Color32, kind: SpeedBarKind) -> (f32, Color32) {
    let Some(reading) = value else {
        return (0.0, default_color);
    };
    if !reading.value.is_finite() || reading.value < 0.0 {
        return (0.0, default_color);
    }
    let v = reading.value;
    match kind {
        SpeedBarKind::Throughput => {
            let frac = ((1.0 + v).ln() / (1.0 + 1000.0_f64).ln()).clamp(0.0, 1.0) as f32;
            (frac, default_color)
        }
        SpeedBarKind::Latency => {
            let color = if v <= 25.0 {
                theme::STATUS_OK
            } else if v <= 75.0 {
                LATENCY
            } else {
                theme::STATUS_ERR
            };
            let frac = (1.0 - (v / 150.0).min(1.0)).max(0.12) as f32;
            (frac, color)
        }
        SpeedBarKind::Jitter => {
            let color = if v <= 10.0 {
                theme::STATUS_OK
            } else if v <= 30.0 {
                LATENCY
            } else {
                theme::STATUS_ERR
            };
            let frac = (1.0 - (v / 60.0).min(1.0)).max(0.12) as f32;
            (frac, color)
        }
    }
}

fn speed_metric(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    value: Option<Measurement>,
    unit: &str,
    color: Color32,
    bar_kind: SpeedBarKind,
) {
    let (bar_fraction, bar_color) = speed_bar_metrics(value, color, bar_kind);
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .rounding(8.0)
        .inner_margin(Margin::same(8.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                icon.badge(ui, 25.0, color, color.gamma_multiply(0.10));
                ui.label(RichText::new(label).size(11.5).color(theme::TEXT_SECONDARY));
            });
            let valid = value.filter(|r| r.value.is_finite() && r.value >= 0.0);
            ui.horizontal(|ui| {
                let number =
                    valid.map_or_else(|| "—".to_owned(), |reading| format!("{:.1}", reading.value));
                ui.label(RichText::new(number).size(20.0).strong());
                if valid.is_some() {
                    ui.label(RichText::new(unit).size(10.5).color(theme::TEXT_SECONDARY));
                }
            });
            ui.add_space(2.0);
            speed_bar(ui, bar_fraction, bar_color);
            ui.add_space(2.0);
            if let Some(reading) = valid {
                let source = if reading.partial {
                    format!("{} · partial sample", reading.server.label())
                } else {
                    reading.server.label().to_owned()
                };
                let host = reading.server.host();
                ui.add(
                    egui::Label::new(
                        RichText::new(&source)
                            .size(10.0)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate(),
                )
                .on_hover_ui(|ui| {
                    ui.label(format!("{source}\n{host}"));
                });
            } else {
                ui.add_space(13.0);
            }
        });
}

fn value_or_dash(value: Option<&str>) -> &str {
    value.filter(|value| !value.is_empty()).unwrap_or("—")
}

fn info_row(ui: &mut Ui, label: &str, value: Option<&str>, copy: bool) {
    let value = value_or_dash(value);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            vec2(69.0, 23.0),
            Layout::left_to_right(Align::Center),
            |ui| ui.label(RichText::new(label).size(11.5).color(theme::TEXT_SECONDARY)),
        );
        let copy = copy && value != "—";
        let copy_width = 44.0;
        let reserved = if copy {
            copy_width + ui.spacing().item_spacing.x
        } else {
            0.0
        };
        let width = (ui.available_width() - reserved - ui.spacing().item_spacing.x).max(0.0);
        ui.allocate_ui_with_layout(
            vec2(width, 23.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(RichText::new(value).size(12.0).family(if copy {
                        FontFamily::Monospace
                    } else {
                        FontFamily::Proportional
                    }))
                    .truncate(),
                )
                .on_hover_ui(|ui| {
                    ui.label(value);
                })
            },
        );
        if copy
            && ui
                .add_sized([copy_width, 23.0], egui::Button::new("Copy").small())
                .on_hover_ui(|ui| {
                    ui.label(format!("Copy {label}"));
                })
                .clicked()
        {
            ui.ctx().copy_text(value.to_owned());
        }
    });
}

fn segment(ui: &mut Ui, label: &str, selected: bool, height: f32) -> egui::Response {
    let mut button =
        egui::Button::new(RichText::new(label).size(11.5).strong().color(if selected {
            DOWN
        } else {
            theme::TEXT_SECONDARY
        }))
        .min_size(vec2(0.0, height));
    if selected {
        button = button
            .fill(theme::AUDIO_SOFT_BG)
            .stroke(Stroke::new(1.0_f32, theme::AUDIO_BORDER));
    } else {
        button = button.frame(false);
    }
    let response = ui.add(button);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    response
}

#[cfg(windows)]
fn empty_apps(ui: &mut Ui, title: &str, detail: &str) {
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .rounding(9.0)
        .inner_margin(Margin::same(14.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(14.0);
                Icon::Apps.badge(ui, 42.0, DOWN, theme::AUDIO_SOFT_BG);
                ui.add_space(4.0);
                ui.label(RichText::new(title).size(15.0).strong());
                ui.label(
                    RichText::new(detail)
                        .size(12.0)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(14.0);
            });
        });
}

pub(super) fn draw_network_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    Icon::Network.draw(painter, center, 17.0, color);
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::backend::network::{HistoryBand, HistoryView, Traffic};

    #[test]
    fn overview_cards_fit_with_long_connection_details() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut tab = NetworkTab::with_monitor(NetworkMonitor::with_test_sample(Traffic {
            down: 6_700_000,
            up: 80_000,
        }));
        tab.local = Some(NetworkInfo {
            ipv4: "192.0.2.42".into(),
            ipv6: "2001:db8:85a3:0:0:8a2e:370:7334, 2001:db8:1234:5678:aabb:ccdd:eeff:11".into(),
            proxy: "Windows user: Manual proxy (example.proxy.net:12345) · WinHTTP default: Direct"
                .into(),
            ..Default::default()
        });
        use crate::backend::speed_test::{AttemptFailure, Failure, Server, Stage};
        tab.speed.download = Some(Measurement {
            value: 1200.5,
            server: Server::Prague,
            partial: true,
        });
        tab.speed.upload = Some(Measurement {
            value: 487.3,
            server: Server::Cloudflare,
            partial: false,
        });
        tab.speed.phase = Phase::Finished;
        tab.speed.failures.push(AttemptFailure {
            stage: Stage::Download,
            server: Server::Cloudflare,
            reason: Failure::Http(403),
        });
        for width in [720.0, 900.0] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(width, 920.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(Frame::none().inner_margin(Margin::symmetric(16.0, 0.0)))
                        .show(ctx, |ui| {
                            let available = ui.available_width();
                            tab.show(ui);
                            assert!(
                                ui.min_rect().width() <= available + 1.0,
                                "used {:.1} of {available:.1} at {width}",
                                ui.min_rect().width()
                            );
                        });
                },
            );
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text()),
                    _ => None,
                })
                .collect();
            for label in [
                "Network Monitor",
                "Applications",
                "Usage history",
                "−60s",
                "No recording",
                "Internet speed test",
                "Auto (fallback)",
                "Partial results",
                "Server diagnostics",
                "Connection",
                "Proxy settings",
            ] {
                assert!(labels.contains(&label), "missing {label} at {width}");
            }
            let title_rect = |label| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some(text.galley.rect.translate(text.pos.to_vec2()))
                        }
                        _ => None,
                    })
                    .unwrap()
            };
            let speed = title_rect("Internet speed test");
            let connection = title_rect("Connection");
            assert!((speed.center().y - connection.center().y).abs() <= 1.0);
            assert!(speed.right() < connection.left());
            assert!(title_rect("Overview").left() < title_rect("Applications").left());
            for pair in ["1h", "6h", "24h", "7d", "30d"].windows(2) {
                assert!(title_rect(pair[0]).left() < title_rect(pair[1]).left());
            }
        }
    }

    #[test]
    fn application_columns_stay_aligned_with_a_scrollbar_and_variable_text() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let history = HistoryView {
            bins: vec![
                HistoryBand {
                    traffic: Traffic {
                        down: 1_240_000,
                        up: 220_000,
                    },
                    monitored_seconds: 14.0,
                },
                HistoryBand::default(),
                HistoryBand {
                    traffic: Traffic {
                        down: 2_820_000,
                        up: 520_000,
                    },
                    monitored_seconds: 49.0,
                },
            ],
            totals: HistoryBand::default(),
        };
        let long_name = "Very long application name that stays inside the name column.exe";
        let row = ProcessRow {
            name: long_name.to_owned(),
            pid: 1234,
            executable: None,
            rate: Traffic {
                down: 11_400_000,
                up: 1_100,
            },
            captured: Traffic {
                down: 5_200_000_000,
                up: 101_400_000,
            },
        };
        let short = ProcessRow {
            name: "edge.exe".into(),
            pid: 6789,
            executable: None,
            rate: Traffic {
                down: 327,
                up: 880_032,
            },
            captured: Traffic {
                down: 800_017,
                up: 992,
            },
        };
        let rows: Vec<_> = [&row, &short]
            .into_iter()
            .chain(std::iter::repeat_n(&row, 20))
            .collect();
        for width in [720.0, 900.0] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(width, 560.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        card(ui, |ui| chart(ui, &history, ChartRange::History(60)));
                        card(ui, |ui| show_process_table(ui, &rows, true, 0.0));
                        assert!(ui.min_rect().width() <= available + 1.0);
                    });
                },
            );
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text()),
                    _ => None,
                })
                .collect();
            for expected in ["Now", "V", "Application", "PID 1234", "Downloaded"] {
                assert!(labels.contains(&expected), "missing {expected} at {width}");
            }
            let bounds = |label: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some(text.galley.rect.translate(text.pos.to_vec2()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {label} at {width}"))
            };
            for (header, first, second) in [
                (
                    "Download/s",
                    rate(Some(row.rate.down)),
                    rate(Some(short.rate.down)),
                ),
                (
                    "Upload/s",
                    rate(Some(row.rate.up)),
                    rate(Some(short.rate.up)),
                ),
                (
                    "Downloaded",
                    format_bytes(row.captured.down),
                    format_bytes(short.captured.down),
                ),
                (
                    "Uploaded",
                    format_bytes(row.captured.up),
                    format_bytes(short.captured.up),
                ),
            ] {
                let edge = bounds(header).right();
                for value in [first, second] {
                    assert!(
                        (bounds(&value).right() - edge).abs() <= 1.0,
                        "misaligned {header} value {value} at {width}",
                    );
                }
            }
            assert!(bounds("Uploaded").right() > width - 68.0);
            assert!((bounds("PID 1234").left() - bounds("PID 6789").left()).abs() <= 1.0);
        }
    }

    #[test]
    fn nice_rate_scale_is_monotonic_finite_and_gives_headroom() {
        let samples = [
            0_u64,
            512,
            1024,
            1025,
            50_000,
            1_048_576,
            6_700_000,
            55_000_000,
            125_000_000,
            2_500_000_000,
            50_000_000_000,
            u64::MAX,
        ];
        let mut prev = 0.0_f64;
        for peak in samples {
            let scale = nice_rate_scale(peak);
            assert!(scale.is_finite(), "non-finite scale for peak={peak}");
            assert!(scale >= 1024.0, "scale below 1024 for peak={peak}: {scale}");
            assert!(
                scale >= prev,
                "scale not monotonic: {scale} < {prev} at peak={peak}"
            );
            if peak > 0 && peak < u64::MAX / 2 {
                assert!(
                    scale > peak as f64,
                    "scale {scale} leaves no headroom for peak={peak}"
                );
            }
            prev = scale;
        }
    }

    #[test]
    fn chart_handles_empty_nonfinite_zero_huge_and_hover_without_panic() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);

        let empty = HistoryView {
            bins: Vec::new(),
            totals: HistoryBand::default(),
        };
        let pathological = HistoryView {
            bins: vec![
                HistoryBand {
                    traffic: Traffic { down: 1000, up: 500 },
                    monitored_seconds: f64::NAN,
                },
                HistoryBand {
                    traffic: Traffic { down: 1000, up: 500 },
                    monitored_seconds: f64::INFINITY,
                },
                HistoryBand {
                    traffic: Traffic { down: 1000, up: 500 },
                    monitored_seconds: -5.0,
                },
                HistoryBand {
                    traffic: Traffic { down: 0, up: 0 },
                    monitored_seconds: 1.0,
                },
                HistoryBand {
                    traffic: Traffic {
                        down: 50_000_000_000,
                        up: 12_000_000_000,
                    },
                    monitored_seconds: 1.0,
                },
                HistoryBand::default(),
            ],
            totals: HistoryBand {
                traffic: Traffic {
                    down: 50_000_000_000,
                    up: 12_000_000_000,
                },
                monitored_seconds: 2.0,
            },
        };

        for width in [360.0, 720.0, 1200.0] {
            for range in [ChartRange::Live, ChartRange::History(60)] {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(width, 480.0),
                    )),
                    ..Default::default()
                };
                // Simulate pointer hover directly inside the plot area to exercise crosshair + tooltip.
                input
                    .events
                    .push(egui::Event::PointerMoved(egui::pos2(width * 0.55, 88.0)));
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let available = ui.available_width();
                        chart(ui, &empty, range);
                        chart(ui, &pathological, range);
                        assert!(
                            ui.min_rect().width() <= available + 1.0,
                            "chart overflow at width={width}"
                        );
                    });
                });
            }
        }
    }

    #[test]
    fn process_sort_orders_columns_and_preserves_alignment() {
        let ctx = Context::default();
        theme::apply_theme(&ctx);

        let alpha = ProcessRow {
            name: "alpha.exe".into(),
            pid: 10,
            executable: None,
            rate: Traffic { down: 500, up: 9_000 },
            captured: Traffic {
                down: 20_000,
                up: 100_000,
            },
        };
        let zeta = ProcessRow {
            name: "zeta.exe".into(),
            pid: 20,
            executable: None,
            rate: Traffic {
                down: 50_000,
                up: 1_000,
            },
            captured: Traffic {
                down: 500_000,
                up: 10_000,
            },
        };

        let mut sort = ProcessSort::default();
        assert_eq!(sort.column, ProcessSortColumn::DownloadRate);
        assert!(sort.descending);
        assert_eq!(sort.compare(&zeta, &alpha), std::cmp::Ordering::Less);

        // Toggle same column flips to ascending.
        sort.toggle(ProcessSortColumn::DownloadRate);
        assert!(!sort.descending);
        assert_eq!(sort.compare(&alpha, &zeta), std::cmp::Ordering::Less);

        // Switch to UploadRate defaults descending.
        sort.toggle(ProcessSortColumn::UploadRate);
        assert_eq!(sort.column, ProcessSortColumn::UploadRate);
        assert!(sort.descending);
        assert_eq!(sort.compare(&alpha, &zeta), std::cmp::Ordering::Less);

        // Switch to Application defaults ascending.
        sort.toggle(ProcessSortColumn::Application);
        assert!(!sort.descending);
        assert_eq!(sort.compare(&alpha, &zeta), std::cmp::Ordering::Less);

        // Render sortable table with active sort triangle and verify exact right-edge alignment.
        sort.toggle(ProcessSortColumn::DownloadRate);
        let rows = [&zeta, &alpha];
        for width in [720.0, 1200.0] {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(width, 400.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show_process_table_sortable(ui, &rows, true, 0.0, Some(&mut sort));
                    });
                },
            );
            let bounds = |label: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some(text.galley.rect.translate(text.pos.to_vec2()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing {label} at {width}"))
            };
            let dl_edge = bounds("Download/s").right();
            assert!((bounds(&rate(Some(zeta.rate.down))).right() - dl_edge).abs() <= 1.0);
        }
    }
}
