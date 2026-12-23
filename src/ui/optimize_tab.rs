use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use egui::{Align, Context, Frame, Layout, Margin, RichText, Rounding, ScrollArea, Stroke, Ui, Vec2};

use crate::backend::optimize::{
    self, DetailedOperationResult, OptimizePlan, OptimizePreview, OptimizeRequest, Outcome,
    StepProgress, SystemDiagnostics, IMAGE_CHECK_INTERVAL_DAYS, RETRIM_INTERVAL_DAYS,
};
use crate::cleaner;
use crate::types::format_bytes;

use super::theme::{self, ActionStyle};

enum WorkerEvent {
    Preview(Result<OptimizePreview, String>, SystemDiagnostics),
    Progress(StepProgress),
    Report(DetailedOperationResult),
    Finished(SystemDiagnostics),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunKind {
    Quick,
    Custom,
}

struct Run {
    kind: RunKind,
    started: Instant,
    elapsed: Option<Duration>,
    progress: StepProgress,
    cancel: Arc<AtomicBool>,
    cancelled: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum QuickAction {
    Run,
    ToggleCustom,
    RefreshDiagnostics,
}

#[derive(Default)]
pub struct OptimizeTab {
    storage: Option<crate::backend::local_storage::LocalStorage>,
    is_elevated: bool,
    mercury: Option<Option<egui::TextureHandle>>,
    custom_open: bool,
    diagnostics: Option<SystemDiagnostics>,
    diag_rx: Option<Receiver<SystemDiagnostics>>,
    preview: Option<OptimizePreview>,
    worker: Option<Receiver<WorkerEvent>>,
    run: Option<Run>,
    restart_shell: bool,
    refresh_icons: bool,
    flush_dns: bool,
    trim_memory: bool,
    flush_arp_cache: bool,
    selected_startup: BTreeSet<usize>,
    retrim: bool,
    check_image: bool,
    pending_request: Option<OptimizeRequest>,
    results: Vec<DetailedOperationResult>,
    error: Option<String>,
    notice: Option<String>,
}

impl OptimizeTab {
    pub(super) fn new(storage: Option<crate::backend::local_storage::LocalStorage>) -> Self {
        Self {
            storage,
            is_elevated: cleaner::is_elevated(),
            ..Self::default()
        }
    }

    fn ensure_diagnostics_loaded(&mut self, ctx: &Context) {
        if self.diagnostics.is_some() || self.diag_rx.is_some() {
            return;
        }
        self.refresh_diagnostics(ctx);
    }

    fn refresh_diagnostics(&mut self, ctx: &Context) {
        if self.diag_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if thread::Builder::new()
            .name("optimize-diag".into())
            .spawn(move || {
                let _ = tx.send(optimize::diagnose());
                ctx.request_repaint();
            })
            .is_ok()
        {
            self.diag_rx = Some(rx);
        }
    }

    pub fn refresh(&mut self, ctx: &Context) {
        if self.worker.is_some() || self.pending_request.is_some() {
            return;
        }
        self.custom_open = true;
        self.preview = None;
        self.selected_startup.clear();
        self.retrim = false;
        self.check_image = false;
        self.error = None;
        self.notice = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("optimize-preview".into())
            .spawn(move || {
                let diag = optimize::diagnose();
                let preview = optimize::preview();
                let _ = tx.send(WorkerEvent::Preview(preview, diag));
                ctx.request_repaint();
            })
        {
            self.error = Some(format!("Could not start preview. {error}"));
        } else {
            self.worker = Some(rx);
        }
    }

