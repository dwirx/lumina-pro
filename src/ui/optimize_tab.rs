use std::collections::BTreeSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use egui::{Align, Context, Frame, Layout, Margin, RichText, Rounding, ScrollArea, Ui};

use crate::backend::optimize::{
    self, OperationResult, OptimizePlan, OptimizePreview, Outcome, IMAGE_CHECK_INTERVAL_DAYS,
    RETRIM_INTERVAL_DAYS,
};
use crate::cleaner;

use super::theme;

enum WorkerEvent {
    Preview(Result<OptimizePreview, String>),
    Report(OperationResult),
    Finished,
}

#[derive(Default)]
pub struct OptimizeTab {
    preview: Option<OptimizePreview>,
    worker: Option<Receiver<WorkerEvent>>,
    preview_requested: bool,
    running: bool,
    restart_shell: bool,
    refresh_icons: bool,
    flush_dns: bool,
    selected_startup: BTreeSet<usize>,
    retrim: bool,
    check_image: bool,
    pending_plan: Option<OptimizePlan>,
    results: Vec<OperationResult>,
    error: Option<String>,
}

impl OptimizeTab {
    pub fn refresh(&mut self, ctx: &Context) {
        if self.worker.is_some() || self.pending_plan.is_some() {
            return;
        }
        self.preview_requested = true;
        self.preview = None;
        self.selected_startup.clear();
        self.retrim = false;
        self.check_image = false;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("optimize-preview".into())
            .spawn(move || {
                let _ = tx.send(WorkerEvent::Preview(optimize::preview()));
                ctx.request_repaint();
            })
        {
            self.error = Some(format!("Could not start preview. {error}"));
        } else {
            self.worker = Some(rx);
        }
    }

    fn apply(&mut self, ctx: &Context, plan: OptimizePlan) {
        self.results.clear();
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("optimize-work".into())
            .spawn(move || {
                optimize::execute(plan, |result| {
                    if result.outcome == Outcome::Completed {
                        crate::backend::activity::OPTIMIZATIONS
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let _ = tx.send(WorkerEvent::Report(result));
                    ctx.request_repaint();
                });
                let _ = tx.send(WorkerEvent::Finished);
                ctx.request_repaint();
            })
        {
            self.error = Some(format!("Could not start Optimize. {error}"));
        } else {
            self.worker = Some(rx);
            self.running = true;
        }
    }

    fn poll(&mut self, ctx: &Context) {
        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(WorkerEvent::Report(result)) => self.results.push(result),
                Ok(WorkerEvent::Preview(preview)) => {
                    match preview {
                        Ok(preview) => self.preview = Some(preview),
                        Err(error) => self.error = Some(error),
                    }
                    self.worker = None;
                }
                Ok(WorkerEvent::Finished) => {
                    self.running = false;
                    self.worker = None;
                    self.restart_shell = false;
                    self.refresh_icons = false;
                    self.flush_dns = false;
                    self.refresh(ctx);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.running = false;
                    self.worker = None;
                    self.error =
                        Some("The Optimize worker closed before returning a result.".into());
                }
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if !self.preview_requested {
            self.refresh(&ctx);
        }

        ui.horizontal(|ui| {
            ui.heading("Optimize");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let action_available = self.worker.is_none() && self.pending_plan.is_none();
                if ui
                    .add_enabled(action_available, egui::Button::new("Refresh preview"))
                    .clicked()
                {
                    self.refresh(&ctx);
                }
            });
        });
        ui.label(
            RichText::new("Refresh Windows components and review maintenance that is due.")
                .color(theme::TEXT_MUTED),
        );
        ui.add_space(8.0);

