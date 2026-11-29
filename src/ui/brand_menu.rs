//! Brand icon dropdown menu and integrated utility modals for Lumina Pro:
//! - Settings
//! - Keep Screen On
//! - Clean Screen
//! - Desktop Icons Hidden / Hide Desktop Icons
//! - Network & Speed Test
//! - Show / Hide Floating Bar
//! - AI Tool Cleanup
//! - Run Doctor
//! - Check for Updates
//! - What's New
//! - About Lumina Pro

use std::collections::HashSet;
use std::f32::consts::{PI, TAU};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use egui::{
    Align, Align2, Area, Color32, Context, CursorIcon, FontId, Frame, Id, Key, Layout, Margin,
    Order, Painter, Pos2, Rect, RichText, Rounding, ScrollArea, Sense, Shadow, Shape, Stroke, Ui,
    Vec2,
};

use crate::backend::tools::{
    self, AiCleanSummary, AiToolTarget, CheckSeverity, DoctorAction, DoctorReport, NetworkInfo,
    SpeedTestPhase, SpeedTestProgress, UpdateCheckResult, APP_VERSION, RELEASES_URL,
};
use crate::types::{format_bytes, AudioInfo, MonitorInfo};
use crate::ui::theme;

const CHANGELOG_TEXT: &str = include_str!("../../CHANGELOG.md");

