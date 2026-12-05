use std::sync::mpsc::{self, Receiver, TryRecvError};

use egui::{
    Align, Align2, Color32, Context, Frame, Id, Key, Layout, Margin, Order, RichText, ScrollArea,
    Sense, Stroke, Ui, Vec2,
};

use crate::backend::apps::IconSource;
use crate::backend::process_inspection::{self as backend, ProcessDetails, StopMode, StopReview};
use crate::backend::status::ProcessStats;
use crate::types::format_bytes;

use super::{percent, process_age, theme};

#[derive(Clone, Copy)]
pub(super) enum ProcessAction {
    Inspect,
    WhyRunning,
    Pin,
    Explorer,
    CopyName,
    CopyPid,
    Stop(StopMode),
}

pub(super) fn menu(ui: &mut Ui, process: &ProcessStats, pinned: bool) -> Option<ProcessAction> {
    let mut action = None;
    let mut item = |ui: &mut Ui, label: &str, enabled, value| {
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            action = Some(value);
            ui.close_menu();
        }
    };
    item(ui, "Inspect process", true, ProcessAction::Inspect);
    item(
        ui,
        if pinned { "Unpin row" } else { "Pin row" },
        process.started_at.is_some(),
        ProcessAction::Pin,
    );
    item(ui, "Why is this running?", true, ProcessAction::WhyRunning);
    ui.separator();
    item(
        ui,
        "Show in File Explorer",
        process.executable.is_some(),
        ProcessAction::Explorer,
    );
    item(ui, "Copy process name", true, ProcessAction::CopyName);
    item(ui, "Copy PID", true, ProcessAction::CopyPid);
    ui.separator();
    let allowed = backend::can_stop(process);
    item(
        ui,
        StopMode::Close.label(),
        allowed,
        ProcessAction::Stop(StopMode::Close),
    );
    item(
        ui,
        StopMode::Force.label(),
        allowed,
        ProcessAction::Stop(StopMode::Force),
    );
    action
}

struct Inspection {
    process: ProcessStats,
    why: bool,
    task: Option<Receiver<Result<ProcessDetails, String>>>,
    result: Option<Result<ProcessDetails, String>>,
}

enum StopResult {
    Review(StopReview),
    Finished(String),
}

struct StopJob {
    task: Receiver<Result<StopResult, String>>,
    requested: bool,
}

#[derive(Default)]
pub(super) struct ProcessInspector {
    inspection: Option<Inspection>,
    stop_job: Option<StopJob>,
    review: Option<StopReview>,
    pub(super) notice: Option<(String, Color32)>,
}

impl ProcessInspector {
    pub(super) fn open(&mut self, ctx: &Context, process: ProcessStats, why: bool) {
        self.notice = None;
        let sample = process.clone();
        self.inspection = Some(Inspection {
            process,
            why,
            task: Some(background(ctx, move || backend::inspect(&sample))),
            result: None,
        });
    }

    pub(super) fn selected(&self) -> Option<backend::ProcessKey> {
        self.inspection
            .as_ref()
            .map(|entry| backend::key(&entry.process))
    }

    pub(super) fn modal_open(&self) -> bool {
        self.inspection.is_some() || self.stop_job.is_some() || self.review.is_some()
    }

    pub(super) fn handle(&mut self, ctx: &Context, process: ProcessStats, action: ProcessAction) {
        match action {
            ProcessAction::Inspect | ProcessAction::WhyRunning => {
                self.open(ctx, process, matches!(action, ProcessAction::WhyRunning));
            }
            ProcessAction::Explorer => {
                if let Some(path) = process.executable {
                    if let Err(error) = crate::cleaner::open_in_explorer(&path) {
                        self.notice = Some((error.to_string(), theme::STATUS_ERR));
                    }
                }
            }
            ProcessAction::CopyName => ctx.copy_text(process.name),
            ProcessAction::CopyPid => ctx.copy_text(process.pid.to_string()),
            ProcessAction::Stop(mode) => {
                if self.stop_job.is_none() && self.review.is_none() {
                    self.notice = None;
                    self.stop_job = Some(StopJob {
                        requested: false,
                        task: background(ctx, move || {
                            backend::prepare_stop(&process, mode).map(StopResult::Review)
                        }),
                    });
                }
            }
            ProcessAction::Pin => {}
        }
    }

