use std::collections::BTreeSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use egui::{Context, Frame, Margin, RichText, Rounding, ScrollArea, Ui};

use crate::backend::optimize::{
    self, OperationResult, OptimizePlan, OptimizePreview, Outcome, IMAGE_CHECK_INTERVAL_DAYS,
    RETRIM_INTERVAL_DAYS,
};
use crate::cleaner;

use super::theme;

enum WorkerEvent {
    Preview(Result<OptimizePreview, String>),
    Step(&'static str),
    Report(OperationResult),
    Finished,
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
    step: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
enum QuickAction {
    Run,
    ToggleCustom,
}

#[derive(Default)]
pub struct OptimizeTab {
    storage: Option<crate::backend::local_storage::LocalStorage>,
    is_elevated: bool,
    mercury: Option<egui::TextureHandle>,
    custom_open: bool,
    preview: Option<OptimizePreview>,
    worker: Option<Receiver<WorkerEvent>>,
    run: Option<Run>,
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
    pub(super) fn new(storage: Option<crate::backend::local_storage::LocalStorage>) -> Self {
        Self {
            storage,
            is_elevated: cleaner::is_elevated(),
            ..Self::default()
        }
    }

    pub fn refresh(&mut self, ctx: &Context) {
        if self.worker.is_some() || self.pending_plan.is_some() {
            return;
        }
        self.custom_open = true;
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

    fn apply(&mut self, ctx: &Context, plan: OptimizePlan, kind: RunKind) {
        if !self.can_act() || plan.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        if let Err(error) = thread::Builder::new()
            .name("optimize-work".into())
            .spawn(move || {
                optimize::execute(
                    plan,
                    |step| {
                        let _ = tx.send(WorkerEvent::Step(step));
                        ctx.request_repaint();
                    },
                    |result| {
                        if result.outcome == Outcome::Completed {
                            crate::backend::activity::OPTIMIZATIONS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let _ = tx.send(WorkerEvent::Report(result));
                        ctx.request_repaint();
                    },
                );
                let _ = tx.send(WorkerEvent::Finished);
                ctx.request_repaint();
            })
        {
            self.error = Some(format!("Could not start Optimize. {error}"));
        } else {
            self.error = None;
            self.results.clear();
            self.worker = Some(rx);
            self.run = Some(Run {
                kind,
                started: Instant::now(),
                elapsed: None,
                step: "Starting Optimize",
            });
        }
    }

    fn can_act(&self) -> bool {
        self.worker.is_none() && self.pending_plan.is_none()
    }

    pub(super) fn poll(&mut self, ctx: &Context) {
        while let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(WorkerEvent::Report(result)) => {
                    if let Some(store) = &self.storage {
                        let result_status = match result.outcome {
                            optimize::Outcome::Completed => "Completed",
                            optimize::Outcome::Skipped => "Skipped",
                            optimize::Outcome::Failed => "Failed",
                        };
                        store.record(crate::backend::local_storage::Kind::Operation, format!("Optimize · {}", result.label), None, result_status);
                    }
                    self.results.push(result);
                }
                Ok(WorkerEvent::Step(step)) => {
                    if let Some(run) = &mut self.run {
                        run.step = step;
                    }
                }
                Ok(WorkerEvent::Preview(preview)) => {
                    match preview {
                        Ok(preview) => self.preview = Some(preview),
                        Err(error) => self.error = Some(error),
                    }
                    self.worker = None;
                }
                Ok(WorkerEvent::Finished) => {
                    self.worker = None;
                    if let Some(run) = &mut self.run {
                        run.elapsed = Some(run.started.elapsed());
                        if run.kind == RunKind::Custom {
                            self.restart_shell = false;
                            self.refresh_icons = false;
                            self.flush_dns = false;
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
    }

    fn quick_card(&mut self, ui: &mut Ui) -> Option<QuickAction> {
        let ready = self.can_act();
        let texture = self.mercury.get_or_insert_with(|| {
            let bitmap = image::load_from_memory(include_bytes!("assets/mercury.png"))
                .expect("bundled Mercury image")
                .to_rgba8();
            ui.ctx().load_texture(
                "Mercury",
                egui::ColorImage::from_rgba_unmultiplied(
                    [bitmap.width() as usize, bitmap.height() as usize],
                    bitmap.as_raw(),
                ),
                egui::TextureOptions::LINEAR,
            )
        });
        let mut action = None;
        Frame::none()
            .fill(theme::SURFACE_ALT)
            .stroke(egui::Stroke::new(1.0_f32, theme::AUDIO_BORDER))
            .rounding(theme::CARD_ROUNDING)
            .inner_margin(Margin::same(14.0))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    let size = if ui.available_width() >= 560.0 {
                        64.0
                    } else {
                        46.0
                    };
                    ui.add(egui::Image::new((texture.id(), egui::Vec2::splat(size))));
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new("Quick Optimize").strong().size(22.0));
                        ui.label(
                            RichText::new("Refresh Windows icons and clear the local DNS cache.")
                                .color(theme::TEXT_SECONDARY),
                        );
                        ui.add_space(5.0);
                        ui.horizontal_wrapped(|ui| {
                            if theme::action_button(
                                ui,
                                "Optimize now",
                                egui::vec2(126.0, 32.0),
                                theme::ActionStyle::EmeraldSolid,
                                ready,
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
                            if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                                action = Some(QuickAction::ToggleCustom);
                            }
                        });
                        if let Some(run) = self.run.as_ref().filter(|run| run.elapsed.is_none()) {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(run.step).color(theme::AUDIO_ACCENT_LIGHT));
                            });
                        }
                    });
                });
            });
        action
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Optimize");
        ui.add_space(6.0);
        match self.quick_card(ui) {
            Some(QuickAction::Run) => self.apply(&ctx, OptimizePlan::recommended(), RunKind::Quick),
            Some(QuickAction::ToggleCustom) => {
                self.custom_open = !self.custom_open;
                if self.custom_open && self.preview.is_none() {
                    self.refresh(&ctx);
                }
            }
            None => {}
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::STATUS_ERR, error);
        }

        ScrollArea::vertical()
            .id_salt("optimize_options")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.show_results(ui);
                if self.custom_open {
                    self.custom_actions(ui);
                }
            });
        self.confirm(&ctx);
    }

    fn custom_actions(&mut self, ui: &mut Ui) {
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.strong("Custom maintenance");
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
                ui.colored_label(theme::CLEANER_ACCENT_LIGHT, "Administrator active");
            }
        });
        let Some(preview) = &self.preview else {
            if self.worker.is_some() && self.run.as_ref().is_none_or(|run| run.elapsed.is_some()) {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Checking available actions…");
                });
            }
            return;
        };
        let plan = self.selection(preview);
        let count = usize::from(plan.restart_shell)
            + usize::from(plan.refresh_icons)
            + usize::from(plan.flush_dns)
            + plan.startup.len()
            + plan.trim_volumes.len()
            + usize::from(plan.check_image);
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{count} selected"));
            if ui
                .add_enabled(
                    self.can_act() && !plan.is_empty(),
                    egui::Button::new("Review selection"),
                )
                .clicked()
            {
                self.pending_plan = Some(plan);
            }
        });
        ui.add_space(5.0);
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
    }

    fn refresh_options(&mut self, ui: &mut Ui) {
        panel(ui).show(ui, |ui| {
            section_heading(ui, "Windows refresh", theme::draw_monitor_icon);
            action_row(
                ui,
                &mut self.restart_shell,
                "Restart Start menu and Search",
                "Windows reopens the hosts as needed in your session.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.refresh_icons,
                "Refresh icon cache",
                "Ask Explorer to reload file and application icons.",
                true,
            );
            ui.separator();
            action_row(
                ui,
                &mut self.flush_dns,
                "Refresh DNS cache",
                "Clear locally cached network address lookups.",
                true,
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
                &format!(
                    "{} · Every {IMAGE_CHECK_INTERVAL_DAYS} days",
                    preview.image_status
                ),
                preview.image_due,
            );
            !preview.elevated
                && cfg!(windows)
                && ui.button("Open Optimize as administrator").clicked()
        });
        if open_admin.inner {
            self.elevate(ui.ctx());
        }
    }

    fn elevate(&mut self, ctx: &Context) {
        match cleaner::relaunch_as_admin_for_tab(Some("optimize")) {
            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(error) => self.error = Some(error.to_string()),
        }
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
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(410.0)
            .max_width((ctx.screen_rect().width() - 42.0).clamp(0.0, 450.0))
            .resizable(false)
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 170.0).clamp(70.0, 330.0))
                    .show(ui, |ui| {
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
                    });
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    apply = ui.button("Run selected actions").clicked();
                    cancel |= ui.button("Cancel").clicked();
                });
            });
        if apply && open && !cancel {
            self.apply(ctx, plan, RunKind::Custom);
        } else if open && !cancel {
            self.pending_plan = Some(plan);
        }
    }

    fn show_results(&mut self, ui: &mut Ui) {
        if self.results.is_empty() {
            return;
        }
        let mut counts = [0; 3];
        for result in &self.results {
            counts[match result.outcome {
                Outcome::Completed => 0,
                Outcome::Skipped => 1,
                Outcome::Failed => 2,
            }] += 1;
        }
        let mut open_admin = false;
        ui.add_space(8.0);
        panel(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let title = match self.run.as_ref().map(|run| run.kind) {
                    Some(RunKind::Quick) => "Quick Optimize results",
                    _ => "Custom maintenance results",
                };
                ui.strong(title);
                if let Some(elapsed) = self.run.as_ref().and_then(|run| run.elapsed) {
                    ui.weak(format!("{:.1} s", elapsed.as_secs_f32()));
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(theme::STATUS_OK, format!("{} completed", counts[0]));
                if counts[1] > 0 {
                    ui.colored_label(theme::ACCENT_LIGHT, format!("{} skipped", counts[1]));
                }
                if counts[2] > 0 {
                    ui.colored_label(theme::STATUS_ERR, format!("{} failed", counts[2]));
                }
            });
            for item in &self.results {
                ui.separator();
                let (state, color) = match item.outcome {
                    Outcome::Completed => ("Completed", theme::STATUS_OK),
                    Outcome::Skipped => ("Skipped", theme::ACCENT_LIGHT),
                    Outcome::Failed => ("Failed", theme::STATUS_ERR),
                };
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&item.label);
                    ui.colored_label(color, state);
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&item.detail)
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
                open_admin = ui
                    .add_enabled(
                        self.can_act(),
                        egui::Button::new("Open Optimize as administrator"),
                    )
                    .clicked();
            }
        });
        if open_admin {
            self.elevate(ui.ctx());
        }
    }
}

