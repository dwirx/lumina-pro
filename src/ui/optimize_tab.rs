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
    mercury: Option<egui::TextureHandle>,
    reviewing: bool,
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
        self.reviewing = true;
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

    pub fn on_landing(&self) -> bool {
        !self.reviewing
    }

    fn landing(&mut self, ui: &mut Ui) -> bool {
        let area = ui.max_rect();
        let mut background = egui::Mesh::default();
        for (point, color) in [
            (area.left_top(), egui::Color32::from_rgb(56, 52, 49)),
            (area.right_top(), egui::Color32::from_rgb(56, 52, 49)),
            (area.right_center(), egui::Color32::from_rgb(39, 37, 37)),
            (area.left_center(), egui::Color32::from_rgb(39, 37, 37)),
        ] {
            background.colored_vertex(point, color);
        }
        background.add_triangle(0, 1, 2);
        background.add_triangle(0, 2, 3);
        ui.painter().add(background);
        let scale = (area.height() / 670.0)
            .min(area.width() / 340.0)
            .clamp(0.35, 1.0);
        let diameter = 244.0 * scale;
        let gap = 65.0 * scale;
        let button_height = 48.0 * scale;
        let caption_height = 46.0 * scale;
        let button_gap = 32.0 * scale;
        let block_height = diameter + gap + caption_height + button_gap + button_height;
        let x = area.center().x;
        let y = area.top() + (area.height() - block_height).max(0.0) * 0.55;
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
        let planet = egui::Rect::from_center_size(
            egui::pos2(x, y + diameter * 0.5),
            egui::Vec2::splat(diameter),
        );
        ui.painter().image(
            texture.id(),
            planet,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        let serif = egui::FontFamily::Name("clean-serif".into());
        let family = if ui.fonts(|fonts| fonts.families().contains(&serif)) {
            serif
        } else {
            egui::FontFamily::Proportional
        };
        let caption_y = planet.bottom() + gap;
        for (line, offset) in [
            ("Closest to the sun, swiftest in flight.", 0.0),
            (
                "The lightest touch, and nothing stalls.",
                caption_height * 0.5,
            ),
        ] {
            ui.painter().text(
                egui::pos2(x, caption_y + offset),
                egui::Align2::CENTER_TOP,
                line,
                egui::FontId::new((15.0 * scale).max(10.0), family.clone()),
                egui::Color32::from_rgb(218, 214, 210),
            );
        }
        let button = egui::Rect::from_center_size(
            egui::pos2(
                x,
                caption_y + caption_height + button_gap + button_height * 0.5,
            ),
            egui::vec2((236.0 * scale).min(area.width()), button_height),
        );
        ui.put(
            button,
            egui::Button::new(
                RichText::new("Optimize")
                    .strong()
                    .color(egui::Color32::from_gray(25)),
            )
            .fill(egui::Color32::WHITE)
            .rounding(button_height / 2.0),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Preview maintenance actions")
        .clicked()
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if self.on_landing() {
            if self.landing(ui) {
                self.refresh(&ctx);
            }
            return;
        }
        if !self.preview_requested {
            self.refresh(&ctx);
        }

        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.worker.is_none() && self.pending_plan.is_none(),
                    egui::Button::new("Back"),
                )
                .clicked()
            {
                self.reviewing = false;
            }
            ui.heading("Mercury Optimize");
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
                        !busy && self.pending_plan.is_none() && !plan.is_empty(),
                        egui::Button::new("Review selection"),
                    )
                    .clicked()
                {
                    self.pending_plan = Some(plan);
                }
            });
            ui.add_space(6.0);
        }

        ScrollArea::vertical()
            .id_salt("optimize_options")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.show_results(ui);
                if self.preview.is_some() {
                    ui.add_enabled_ui(!busy && self.pending_plan.is_none(), |ui| {
                        self.show_options(ui)
                    });
                }
            });

        self.confirm(&ctx);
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
        panel(ui).show(ui, |ui| {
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
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .vscroll(true)
            .max_height(ctx.screen_rect().height() * 0.75)
            .resizable(true)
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
    fn mercury_landing_centers_the_caption_and_action_without_starting_maintenance() {
        let mut tab = OptimizeTab::default();
        let ctx = Context::default();
        for (width, height) in [(420.0, 350.0), (720.0, 500.0), (1202.0, 700.0)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| tab.show(ui));
            });
            let labels: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => {
                        Some((text.galley.text(), text.pos, text.galley.size()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(labels.len(), 3);
            assert_eq!(labels[2].0, "Optimize");
            for (_, pos, size) in &labels {
                assert!((pos.x + size.x * 0.5 - width * 0.5).abs() < 2.0);
                assert!(pos.y + size.y <= height);
            }
            assert!(labels
                .windows(2)
                .all(|pair| pair[0].1.y + pair[0].2.y < pair[1].1.y));
            assert!(tab.on_landing() && !tab.preview_requested);
        }
    }

    #[test]
    fn optimize_sections_fit_narrow_and_wide_windows() {
        let mut tab = OptimizeTab {
            reviewing: true,
            preview_requested: true,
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