    fn poll(&mut self) {
        if let Some(entry) = &mut self.inspection {
            if let Some(task) = &entry.task {
                let result = match task.try_recv() {
                    Ok(result) => Some(result),
                    Err(TryRecvError::Disconnected) => {
                        Some(Err("Process inspection stopped unexpectedly.".into()))
                    }
                    Err(TryRecvError::Empty) => None,
                };
                if let Some(result) = result {
                    entry.task = None;
                    entry.result = Some(result);
                }
            }
        }
        if let Some(job) = &self.stop_job {
            let result = match job.task.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Disconnected) => {
                    Err("The process action stopped unexpectedly.".into())
                }
                Err(TryRecvError::Empty) => return,
            };
            self.stop_job = None;
            match result {
                Ok(StopResult::Review(review)) => self.review = Some(review),
                Ok(StopResult::Finished(message)) => {
                    self.notice = Some((message, theme::STATUS_OK))
                }
                Err(message) => self.notice = Some((message, theme::STATUS_ERR)),
            }
        }
    }

    pub(super) fn show(&mut self, ctx: &Context, processes: Option<&[ProcessStats]>) {
        self.poll();
        if !self.modal_open() {
            return;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            match &self.stop_job {
                Some(job) if !job.requested => self.stop_job = None,
                Some(_) => {}
                None if self.review.is_some() => self.review = None,
                None => self.inspection = None,
            }
            if !self.modal_open() {
                return;
            }
        }

        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("status_process_scrim"))
            .order(Order::Middle)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(155));
            });

        if self.review.is_some() || self.stop_job.is_some() {
            self.show_stop(ctx);
        } else {
            self.show_inspection(ctx, processes);
        }
    }

    fn show_stop(&mut self, ctx: &Context) {
        let width = (ctx.screen_rect().width() - 52.0).clamp(240.0, 405.0);
        let mut accept = false;
        let mut cancel = false;
        dialog(ctx, "Confirm process action", width, |ui| {
            if let Some(review) = &self.review {
                ui.heading(format!("{}?", review.mode.label()));
                ui.label(RichText::new(format!("{} · PID {}", review.name, review.pid)).strong());
                ui.add_space(4.0);
                ui.label(match review.mode {
                    StopMode::Close => "Windows will send a close request to this process’s visible windows. The application can prompt you to save changes.",
                    StopMode::Force => "Windows will end this process immediately. Unsaved work may be lost.",
                });
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    accept = ui
                        .add(
                            egui::Button::new(RichText::new(review.mode.label()).color(
                                if review.mode == StopMode::Force {
                                    theme::STATUS_ERR
                                } else {
                                    theme::AUDIO_ACCENT_LIGHT
                                },
                            ))
                            .fill(theme::CONTROL_BG),
                        )
                        .clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            } else if let Some(job) = &self.stop_job {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if job.requested {
                        "Waiting for Windows…"
                    } else {
                        "Checking process identity…"
                    });
                });
                if !job.requested {
                    cancel = ui.button("Cancel").clicked();
                }
            }
        });
        if cancel {
            self.review = None;
            self.stop_job = None;
        } else if accept {
            if let Some(review) = self.review.take() {
                self.stop_job = Some(StopJob {
                    requested: true,
                    task: background(ctx, move || backend::stop(review).map(StopResult::Finished)),
                });
            }
        }
    }

    fn show_inspection(&mut self, ctx: &Context, processes: Option<&[ProcessStats]>) {
        let Some(entry) = self.inspection.as_ref() else {
            return;
        };
        let width = (ctx.screen_rect().width() - 60.0).clamp(250.0, 620.0);
        let body_height = (ctx.screen_rect().height() - 193.0).clamp(145.0, 510.0);
        let rows = processes.unwrap_or_default();
        let live = rows
            .iter()
            .find(|row| backend::key(row) == backend::key(&entry.process));
        let process = live.unwrap_or(&entry.process);
        let ended = processes.is_some() && live.is_none();
        let details = entry
            .result
            .as_ref()
            .and_then(|result| result.as_ref().ok());
        let chain = parent_chain(process, rows);
        let group = related(process, rows);
        let mut close = false;
        let mut action = None;
        dialog(ctx, "Process Inspector", width, |ui| {
            ui.horizontal(|ui| {
                let icon = process
                    .executable
                    .as_ref()
                    .map(|path| IconSource::File(path.clone(), 0));
                super::super::app_icons::show(ui, 36.0, &process.name, icon.as_ref());
                let title_width = (ui.available_width() - 57.0).max(44.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(title_width, 40.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(
                            egui::Label::new(
                                RichText::new(&process.name)
                                    .size(19.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                        ui.label(
                            RichText::new(format!(
                                "PID {}  ·  CPU {}  ·  Memory {}",
                                process.pid,
                                percent(process.cpu_percent),
                                format_bytes(process.memory_bytes)
                            ))
                            .size(11.5)
                            .color(theme::TEXT_SECONDARY),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = ui
                        .button("Close")
                        .on_hover_text("Close Process Inspector (Esc)")
                        .clicked();
                });
            });
            ui.separator();
            ScrollArea::vertical().id_salt(("process-inspector-body", backend::key(process)))
                .auto_shrink([false, true]).max_height(body_height)
                .show(ui, |ui| {
                    if ended { ui.colored_label(theme::TEXT_SECONDARY, "This process is no longer running."); }
                    if let Some((notice, color)) = &self.notice { ui.colored_label(*color, notice); }
                    let parent = chain.get(chain.len().saturating_sub(2)).filter(|_| chain.len() > 1);
                    if entry.why {
                        ui.label(RichText::new("Why is this running?").strong());
                        ui.label(match parent {
                            Some(parent) => format!("Windows recorded {} (PID {}) as the process that launched {}.", parent.name, parent.pid, process.name),
                            None => "A matching parent process is unavailable. The executable and command line can help identify how it was launched.".into(),
                        });
                        ui.add_space(6.0);
                    }
                    ui.label(RichText::new("Parent chain").size(11.5).strong().color(theme::TEXT_SECONDARY));
                    if chain.len() > 1 {
                        ui.label(chain.iter().map(|row| format!("{} ({})", row.name, row.pid)).collect::<Vec<_>>().join("  ›  "));
                    } else if let Some(pid) = process.parent_pid {
                        ui.label(format!("Parent PID {pid} · details unavailable"));
                    } else {
                        ui.label("Unavailable");
                    }
                    ui.add_space(7.0);
                    ui.columns(3, |cols| {
                        fact(&mut cols[0], "Threads", count(details.and_then(|details| details.threads)));
                        fact(&mut cols[1], "Handles", count(details.and_then(|details| details.handles)));
                        fact(&mut cols[2], "Running for", process.started_at.and_then(process_age).unwrap_or_else(|| "—".into()));
                    });
                    ui.add_space(6.0);
                    fact(ui, "I/O", details.and_then(|details| details.io)
                        .map_or_else(|| "—".into(), |(read, write)| format!("Read {}  ·  Write {}", format_bytes(read), format_bytes(write))));
                    ui.add_space(5.0);
                    show_endpoints(ui, details);

                    ui.separator();
                    detail_text(ui, "Executable", process.executable.as_ref().map(|path| path.to_string_lossy()).as_deref(), Some("Copy path"));
                    detail_text(ui, "Command line", details.and_then(|details| details.command.as_deref()), None);
                    if let Some(Err(error)) = &entry.result {
                        ui.label(RichText::new(error).size(11.0).color(theme::TEXT_SECONDARY));
                    } else if entry.task.is_some() {
                        ui.horizontal(|ui| { ui.spinner(); ui.small("Reading process details…"); });
                    }
                    if group.len() > 1 {
                        show_group(ui, &group);
                    }
                });
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui.button("Copy summary").clicked() {
                    ctx.copy_text(summary(process, &chain, details, &group));
                }
                if ui
                    .add_enabled(
                        process.executable.is_some(),
                        egui::Button::new("Show in File Explorer"),
                    )
                    .clicked()
                {
                    action = Some(ProcessAction::Explorer);
                }
                let allowed = !ended && backend::can_stop(process);
                if ui
                    .add_enabled(allowed, egui::Button::new(StopMode::Close.label()))
                    .clicked()
                {
                    action = Some(ProcessAction::Stop(StopMode::Close));
                }
                if ui
                    .add_enabled(
                        allowed,
                        egui::Button::new(
                            RichText::new(StopMode::Force.label()).color(theme::STATUS_ERR),
                        ),
                    )
                    .clicked()
                {
                    action = Some(ProcessAction::Stop(StopMode::Force));
                }
            });
        });
        if close {
            self.inspection = None;
        } else if let Some(action) = action {
            self.handle(ctx, process.clone(), action);
        }
    }
}

fn dialog(ctx: &Context, title: &str, width: f32, content: impl FnOnce(&mut Ui)) {
    egui::Window::new(title)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .default_width(width)
        .max_width(width)
        .frame(
            Frame::none()
                .fill(theme::CARD_BG)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(13.0)
                .inner_margin(Margin::same(16.0)),
        )
        .show(ctx, |ui| {
            ui.set_width(width);
            content(ui);
        });
}

fn background<T: Send + 'static>(
    ctx: &Context,
    work: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (send, receive) = mpsc::channel();
    let ctx = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("process-inspect".into())
        .spawn(move || {
            let _ = send.send(work());
            ctx.request_repaint();
        });
    receive
}