        let busy = self.worker.is_some();
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if self.running {
                    "Applying selected maintenance…"
                } else {
                    "Checking available actions…"
                });
            });
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::STATUS_ERR, error);
        }

        if let Some(preview) = &self.preview {
            let selected = self.selection(preview);
            if ui
                .add_enabled(
                    !busy && self.pending_plan.is_none() && !selected.is_empty(),
                    egui::Button::new("Review selected actions"),
                )
                .clicked()
            {
                self.pending_plan = Some(selected);
            }
        }

        ScrollArea::vertical()
            .id_salt("optimize_options")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.preview.is_some() {
                    ui.add_enabled_ui(!busy && self.pending_plan.is_none(), |ui| {
                        self.show_options(ui)
                    });
                }
                self.show_results(ui);
            });

        self.confirm(&ctx);
    }

    fn show_options(&mut self, ui: &mut Ui) {
        let Some(preview) = &self.preview else { return };
        panel(ui).show(ui, |ui| {
            ui.strong("Windows refresh");
            ui.checkbox(&mut self.restart_shell, "Restart Start and Search")
                .on_hover_text(
                    "Windows relaunches these hosts as needed in the current user's session.",
                );
            ui.checkbox(&mut self.refresh_icons, "Refresh icon cache");
            ui.checkbox(&mut self.flush_dns, "Refresh DNS cache");
        });
        ui.add_space(8.0);

        panel(ui).show(ui, |ui| {
            ui.strong("Broken startup entries");
            if let Some(error) = &preview.startup_error {
                ui.colored_label(theme::STATUS_ERR, error);
            } else if preview.startup.is_empty() {
                ui.label("No broken entries found in your Run key or Startup folder.");
            } else {
                ui.label("Selected entries are backed up and checked again before removal.");
                if let Some(directory) = &preview.backup_directory {
                    ui.small(format!("Backup location · {}", directory.display()));
                }
                for (index, entry) in preview.startup.iter().enumerate() {
                    let mut selected = self.selected_startup.contains(&index);
                    if ui
                        .checkbox(&mut selected, format!("{} · {}", entry.name, entry.source))
                        .changed()
                    {
                        if selected {
                            self.selected_startup.insert(index);
                        } else {
                            self.selected_startup.remove(&index);
                        }
                    }
                    ui.small(entry.target.display().to_string());
                }
            }
        });
        ui.add_space(8.0);

        panel(ui).show(ui, |ui| {
            ui.strong("Scheduled maintenance");
            ui.label(if preview.elevated {
                "Administrator access active"
            } else {
                "Standard user access"
            });
            ui.add_enabled(
                !preview.trim_volumes.is_empty(),
                egui::Checkbox::new(&mut self.retrim, "Retrim due SSDs"),
            );
            ui.small(format!(
                "{} · every {RETRIM_INTERVAL_DAYS} days",
                preview.trim_status
            ));
            ui.add_enabled(
                preview.image_due,
                egui::Checkbox::new(&mut self.check_image, "Check Windows image"),
            );
            ui.small(format!(
                "{} · every {IMAGE_CHECK_INTERVAL_DAYS} days",
                preview.image_status
            ));
            if !preview.elevated
                && cfg!(windows)
                && ui.button("Open Optimize as administrator").clicked()
            {
                match cleaner::relaunch_as_admin_for_tab(Some("optimize")) {
                    Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
        });
    }

    fn selection(&self, preview: &OptimizePreview) -> OptimizePlan {
        OptimizePlan {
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
        }
    }

    fn confirm(&mut self, ctx: &Context) {
        let Some(plan) = self.pending_plan.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        egui::Window::new("Confirm Optimize")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                if plan.restart_shell {
                    ui.label("Restart Start and Search for this Windows user");
                }
                if plan.refresh_icons {
                    ui.label("Refresh Windows icon cache");
                }
                if plan.flush_dns {
                    ui.label("Refresh Windows DNS cache");
                }
                for entry in &plan.startup {
                    ui.label(format!("Back up and remove {}", entry.name));
                }
                for volume in &plan.trim_volumes {
                    ui.label(format!("Retrim {} if still due", volume.letter));
                }
                if plan.check_image {
                    ui.label("Scan the Windows image if still due. This can take several minutes.");
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    apply = ui.button("Run selected actions").clicked();
                    cancel |= ui.button("Cancel").clicked();
                });
            });
        if apply {
            self.apply(ctx, plan);
        } else if open && !cancel {
            self.pending_plan = Some(plan);
        }
    }

    fn show_results(&self, ui: &mut Ui) {
        if self.results.is_empty() {
            return;
        }
        ui.add_space(8.0);
        panel(ui).show(ui, |ui| {
            ui.strong("Results");
            for item in &self.results {
                let (state, color) = match item.outcome {
                    Outcome::Completed => ("Completed", theme::STATUS_OK),
                    Outcome::Skipped => ("Skipped", theme::TEXT_MUTED),
                    Outcome::Failed => ("Failed", theme::STATUS_ERR),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&item.label);
                    ui.colored_label(color, state);
                });
                ui.label(&item.detail);
            }
        });
    }
}

fn panel(ui: &Ui) -> Frame {
    Frame::none()
        .fill(theme::CARD_BG)
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::same(12.0))
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
}
