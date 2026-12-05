use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, Context, FontFamily, Frame, Layout, Margin, RichText, ScrollArea, Stroke, Ui,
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
use process_table::show_process_table;

#[path = "network_visuals.rs"]
mod visuals;
use visuals::{
    action, card, chart, duration, rate, section, status_dot, ChartRange, Icon, DOWN, LATENCY, UP,
};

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
const TOOL_CARD_HEIGHT: f32 = 270.0;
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
    capture_error: Option<String>,
    application_filter: String,
    is_elevated: bool,
    cached_history: Option<(usize, Instant, HistoryView)>,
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
            capture_error: None,
            application_filter: String::new(),
            is_elevated: crate::cleaner::is_elevated(),
            cached_history: None,
        }
    }

    pub fn set_visible(&self, visible: bool) {
        self.monitor.set_visible(visible);
    }

    pub fn open_overview(&mut self) {
        self.page = Page::Overview;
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
                ScrollArea::vertical()
                    .id_salt("network-overview")
                    .show(ui, |ui| {
                        ui.columns(2, |columns| {
                            live_tile(
                                &mut columns[0],
                                Icon::Download,
                                "Download",
                                live.map(|value| value.down),
                                DOWN,
                            );
                            live_tile(
                                &mut columns[1],
                                Icon::Upload,
                                "Upload",
                                live.map(|value| value.up),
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
                egui::vec2(width, 45.0),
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
                            .on_hover_text(interfaces);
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
            ui.horizontal(|ui| {
                section(ui, Icon::History, "Usage history", DOWN);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        for (index, (label, range)) in WINDOWS.iter().enumerate().rev() {
                            let range_button = segment(ui, label, self.range == index, 24.0);
                            let range_button = if matches!(range, ChartRange::Live) {
                                range_button.on_hover_text("Last 60 seconds · one-second samples")
                            } else {
                                range_button
                            };
                            if range_button.clicked() {
                                self.range = index;
                            }
                        }
                    });
                });
            });
            ui.add_space(6.0);
            let range = WINDOWS[self.range].1;
            let ttl = match range {
                ChartRange::Live => Duration::from_millis(400),
                ChartRange::History(_) => Duration::from_millis(900),
            };
            let now = Instant::now();
            let needs_refresh = self.cached_history.as_ref().is_none_or(|(idx, at, _)| {
                *idx != self.range || now.saturating_duration_since(*at) >= ttl
            });
            if needs_refresh {
                let fresh = match range {
                    ChartRange::Live => self.monitor.live_history(),
                    ChartRange::History(minutes) => {
                        self.monitor.history(minutes, minutes.min(100) as usize)
                    }
                };
                self.cached_history = Some((self.range, now, fresh));
            }
            let history = &self.cached_history.as_ref().unwrap().2;
            chart(ui, history, range);
            ui.add_space(5.0);
            ui.horizontal_wrapped(|ui| {
                let totals = history.totals;
                history_total(ui, "Downloaded", totals.traffic.down, DOWN);
                ui.add_space(10.0);
                history_total(ui, "Uploaded", totals.traffic.up, UP);
                if totals.monitored_seconds > 0.0
                    && history.bins.iter().any(|bin| bin.monitored_seconds == 0.0)
                {
                    ui.add_space(10.0);
                    status_dot(ui, "No recording", theme::TEXT_SECONDARY);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if totals.monitored_seconds > 0.0 {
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
                                let response = ui.selectable_value(&mut self.speed_choice, choice, choice.label());
                                match choice {
                                    ServerChoice::Auto => response.on_hover_text(
                                        "Tries Cloudflare, LibreSpeed Prague and LibreSpeed London for each missing metric.",
                                    ),
                                    ServerChoice::Manual(server) => response.on_hover_text(server.host()),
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
                );
                speed_metric(
                    &mut columns[1],
                    Icon::Upload,
                    "Upload",
                    self.speed.upload,
                    "Mbps",
                    UP,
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
                );
                speed_metric(
                    &mut columns[1],
                    Icon::Jitter,
                    "Jitter",
                    self.speed.jitter,
                    "ms",
                    theme::TEXT_SECONDARY,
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
                ui.add(
                    egui::ProgressBar::new(stage.number() as f32 / 4.0)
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
                    .on_hover_text(location);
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
                    match ProcessTraffic::start() {
                        Ok(capture) => {
                            self.applications.clear();
                            self.capture = Some(capture);
                        }
                        Err(error) => self.capture_error = Some(error),
                    }
                }
            }
        });
    }

    #[cfg(windows)]
    fn show_application_list(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.capture_error {
            ui.add_space(6.0);
            ui.colored_label(theme::STATUS_ERR, error);
            if !self.is_elevated
                && action(ui, "Run as Administrator", false, true).clicked()
            {
                match crate::cleaner::relaunch_as_admin_for_tab(Some(APPLICATIONS_TAB_ARG)) {
                    Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(error) => self.capture_error = Some(error.to_string()),
                }
            }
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
        let rows = ui
            .horizontal(|ui| {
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
                let filter = self.application_filter.trim().to_lowercase();
                let rows: Vec<_> = self
                    .applications
                    .iter()
                    .filter(|row| {
                        filter.is_empty()
                            || row.name.to_lowercase().contains(&filter)
                            || row.pid.to_string().contains(&filter)
                    })
                    .collect();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let total = self.applications.len();
                    let count = if filter.is_empty() || rows.len() == total {
                        if total == 1 {
                            "1 process".to_owned()
                        } else {
                            format!("{total} processes")
                        }
                    } else {
                        format!("{} of {total} processes", rows.len())
                    };
                    ui.label(RichText::new(count).size(11.5).color(theme::TEXT_SECONDARY));
                });
                rows
            })
            .inner;
        if rows.is_empty() {
            empty_apps(
                ui,
                "No matching processes",
                "Try another application name or PID.",
            );
            return;
        }
        ui.add_space(4.0);
        let shown = rows.len().min(200);
        let footer = if rows.len() > shown { 22.0 } else { 0.0 };
        show_process_table(ui, &rows[..shown], running, footer);
        if rows.len() > shown {
            ui.small(format!("Showing {shown} of {} matches", rows.len()));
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

fn live_tile(ui: &mut Ui, icon: Icon, label: &str, value: Option<u64>, color: Color32) {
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
                let rate = rate(value);
                let (number, unit) = rate.split_once(' ').unwrap_or((&rate, ""));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(number).size(24.0).strong().color(color));
                    ui.label(RichText::new(unit).size(12.0).color(theme::TEXT_SECONDARY));
                });
            });
        });
    });
}