    fn apply(&mut self, ctx: &Context, request: OptimizeRequest, kind: RunKind) {
        if !self.can_act() || request.is_empty() {
            return;
        }
        let total_steps = request.step_count().max(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("optimize-work".into())
            .spawn(move || {
                optimize::execute_request(
                    request,
                    Some(&worker_cancel),
                    |progress| {
                        let _ = tx.send(WorkerEvent::Progress(progress));
                        ctx.request_repaint();
                    },
                    |detailed| {
                        if detailed.result.outcome == Outcome::Completed {
                            crate::backend::activity::OPTIMIZATIONS
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        let _ = tx.send(WorkerEvent::Report(detailed));
                        ctx.request_repaint();
                    },
                );
                let after_diag = optimize::diagnose();
                let _ = tx.send(WorkerEvent::Finished(after_diag));
                ctx.request_repaint();
            })
        {
            self.error = Some(format!("Could not start Optimize. {error}"));
        } else {
            self.error = None;
            self.notice = None;
            self.results.clear();
            self.worker = Some(rx);
            self.run = Some(Run {
                kind,
                started: Instant::now(),
                elapsed: None,
                progress: StepProgress {
                    step_index: 1,
                    total_steps,
                    label: "Starting Optimize",
                },
                cancel,
                cancelled: false,
            });
        }
    }

    fn can_act(&self) -> bool {
        self.worker.is_none() && self.pending_request.is_none()
    }

    pub(super) fn poll(&mut self, ctx: &Context) {
        if let Some(rx) = &self.diag_rx {
            match rx.try_recv() {
                Ok(diag) => {
                    self.diagnostics = Some(diag);
                    self.diag_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.diag_rx = None;
                }
            }
        }

        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(WorkerEvent::Report(detailed)) => {
                    if let Some(store) = &self.storage {
                        let result_status = match detailed.result.outcome {
                            Outcome::Completed => "Completed",
                            Outcome::Skipped => "Skipped",
                            Outcome::Failed => "Failed",
                        };
                        let detail = match detailed.reclaimed_bytes.filter(|&b| b > 0) {
                            Some(bytes) => {
                                format!("{result_status} · {} reclaimed", format_bytes(bytes))
                            }
                            None => result_status.to_owned(),
                        };
                        store.record(
                            crate::backend::local_storage::Kind::Operation,
                            format!("Optimize · {}", detailed.result.label),
                            None,
                            detail,
                        );
                    }
                    self.results.push(detailed);
                }
                Ok(WorkerEvent::Progress(progress)) => {
                    if let Some(run) = &mut self.run {
                        run.progress = progress;
                    }
                }
                Ok(WorkerEvent::Preview(preview, diag)) => {
                    self.diagnostics = Some(diag);
                    match preview {
                        Ok(preview) => {
                            self.is_elevated = preview.elevated;
                            self.preview = Some(preview);
                        }
                        Err(error) => self.error = Some(error),
                    }
                    self.worker = None;
                }
                Ok(WorkerEvent::Finished(after_diag)) => {
                    self.worker = None;
                    self.diagnostics = Some(after_diag);
                    if let Some(run) = &mut self.run {
                        run.elapsed = Some(run.started.elapsed());
                        run.cancelled = run.cancel.load(Ordering::Relaxed);
                        if run.kind == RunKind::Custom {
                            self.restart_shell = false;
                            self.refresh_icons = false;
                            self.flush_dns = false;
                            self.trim_memory = false;
                            self.flush_arp_cache = false;
                            self.refresh(ctx);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    if let Some(run) = self.run.as_mut().filter(|run| run.elapsed.is_none()) {
                        run.elapsed = Some(run.started.elapsed());
                    }
                    self.error =
                        Some("The Optimize worker closed before returning a result.".into());
                }
            }
        }

        if self.run.as_ref().is_some_and(|r| r.elapsed.is_none()) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn quick_card(&mut self, ui: &mut Ui) -> Option<QuickAction> {
        let ready = self.can_act();
        let texture = self
            .mercury
            .get_or_insert_with(|| {
                image::load_from_memory(include_bytes!("assets/mercury.png"))
                    .ok()
                    .map(|img| {
                        let bitmap = img.to_rgba8();
                        ui.ctx().load_texture(
                            "Mercury",
                            egui::ColorImage::from_rgba_unmultiplied(
                                [bitmap.width() as usize, bitmap.height() as usize],
                                bitmap.as_raw(),
                            ),
                            egui::TextureOptions::LINEAR,
                        )
                    })
            })
            .clone();
        let mut action = None;
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
            .rounding(theme::CARD_ROUNDING)
            .inner_margin(Margin::same(14.0))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    let size = if ui.available_width() >= 560.0 {
                        58.0
                    } else {
                        44.0
                    };
                    if let Some(texture) = &texture {
                        ui.add(egui::Image::new((texture.id(), Vec2::splat(size))));
                    }
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width().max(80.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Quick Optimize")
                                    .strong()
                                    .size(20.0)
                                    .color(theme::TEXT_PRIMARY),
                            );
                            theme::draw_pill_badge(
                                ui,
                                "Safe · 1-Click",
                                theme::CLEANER_SOFT_BG,
                                theme::CLEANER_BORDER,
                                theme::CLEANER_ACCENT_LIGHT,
                            );
                            if self.is_elevated {
                                theme::draw_pill_badge(
                                    ui,
                                    "Admin",
                                    theme::AUDIO_SOFT_BG,
                                    theme::AUDIO_BORDER,
                                    theme::AUDIO_ACCENT_LIGHT,
                                );
                            }
                        });
                        ui.label(
                            RichText::new(
                                "Refresh Windows icons, flush the local DNS cache, and safely trim idle app memory.",
                            )
                            .size(12.0)
                            .color(theme::TEXT_SECONDARY),
                        );
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            for tag in ["Icon cache", "Native DNS flush", "Idle RAM trim"] {
                                theme::draw_pill_badge(
                                    ui,
                                    tag,
                                    theme::CONTROL_BG,
                                    theme::BORDER,
                                    theme::TEXT_SECONDARY,
                                );
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if theme::action_button(
                                ui,
                                "Optimize now",
                                Vec2::new(128.0, 30.0),
                                ActionStyle::EmeraldSolid,
                                ready,
                            )
                            .on_hover_text(
                                "Run all safe Quick Optimize steps in one click (no apps closed)",
                            )
                            .clicked()
                            {
                                action = Some(QuickAction::Run);
                            }
                            let label = if self.custom_open {
                                "Hide custom actions"
                            } else {
                                "Customize…"
                            };
                            if theme::action_button(
                                ui,
                                label,
                                Vec2::new(134.0, 30.0),
                                ActionStyle::Neutral,
                                ready,
                            )
                            .clicked()
                            {
                                action = Some(QuickAction::ToggleCustom);
                            }
                            if theme::action_button(
                                ui,
                                "Refresh",
                                Vec2::new(72.0, 30.0),
                                ActionStyle::Neutral,
                                ready && self.diag_rx.is_none(),
                            )
                            .on_hover_text("Refresh live system diagnostics")
                            .clicked()
                            {
                                action = Some(QuickAction::RefreshDiagnostics);
                            }
                        });

                        if let Some(run) = self.run.as_ref().filter(|run| run.elapsed.is_none()) {
                            ui.add_space(8.0);
                            let stopping = run.cancel.load(Ordering::Relaxed);
                            let elapsed_s = run.started.elapsed().as_secs_f32();
                            let completed = self.results.len();
                            let total = run.progress.total_steps.max(1);
                            let frac = ((completed as f32 / total as f32)
                                .max(run.progress.fraction()))
                            .clamp(0.05, 1.0);
                            Frame::none()
                                .fill(theme::CARD_BG)
                                .stroke(Stroke::new(1.0_f32, theme::AUDIO_BORDER))
                                .rounding(Rounding::same(8.0))
                                .inner_margin(Margin::symmetric(10.0, 7.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        let step_text = if stopping {
                                            "Stopping after current step…".to_owned()
                                        } else {
                                            format!(
                                                "Step {}/{} · {}",
                                                run.progress.step_index.min(total),
                                                total,
                                                run.progress.label
                                            )
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(step_text)
                                                    .size(11.5)
                                                    .strong()
                                                    .color(theme::AUDIO_ACCENT_LIGHT),
                                            )
                                            .truncate(),
                                        );
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if theme::action_button(
                                                    ui,
                                                    if stopping { "Stopping" } else { "Cancel" },
                                                    Vec2::new(66.0, 22.0),
                                                    ActionStyle::AmberSubtle,
                                                    !stopping,
                                                )
                                                .clicked()
                                                {
                                                    run.cancel.store(true, Ordering::Relaxed);
                                                }
                                                ui.label(
                                                    RichText::new(format!("{elapsed_s:.1}s"))
                                                        .size(10.5)
                                                        .color(theme::TEXT_MUTED),
                                                );
                                            },
                                        );
                                    });
                                    ui.add_space(4.0);
                                    ui.add(
                                        egui::ProgressBar::new(frac)
                                            .desired_height(5.0)
                                            .fill(theme::CLEANER_ACCENT)
                                            .animate(true),
                                    );
                                });
                        }
                    });
                });
            });
        action
    }

    fn render_diagnostics_strip(&self, ui: &mut Ui) {
        let Some(diag) = &self.diagnostics else {
            return;
        };
        let avail_w = ui.available_width();
        let cols = if avail_w >= 640.0 { 3 } else { 1 };

        let render_mem = |ui: &mut Ui| {
            let pct = if diag.memory_percent.is_finite() {
                diag.memory_percent.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let bar_col = if pct >= 88.0 {
                theme::STATUS_ERR
            } else if pct >= 75.0 {
                theme::ACCENT_LIGHT
            } else {
                theme::CLEANER_ACCENT_LIGHT
            };
            diag_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Memory")
                            .size(11.0)
                            .strong()
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format!("{pct:.0}%")).size(12.0).strong().color(bar_col));
                    });
                });
                ui.add(
                    egui::ProgressBar::new((pct / 100.0).clamp(0.0, 1.0))
                        .desired_height(4.0)
                        .fill(bar_col),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "{} free · {} / {}",
                            format_bytes(diag.memory_available_bytes),
                            format_bytes(diag.memory_used_bytes),
                            format_bytes(diag.memory_total_bytes),
                        ))
                        .size(10.5)
                        .color(theme::TEXT_MUTED),
                    )
                    .truncate(),
                );
            });
        };

        let render_uptime = |ui: &mut Ui| {
            let days = diag.uptime_secs / 86_400;
            let hours = (diag.uptime_secs % 86_400) / 3_600;
            let mins = (diag.uptime_secs % 3_600) / 60;
            let up_text = if days > 0 {
                format!("{days}d {hours}h {mins}m")
            } else if hours > 0 {
                format!("{hours}h {mins}m")
            } else {
                format!("{mins}m")
            };
            diag_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("System uptime")
                            .size(11.0)
                            .strong()
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if diag.pending_reboot {
                            theme::draw_pill_badge(
                                ui,
                                "Reboot pending",
                                theme::ACCENT_SOFT_BG,
                                theme::ACCENT_BORDER,
                                theme::ACCENT_LIGHT,
                            );
                        } else {
                            theme::draw_pill_badge(
                                ui,
                                "Healthy",
                                theme::CLEANER_SOFT_BG,
                                theme::CLEANER_BORDER,
                                theme::CLEANER_ACCENT_LIGHT,
                            );
                        }
                    });
                });
                ui.label(
                    RichText::new(up_text)
                        .size(14.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(if diag.pending_reboot {
                        "Windows Update or install awaits restart"
                    } else {
                        "No pending Windows reboot flags"
                    })
                    .size(10.5)
                    .color(theme::TEXT_MUTED),
                );
            });
        };

        let render_power = |ui: &mut Ui| {
            let plan = diag
                .active_power_plan
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Standard Windows plan");
            diag_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Power & privileges")
                            .size(11.0)
                            .strong()
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.is_elevated {
                            theme::draw_pill_badge(
                                ui,
                                "Elevated",
                                theme::CLEANER_SOFT_BG,
                                theme::CLEANER_BORDER,
                                theme::CLEANER_ACCENT_LIGHT,
                            );
                        } else {
                            theme::draw_pill_badge(
                                ui,
                                "Standard",
                                theme::CONTROL_BG,
                                theme::BORDER,
                                theme::TEXT_SECONDARY,
                            );
                        }
                    });
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(plan)
                            .size(14.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    )
                    .truncate(),
                )
                .on_hover_text(plan);
                ui.label(
                    RichText::new(if self.is_elevated {
                        "Full SSD trim, ARP & DISM checks enabled"
                    } else {
                        "Quick actions ready · Admin unlocks SSD/DISM"
                    })
                    .size(10.5)
                    .color(theme::TEXT_MUTED),
                );
            });
        };

        if cols == 3 {
            ui.columns(3, |columns| {
                render_mem(&mut columns[0]);
                render_uptime(&mut columns[1]);
                render_power(&mut columns[2]);
            });
        } else {
            render_mem(ui);
            ui.add_space(4.0);
            render_uptime(ui);
            ui.add_space(4.0);
            render_power(ui);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.ensure_diagnostics_loaded(&ctx);

        ui.horizontal(|ui| {
            ui.heading("Optimize");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.is_elevated && cfg!(windows) && ui.small_button("Run as Admin").clicked() {
                    self.elevate(&ctx);
                }
            });
        });
        ui.add_space(5.0);

        match self.quick_card(ui) {
            Some(QuickAction::Run) => {
                self.apply(&ctx, OptimizeRequest::quick_recommended(), RunKind::Quick);
            }
            Some(QuickAction::ToggleCustom) => {
                self.custom_open = !self.custom_open;
                if self.custom_open && self.preview.is_none() {
                    self.refresh(&ctx);
                }
            }
            Some(QuickAction::RefreshDiagnostics) => {
                self.refresh_diagnostics(&ctx);
                if self.custom_open {
                    self.refresh(&ctx);
                }
            }
            None => {}
        }

        if let Some(error) = &self.error {
            ui.add_space(4.0);
            ui.colored_label(theme::STATUS_ERR, error);
        } else if let Some(notice) = &self.notice {
            ui.add_space(4.0);
            ui.colored_label(theme::TEXT_SECONDARY, notice);
        }

        ScrollArea::vertical()
            .id_salt("optimize_options")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.diagnostics.is_some() {
                    ui.add_space(8.0);
                    self.render_diagnostics_strip(ui);
                }
                self.show_results(ui);
                if self.custom_open {
                    self.custom_actions(ui);
                }
            });
        self.confirm(&ctx);
    }

    fn custom_actions(&mut self, ui: &mut Ui) {
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Custom maintenance")
                    .size(14.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            if ui
                .add_enabled(self.can_act(), egui::Button::new("Refresh preview"))
                .clicked()
            {
                self.refresh(ui.ctx());
            }
            if self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.elevated)
            {
                theme::draw_pill_badge(
                    ui,
                    "Administrator active",
                    theme::CLEANER_SOFT_BG,
                    theme::CLEANER_BORDER,
                    theme::CLEANER_ACCENT_LIGHT,
                );
            }
        });

        let Some(preview) = self.preview.as_ref() else {
            if self.worker.is_some() && self.run.as_ref().is_none_or(|run| run.elapsed.is_some()) {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("Checking available maintenance actions…")
                            .color(theme::TEXT_SECONDARY),
                    );
                });
            }
            return;
        };

        let request = self.selection(preview);
        let count = usize::from(request.plan.restart_shell)
            + usize::from(request.plan.refresh_icons)
            + usize::from(request.plan.flush_dns)
            + usize::from(request.trim_memory)
            + usize::from(request.flush_arp_cache)
            + request.plan.startup.len()
            + request.plan.trim_volumes.len()
            + usize::from(request.plan.check_image);

        let elevated = preview.elevated;
        let has_trim = !preview.trim_volumes.is_empty();
        let image_due = preview.image_due;

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            theme::draw_pill_badge(
                ui,
                &format!("{count} selected"),
                if count > 0 {
                    theme::CLEANER_SOFT_BG
                } else {
                    theme::CONTROL_BG
                },
                if count > 0 {
                    theme::CLEANER_BORDER
                } else {
                    theme::BORDER
                },
                if count > 0 {
                    theme::CLEANER_ACCENT_LIGHT
                } else {
                    theme::TEXT_SECONDARY
                },
            );
            if theme::action_button(
                ui,
                "Review & Run",
                Vec2::new(108.0, 26.0),
                ActionStyle::EmeraldSolid,
                self.can_act() && !request.is_empty(),
            )
            .clicked()
            {
                self.pending_request = Some(request);
            }
            if ui
                .add_enabled(self.can_act(), egui::Button::new("Select Recommended"))
                .on_hover_text("Select safe icon refresh, DNS flush, and idle RAM trim")
                .clicked()
            {
                self.refresh_icons = true;
                self.flush_dns = true;
                self.trim_memory = true;
                self.retrim = has_trim;
            }
            if ui
                .add_enabled(self.can_act() && count > 0, egui::Button::new("Clear"))
                .clicked()
            {
                self.restart_shell = false;
                self.refresh_icons = false;
                self.flush_dns = false;
                self.trim_memory = false;
                self.flush_arp_cache = false;
                self.selected_startup.clear();
                self.retrim = false;
                self.check_image = false;
            }
            if elevated && (has_trim || image_due) {
                ui.label(
                    RichText::new("Scheduled admin maintenance due")
                        .size(11.0)
                        .color(theme::ACCENT_LIGHT),
                );
            }
        });
        ui.add_space(6.0);
        ui.add_enabled_ui(self.can_act(), |ui| self.show_options(ui));
    }

    fn show_options(&mut self, ui: &mut Ui) {
        if ui.available_width() >= 760.0 {
            ui.columns(2, |columns| {
                self.refresh_options(&mut columns[0]);
                self.maintenance_options(&mut columns[1]);
            });
        } else {
            self.refresh_options(ui);
            ui.add_space(8.0);
            self.maintenance_options(ui);
        }
        ui.add_space(8.0);
        let Some(preview) = &self.preview else { return };
        panel(ui).show(ui, |ui| {
            section_heading(ui, "Broken startup entries", theme::draw_folder_icon);
            if let Some(error) = &preview.startup_error {
                ui.colored_label(theme::STATUS_ERR, error);
            } else if preview.startup.is_empty() {
                ui.label(
                    RichText::new("No broken entries found in your Run key or Startup folder.")
                        .color(theme::TEXT_SECONDARY),
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(
                            "Selected entries are backed up and verified again before removal.",
                        )
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                    );
                    if ui.small_button("Select all").clicked() {
                        for idx in 0..preview.startup.len() {
                            self.selected_startup.insert(idx);
                        }
                    }
                    if !self.selected_startup.is_empty() && ui.small_button("None").clicked() {
                        self.selected_startup.clear();
                    }
                });
                if let Some(directory) = &preview.backup_directory {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Backup location · {}", directory.display()))
                                .size(10.5)
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(directory.display().to_string());
                }
                ui.add_space(4.0);
                for (index, entry) in preview.startup.iter().enumerate() {
                    let mut selected = self.selected_startup.contains(&index);
                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut selected, RichText::new(&entry.name).strong())
                            .changed()
                        {
                            if selected {
                                self.selected_startup.insert(index);
                            } else {
                                self.selected_startup.remove(&index);
                            }
                        }
                        theme::draw_pill_badge(
                            ui,
                            &entry.source,
                            theme::CONTROL_BG,
                            theme::BORDER,
                            theme::TEXT_SECONDARY,
                        );
                    });
                    let target = entry.target.display().to_string();
                    ui.add(
                        egui::Label::new(
                            RichText::new(&target)
                                .size(10.5)
                                .color(theme::TEXT_MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(target);
                }
            }
        });
    }

    fn refresh_options(&mut self, ui: &mut Ui) {
        let elevated = self.preview.as_ref().is_some_and(|p| p.elevated);
        panel(ui).show(ui, |ui| {
            section_heading(ui, "Windows refresh", theme::draw_monitor_icon);
            action_row(
                ui,
                &mut self.trim_memory,
                "Trim idle app memory",
                Some(("Safe", theme::CLEANER_SOFT_BG, theme::CLEANER_BORDER, theme::CLEANER_ACCENT_LIGHT)),
                "Reclaim unused working-set RAM from current-user apps without closing them.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.refresh_icons,
                "Refresh icon cache",
                Some(("Instant", theme::CLEANER_SOFT_BG, theme::CLEANER_BORDER, theme::CLEANER_ACCENT_LIGHT)),
                "Ask Explorer to reload file and application icons cleanly.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.flush_dns,
                "Refresh DNS cache",
                Some(("Native", theme::CLEANER_SOFT_BG, theme::CLEANER_BORDER, theme::CLEANER_ACCENT_LIGHT)),
                "Clear locally cached network address lookups via Win32 resolver API.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.restart_shell,
                "Restart Start menu and Search",
                None,
                "Reopens Windows Start and Search hosts if the taskbar or search becomes unresponsive.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.flush_arp_cache,
                "Flush ARP neighbor cache",
                Some((
                    "Admin",
                    theme::ACCENT_SOFT_BG,
                    theme::ACCENT_BORDER,
                    theme::ACCENT_LIGHT,
                )),
                if elevated {
                    "Clear stale IPv4/IPv6 neighbor entries to resolve local LAN routing glitches."
                } else {
                    "Requires Administrator rights to flush the Windows ARP neighbor table."
                },
                elevated,
            );
        });
    }

    fn maintenance_options(&mut self, ui: &mut Ui) {
        let Some(preview) = &self.preview else { return };
        let open_admin = panel(ui).show(ui, |ui| {
            section_heading(ui, "Scheduled maintenance", theme::draw_drive_icon);
            action_row(
                ui,
                &mut self.retrim,
                "Retrim SSDs",
                Some((
                    if !preview.trim_volumes.is_empty() {
                        "Due"
                    } else {
                        "Admin"
                    },
                    theme::ACCENT_SOFT_BG,
                    theme::ACCENT_BORDER,
                    theme::ACCENT_LIGHT,
                )),
                &format!(
                    "{} · Every {RETRIM_INTERVAL_DAYS} days",
                    preview.trim_status
                ),
                !preview.trim_volumes.is_empty(),
            );
            ui.separator();
            action_row(
                ui,
                &mut self.check_image,
                "Check Windows image",
                Some((
                    if preview.image_due { "Due" } else { "Admin" },
                    theme::ACCENT_SOFT_BG,
                    theme::ACCENT_BORDER,
                    theme::ACCENT_LIGHT,
                )),
                &format!(
                    "{} · Every {IMAGE_CHECK_INTERVAL_DAYS} days",
                    preview.image_status
                ),
                preview.image_due,
            );
            if !preview.elevated && cfg!(windows) {
                ui.add_space(6.0);
                theme::action_button(
                    ui,
                    "Open Optimize as administrator",
                    Vec2::new(210.0, 26.0),
                    ActionStyle::AmberSubtle,
                    true,
                )
                .clicked()
            } else {
                false
            }
        });
        if open_admin.inner {
            self.elevate(ui.ctx());
        }
    }

    fn elevate(&mut self, ctx: &Context) {
        self.error = None;
        self.notice = None;
        match super::app::relaunch_as_admin(ctx, Some("optimize")) {
            Ok(()) => {
                self.notice = Some("Launching elevated Lumina Pro…".into());
            }
            Err(crate::types::CleanerError::Cancelled) => {
                self.notice = Some("Administrator elevation cancelled.".into());
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn selection(&self, preview: &OptimizePreview) -> OptimizeRequest {
        OptimizeRequest {
            plan: OptimizePlan {
                restart_shell: self.restart_shell,
                refresh_icons: self.refresh_icons,
                flush_dns: self.flush_dns,
                startup: self
                    .selected_startup
                    .iter()
                    .filter_map(|&index| preview.startup.get(index).cloned())
                    .collect(),
                trim_volumes: if self.retrim {
                    preview.trim_volumes.clone()
                } else {
                    Vec::new()
                },
                check_image: self.check_image && preview.image_due,
            },
            trim_memory: self.trim_memory,
            flush_arp_cache: self.flush_arp_cache && preview.elevated,
        }
    }

    fn confirm(&mut self, ctx: &Context) {
        let Some(request) = self.pending_request.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        egui::Window::new("Confirm Optimize")
            .open(&mut open)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(420.0)
            .max_width((ctx.screen_rect().width() - 42.0).clamp(220.0, 460.0))
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("The following maintenance actions will run:")
                        .size(11.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 180.0).clamp(70.0, 320.0))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if request.trim_memory {
                            ui.label("• Trim idle working-set memory for current-user apps");
                        }
                        if request.plan.restart_shell {
                            ui.label("• Restart Start menu and Search for this Windows user");
                        }
                        if request.plan.refresh_icons {
                            ui.label("• Refresh Windows icon cache");
                        }
                        if request.plan.flush_dns {
                            ui.label("• Refresh Windows DNS cache");
                        }
                        if request.flush_arp_cache {
                            ui.label("• Flush IPv4/IPv6 ARP neighbor cache");
                        }
                        for entry in &request.plan.startup {
                            ui.label(format!("• Back up and remove {}", entry.name));
                        }
                        for volume in &request.plan.trim_volumes {
                            ui.label(format!("• Retrim {} if still due", volume.letter));
                        }
                        if request.plan.check_image {
                            ui.label(
                                "• Scan the Windows image if still due (can take several minutes)",
                            );
                        }
                    });
                ui.add_space(4.0);
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    apply = theme::action_button(
                        ui,
                        "Run selected actions",
                        Vec2::new(150.0, 28.0),
                        ActionStyle::EmeraldSolid,
                        true,
                    )
                    .clicked();
                    cancel |= theme::action_button(
                        ui,
                        "Cancel",
                        Vec2::new(76.0, 28.0),
                        ActionStyle::Neutral,
                        true,
                    )
                    .clicked();
                });
            });
        if apply && open && !cancel {
            self.apply(ctx, request, RunKind::Custom);
        } else if open && !cancel {
            self.pending_request = Some(request);
        }
    }

    fn show_results(&mut self, ui: &mut Ui) {
        if self.results.is_empty() {
            return;
        }
        let mut counts = [0usize; 3];
        let mut total_reclaimed = 0u64;
        for item in &self.results {
            counts[match item.result.outcome {
                Outcome::Completed => 0,
                Outcome::Skipped => 1,
                Outcome::Failed => 2,
            }] += 1;
            if let Some(bytes) = item.reclaimed_bytes {
                total_reclaimed = total_reclaimed.saturating_add(bytes);
            }
        }
        let mut open_admin = false;
        let mut dismiss = false;
        let mut copy_report = false;
        let finished = self.run.as_ref().is_none_or(|r| r.elapsed.is_some());

        ui.add_space(8.0);
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width().max(80.0));
            ui.horizontal_wrapped(|ui| {
                let title = match self.run.as_ref() {
                    Some(r) if r.cancelled => "Optimize stopped",
                    Some(r) if r.kind == RunKind::Quick => "Quick Optimize results",
                    _ => "Custom maintenance results",
                };
                ui.label(RichText::new(title).size(13.5).strong());
                if let Some(elapsed) = self.run.as_ref().and_then(|run| run.elapsed) {
                    ui.label(
                        RichText::new(format_duration_ms(elapsed.as_millis() as u64))
                            .size(11.0)
                            .color(theme::TEXT_MUTED),
                    );
                }
                if total_reclaimed > 0 {
                    theme::draw_pill_badge(
                        ui,
                        &format!("{} RAM freed", format_bytes(total_reclaimed)),
                        theme::CLEANER_SOFT_BG,
                        theme::CLEANER_BORDER,
                        theme::CLEANER_ACCENT_LIGHT,
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if finished && ui.small_button("Dismiss").clicked() {
                        dismiss = true;
                    }
                    if ui.small_button("Copy report").clicked() {
                        copy_report = true;
                    }
                });
            });

            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                theme::draw_pill_badge(
                    ui,
                    &format!("{} completed", counts[0]),
                    theme::CLEANER_SOFT_BG,
                    theme::CLEANER_BORDER,
                    theme::STATUS_OK,
                );
                if counts[1] > 0 {
                    theme::draw_pill_badge(
                        ui,
                        &format!("{} skipped", counts[1]),
                        theme::ACCENT_SOFT_BG,
                        theme::ACCENT_BORDER,
                        theme::ACCENT_LIGHT,
                    );
                }
                if counts[2] > 0 {
                    theme::draw_pill_badge(
                        ui,
                        &format!("{} failed", counts[2]),
                        theme::MUTED_BG,
                        theme::MUTED_BORDER,
                        theme::STATUS_ERR,
                    );
                }
            });

            for item in &self.results {
                ui.separator();
                let (state, bg, bdr, fg) = match item.result.outcome {
                    Outcome::Completed => (
                        "Completed",
                        theme::CLEANER_SOFT_BG,
                        theme::CLEANER_BORDER,
                        theme::STATUS_OK,
                    ),
                    Outcome::Skipped => (
                        "Skipped",
                        theme::ACCENT_SOFT_BG,
                        theme::ACCENT_BORDER,
                        theme::ACCENT_LIGHT,
                    ),
                    Outcome::Failed => (
                        "Failed",
                        theme::MUTED_BG,
                        theme::MUTED_BORDER,
                        theme::STATUS_ERR,
                    ),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&item.result.label);
                    theme::draw_pill_badge(ui, state, bg, bdr, fg);
                    if let Some(bytes) = item.reclaimed_bytes.filter(|&b| b > 0) {
                        theme::draw_pill_badge(
                            ui,
                            &format!("+{}", format_bytes(bytes)),
                            theme::CLEANER_SOFT_BG,
                            theme::CLEANER_BORDER,
                            theme::CLEANER_ACCENT_LIGHT,
                        );
                    }
                    if item.duration_ms > 0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format_duration_ms(item.duration_ms))
                                    .size(10.5)
                                    .color(theme::TEXT_MUTED),
                            );
                        });
                    }
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&item.result.detail)
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    )
                    .wrap()
                    .selectable(true),
                );
            }

            if counts[2] > 0
                && self
                    .run
                    .as_ref()
                    .is_some_and(|run| run.kind == RunKind::Quick)
                && cfg!(windows)
                && !self.is_elevated
            {
                ui.add_space(4.0);
                open_admin = theme::action_button(
                    ui,
                    "Open Optimize as administrator",
                    Vec2::new(210.0, 26.0),
                    ActionStyle::AmberSubtle,
                    self.can_act(),
                )
                .clicked();
            }
        });

        if copy_report {
            let mut report = String::from("Lumina Pro Optimize Report\n");
            for item in &self.results {
                let status = match item.result.outcome {
                    Outcome::Completed => "Completed",
                    Outcome::Skipped => "Skipped",
                    Outcome::Failed => "Failed",
                };
                report.push_str(&format!(
                    "- {} [{}] ({}): {}\n",
                    item.result.label,
                    status,
                    format_duration_ms(item.duration_ms),
                    item.result.detail
                ));
            }
            ui.ctx().copy_text(report);
        }
        if dismiss {
            self.results.clear();
        }
        if open_admin {
            self.elevate(ui.ctx());
        }
    }
}