fn parent_chain<'a>(process: &'a ProcessStats, rows: &'a [ProcessStats]) -> Vec<&'a ProcessStats> {
    let mut chain = vec![process];
    let mut current = process;
    for _ in 0..7 {
        let Some(parent_pid) = current.parent_pid else {
            break;
        };
        if chain.iter().any(|row| row.pid == parent_pid) {
            break;
        }
        let Some(parent) = rows.iter().find(|parent| {
            parent.pid == parent_pid
                && parent
                    .started_at
                    .zip(current.started_at)
                    .is_some_and(|(start, child)| start <= child)
        }) else {
            break;
        };
        chain.push(parent);
        current = parent;
    }
    chain.reverse();
    chain
}

fn related<'a>(process: &'a ProcessStats, rows: &'a [ProcessStats]) -> Vec<&'a ProcessStats> {
    let mut list = vec![process];
    if let Some(exe) = &process.executable {
        list.extend(rows.iter().filter(|row| {
            backend::key(row) != backend::key(process)
                && row
                    .executable
                    .as_ref()
                    .is_some_and(|path| path.as_os_str().eq_ignore_ascii_case(exe.as_os_str()))
        }));
    }
    if list.len() > 1 {
        list.sort_unstable_by(|a, b| {
            b.memory_bytes
                .cmp(&a.memory_bytes)
                .then_with(|| a.pid.cmp(&b.pid))
        });
    }
    list
}