fn history_total(ui: &mut Ui, label: &str, bytes: u64, color: Color32) {
    status_dot(ui, label, color);
    ui.label(RichText::new(format_bytes(bytes)).size(11.5).strong());
}

fn speed_metric(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    value: Option<Measurement>,
    unit: &str,
    color: Color32,
) {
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
            ui.horizontal(|ui| {
                let number =
                    value.map_or_else(|| "—".to_owned(), |reading| format!("{:.1}", reading.value));
                ui.label(RichText::new(number).size(20.0).strong());
                if value.is_some() {
                    ui.label(RichText::new(unit).size(10.5).color(theme::TEXT_SECONDARY));
                }
            });
            if let Some(reading) = value {
                let source = if reading.partial {
                    format!("{} · partial sample", reading.server.label())
                } else {
                    reading.server.label().to_owned()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&source)
                            .size(10.0)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate(),
                )
                .on_hover_text(format!("{source}\n{}", reading.server.host()));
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
            egui::vec2(69.0, 23.0),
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
            egui::vec2(width, 23.0),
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
                .on_hover_text(value)
            },
        );
        if copy
            && ui
                .add_sized([copy_width, 23.0], egui::Button::new("Copy").small())
                .on_hover_text(format!("Copy {label}"))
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
        .min_size(egui::vec2(0.0, height));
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
                        egui::vec2(width, 920.0),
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
                        egui::vec2(width, 560.0),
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
}