type SectionIcon = fn(&egui::Painter, egui::Pos2, f32, egui::Color32);

fn section_heading(ui: &mut Ui, title: &str, icon: SectionIcon) {
    ui.set_min_width(ui.available_width());
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::hover());
        icon(ui.painter(), rect.center(), 18.0, theme::ACCENT_LIGHT);
        ui.strong(title);
    });
    ui.add_space(5.0);
}

fn action_row(
    ui: &mut Ui,
    selected: &mut bool,
    name: &str,
    badge: Option<(&str, egui::Color32, egui::Color32, egui::Color32)>,
    detail: &str,
    available: bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.add_enabled(
            available,
            egui::Checkbox::new(selected, RichText::new(name).strong()),
        );
        if let Some((text, bg, bdr, fg)) = badge {
            theme::draw_pill_badge(ui, text, bg, bdr, fg);
        }
    });
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(ui.spacing().icon_width + ui.spacing().icon_spacing);
        ui.add(egui::Label::new(RichText::new(detail).small().color(theme::TEXT_SECONDARY)).wrap());
    });
}

fn panel(ui: &Ui) -> Frame {
    Frame::none()
        .fill(theme::CARD_BG)
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::same(12.0))
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
}

fn diag_card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(theme::CARD_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(10.0, 8.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            content(ui);
        });
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::optimize::OperationResult;

    #[test]
    fn quick_button_produces_a_direct_run_intent_and_blocks_duplicate_clicks() {
        use egui::{Event, FullOutput, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};

        fn frame(
            ctx: &Context,
            tab: &mut OptimizeTab,
            events: Vec<Event>,
        ) -> (FullOutput, Option<QuickAction>) {
            let mut intent = None;
            let output = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(420.0, 510.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        intent = tab.quick_card(ui);
                    });
                },
            );
            (output, intent)
        }

        fn click(ctx: &Context, tab: &mut OptimizeTab, pos: Pos2) -> Option<QuickAction> {
            let event = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            frame(ctx, tab, vec![Event::PointerMoved(pos), event(true)]);
            frame(ctx, tab, vec![event(false)]).1
        }

        let ctx = Context::default();
        theme::apply_theme(&ctx);
        let mut tab = OptimizeTab::default();
        let (first, intent) = frame(&ctx, &mut tab, Vec::new());
        assert_eq!(intent, None);
        assert!(tab.can_act());
        assert!(tab.preview.is_none());
        let pos = first
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Text(text) if text.galley.text() == "Optimize now" => {
                    Some(text.pos + text.galley.rect.center().to_vec2())
                }
                _ => None,
            })
            .expect("the default dashboard offers Optimize now");
        assert_eq!(click(&ctx, &mut tab, pos), Some(QuickAction::Run));
        let (_tx, rx) = mpsc::channel();
        tab.worker = Some(rx);
        frame(&ctx, &mut tab, Vec::new());
        assert_eq!(click(&ctx, &mut tab, pos), None);
    }

    #[test]
    fn quick_plan_only_refreshes_icons_and_dns() {
        let plan = OptimizePlan::recommended();
        assert!(plan.refresh_icons && plan.flush_dns);
        assert!(!plan.restart_shell && !plan.check_image);
        assert!(plan.startup.is_empty() && plan.trim_volumes.is_empty());

        let req = OptimizeRequest::quick_recommended();
        assert!(req.plan.refresh_icons && req.plan.flush_dns && req.trim_memory);
        assert!(!req.flush_arp_cache);
        assert_eq!(req.step_count(), 3);
    }

    #[test]
    fn quick_run_preserves_custom_selections_and_partial_results() {
        let (tx, rx) = mpsc::channel();
        let mut tab = OptimizeTab {
            custom_open: true,
            restart_shell: true,
            worker: Some(rx),
            run: Some(Run {
                kind: RunKind::Quick,
                started: Instant::now(),
                elapsed: None,
                progress: StepProgress {
                    step_index: 1,
                    total_steps: 3,
                    label: "Starting Optimize",
                },
                cancel: Arc::new(AtomicBool::new(false)),
                cancelled: false,
            }),
            ..Default::default()
        };
        let ctx = Context::default();
        tx.send(WorkerEvent::Progress(StepProgress {
            step_index: 2,
            total_steps: 3,
            label: "Clearing the DNS cache",
        }))
        .unwrap();
        tab.poll(&ctx);
        assert_eq!(
            tab.run.as_ref().unwrap().progress.label,
            "Clearing the DNS cache"
        );
        for (label, outcome, reclaimed) in [
            ("Refresh icon cache", Outcome::Completed, None),
            ("Trim idle app memory", Outcome::Completed, Some(256 * 1024 * 1024)),
            ("Refresh DNS cache", Outcome::Failed, None),
        ] {
            tx.send(WorkerEvent::Report(DetailedOperationResult {
                result: OperationResult {
                    label: label.into(),
                    outcome,
                    detail: "Example result".into(),
                },
                duration_ms: 42,
                reclaimed_bytes: reclaimed,
            }))
            .unwrap();
        }
        tx.send(WorkerEvent::Finished(SystemDiagnostics::default()))
            .unwrap();
        tab.poll(&ctx);
        assert!(tab.can_act());
        assert!(tab.custom_open && tab.restart_shell);
        assert!(tab.run.as_ref().unwrap().elapsed.is_some());
        assert_eq!(tab.results.len(), 3);
        assert!(tab.results[2].result.outcome == Outcome::Failed);
        assert_eq!(tab.results[1].reclaimed_bytes, Some(256 * 1024 * 1024));
    }

    #[test]
    fn optimize_sections_fit_narrow_and_wide_windows() {
        let mut tab = OptimizeTab {
            custom_open: true,
            diagnostics: Some(SystemDiagnostics {
                memory_used_bytes: 10_000_000_000,
                memory_total_bytes: 16_000_000_000,
                memory_available_bytes: 6_000_000_000,
                memory_percent: 62.5,
                uptime_secs: 90_000,
                pending_reboot: false,
                active_power_plan: Some("Balanced".into()),
            }),
            preview: Some(OptimizePreview {
                elevated: false,
                backup_directory: None,
                startup: Vec::new(),
                startup_error: None,
                trim_volumes: Vec::new(),
                trim_status: "Administrator access required for eligibility checks".into(),
                image_due: false,
                image_status: "Administrator access required for eligibility checks".into(),
            }),
            results: vec![DetailedOperationResult {
                result: OperationResult {
                    label: "Trim idle app memory".into(),
                    outcome: Outcome::Completed,
                    detail: "Trimmed working sets across 24 user processes.".into(),
                },
                duration_ms: 120,
                reclaimed_bytes: Some(320 * 1024 * 1024),
            }],
            ..Default::default()
        };
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for width in [420.0, 720.0, 900.0, 1200.0] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 1600.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let avail = ui.available_width();
                    tab.show(ui);
                    assert!(
                        ui.min_rect().width() <= avail + 1.0,
                        "optimize tab overflowed at {width}: {:?}",
                        ui.min_rect()
                    );
                });
            });
            let headings: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(t)
                        if [
                            "Windows refresh",
                            "Scheduled maintenance",
                            "Broken startup entries",
                        ]
                        .contains(&t.galley.text()) =>
                    {
                        assert!(t.pos.x + t.galley.size().x <= width);
                        Some(t.pos)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(headings.len(), 3, "missing headings at width {width}");
            if width >= 900.0 {
                assert!((headings[0].y - headings[1].y).abs() < 1.0);
            } else {
                assert!((headings[0].x - headings[1].x).abs() < 1.0);
                assert!(headings[1].y > headings[0].y);
            }
        }
    }
}