/// Actions emitted by the brand menu or its modals back to `BrightnessApp`.
#[derive(Debug, Clone)]
pub enum BrandMenuEvent {
    ToggleKeepScreenOn,
    StartCleanScreen,
    ToggleFloatingBar,
    DoctorAction(DoctorAction),
    ToastInfo(String),
    ToastSuccess(String),
    ToastError(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveModal {
    Settings,
    NetworkSpeedTest,
    AiToolCleanup,
    Doctor,
    CheckUpdates,
    WhatsNew,
    About,
}

#[derive(Debug, Clone, Copy)]
enum MenuIcon {
    Settings,
    Coffee,
    CleanScreen,
    Monitor,
    Speedometer,
    FloatingBar,
    AiMoon,
    Doctor,
    Updates,
    WhatsNew,
    About,
}

pub struct BrandMenuState {
    pub menu_open: bool,
    active_modal: Option<ActiveModal>,

    // Live system toggles
    pub desktop_icons_hidden: bool,
    pub launch_at_startup: bool,
    pub external_sync_enabled: bool,

    // Network & Speed Test state
    net_info: Option<NetworkInfo>,
    net_info_rx: Option<Receiver<NetworkInfo>>,
    speed_progress: SpeedTestProgress,
    speed_rx: Option<Receiver<SpeedTestProgress>>,

    // AI Tool Cleanup state
    ai_targets: Vec<AiToolTarget>,
    ai_selected: HashSet<String>,
    ai_expanded: HashSet<String>,
    ai_filter: String,
    ai_hide_empty: bool,
    ai_c_drive_space: Option<(u64, u64)>,
    ai_scanning: bool,
    ai_cleaning: bool,
    ai_scan_rx: Option<Receiver<Vec<AiToolTarget>>>,
    ai_clean_rx: Option<Receiver<AiCleanSummary>>,
    ai_last_summary: Option<AiCleanSummary>,

    // Doctor state
    doctor_running: bool,
    doctor_report: Option<DoctorReport>,
    doctor_rx: Option<Receiver<DoctorReport>>,

    // Update checker state
    update_checking: bool,
    update_result: Option<UpdateCheckResult>,
    update_rx: Option<Receiver<UpdateCheckResult>>,
}

impl Default for BrandMenuState {
    fn default() -> Self {
        Self::new()
    }
}

impl BrandMenuState {
    pub fn new() -> Self {
        Self {
            menu_open: false,
            active_modal: None,
            desktop_icons_hidden: tools::is_desktop_icons_hidden(),
            launch_at_startup: tools::is_launch_at_startup(),
            external_sync_enabled: true,
            net_info: None,
            net_info_rx: None,
            speed_progress: SpeedTestProgress::default(),
            speed_rx: None,
            ai_targets: Vec::new(),
            ai_selected: HashSet::new(),
            ai_expanded: HashSet::new(),
            ai_filter: String::new(),
            ai_hide_empty: false,
            ai_c_drive_space: None,
            ai_scanning: false,
            ai_cleaning: false,
            ai_scan_rx: None,
            ai_clean_rx: None,
            ai_last_summary: None,
            doctor_running: false,
            doctor_report: None,
            doctor_rx: None,
            update_checking: false,
            update_result: None,
            update_rx: None,
        }
    }

    pub fn toggle_menu(&mut self) {
        self.menu_open = !self.menu_open;
        if self.menu_open {
            // Refresh live desktop icons state whenever menu opens
            self.desktop_icons_hidden = tools::is_desktop_icons_hidden();
        }
    }

    pub fn poll_background_jobs(&mut self, ctx: &Context) {
        if let Some(rx) = &self.net_info_rx {
            if let Ok(info) = rx.try_recv() {
                self.net_info = Some(info);
                self.net_info_rx = None;
                ctx.request_repaint();
            }
        }
        if let Some(rx) = &self.speed_rx {
            let mut finished = false;
            while let Ok(progress) = rx.try_recv() {
                if matches!(
                    progress.phase,
                    SpeedTestPhase::Done | SpeedTestPhase::Error(_)
                ) {
                    finished = true;
                }
                self.speed_progress = progress;
                ctx.request_repaint();
            }
            if finished {
                self.speed_rx = None;
            }
        }
        if let Some(rx) = &self.ai_scan_rx {
            if let Ok(targets) = rx.try_recv() {
                self.ai_selected = targets
                    .iter()
                    .filter(|t| t.default_selected)
                    .map(|t| t.id.clone())
                    .collect();
                self.ai_c_drive_space = tools::system_drive_space();
                self.ai_targets = targets;
                self.ai_scanning = false;
                self.ai_scan_rx = None;
                ctx.request_repaint();
            }
        }
        if let Some(rx) = &self.ai_clean_rx {
            if let Ok(summary) = rx.try_recv() {
                let was_dry_run = summary.dry_run;
                self.ai_last_summary = Some(summary);
                self.ai_cleaning = false;
                self.ai_clean_rx = None;
                if !was_dry_run {
                    self.start_ai_scan(ctx);
                }
                ctx.request_repaint();
            }
        }
        if let Some(rx) = &self.doctor_rx {
            if let Ok(report) = rx.try_recv() {
                self.doctor_report = Some(report);
                self.doctor_running = false;
                self.doctor_rx = None;
                ctx.request_repaint();
            }
        }
        if let Some(rx) = &self.update_rx {
            if let Ok(result) = rx.try_recv() {
                self.update_result = Some(result);
                self.update_checking = false;
                self.update_rx = None;
                ctx.request_repaint();
            }
        }
    }

    fn start_net_info_fetch(&mut self, ctx: &Context) {
        if self.net_info_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.net_info_rx = Some(rx);
        thread::spawn(move || {
            let info = tools::fetch_network_info();
            let _ = tx.send(info);
            ctx.request_repaint();
        });
    }

    fn start_speed_test(&mut self, ctx: &Context) {
        if self.speed_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (inner_tx, inner_rx) = mpsc::channel();
        let ctx_clone = ctx.clone();
        self.speed_progress = SpeedTestProgress {
            phase: SpeedTestPhase::Pinging,
            ..Default::default()
        };
        self.speed_rx = Some(rx);

        thread::spawn(move || {
            tools::run_speed_test(inner_tx);
        });
        thread::spawn(move || {
            while let Ok(p) = inner_rx.recv() {
                let done = matches!(p.phase, SpeedTestPhase::Done | SpeedTestPhase::Error(_));
                let _ = tx.send(p);
                ctx_clone.request_repaint();
                if done {
                    break;
                }
            }
        });
    }

    fn start_ai_scan(&mut self, ctx: &Context) {
        if self.ai_scanning {
            return;
        }
        self.ai_scanning = true;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.ai_scan_rx = Some(rx);
        thread::spawn(move || {
            let targets = tools::scan_ai_tools();
            let _ = tx.send(targets);
            ctx.request_repaint();
        });
    }

    fn start_ai_clean(&mut self, ctx: &Context, dry_run: bool) {
        if self.ai_cleaning || self.ai_selected.is_empty() {
            return;
        }
        self.ai_cleaning = true;
        let targets = self.ai_targets.clone();
        let selected: Vec<String> = self.ai_selected.iter().cloned().collect();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.ai_clean_rx = Some(rx);
        thread::spawn(move || {
            let summary = tools::clean_ai_tools(&targets, &selected, dry_run);
            let _ = tx.send(summary);
            ctx.request_repaint();
        });
    }

    fn start_doctor(&mut self, ctx: &Context, monitors: &[MonitorInfo], audio: Option<&AudioInfo>) {
        if self.doctor_running {
            return;
        }
        self.doctor_running = true;
        let monitors_owned = monitors.to_vec();
        let audio_owned = audio.cloned();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.doctor_rx = Some(rx);
        thread::spawn(move || {
            let report = tools::run_doctor(monitors_owned, audio_owned);
            let _ = tx.send(report);
            ctx.request_repaint();
        });
    }

    fn start_update_check(&mut self, ctx: &Context) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.update_rx = Some(rx);
        thread::spawn(move || {
            let res = tools::check_for_updates();
            let _ = tx.send(res);
            ctx.request_repaint();
        });
    }

    /// Renders the floating brand dropdown menu (if open) and any active utility modal.
    pub fn show(
        &mut self,
        ctx: &Context,
        brand_rect: Rect,
        keep_screen_on: bool,
        floating_bar_open: bool,
        monitors: &[MonitorInfo],
        audio: Option<&AudioInfo>,
    ) -> Vec<BrandMenuEvent> {
        self.poll_background_jobs(ctx);
        let mut events = Vec::new();

        if self.menu_open {
            self.render_dropdown(
                ctx,
                brand_rect,
                keep_screen_on,
                floating_bar_open,
                monitors,
                audio,
                &mut events,
            );
        }

        if let Some(modal) = self.active_modal {
            self.render_modal(
                ctx,
                modal,
                keep_screen_on,
                floating_bar_open,
                monitors,
                audio,
                &mut events,
            );
        }

        events
    }

    #[allow(clippy::too_many_arguments)]
    fn render_dropdown(
        &mut self,
        ctx: &Context,
        brand_rect: Rect,
        keep_screen_on: bool,
        floating_bar_open: bool,
        monitors: &[MonitorInfo],
        audio: Option<&AudioInfo>,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.menu_open = false;
            return;
        }

        let menu_pos = Pos2::new(brand_rect.left(), brand_rect.bottom() + 8.0);
        let mut close_menu = false;

        let area_resp = Area::new(Id::new("lumina_brand_dropdown"))
            .order(Order::Foreground)
            .fixed_pos(menu_pos)
            .show(ctx, |ui| {
                Frame::none()
                    .fill(Color32::from_rgb(0x1E, 0x22, 0x2B))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x32, 0x38, 0x46)))
                    .rounding(Rounding::same(12.0))
                    .shadow(Shadow {
                        offset: Vec2::new(0.0, 8.0),
                        blur: 22.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(145),
                    })
                    .inner_margin(Margin::symmetric(8.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_min_width(226.0);
                        ui.set_max_width(236.0);
                        ui.spacing_mut().item_spacing.y = 2.0;

                        // 1. Settings
                        if menu_row(ui, MenuIcon::Settings, "Settings", false, None) {
                            self.launch_at_startup = tools::is_launch_at_startup();
                            self.desktop_icons_hidden = tools::is_desktop_icons_hidden();
                            self.active_modal = Some(ActiveModal::Settings);
                            close_menu = true;
                        }

                        // 2. Keep Screen On
                        if menu_row(
                            ui,
                            MenuIcon::Coffee,
                            "Keep Screen On",
                            keep_screen_on,
                            keep_screen_on.then_some("ON"),
                        ) {
                            events.push(BrandMenuEvent::ToggleKeepScreenOn);
                            close_menu = true;
                        }

                        // 3. Clean Screen
                        if menu_row(ui, MenuIcon::CleanScreen, "Clean Screen", false, None) {
                            events.push(BrandMenuEvent::StartCleanScreen);
                            close_menu = true;
                        }

                        // 4. Desktop Icons Hidden / Hide Desktop Icons
                        let desktop_label = if self.desktop_icons_hidden {
                            "Desktop Icons Hidden"
                        } else {
                            "Hide Desktop Icons"
                        };
                        if menu_row(
                            ui,
                            MenuIcon::Monitor,
                            desktop_label,
                            self.desktop_icons_hidden,
                            None,
                        ) {
                            match tools::toggle_desktop_icons() {
                                Ok(hidden) => {
                                    self.desktop_icons_hidden = hidden;
                                    let msg = if hidden {
                                        "Desktop icons hidden"
                                    } else {
                                        "Desktop icons visible"
                                    };
                                    events.push(BrandMenuEvent::ToastSuccess(msg.into()));
                                }
                                Err(err) => {
                                    events.push(BrandMenuEvent::ToastError(err));
                                }
                            }
                            close_menu = true;
                        }

                        // 5. Network & Speed Test
                        if menu_row(ui, MenuIcon::Speedometer, "Network & Speed Test", false, None)
                        {
                            self.active_modal = Some(ActiveModal::NetworkSpeedTest);
                            self.start_net_info_fetch(ctx);
                            close_menu = true;
                        }

                        // 6. Show Floating Bar
                        let bar_label = if floating_bar_open {
                            "Hide Floating Bar"
                        } else {
                            "Show Floating Bar"
                        };
                        if menu_row(
                            ui,
                            MenuIcon::FloatingBar,
                            bar_label,
                            floating_bar_open,
                            floating_bar_open.then_some("ON"),
                        ) {
                            events.push(BrandMenuEvent::ToggleFloatingBar);
                            close_menu = true;
                        }

                        // 7. AI Tool Cleanup
                        if menu_row(ui, MenuIcon::AiMoon, "AI Tool Cleanup", false, None) {
                            self.active_modal = Some(ActiveModal::AiToolCleanup);
                            self.ai_last_summary = None;
                            self.start_ai_scan(ctx);
                            close_menu = true;
                        }

                        // 8. Run Doctor
                        if menu_row(ui, MenuIcon::Doctor, "Run Doctor", false, None) {
                            self.active_modal = Some(ActiveModal::Doctor);
                            self.start_doctor(ctx, monitors, audio);
                            close_menu = true;
                        }

                        // 9. Check for Updates
                        if menu_row(ui, MenuIcon::Updates, "Check for Updates", false, None) {
                            self.active_modal = Some(ActiveModal::CheckUpdates);
                            self.start_update_check(ctx);
                            close_menu = true;
                        }

                        // 10. What's New
                        if menu_row(ui, MenuIcon::WhatsNew, "What's New", false, None) {
                            self.active_modal = Some(ActiveModal::WhatsNew);
                            close_menu = true;
                        }

                        // 11. About Lumina Pro
                        if menu_row(ui, MenuIcon::About, "About Lumina Pro", false, None) {
                            self.active_modal = Some(ActiveModal::About);
                            close_menu = true;
                        }
                    });
            });

        // Close if clicking outside both the dropdown and the brand button
        let clicked_outside = ctx.input(|i| {
            i.pointer.primary_pressed()
                && i.pointer.interact_pos().is_some_and(|pos| {
                    !area_resp.response.rect.contains(pos) && !brand_rect.contains(pos)
                })
        });

        if close_menu || clicked_outside {
            self.menu_open = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modal(
        &mut self,
        ctx: &Context,
        modal: ActiveModal,
        keep_screen_on: bool,
        floating_bar_open: bool,
        monitors: &[MonitorInfo],
        audio: Option<&AudioInfo>,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        let mut open = true;
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            open = false;
        }

        let (title, width) = match modal {
            ActiveModal::Settings => ("Settings", 460.0),
            ActiveModal::NetworkSpeedTest => ("Network & Speed Test", 500.0),
            ActiveModal::AiToolCleanup => ("AI Tool Cleanup", 680.0),
            ActiveModal::Doctor => ("System Doctor", 540.0),
            ActiveModal::CheckUpdates => ("Check for Updates", 450.0),
            ActiveModal::WhatsNew => ("What's New in Lumina Pro", 560.0),
            ActiveModal::About => ("About Lumina Pro", 440.0),
        };

        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(width)
            .min_width(width)
            .max_width(width)
            .open(&mut open)
            .frame(
                Frame::none()
                    .fill(theme::CARD_BG)
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x34, 0x3C, 0x4C)))
                    .rounding(Rounding::same(14.0))
                    .shadow(Shadow {
                        offset: Vec2::new(0.0, 12.0),
                        blur: 28.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(160),
                    })
                    .inner_margin(Margin::same(16.0)),
            )
            .show(ctx, |ui| match modal {
                ActiveModal::Settings => {
                    self.render_settings_modal(ui, keep_screen_on, floating_bar_open, events);
                }
                ActiveModal::NetworkSpeedTest => {
                    self.render_network_modal(ui, ctx);
                }
                ActiveModal::AiToolCleanup => {
                    self.render_ai_cleanup_modal(ui, ctx, events);
                }
                ActiveModal::Doctor => {
                    self.render_doctor_modal(ui, ctx, monitors, audio, events);
                }
                ActiveModal::CheckUpdates => {
                    self.render_updates_modal(ui, ctx, events);
                }
                ActiveModal::WhatsNew => {
                    self.render_whats_new_modal(ui);
                }
                ActiveModal::About => {
                    self.render_about_modal(ui, monitors, events);
                }
            });

        if !open {
            self.active_modal = None;
        }
    }

    // -----------------------------------------------------------------------
    // Modal 1: Settings
    // -----------------------------------------------------------------------

    fn render_settings_modal(
        &mut self,
        ui: &mut Ui,
        keep_screen_on: bool,
        floating_bar_open: bool,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.label(
            RichText::new("Configure Lumina Pro behavior and quick system toggles.")
                .size(12.0)
                .color(theme::TEXT_SECONDARY),
        );

        setting_row(
            ui,
            "Launch at Windows Startup",
            "Automatically start Lumina Pro when you sign in to Windows",
            |ui| {
                let mut val = self.launch_at_startup;
                if theme::toggle_switch(ui, &mut val) {
                    match tools::set_launch_at_startup(val) {
                        Ok(()) => {
                            self.launch_at_startup = val;
                            events.push(BrandMenuEvent::ToastSuccess(if val {
                                "Lumina Pro will launch at Windows startup".into()
                            } else {
                                "Removed Lumina Pro from Windows startup".into()
                            }));
                        }
                        Err(e) => events.push(BrandMenuEvent::ToastError(e)),
                    }
                }
            },
        );

        setting_row(
            ui,
            "Background Display & Audio Sync",
            "Automatically sync brightness & volume changes made outside Lumina",
            |ui| {
                let mut val = self.external_sync_enabled;
                if theme::toggle_switch(ui, &mut val) {
                    self.external_sync_enabled = val;
                    events.push(BrandMenuEvent::ToastInfo(if val {
                        "Background display/audio sync enabled".into()
                    } else {
                        "Background display/audio sync paused".into()
                    }));
                }
            },
        );

        setting_row(
            ui,
            "Keep Screen On",
            "Prevent Windows from turning off displays or sleeping",
            |ui| {
                let mut val = keep_screen_on;
                if theme::toggle_switch(ui, &mut val) {
                    events.push(BrandMenuEvent::ToggleKeepScreenOn);
                }
            },
        );

        setting_row(
            ui,
            "Hide Desktop Icons",
            "Keep your Windows desktop clean for presentations or screenshots",
            |ui| {
                let mut val = self.desktop_icons_hidden;
                if theme::toggle_switch(ui, &mut val) {
                    match tools::toggle_desktop_icons() {
                        Ok(hidden) => self.desktop_icons_hidden = hidden,
                        Err(e) => events.push(BrandMenuEvent::ToastError(e)),
                    }
                }
            },
        );

        setting_row(
            ui,
            "Floating Status Bar",
            "Show compact always-on-top CPU, RAM & network bar",
            |ui| {
                let mut val = floating_bar_open;
                if theme::toggle_switch(ui, &mut val) {
                    events.push(BrandMenuEvent::ToggleFloatingBar);
                }
            },
        );

        ui.separator();
        ui.horizontal(|ui| {
            let elevated = crate::cleaner::is_elevated();
            if elevated {
                theme::draw_pill_badge(
                    ui,
                    "Administrator Mode",
                    theme::CLEANER_SOFT_BG,
                    theme::CLEANER_BORDER,
                    theme::CLEANER_ACCENT_LIGHT,
                );
            } else {
                theme::draw_pill_badge(
                    ui,
                    "Standard User",
                    theme::CONTROL_BG,
                    theme::BORDER,
                    theme::TEXT_SECONDARY,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Relaunch as Administrator").clicked() {
                        events.push(BrandMenuEvent::DoctorAction(DoctorAction::ElevateAdmin));
                    }
                });
            }
        });
    }

    // -----------------------------------------------------------------------
    // Modal 2: Network & Speed Test
    // -----------------------------------------------------------------------

    fn render_network_modal(&mut self, ui: &mut Ui, ctx: &Context) {
        ui.spacing_mut().item_spacing.y = 10.0;

        // Adapter info card
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::same(12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTIVE NETWORK")
                            .size(10.5)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.net_info_rx.is_some() {
                            ui.spinner();
                        } else if ui.small_button("Refresh").clicked() {
                            self.start_net_info_fetch(ctx);
                        }
                    });
                });
                ui.add_space(4.0);
                if let Some(info) = &self.net_info {
                    egui::Grid::new("net_info_grid")
                        .num_columns(2)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            kv_row(ui, "Adapter", &info.adapter_name);
                            kv_row(ui, "Local IPv4", &info.ipv4);
                            kv_row(ui, "Gateway", &info.gateway);
                            kv_row(ui, "DNS", &info.dns_servers);
                            kv_row(ui, "Link Speed", &info.link_speed);
                            if let Some(ip) = &self.speed_progress.public_ip {
                                kv_row(ui, "Public IP", ip);
                            }
                            if let Some(isp) = &self.speed_progress.isp {
                                let loc = self
                                    .speed_progress
                                    .location
                                    .as_deref()
                                    .map(|l| format!("{isp} ({l})"))
                                    .unwrap_or_else(|| isp.clone());
                                kv_row(ui, "ISP / Edge", &loc);
                            }
                        });
                } else {
                    ui.label(
                        RichText::new("Reading Windows network configuration...")
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                }
            });

        // Speed test metrics
        let p = &self.speed_progress;
        ui.columns(3, |cols| {
            metric_tile(
                &mut cols[0],
                "PING",
                p.ping_ms
                    .map_or_else(|| "—".into(), |v| format!("{v:.0} ms")),
                p.jitter_ms
                    .map_or_else(|| "Latency".into(), |j| format!("Jitter {j:.1} ms")),
                theme::ACCENT_LIGHT,
            );
            metric_tile(
                &mut cols[1],
                "DOWNLOAD",
                p.download_mbps
                    .map_or_else(|| "—".into(), |v| format!("{v:.1} Mbps")),
                "Cloudflare CDN",
                theme::CLEANER_ACCENT_LIGHT,
            );
            metric_tile(
                &mut cols[2],
                "UPLOAD",
                p.upload_mbps
                    .map_or_else(|| "—".into(), |v| format!("{v:.1} Mbps")),
                "Cloudflare CDN",
                theme::AUDIO_ACCENT_LIGHT,
            );
        });

        let running = self.speed_rx.is_some();
        ui.horizontal(|ui| {
            let status_text = match &self.speed_progress.phase {
                SpeedTestPhase::Idle => "Ready to measure latency, download & upload speed.",
                SpeedTestPhase::Pinging => "Measuring ping & jitter...",
                SpeedTestPhase::TestingDownload => "Testing download speed (15 MB)...",
                SpeedTestPhase::TestingUpload => "Testing upload speed (4 MB)...",
                SpeedTestPhase::Done => "Speed test completed.",
                SpeedTestPhase::Error(e) => e.as_str(),
            };
            let status_color = match &self.speed_progress.phase {
                SpeedTestPhase::Error(_) => theme::STATUS_ERR,
                SpeedTestPhase::Done => theme::STATUS_OK,
                _ => theme::TEXT_SECONDARY,
            };
            if running {
                ui.spinner();
            }
            ui.label(RichText::new(status_text).size(12.0).color(status_color));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let btn = ui.add_enabled(
                    !running,
                    egui::Button::new(if running {
                        "Testing..."
                    } else {
                        "Run Speed Test"
                    }),
                );
                if btn.clicked() {
                    self.start_speed_test(ctx);
                }
            });
        });
    }

    // -----------------------------------------------------------------------
    // Modal 3: AI Tool Cleanup
    // -----------------------------------------------------------------------

    fn render_ai_cleanup_modal(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(
            RichText::new(
                "Inspect and safely clean temporary caches, GPU/Dawn shaders, logs, and broken partial downloads from AI IDEs & assistants. Conversations, configs, and finished models remain untouched unless explicitly selected.",
            )
            .size(12.0)
            .color(theme::TEXT_SECONDARY),
        );

        let total_bytes: u64 = self.ai_targets.iter().map(|t| t.bytes).sum();
        let total_files: u64 = self.ai_targets.iter().map(|t| t.files).sum();
        let selected_bytes: u64 = self
            .ai_targets
            .iter()
            .filter(|t| self.ai_selected.contains(&t.id))
            .map(|t| t.bytes)
            .sum();

        // Drive C: Storage Impact Banner
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(12.0, 8.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Detected: {} ({total_files} files across {} tools)",
                            format_bytes(total_bytes),
                            self.ai_targets.len()
                        ))
                        .size(12.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                    );
                    if let Some((free, _total)) = self.ai_c_drive_space {
                        ui.label(RichText::new("|").color(theme::BORDER));
                        ui.label(
                            RichText::new(format!("C: Free: {}", format_bytes(free)))
                                .size(11.5)
                                .color(theme::TEXT_SECONDARY),
                        );
                        if selected_bytes > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "→ {} (+{})",
                                    format_bytes(free.saturating_add(selected_bytes)),
                                    format_bytes(selected_bytes)
                                ))
                                .size(11.5)
                                .strong()
                                .color(theme::CLEANER_ACCENT_LIGHT),
                            );
                        }
                    }
                });
            });

        if let Some(summary) = &self.ai_last_summary {
            let (bg, bdr, fg, verb) = if summary.dry_run {
                (
                    theme::AUDIO_SOFT_BG,
                    theme::AUDIO_BORDER,
                    theme::AUDIO_ACCENT_LIGHT,
                    "Dry Run preview: would free",
                )
            } else {
                (
                    theme::CLEANER_SOFT_BG,
                    theme::CLEANER_BORDER,
                    theme::CLEANER_ACCENT_LIGHT,
                    "Cleaned & freed",
                )
            };
            Frame::none()
                .fill(bg)
                .stroke(Stroke::new(1.0_f32, bdr))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(12.0, 8.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{verb} {} ({} files, {} skipped in {} ms)",
                            format_bytes(summary.freed_bytes),
                            summary.removed_files,
                            summary.skipped_items,
                            summary.duration_ms
                        ))
                        .size(12.0)
                        .strong()
                        .color(fg),
                    );
                });
        }

        if self.ai_scanning {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Scanning AI tools, folders & largest files...");
            });
            return;
        }

        // Filter & Quick Selection Bar
        if !self.ai_targets.is_empty() {
            ui.horizontal(|ui| {
                ui.add_sized(
                    Vec2::new(210.0, 24.0),
                    egui::TextEdit::singleline(&mut self.ai_filter)
                        .hint_text("Filter AI tools, folders, or files..."),
                );
                ui.checkbox(&mut self.ai_hide_empty, "Hide Empty");

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let any_expanded = !self.ai_expanded.is_empty();
                    if ui
                        .small_button(if any_expanded {
                            "Collapse All"
                        } else {
                            "Expand All"
                        })
                        .clicked()
                    {
                        if any_expanded {
                            self.ai_expanded.clear();
                        } else {
                            self.ai_expanded =
                                self.ai_targets.iter().map(|t| t.id.clone()).collect();
                        }
                    }
                    if ui.small_button("None").clicked() {
                        self.ai_selected.clear();
                    }
                    if ui
                        .small_button("All")
                        .on_hover_text("Select all non-empty AI tool caches (including Model Caches)")
                        .clicked()
                    {
                        self.ai_selected = self
                            .ai_targets
                            .iter()
                            .filter(|t| t.bytes > 0)
                            .map(|t| t.id.clone())
                            .collect();
                    }
                    if ui
                        .small_button("Safe")
                        .on_hover_text("Select only safe rebuildable caches & logs (excludes Model Caches)")
                        .clicked()
                    {
                        self.ai_selected = self
                            .ai_targets
                            .iter()
                            .filter(|t| t.default_selected)
                            .map(|t| t.id.clone())
                            .collect();
                    }
                });
            });

            // Quick Category Select Chips
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                ui.label(
                    RichText::new("Quick Select:")
                        .size(11.0)
                        .color(theme::TEXT_MUTED),
                );
                let groups: [(&str, &[&str]); 4] = [
                    ("AI IDEs", &["AI IDE"]),
                    ("AI Desktop", &["AI Desktop"]),
                    ("Local LLM", &["Local LLM"]),
                    ("ML & Models", &["ML Cache", "Model Cache"]),
                ];
                for (label, cats) in groups {
                    let matching: Vec<&AiToolTarget> = self
                        .ai_targets
                        .iter()
                        .filter(|t| cats.contains(&t.category))
                        .collect();
                    if matching.is_empty() {
                        continue;
                    }
                    let group_bytes: u64 = matching.iter().map(|t| t.bytes).sum();
                    let all_sel = matching
                        .iter()
                        .all(|t| self.ai_selected.contains(&t.id));
                    let chip_txt = if group_bytes > 0 {
                        format!("{label} ({})", format_bytes(group_bytes))
                    } else {
                        label.to_owned()
                    };
                    if ui
                        .add(egui::Button::new(RichText::new(chip_txt).size(11.0)).selected(all_sel))
                        .clicked()
                    {
                        if all_sel {
                            for t in matching {
                                self.ai_selected.remove(&t.id);
                            }
                        } else {
                            for t in matching {
                                self.ai_selected.insert(t.id.clone());
                            }
                        }
                    }
                }
            });
        }

        if self.ai_targets.is_empty() {
            ui.label(
                RichText::new("No supported AI tool caches found on this PC.")
                    .color(theme::TEXT_SECONDARY),
            );
        } else {
            let query = self.ai_filter.trim().to_ascii_lowercase();
            let mut open_folder_req: Option<std::path::PathBuf> = None;

            ScrollArea::vertical()
                .id_salt("ai_tool_cleanup_scroll")
                .max_height(340.0)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for target in &self.ai_targets {
                        if self.ai_hide_empty && target.bytes == 0 {
                            continue;
                        }
                        if !query.is_empty() {
                            let matches_meta = target.name.to_ascii_lowercase().contains(&query)
                                || target.description.to_ascii_lowercase().contains(&query)
                                || target.category.to_ascii_lowercase().contains(&query);
                            let matches_path = target.folder_details.iter().any(|f| {
                                f.path.to_string_lossy().to_ascii_lowercase().contains(&query)
                            });
                            let matches_file = target
                                .top_files
                                .iter()
                                .any(|f| f.name.to_ascii_lowercase().contains(&query));
                            if !matches_meta && !matches_path && !matches_file {
                                continue;
                            }
                        }

                        let mut checked = self.ai_selected.contains(&target.id);
                        let expanded = self.ai_expanded.contains(&target.id);

                        Frame::none()
                            .fill(theme::SURFACE_ALT)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if checked {
                                    theme::CLEANER_BORDER
                                } else {
                                    theme::BORDER
                                },
                            ))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(10.0, 8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if ui.checkbox(&mut checked, "").changed() {
                                        if checked {
                                            self.ai_selected.insert(target.id.clone());
                                        } else {
                                            self.ai_selected.remove(&target.id);
                                        }
                                    }
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 1.0;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(&target.name)
                                                    .size(13.0)
                                                    .strong()
                                                    .color(theme::TEXT_PRIMARY),
                                            );
                                            if target.is_model_cache {
                                                theme::draw_pill_badge(
                                                    ui,
                                                    "Model Cache",
                                                    theme::ACCENT_SOFT_BG,
                                                    theme::ACCENT_BORDER,
                                                    theme::ACCENT_LIGHT,
                                                );
                                            } else {
                                                theme::draw_pill_badge(
                                                    ui,
                                                    target.category,
                                                    theme::CONTROL_BG,
                                                    theme::BORDER,
                                                    theme::TEXT_SECONDARY,
                                                );
                                            }
                                        });
                                        ui.label(
                                            RichText::new(&target.description)
                                                .size(11.0)
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let det_label = if expanded {
                                            "Hide ▾"
                                        } else {
                                            "Details ▸"
                                        };
                                        if ui.small_button(det_label).clicked() {
                                            if expanded {
                                                self.ai_expanded.remove(&target.id);
                                            } else {
                                                self.ai_expanded.insert(target.id.clone());
                                            }
                                        }
                                        ui.add_space(6.0);
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(format_bytes(target.bytes))
                                                    .size(12.5)
                                                    .strong()
                                                    .color(if target.bytes > 0 {
                                                        theme::CLEANER_ACCENT_LIGHT
                                                    } else {
                                                        theme::TEXT_MUTED
                                                    }),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} files · {} locs",
                                                    target.files,
                                                    target.folder_details.len()
                                                ))
                                                .size(10.0)
                                                .color(theme::TEXT_MUTED),
                                            );
                                        });
                                    });
                                });

                                // Proportional size bar inside each non-empty AI tool card
                                if target.bytes > 0 && total_bytes > 0 {
                                    ui.add_space(4.0);
                                    let frac = (target.bytes as f32 / total_bytes as f32)
                                        .clamp(0.02, 1.0);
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
                                    } else if target.is_model_cache {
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

                                // Expanded Per-Folder & Top Largest Files Breakdown
                                if expanded {
                                    ui.add_space(6.0);
                                    Frame::none()
                                        .fill(theme::BG_DARK)
                                        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                                        .rounding(Rounding::same(6.0))
                                        .inner_margin(Margin::symmetric(10.0, 7.0))
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 3.0;
                                            ui.label(
                                                RichText::new(format!(
                                                    "Scanned Folders ({})",
                                                    target.folder_details.len()
                                                ))
                                                .size(10.5)
                                                .strong()
                                                .color(theme::TEXT_MUTED),
                                            );
                                            for folder in &target.folder_details {
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .small_button("Open")
                                                        .on_hover_text(folder.path.display().to_string())
                                                        .clicked()
                                                    {
                                                        open_folder_req = Some(folder.path.clone());
                                                    }
                                                    ui.label(
                                                        RichText::new(&folder.label)
                                                            .size(11.0)
                                                            .strong()
                                                            .color(theme::TEXT_PRIMARY),
                                                    )
                                                    .on_hover_text(folder.path.display().to_string());
                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "{} ({} files)",
                                                                    format_bytes(folder.bytes),
                                                                    folder.files
                                                                ))
                                                                .size(10.5)
                                                                .color(if folder.bytes > 0 {
                                                                    theme::CLEANER_ACCENT_LIGHT
                                                                } else {
                                                                    theme::TEXT_MUTED
                                                                }),
                                                            );
                                                        },
                                                    );
                                                });
                                            }

                                            if !target.top_files.is_empty() {
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Largest Files (Top {})",
                                                        target.top_files.len()
                                                    ))
                                                    .size(10.5)
                                                    .strong()
                                                    .color(theme::TEXT_MUTED),
                                                );
                                                for file in &target.top_files {
                                                    ui.horizontal(|ui| {
                                                        if ui
                                                            .small_button("Open")
                                                            .on_hover_text(file.path.display().to_string())
                                                            .clicked()
                                                        {
                                                            open_folder_req = Some(
                                                                file.path
                                                                    .parent()
                                                                    .map(std::path::Path::to_path_buf)
                                                                    .unwrap_or_else(|| file.path.clone()),
                                                            );
                                                        }
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&file.name)
                                                                    .size(10.5)
                                                                    .color(theme::TEXT_SECONDARY),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(file.path.display().to_string());
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                ui.label(
                                                                    RichText::new(format_bytes(
                                                                        file.bytes,
                                                                    ))
                                                                    .size(10.5)
                                                                    .color(theme::ACCENT_LIGHT),
                                                                );
                                                            },
                                                        );
                                                    });
                                                }
                                            }
                                        });
                                }
                            });
                    }
                });

            if let Some(path) = open_folder_req {
                if let Err(e) = crate::cleaner::open_in_explorer(&path) {
                    events.push(BrandMenuEvent::ToastError(e.to_string()));
                }
            }
        }

        ui.separator();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "Selected: {} ({} tools)",
                    format_bytes(selected_bytes),
                    self.ai_selected.len()
                ))
                .size(12.5)
                .strong()
                .color(theme::TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can_run =
                    !self.ai_cleaning && !self.ai_selected.is_empty() && selected_bytes > 0;
                let clean_label = if self.ai_cleaning {
                    "Cleaning...".to_owned()
                } else if selected_bytes > 0 {
                    format!("1-Click Clean ({})", format_bytes(selected_bytes))
                } else {
                    "1-Click Clean".to_owned()
                };
                if theme::action_button(
                    ui,
                    &clean_label,
                    Vec2::new(146.0, 26.0),
                    theme::ActionStyle::EmeraldSolid,
                    can_run,
                )
                .on_hover_text("Clean all selected AI tool caches immediately in 1 click")
                .clicked()
                {
                    self.start_ai_clean(ctx, false);
                }
                if ui
                    .add_enabled(can_run, egui::Button::new("Dry Run"))
                    .on_hover_text("Simulate cleanup and preview exact freed space without deleting any files")
                    .clicked()
                {
                    self.start_ai_clean(ctx, true);
                }
                if ui.button("Rescan").clicked() {
                    self.ai_last_summary = None;
                    self.start_ai_scan(ctx);
                }
            });
        });
    }

    // -----------------------------------------------------------------------
    // Modal 4: System Doctor
    // -----------------------------------------------------------------------

    fn render_doctor_modal(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        monitors: &[MonitorInfo],
        audio: Option<&AudioInfo>,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        ui.spacing_mut().item_spacing.y = 10.0;

        if self.doctor_running {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Running 8-point Windows system health diagnostics...");
            });
            return;
        }

        let Some(report) = self.doctor_report.clone() else {
            ui.label("Click Re-run Diagnostics to inspect system health.");
            return;
        };

        let score_color = if report.health_score >= 85 {
            theme::STATUS_OK
        } else if report.health_score >= 65 {
            theme::ACCENT_LIGHT
        } else {
            theme::STATUS_ERR
        };

        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::same(12.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{}/100", report.health_score))
                            .size(26.0)
                            .strong()
                            .color(score_color),
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        let verdict = if report.health_score >= 85 {
                            "System looks healthy"
                        } else if report.health_score >= 65 {
                            "Some items need attention"
                        } else {
                            "Action recommended"
                        };
                        ui.label(
                            RichText::new(verdict)
                                .size(13.5)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        let passes = report
                            .checks
                            .iter()
                            .filter(|c| c.severity == CheckSeverity::Pass)
                            .count();
                        ui.label(
                            RichText::new(format!(
                                "{passes} of {} checks passed",
                                report.checks.len()
                            ))
                            .size(11.5)
                            .color(theme::TEXT_SECONDARY),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Re-run").clicked() {
                            self.start_doctor(ctx, monitors, audio);
                        }
                    });
                });
            });

        ScrollArea::vertical()
            .id_salt("doctor_checks_scroll")
            .max_height(300.0)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for check in &report.checks {
                    let (badge_label, bg, bdr, fg) = match check.severity {
                        CheckSeverity::Pass => (
                            "PASS",
                            theme::CLEANER_SOFT_BG,
                            theme::CLEANER_BORDER,
                            theme::CLEANER_ACCENT_LIGHT,
                        ),
                        CheckSeverity::Warning => (
                            "WARN",
                            theme::ACCENT_SOFT_BG,
                            theme::ACCENT_BORDER,
                            theme::ACCENT_LIGHT,
                        ),
                        CheckSeverity::Issue => (
                            "ISSUE",
                            theme::MUTED_BG,
                            theme::MUTED_BORDER,
                            theme::MUTED_FG,
                        ),
                    };

                    Frame::none()
                        .fill(theme::SURFACE_ALT)
                        .stroke(Stroke::new(1.0_f32, theme::BORDER))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                theme::draw_pill_badge(ui, badge_label, bg, bdr, fg);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.label(
                                        RichText::new(&check.title)
                                            .size(12.5)
                                            .strong()
                                            .color(theme::TEXT_PRIMARY),
                                    );
                                    ui.label(
                                        RichText::new(&check.summary)
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                });
                                if let Some((action, btn_label)) = check.action {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ui.small_button(btn_label).clicked() {
                                            events.push(BrandMenuEvent::DoctorAction(action));
                                            self.active_modal = None;
                                        }
                                    });
                                }
                            });
                        });
                }
            });
    }

    // -----------------------------------------------------------------------
    // Modal 5: Check for Updates
    // -----------------------------------------------------------------------

    fn render_updates_modal(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        events: &mut Vec<BrandMenuEvent>,
    ) {
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Current Version:")
                    .size(12.5)
                    .color(theme::TEXT_SECONDARY),
            );
            ui.label(
                RichText::new(format!("v{APP_VERSION}"))
                    .size(12.5)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
        });

        if self.update_checking {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Checking GitHub Releases...");
            });
            return;
        }

        if let Some(res) = &self.update_result {
            let color = if res.update_available {
                theme::ACCENT_LIGHT
            } else if res.latest_version.is_some() {
                theme::STATUS_OK
            } else {
                theme::TEXT_SECONDARY
            };
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(Rounding::same(10.0))
                .inner_margin(Margin::same(12.0))
                .show(ui, |ui| {
                    ui.label(RichText::new(&res.status_message).size(13.0).strong().color(color));
                    if !res.release_notes.is_empty() {
                        ui.add_space(6.0);
                        ScrollArea::vertical()
                            .id_salt("update_notes_scroll")
                            .max_height(180.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&res.release_notes)
                                        .size(11.5)
                                        .color(theme::TEXT_SECONDARY),
                                );
                            });
                    }
                });

            let url = res.release_url.clone();
            ui.horizontal(|ui| {
                if ui.button("Check Again").clicked() {
                    self.start_update_check(ctx);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Open GitHub Releases").clicked() {
                        if let Err(e) = tools::open_url(&url) {
                            events.push(BrandMenuEvent::ToastError(e));
                        }
                    }
                });
            });
        }
    }

    // -----------------------------------------------------------------------
    // Modal 6: What's New
    // -----------------------------------------------------------------------

    fn render_whats_new_modal(&self, ui: &mut Ui) {
        ui.label(
            RichText::new(format!("Release history · Current v{APP_VERSION}"))
                .size(12.0)
                .color(theme::TEXT_SECONDARY),
        );
        ui.add_space(6.0);
        ScrollArea::vertical()
            .id_salt("whats_new_scroll")
            .max_height(360.0)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for line in CHANGELOG_TEXT.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with("# ") {
                        continue;
                    }
                    if let Some(ver) = trimmed.strip_prefix("## ") {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(ver)
                                .size(14.0)
                                .strong()
                                .color(theme::ACCENT_LIGHT),
                        );
                    } else if let Some(sec) = trimmed.strip_prefix("### ") {
                        ui.add_space(3.0);
                        let color = match sec {
                            "Added" => theme::CLEANER_ACCENT_LIGHT,
                            "Changed" => theme::AUDIO_ACCENT_LIGHT,
                            "Fixed" => theme::ACCENT_LIGHT,
                            _ => theme::TEXT_PRIMARY,
                        };
                        ui.label(RichText::new(sec).size(12.0).strong().color(color));
                    } else if let Some(item) = trimmed.strip_prefix("- ") {
                        let clean = item.replace("**", "").replace('`', "");
                        ui.label(
                            RichText::new(format!("• {clean}"))
                                .size(11.5)
                                .color(theme::TEXT_PRIMARY),
                        );
                    } else if let Some(sub) = trimmed.strip_prefix("#### ") {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(sub)
                                .size(12.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    }
                }
            });
    }

    // -----------------------------------------------------------------------
    // Modal 7: About Lumina Pro
    // -----------------------------------------------------------------------

    fn render_about_modal(
        &self,
        ui: &mut Ui,
        monitors: &[MonitorInfo],
        events: &mut Vec<BrandMenuEvent>,
    ) {
        ui.vertical_centered(|ui| {
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
            ui.painter()
                .rect_filled(icon_rect, Rounding::same(14.0), theme::ACCENT_SOFT_BG);
            ui.painter().rect_stroke(
                icon_rect,
                Rounding::same(14.0),
                Stroke::new(1.0_f32, theme::ACCENT_BORDER),
            );
            theme::draw_sun_icon(ui.painter(), icon_rect.center(), 18.0, 0.85);

            ui.add_space(8.0);
            ui.label(
                RichText::new("Lumina Pro")
                    .size(18.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(
                RichText::new(format!("Version v{APP_VERSION} · Windows 10/11 x64"))
                    .size(12.0)
                    .color(theme::TEXT_SECONDARY),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Native Rust desktop utility for multi-monitor brightness, Core Audio volume, disk cleanup, NTFS MFT analysis, app & startup management, and live system telemetry.",
                )
                .size(12.0)
                .color(theme::TEXT_SECONDARY),
            );
        });

        ui.add_space(10.0);
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::BORDER))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::same(10.0))
            .show(ui, |ui| {
                egui::Grid::new("about_sys_grid")
                    .num_columns(2)
                    .spacing([16.0, 4.0])
                    .show(ui, |ui| {
                        kv_row(ui, "Engine", "Rust + egui/eframe (wgpu DX12)");
                        kv_row(ui, "Displays", &format!("{} detected", monitors.len()));
                        kv_row(
                            ui,
                            "Privilege",
                            if crate::cleaner::is_elevated() {
                                "Administrator"
                            } else {
                                "Standard User"
                            },
                        );
                    });
            });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Open GitHub Repository").clicked() {
                if let Err(e) = tools::open_url(RELEASES_URL) {
                    events.push(BrandMenuEvent::ToastError(e));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Copy Version").clicked() {
                    ui.ctx().copy_text(format!("Lumina Pro v{APP_VERSION}"));
                    events.push(BrandMenuEvent::ToastInfo("Version copied to clipboard".into()));
                }
            });
        });
    }
}