fn count(value: Option<u32>) -> String {
    value.map_or_else(|| "—".into(), |value| value.to_string())
}

fn fact(ui: &mut Ui, label: &str, value: String) {
    ui.label(RichText::new(label).size(11.0).color(theme::TEXT_SECONDARY));
    ui.label(RichText::new(value).size(12.0).color(theme::TEXT_PRIMARY));
}

fn detail_text(ui: &mut Ui, name: &str, value: Option<&str>, copy_label: Option<&str>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(name).size(11.0).color(theme::TEXT_SECONDARY));
        if let Some((value, label)) = value.zip(copy_label) {
            if ui.small_button(label).clicked() {
                ui.ctx().copy_text(value.to_owned());
            }
        }
    });
    ui.add(
        egui::Label::new(
            RichText::new(value.unwrap_or("Unavailable"))
                .monospace()
                .size(11.5),
        )
        .wrap()
        .selectable(true),
    );
    ui.add_space(5.0);
}

fn show_endpoints(ui: &mut Ui, details: Option<&ProcessDetails>) {
    ui.label(
        RichText::new("Listening TCP and bound UDP")
            .size(11.0)
            .color(theme::TEXT_SECONDARY),
    );
    let Some(endpoints) = details.and_then(|details| details.endpoints.as_ref()) else {
        ui.label("—");
        return;
    };
    if endpoints.is_empty() {
        ui.label("No endpoints reported");
    } else {
        let visible = endpoints
            .iter()
            .take(8)
            .map(|endpoint| format!("{} {}", endpoint.protocol.label(), endpoint.address))
            .collect::<Vec<_>>();
        ui.label(visible.join("  ·  "));
        if endpoints.len() > visible.len() {
            ui.collapsing(
                format!("{} more endpoints", endpoints.len() - visible.len()),
                |ui| {
                    for endpoint in &endpoints[visible.len()..] {
                        ui.label(format!(
                            "{} {}",
                            endpoint.protocol.label(),
                            endpoint.address
                        ));
                    }
                },
            );
        }
        if endpoints
            .iter()
            .any(|endpoint| !endpoint.address.ip().is_loopback())
        {
            ui.label(
                RichText::new("One or more endpoints are bound beyond loopback.")
                    .size(11.0)
                    .color(theme::ACCENT_LIGHT),
            );
        }
    }
    if details.is_some_and(|details| details.endpoints_partial) {
        ui.small("Some endpoint tables were unavailable.");
    }
}

