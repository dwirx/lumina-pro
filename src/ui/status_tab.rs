use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{
    Align, CentralPanel, Color32, Context, Frame, Key, Layout, Margin, Pos2, RichText, Rounding,
    ScrollArea, Sense, Stroke, Ui, Vec2, ViewportBuilder, ViewportClass, ViewportCommand,
    ViewportId, WidgetInfo, WidgetType, WindowLevel,
};

use crate::backend::status::{ProcessStats, StatusSampler, StatusSnapshot};
use crate::types::format_bytes;

use super::status_tray::{StatusTray, TrayAction};
use super::theme;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const HISTORY_LENGTH: usize = 30;
const COMPACT_SIZE: [f32; 2] = [328.0, 220.0];
const STATUS_ACCENT: Color32 = theme::AUDIO_ACCENT_LIGHT;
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

        thread::spawn(move || {
            let mut mode = SamplingMode::Idle;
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
                            let snapshot = sampler.sample(mode == SamplingMode::Dashboard);
                            if let Some(update) = &update_tray {
                                update(snapshot.cpu_percent);
                            }
                            if let Ok(mut latest) = output.lock() {
                                *latest = Some(StatusReading { snapshot, mode });
                            }
                            ctx.request_repaint_of(ViewportId::ROOT);
                        }
                        next_sample = Instant::now() + SAMPLE_INTERVAL;
                    }
                }
            }
        });

        Self {
            mode: SamplingMode::Idle,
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

pub struct StatusTab {
    worker: StatusWorker,
    tray: Option<StatusTray>,
    snapshot: Option<StatusSnapshot>,
    processes_ready: bool,
    history: VecDeque<[Option<f32>; 6]>,
    process_query: String,
    sort_column: ProcessColumn,
    descending: bool,
    selected_process: Option<(u32, Option<u64>)>,
    compact: Option<ViewportBuilder>,
    clean_screen: Option<Instant>,
    keep_screen_on: bool,
    power_error: bool,
}

impl StatusTab {
    pub fn new(ctx: Context) -> Self {
        let tray = StatusTray::new(ctx.clone());
        Self {
            worker: StatusWorker::new(ctx, tray.as_ref()),
            tray,
            snapshot: None,
            processes_ready: false,
            history: VecDeque::with_capacity(HISTORY_LENGTH),
            process_query: String::new(),
            sort_column: ProcessColumn::Cpu,
            descending: true,
            selected_process: None,
            compact: None,
            clean_screen: None,
            keep_screen_on: false,
            power_error: false,
        }
    }

    pub fn poll_tray(&mut self, ctx: &Context) -> bool {
        let actions = self
            .tray
            .as_ref()
            .map(|tray| tray.events().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut open_status = false;

        for action in actions {
            match action {
                TrayAction::OpenCompact(location) => {
                    let mut builder = ViewportBuilder::default()
                        .with_title("Lumina Status")
                        .with_inner_size(COMPACT_SIZE)
                        .with_resizable(false)
                        .with_minimize_button(false)
                        .with_maximize_button(false)
                        .with_window_level(WindowLevel::AlwaysOnTop)
                        .with_taskbar(false);
                    if let Some(position) = location.and_then(|point| compact_position(ctx, point))
                    {
                        builder = builder.with_position(position);
                    }
                    self.compact = Some(builder);
                    ctx.send_viewport_cmd_to(compact_id(), ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd_to(compact_id(), ViewportCommand::Focus);
                }
                TrayAction::OpenStatus => {
                    self.compact = None;
                    open_status = true;
                    focus_main_window(ctx);
                }
                TrayAction::ToggleKeepScreenOn => self.toggle_keep_screen_on(),
                TrayAction::KeepScreenOnFailed(previous) => {
                    self.keep_screen_on = previous;
                    self.power_error = true;
                }
                TrayAction::CleanScreen => self.start_clean_screen(),
                TrayAction::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
            }
        }

        open_status
    }

    pub fn update(&mut self, dashboard: bool) {
        let mode = if dashboard {
            SamplingMode::Dashboard
        } else if self.compact.is_some() {
            SamplingMode::Compact
        } else if self.tray.is_some() {
            SamplingMode::Tray
        } else {
            SamplingMode::Idle
        };
        if self.worker.mode != mode {
            self.processes_ready = false;
            if !matches!(
                self.worker.mode,
                SamplingMode::Compact | SamplingMode::Dashboard
            ) {
                self.history.clear();
                self.snapshot = None;
                self.worker.take_sample();
            }
        }
        self.worker.set_mode(mode);

        if let Some(StatusReading {
            snapshot,
            mode: sampled_mode,
        }) = self.worker.take_sample()
        {
            self.processes_ready = sampled_mode == SamplingMode::Dashboard;
            if self.history.len() == HISTORY_LENGTH {
                self.history.pop_front();
            }
            self.history.push_back([
                snapshot.cpu_percent,
                snapshot.gpu_percent,
                memory_percent(&snapshot),
                combined_rate(snapshot.disk_read_per_sec, snapshot.disk_write_per_sec),
                combined_rate(snapshot.network_down_per_sec, snapshot.network_up_per_sec),
                snapshot
                    .battery
                    .as_ref()
                    .map(|battery| f32::from(battery.percent)),
            ]);
            self.snapshot = Some(snapshot);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("System status");
            if self.tray.is_some() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Clean Screen").clicked() {
                        self.start_clean_screen();
                    }
                    if ui
                        .selectable_label(self.keep_screen_on, "Keep Screen On")
                        .clicked()
                    {
                        self.toggle_keep_screen_on();
                    }
                    if self.power_error {
                        ui.label(
                            RichText::new("Display power request failed").color(theme::STATUS_ERR),
                        );
                    }
                });
            }
        });
        ui.add_space(5.0);
        for offset in [0, 3] {
            let width = (ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
            ui.horizontal(|ui| {
                for index in offset..offset + 3 {
                    self.metric_card(ui, index, width);
                }
            });
        }

        ui.add_space(6.0);
        self.show_processes(ui);
        self.show_process_details(ui.ctx());
    }

    fn metric_card(&self, ui: &mut Ui, index: usize, width: f32) {
        let (label, color) = METRICS[index];
        let (value, detail) = metric_text(self.snapshot.as_ref(), index);
        let margin = 10.0;

        Frame::none()
            .fill(theme::CARD_BG)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .rounding(Rounding::same(theme::CARD_ROUNDING))
            .inner_margin(Margin::same(margin))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(width - 2.0 * (margin + 1.0));
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(RichText::new(label).size(12.0).strong().color(color));
                    ui.label(
                        RichText::new(value)
                            .size(24.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    self.draw_history(ui, index, color);
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail)
                                .size(11.0)
                                .color(theme::TEXT_SECONDARY),
                        )
                        .truncate(),
                    );
                });
            });
    }

    fn draw_history(&self, ui: &mut Ui, index: usize, color: Color32) {
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
        let painter = ui.painter_at(rect);
        let baseline = rect.bottom() - 1.0;
        let step = rect.width() / HISTORY_LENGTH as f32;
        let sample_max = self
            .history
            .iter()
            .filter_map(|sample| sample[index])
            .fold(1.0, f32::max);
        let ceiling = if matches!(index, 3 | 4) {
            sample_max
        } else {
            100.0
        };
        painter.hline(rect.x_range(), baseline, Stroke::new(1.0, theme::TRACK_BG));

        for (slot, sample) in (HISTORY_LENGTH - self.history.len()..).zip(&self.history) {
            if let Some(value) = sample[index] {
                let height = ((value / ceiling).clamp(0.0, 1.0) * (rect.height() - 2.0)).max(1.0);
                let x = rect.left() + (slot as f32 + 0.5) * step;
                painter.vline(
                    x,
                    baseline - height..=baseline,
                    Stroke::new(step.min(5.0), color),
                );
            }
        }
        response.on_hover_text(match index {
            3 => "Disk read and write combined · Last 30 samples",
            4 => "Network download and upload combined · Last 30 samples",
            _ => "Last 30 samples",
        });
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
                        .hint_text("Search name or PID")
                        .desired_width(176.0),
                );
            });
        });

        let widths = [(ui.available_width() - 281.0).max(120.0), 80.0, 104.0, 65.0];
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
                        Stroke::new(1.2, STATUS_ACCENT),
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

        let query = self.process_query.trim().to_lowercase();
        let mut processes: Vec<_> = sample
            .processes
            .iter()
            .filter(|process| {
                query.is_empty()
                    || process.name.to_lowercase().contains(&query)
                    || process.pid.to_string().contains(&query)
            })
            .collect();
        if processes.is_empty() {
            ui.label("No matching processes");
            return;
        }
        processes.sort_unstable_by(|left, right| {
            let order = match self.sort_column {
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
            let order = if self.descending {
                order.reverse()
            } else {
                order
            };
            order.then_with(|| left.pid.cmp(&right.pid))
        });

        ScrollArea::vertical()
            .id_salt("status_processes")
            .auto_shrink([false, false])
            .show_rows(ui, 24.0, processes.len(), |ui, range| {
                for process in &processes[range] {
                    let identity = (process.pid, process.started_at);
                    ui.push_id(identity, |ui| {
                        if process_row(ui, process, widths, self.selected_process == Some(identity))
                        {
                            self.selected_process = Some(identity);
                        }
                    });
                }
            });
    }

    fn show_process_details(&mut self, ctx: &Context) {
        let Some((pid, started_at)) = self.selected_process else {
            return;
        };
        let mut open = true;
        egui::Window::new("Process details")
            .resizable(false)
            .default_width(410.0)
            .open(&mut open)
            .show(ctx, |ui| {
                Frame::none()
                    .inner_margin(Margin::same(14.0))
                    .show(ui, |ui| {
                        if !self.processes_ready {
                            ui.label("Waiting for process data…");
                            return;
                        }
                        let processes = self
                            .snapshot
                            .as_ref()
                            .map(|sample| sample.processes.as_slice())
                            .unwrap_or_default();
                        let Some(process) = processes
                            .iter()
                            .find(|process| process.pid == pid && process.started_at == started_at)
                        else {
                            ui.label(format!("Process {pid} is no longer in the list."));
                            return;
                        };
                        ui.heading(&process.name);
                        ui.label(format!(
                            "PID {}  ·  CPU {}  ·  Memory {}",
                            process.pid,
                            percent(process.cpu_percent),
                            format_bytes(process.memory_bytes)
                        ));
                        ui.separator();
                        ui.label(RichText::new("Parent process").strong());
                        ui.label(parent_label(process, processes));
                        ui.label(RichText::new("Executable").strong());
                        if let Some(path) = &process.executable {
                            ui.add(
                                egui::Label::new(path.display().to_string())
                                    .wrap()
                                    .selectable(true),
                            );
                        } else {
                            ui.label("Unavailable");
                        }
                        if let Some(age) = process.started_at.and_then(process_age) {
                            ui.label(format!("Running for {age}"));
                        }
                    });
            });
        if !open {
            self.selected_process = None;
        }
    }

    fn toggle_keep_screen_on(&mut self) {
        if let Some(tray) = &self.tray {
            self.power_error = false;
            self.keep_screen_on = !self.keep_screen_on;
            tray.set_keep_screen_on(self.keep_screen_on);
        }
    }

    fn start_clean_screen(&mut self) {
        self.compact = None;
        self.clean_screen = Some(Instant::now());
    }

    pub fn render_auxiliary(&mut self, ctx: &Context) -> bool {
        self.render_clean_screen(ctx);
        let Some(builder) = self.compact.clone() else {
            return false;
        };
        let (close, expand, toggle) =
            ctx.show_viewport_immediate(compact_id(), builder, |ctx, class| {
                let mut close = ctx.input(|input| input.key_pressed(Key::Escape));
                let mut expand = false;
                let mut toggle = false;
                let content = |ui: &mut Ui| {
                    egui::Grid::new("compact_metrics")
                        .num_columns(2)
                        .spacing([16.0, 5.0])
                        .show(ui, |ui| {
                            for (index, (label, color)) in METRICS.into_iter().enumerate() {
                                let (mut value, detail) =
                                    metric_text(self.snapshot.as_ref(), index);
                                if let Some(sample) = &self.snapshot {
                                    value = match index {
                                        3 => format!(
                                            "Read {}   Write {}",
                                            rate(sample.disk_read_per_sec),
                                            rate(sample.disk_write_per_sec)
                                        ),
                                        4 => format!(
                                            "Down {}   Up {}",
                                            rate(sample.network_down_per_sec),
                                            rate(sample.network_up_per_sec)
                                        ),
                                        _ => value,
                                    };
                                }
                                ui.label(RichText::new(label).color(color));
                                ui.label(value).on_hover_text(detail);
                                ui.end_row();
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        toggle = ui
                            .selectable_label(self.keep_screen_on, "Keep Screen On")
                            .clicked();
                        expand = ui.button("Open Status").clicked();
                    });
                    if self.power_error {
                        ui.label(
                            RichText::new("Display power request failed").color(theme::STATUS_ERR),
                        );
                    }
                };
                if class == ViewportClass::Embedded {
                    let mut open = true;
                    egui::Window::new("Lumina Status")
                        .open(&mut open)
                        .show(ctx, content);
                    close |= !open;
                } else {
                    close |= ctx.input(|input| input.viewport().close_requested());
                    CentralPanel::default()
                        .frame(
                            Frame::none()
                                .fill(theme::BG_DARK)
                                .inner_margin(Margin::same(12.0)),
                        )
                        .show(ctx, content);
                }
                (close, expand, toggle)
            });

        if close || expand {
            self.compact = None;
            ctx.request_repaint();
        }
        if toggle {
            self.toggle_keep_screen_on();
        }
        if expand {
            focus_main_window(ctx);
        }
        expand
    }

    fn render_clean_screen(&mut self, ctx: &Context) {
        let Some(start) = self.clean_screen else {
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
                ctx.set_cursor_icon(egui::CursorIcon::None);
                CentralPanel::default()
                    .frame(Frame::none().fill(Color32::BLACK))
                    .show(ctx, |ui| {
                        let hint_duration = Duration::from_secs(3);
                        if start.elapsed() < hint_duration {
                            ui.centered_and_justified(|ui| {
                                ui.label(
                                    RichText::new("Press Esc to exit Clean Screen")
                                        .color(Color32::GRAY),
                                );
                            });
                            ctx.request_repaint_after(
                                hint_duration.saturating_sub(start.elapsed()),
                            );
                        }
                    });
                ctx.input(|input| {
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

fn process_row(ui: &mut Ui, process: &ProcessStats, widths: [f32; 4], selected: bool) -> bool {
    let gap = ui.spacing().item_spacing.x;
    let width = widths.iter().sum::<f32>() + 3.0 * gap;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::click());
    response.widget_info(|| {
        WidgetInfo::selected(
            WidgetType::SelectableLabel,
            true,
            selected,
            format!("{}, PID {}", process.name, process.pid),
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

    let values = [
        process.name.clone(),
        percent(process.cpu_percent),
        format_bytes(process.memory_bytes),
        process.pid.to_string(),
    ];
    let mut left = rect.left();
    for (index, (value, width)) in values.into_iter().zip(widths).enumerate() {
        let galley = egui::WidgetText::from(value).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            width - 16.0,
            egui::TextStyle::Body,
        );
        let size = galley.size();
        let x = if index == 0 {
            left + 10.0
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

    response.on_hover_text(&process.name).clicked()
}

#[cfg(windows)]
fn compact_position(ctx: &Context, [x, y]: [i32; 2]) -> Option<Pos2> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }

    let scale = ctx.pixels_per_point();
    let work = info.rcWork;
    let left = work.left as f32 / scale;
    let right = work.right as f32 / scale;
    let top = work.top as f32 / scale;
    let bottom = work.bottom as f32 / scale;
    let width = COMPACT_SIZE[0] + 16.0;
    let height = COMPACT_SIZE[1] + 40.0;
    let centered_x = x as f32 / scale - width / 2.0;
    let above = y as f32 / scale - height - 8.0;
    let preferred_y = if above >= top {
        above
    } else {
        y as f32 / scale + 8.0
    };
    Some(Pos2::new(
        centered_x.clamp(left, (right - width).max(left)),
        preferred_y.clamp(top, (bottom - height).max(top)),
    ))
}

#[cfg(not(windows))]
fn compact_position(_: &Context, _: [i32; 2]) -> Option<Pos2> {
    None
}

fn focus_main_window(ctx: &Context) {
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
}

fn memory_percent(sample: &StatusSnapshot) -> Option<f32> {
    let total = sample.memory_total.filter(|total| *total > 0)?;
    Some(100.0 * sample.memory_used? as f32 / total as f32)
}

fn combined_rate(first: Option<u64>, second: Option<u64>) -> Option<f32> {
    Some(first?.saturating_add(second?) as f32)
}

fn percent(value: Option<f32>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1}%"))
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
            format!("Read  ·  Write {}", rate(sample.disk_write_per_sec)),
        ),
        4 => (
            rate(sample.network_down_per_sec),
            format!("Download  ·  Upload {}", rate(sample.network_up_per_sec)),
        ),
        _ => match &sample.battery {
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

fn parent_label(process: &ProcessStats, processes: &[ProcessStats]) -> String {
    let Some(pid) = process.parent_pid else {
        return "Unavailable".into();
    };
    let parent = processes.iter().find(|parent| {
        parent.pid == pid
            && match (parent.started_at, process.started_at) {
                (Some(parent), Some(child)) => parent <= child,
                _ => false,
            }
    });
    parent.map_or_else(
        || format!("PID {pid} · details unavailable"),
        |parent| format!("{} (PID {pid})", parent.name),
    )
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