// ---------------------------------------------------------------------------
// UI Building Blocks & Custom Vector Icons
// ---------------------------------------------------------------------------

fn menu_row(
    ui: &mut Ui,
    icon: MenuIcon,
    label: &str,
    active: bool,
    badge: Option<&str>,
) -> bool {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    let bg = if response.hovered() {
        Color32::from_rgb(0x2A, 0x30, 0x3E)
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, Rounding::same(8.0), bg);

    let icon_color = if active {
        theme::CLEANER_ACCENT_LIGHT
    } else if response.hovered() {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_SECONDARY
    };
    let text_color = if response.hovered() || active {
        theme::TEXT_PRIMARY
    } else {
        Color32::from_rgb(0xE2, 0xE6, 0xEE)
    };

    let icon_center = Pos2::new(rect.left() + 18.0, rect.center().y);
    draw_menu_icon(ui.painter(), icon, icon_center, icon_color);

    ui.painter().text(
        Pos2::new(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        text_color,
    );

    if let Some(badge_text) = badge {
        let badge_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 22.0, rect.center().y),
            Vec2::new(28.0, 16.0),
        );
        ui.painter()
            .rect_filled(badge_rect, Rounding::same(8.0), theme::CLEANER_SOFT_BG);
        ui.painter().text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            badge_text,
            FontId::proportional(9.5),
            theme::CLEANER_ACCENT_LIGHT,
        );
    }

    response.clicked()
}