type SectionIcon = fn(&egui::Painter, egui::Pos2, f32, egui::Color32);

fn section_heading(ui: &mut Ui, title: &str, icon: SectionIcon) {
    ui.set_min_width(ui.available_width());
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(22.0), egui::Sense::hover());
        icon(ui.painter(), rect.center(), 18.0, theme::ACCENT_LIGHT);
        ui.strong(title);
    });
    ui.add_space(5.0);
}

fn action_row(ui: &mut Ui, selected: &mut bool, name: &str, detail: &str, available: bool) {
    ui.add_enabled(
        available,
        egui::Checkbox::new(selected, RichText::new(name).strong()),
    );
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

#[cfg(test)]
mod tests {
    use super::*;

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
                step: "Starting Optimize",
            }),
            ..Default::default()
        };
        let ctx = Context::default();
        tx.send(WorkerEvent::Step("Clearing the DNS cache"))
            .unwrap();
        tab.poll(&ctx);
        assert_eq!(tab.run.as_ref().unwrap().step, "Clearing the DNS cache");
        for (label, outcome) in [
            ("Refresh icon cache", Outcome::Completed),
            ("Refresh DNS cache", Outcome::Failed),
        ] {
            tx.send(WorkerEvent::Report(OperationResult {
                label: label.into(),
                outcome,
                detail: "Example result".into(),
            }))
            .unwrap();
        }
        tx.send(WorkerEvent::Finished).unwrap();
        tab.poll(&ctx);
        assert!(tab.can_act());
        assert!(tab.custom_open && tab.restart_shell);
        assert!(tab.run.as_ref().unwrap().elapsed.is_some());
        assert_eq!(tab.results.len(), 2);
        assert!(tab.results[1].outcome == Outcome::Failed);
    }

    #[test]
    fn optimize_sections_fit_narrow_and_wide_windows() {
        let mut tab = OptimizeTab {
            custom_open: true,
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
            ..Default::default()
        };
        let ctx = Context::default();
        theme::apply_theme(&ctx);
        for width in [420.0, 720.0, 900.0, 1200.0] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 850.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| tab.show(ui));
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
            assert_eq!(headings.len(), 3);
            if width >= 900.0 {
                assert!((headings[0].y - headings[1].y).abs() < 1.0);
            } else {
                assert!((headings[0].x - headings[1].x).abs() < 1.0);
                assert!(headings[1].y > headings[0].y);
            }
        }
    }
}