fn show_group(ui: &mut Ui, rows: &[&ProcessStats]) {
    ui.separator();
    let memory = rows
        .iter()
        .fold(0u64, |sum, row| sum.saturating_add(row.memory_bytes));
    let cpu = rows
        .iter()
        .filter_map(|row| row.cpu_percent)
        .reduce(|a, b| a + b);
    ui.label(RichText::new("Related processes").strong());
    ui.small(format!(
        "{} with the same executable · CPU {} · Memory {}",
        rows.len(),
        percent(cpu),
        format_bytes(memory)
    ));
    egui::Grid::new("inspected_related_processes")
        .num_columns(4)
        .striped(true)
        .spacing([15.0, 4.0])
        .show(ui, |ui| {
            for label in ["Process", "PID", "CPU", "Memory"] {
                ui.strong(label);
            }
            ui.end_row();
            for row in rows.iter().take(6) {
                ui.add(egui::Label::new(&row.name).truncate())
                    .on_hover_text(&row.name);
                ui.label(row.pid.to_string());
                ui.label(percent(row.cpu_percent));
                ui.label(format_bytes(row.memory_bytes));
                ui.end_row();
            }
        });
    if rows.len() > 6 {
        ui.collapsing(format!("{} more processes", rows.len() - 6), |ui| {
            for row in &rows[6..] {
                ui.label(format!(
                    "{}  ·  PID {}  ·  {}  ·  {}",
                    row.name,
                    row.pid,
                    percent(row.cpu_percent),
                    format_bytes(row.memory_bytes)
                ));
            }
        });
    }
}

fn summary(
    process: &ProcessStats,
    chain: &[&ProcessStats],
    details: Option<&ProcessDetails>,
    group: &[&ProcessStats],
) -> String {
    let mut lines = vec![
        format!("{} (PID {})", process.name, process.pid),
        format!(
            "CPU {} · Memory {}",
            percent(process.cpu_percent),
            format_bytes(process.memory_bytes)
        ),
    ];
    if let Some(path) = &process.executable {
        lines.push(format!("Executable: {}", path.display()));
    }
    if chain.len() > 1 {
        lines.push(format!(
            "Parent chain: {}",
            chain
                .iter()
                .map(|p| format!("{} ({})", p.name, p.pid))
                .collect::<Vec<_>>()
                .join(" > ")
        ));
    }
    if let Some(details) = details {
        lines.push(format!(
            "Threads: {} · Handles: {}",
            count(details.threads),
            count(details.handles)
        ));
        if let Some((read, write)) = details.io {
            lines.push(format!(
                "Read {} · Write {}",
                format_bytes(read),
                format_bytes(write)
            ));
        }
        if let Some(endpoints) = &details.endpoints {
            lines.extend(
                endpoints
                    .iter()
                    .map(|endpoint| format!("{} {}", endpoint.protocol.label(), endpoint.address)),
            );
        }
    }
    if group.len() > 1 {
        lines.push(format!(
            "Related processes with the same executable: {}",
            group.len()
        ));
    }
    lines.join("\n")
}