fn setting_row(ui: &mut Ui, title: &str, subtitle: &str, control: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .rounding(Rounding::same(9.0))
        .inner_margin(Margin::symmetric(12.0, 9.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(title)
                            .size(13.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(subtitle)
                            .size(11.0)
                            .color(theme::TEXT_SECONDARY),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), control);
            });
        });
}

fn kv_row(ui: &mut Ui, key: &str, val: &str) {
    ui.label(RichText::new(key).size(11.5).color(theme::TEXT_SECONDARY));
    ui.label(
        RichText::new(val)
            .size(11.5)
            .strong()
            .color(theme::TEXT_PRIMARY),
    );
    ui.end_row();
}

fn metric_tile(ui: &mut Ui, label: &str, value: String, sub: impl Into<String>, color: Color32) {
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::symmetric(10.0, 10.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(label).size(10.0).strong().color(theme::TEXT_MUTED));
                ui.add_space(2.0);
                ui.label(RichText::new(value).size(17.0).strong().color(color));
                ui.label(
                    RichText::new(sub.into())
                        .size(10.5)
                        .color(theme::TEXT_SECONDARY),
                );
            });
        });
}

fn draw_menu_icon(painter: &Painter, icon: MenuIcon, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.35_f32, color);
    match icon {
        MenuIcon::Settings => {
            painter.circle_stroke(c, 3.0, stroke);
            painter.circle_stroke(c, 5.6, Stroke::new(1.1_f32, color));
            for i in 0..6 {
                let a = (i as f32) * TAU / 6.0;
                let p0 = Pos2::new(c.x + a.cos() * 5.2, c.y + a.sin() * 5.2);
                let p1 = Pos2::new(c.x + a.cos() * 7.2, c.y + a.sin() * 7.2);
                painter.line_segment([p0, p1], stroke);
            }
        }
        MenuIcon::Coffee => {
            // Cup body
            let cup = Rect::from_min_max(
                Pos2::new(c.x - 5.5, c.y - 2.0),
                Pos2::new(c.x + 3.5, c.y + 4.5),
            );
            painter.rect_stroke(cup, Rounding::same(2.0), stroke);
            // Handle
            let handle = Rect::from_min_max(
                Pos2::new(c.x + 3.5, c.y - 0.5),
                Pos2::new(c.x + 6.5, c.y + 2.8),
            );
            painter.rect_stroke(handle, Rounding::same(1.5), stroke);
            // Saucer
            painter.line_segment(
                [Pos2::new(c.x - 6.5, c.y + 6.2), Pos2::new(c.x + 5.0, c.y + 6.2)],
                stroke,
            );
            // Steam lines
            for dx in [-2.8_f32, 0.5] {
                painter.line_segment(
                    [Pos2::new(c.x + dx, c.y - 4.0), Pos2::new(c.x + dx, c.y - 6.5)],
                    Stroke::new(1.1_f32, color),
                );
            }
        }
        MenuIcon::CleanScreen => {
            // Wiper / brush head + handle
            let head = Rect::from_min_max(
                Pos2::new(c.x - 6.0, c.y - 5.5),
                Pos2::new(c.x + 6.0, c.y - 0.5),
            );
            painter.rect_stroke(head, Rounding::same(1.5), stroke);
            painter.line_segment(
                [Pos2::new(c.x, c.y - 0.5), Pos2::new(c.x, c.y + 6.2)],
                Stroke::new(2.0_f32, color),
            );
        }
        MenuIcon::Monitor => {
            let screen = Rect::from_min_max(
                Pos2::new(c.x - 6.5, c.y - 5.2),
                Pos2::new(c.x + 6.5, c.y + 2.8),
            );
            painter.rect_stroke(screen, Rounding::same(2.0), stroke);
            painter.line_segment(
                [Pos2::new(c.x, c.y + 2.8), Pos2::new(c.x, c.y + 5.6)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - 3.5, c.y + 5.8), Pos2::new(c.x + 3.5, c.y + 5.8)],
                stroke,
            );
        }
        MenuIcon::Speedometer => {
            let pts: Vec<Pos2> = (0..=12)
                .map(|i| {
                    let a = PI + (i as f32 / 12.0) * PI;
                    Pos2::new(c.x + a.cos() * 6.5, c.y + 3.0 + a.sin() * 6.5)
                })
                .collect();
            painter.add(Shape::line(pts, stroke));
            painter.line_segment(
                [Pos2::new(c.x - 6.5, c.y + 3.0), Pos2::new(c.x + 6.5, c.y + 3.0)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x, c.y + 2.5), Pos2::new(c.x + 3.5, c.y - 2.0)],
                stroke,
            );
        }
        MenuIcon::FloatingBar => {
            // Line chart axes + rising polyline
            painter.line_segment(
                [Pos2::new(c.x - 6.0, c.y - 5.5), Pos2::new(c.x - 6.0, c.y + 5.5)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - 6.0, c.y + 5.5), Pos2::new(c.x + 6.0, c.y + 5.5)],
                stroke,
            );
            painter.add(Shape::line(
                vec![
                    Pos2::new(c.x - 4.0, c.y + 2.5),
                    Pos2::new(c.x - 1.0, c.y - 1.0),
                    Pos2::new(c.x + 1.8, c.y + 0.8),
                    Pos2::new(c.x + 5.2, c.y - 3.8),
                ],
                stroke,
            ));
        }
        MenuIcon::AiMoon => {
            let pts: Vec<Pos2> = (0..=14)
                .map(|i| {
                    let a = -0.35 * PI + (i as f32 / 14.0) * 1.45 * PI;
                    Pos2::new(c.x + a.cos() * 6.0, c.y + a.sin() * 6.0)
                })
                .collect();
            painter.add(Shape::line(pts, stroke));
            let inner: Vec<Pos2> = (0..=10)
                .map(|i| {
                    let a = -0.15 * PI + (i as f32 / 10.0) * 1.05 * PI;
                    Pos2::new(c.x + 2.5 + a.cos() * 4.5, c.y - 0.8 + a.sin() * 4.5)
                })
                .collect();
            painter.add(Shape::line(inner, stroke));
        }
        MenuIcon::Doctor => {
            // Stethoscope U-tube + bell
            painter.add(Shape::line(
                vec![
                    Pos2::new(c.x - 5.0, c.y - 5.5),
                    Pos2::new(c.x - 5.0, c.y - 1.0),
                    Pos2::new(c.x - 2.0, c.y + 2.0),
                    Pos2::new(c.x + 1.0, c.y - 1.0),
                    Pos2::new(c.x + 1.0, c.y - 5.5),
                ],
                stroke,
            ));
            painter.line_segment(
                [Pos2::new(c.x - 2.0, c.y + 2.0), Pos2::new(c.x - 2.0, c.y + 5.5)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - 2.0, c.y + 5.5), Pos2::new(c.x + 3.5, c.y + 5.5)],
                stroke,
            );
            painter.circle_stroke(Pos2::new(c.x + 4.8, c.y + 3.5), 2.0, stroke);
        }
        MenuIcon::Updates => {
            theme::draw_refresh_icon(painter, c, 5.8, color, 0.0);
        }
        MenuIcon::WhatsNew => {
            let doc = Rect::from_min_max(
                Pos2::new(c.x - 5.0, c.y - 6.2),
                Pos2::new(c.x + 5.0, c.y + 6.2),
            );
            painter.rect_stroke(doc, Rounding::same(1.5), stroke);
            for dy in [-2.2_f32, 0.4, 3.0] {
                painter.line_segment(
                    [Pos2::new(c.x - 2.6, c.y + dy), Pos2::new(c.x + 2.6, c.y + dy)],
                    Stroke::new(1.1_f32, color),
                );
            }
        }
        MenuIcon::About => {
            painter.circle_stroke(c, 6.2, stroke);
            painter.circle_filled(Pos2::new(c.x, c.y - 2.5), 1.0, color);
            painter.line_segment(
                [Pos2::new(c.x, c.y - 0.3), Pos2::new(c.x, c.y + 3.5)],
                Stroke::new(1.5_f32, color),
            );
        }
    }
}
