use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use egui::{Align, Align2, Button, Context, Frame, Layout, Margin, RichText, ScrollArea, Ui};

use crate::backend::apps::{
    self, AppIdentity, AppInventory, CleanupReport, IconSource, LeftoverTarget, RemovedApp,
};
use crate::ui::theme;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum View {
    #[default]
    Installed,
    Leftovers,
}

enum Action {
    Uninstall(AppIdentity),
    Cleanup(AppIdentity, Vec<LeftoverTarget>),
}

enum Completed {
    Refresh(AppInventory),
    Uninstall(Result<(AppInventory, String), String>),
    Cleanup(Result<(AppInventory, CleanupReport), String>),
}

#[derive(Default)]
pub struct AppsTab {
    inventory: AppInventory,
    view: View,
    search: String,
    current: Option<AppIdentity>,
    selected: HashSet<LeftoverTarget>,
    confirmation: Option<Action>,
    worker: Option<Receiver<Completed>>,
    busy_text: &'static str,
    loaded: bool,
    message: Option<(String, bool)>,
    cleanup_report: Option<CleanupReport>,
}

impl AppsTab {
    pub fn refresh(&mut self, ctx: &Context) {
        if self.worker.is_some() {
            return;
        }
        self.loaded = true;
        self.message = None;
        self.cleanup_report = None;
        self.run(ctx, "Reading installed apps", || {
            Completed::Refresh(apps::refresh())
        });
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if !self.loaded {
            self.refresh(ui.ctx());
        }
        self.poll();
        ui.add_enabled_ui(self.confirmation.is_none(), |ui| {
            self.toolbar(ui);
            self.feedback(ui);
            ui.horizontal_top(|ui| {
                let list_width = (ui.available_width() * 0.43).clamp(210.0, 420.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(list_width, ui.available_height()),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(list_width);
                        self.app_list(ui);
                    },
                );
                ui.separator();
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    self.details(ui);
                });
            });
        });
        self.confirm(ui.ctx());
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let installed = format!("Installed ({})", self.inventory.installed.len());
            let leftovers = format!("Leftovers ({})", self.inventory.removed.len());
            for (view, label) in [(View::Installed, installed), (View::Leftovers, leftovers)] {
                if ui.selectable_label(self.view == view, label).clicked() && self.view != view {
                    self.view = view;
                    self.current = None;
                    self.selected.clear();
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(self.worker.is_none(), Button::new("Refresh"))
                    .clicked()
                {
                    self.refresh(ui.ctx());
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .desired_width(170.0)
                        .hint_text("Find an app"),
                );
            });
        });
        ui.add_space(8.0);
    }

    fn feedback(&self, ui: &mut Ui) {
        if self.worker.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(self.busy_text);
            });
        }
        if let Some((message, error)) = &self.message {
            ui.label(RichText::new(message).color(if *error {
                theme::STATUS_ERR
            } else {
                theme::STATUS_OK
            }));
        }
        if !self.inventory.notices.is_empty() {
            ui.collapsing("Inventory details", |ui| {
                for notice in &self.inventory.notices {
                    ui.label(notice);
                }
            });
        }
        if let Some(report) = &self.cleanup_report {
            if let Some(folder) = &report.backup_folder {
                ui.add(
                    egui::Label::new(format!("Registry backups · {}", folder.display()))
                        .wrap()
                        .selectable(true),
                );
            }
            if !report.skipped.is_empty() {
                ui.collapsing(format!("Skipped ({})", report.skipped.len()), |ui| {
                    ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                        for message in &report.skipped {
                            ui.label(message);
                        }
                    });
                });
            }
        }
    }

    fn app_list(&mut self, ui: &mut Ui) {
        let query = self.search.trim().to_lowercase();
        let matches = |(app, _): &(&AppIdentity, Option<&IconSource>)| {
            query.is_empty()
                || app.name.to_lowercase().contains(&query)
                || app.publisher.to_lowercase().contains(&query)
                || app.source.label().to_lowercase().contains(&query)
        };
        let apps: Vec<_> = match self.view {
            View::Installed => self
                .inventory
                .installed
                .iter()
                .map(|app| (&app.identity, app.icon.as_ref()))
                .filter(matches)
                .collect(),
            View::Leftovers => self
                .inventory
                .removed
                .iter()
                .map(|app| (&app.identity, None))
                .filter(matches)
                .collect(),
        };
        if apps.is_empty() && self.worker.is_none() {
            ui.label(if !query.is_empty() {
                "No matching apps."
            } else if self.view == View::Installed {
                "No installed apps were found."
            } else {
                "No leftovers found. Refresh after removing an app to check again."
            });
            return;
        }
        ScrollArea::vertical()
            .id_salt(("apps_list", self.view == View::Leftovers))
            .auto_shrink([false, false])
            .show_rows(ui, 44.0, apps.len(), |ui, range| {
                for &(app, icon) in &apps[range] {
                    let selected = self.current.as_ref() == Some(app);
                    if app_row(ui, app, icon, selected) {
                        self.current = Some(app.clone());
                        self.selected.clear();
                    }
                }
            });
    }

    fn details(&mut self, ui: &mut Ui) {
        let Some(app) = &self.current else {
            ui.label(match self.view {
                View::Installed => "Select an app to see its uninstall options.",
                View::Leftovers => "Select a removed app to review its leftovers.",
            });
            return;
        };
        match self.view {
            View::Installed => {
                let Some(entry) = self
                    .inventory
                    .installed
                    .iter()
                    .find(|entry| entry.identity == *app)
                else {
                    return;
                };
                info_card(ui, &entry.identity, &entry.version, entry.icon.as_ref());
                if entry.uninstall_available {
                    if ui
                        .add_enabled(self.worker.is_none(), Button::new("Uninstall…"))
                        .clicked()
                    {
                        self.confirmation = Some(Action::Uninstall(app.clone()));
                    }
                } else {
                    ui.label("A supported uninstaller is unavailable for this app.");
                }
            }
            View::Leftovers => {
                let Some(entry) = self
                    .inventory
                    .removed
                    .iter()
                    .find(|entry| entry.identity == *app)
                else {
                    return;
                };
                let result = leftover_details(ui, entry, &mut self.selected, self.worker.is_none());
                if result {
                    let targets = entry
                        .leftovers
                        .iter()
                        .filter(|item| self.selected.contains(&item.target))
                        .map(|item| item.target.clone())
                        .collect();
                    self.confirmation = Some(Action::Cleanup(app.clone(), targets));
                }
            }
        }
    }

    fn confirm(&mut self, ctx: &Context) {
        let Some(action) = &self.confirmation else {
            return;
        };
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let mut confirmed = false;
        let (name, title, button) = match action {
            Action::Uninstall(app) => (&app.name, "Run the app uninstaller?", "Run uninstaller"),
            Action::Cleanup(app, _) => (
                &app.name,
                "Clean selected leftovers?",
                "Clean selected items",
            ),
        };
        egui::Window::new(title)
            .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                Frame::none().inner_margin(Margin::same(16.0)).show(ui, |ui| {
                    ui.set_max_width(410.0);
                    ui.heading(name);
                    match action {
                        Action::Uninstall(_) => {
                            ui.label("The app’s own uninstaller will run. It may remove app data or ask for administrator approval.");
                        }
                        Action::Cleanup(_, selected) => {
                            ui.label(format!(
                                "{} selected items. Folders go to the Recycle Bin. Selected registry keys are backed up before removal.",
                                selected.len()
                            ));
                        }
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        cancel |= ui.button("Cancel").clicked();
                        confirmed = ui.button(RichText::new(button).color(theme::STATUS_ERR)).clicked();
                    });
                });
            });
        if cancel {
            self.confirmation = None;
        } else if confirmed {
            let action = self.confirmation.take().expect("confirmation is active");
            self.message = None;
            self.cleanup_report = None;
            match action {
                Action::Uninstall(app) => {
                    self.run(ctx, "Waiting for the app uninstaller", move || {
                        Completed::Uninstall(apps::uninstall(&app))
                    })
                }
                Action::Cleanup(app, targets) => {
                    self.run(ctx, "Cleaning selected leftovers", move || {
                        Completed::Cleanup(
                            apps::cleanup(&app, &targets).map(|report| (apps::refresh(), report)),
                        )
                    })
                }
            }
        }
    }

    fn run(
        &mut self,
        ctx: &Context,
        busy: &'static str,
        job: impl FnOnce() -> Completed + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("apps-task".into())
            .spawn(move || {
                let _ = tx.send(job());
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }) {
            Ok(_) => {
                self.busy_text = busy;
                self.worker = Some(rx);
            }
            Err(error) => {
                self.message = Some((format!("Could not start Apps task · {error}"), true))
            }
        }
    }

    fn poll(&mut self) {
        let Some(worker) = &self.worker else { return };
        let result = match worker.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                self.message = Some((
                    "The Apps task ended before returning a result.".into(),
                    true,
                ));
                return;
            }
        };
        self.worker = None;
        self.selected.clear();
        match result {
            Completed::Refresh(inventory) => self.inventory = inventory,
            Completed::Uninstall(Ok((inventory, message))) => {
                if let Some(current) = &self.current {
                    if inventory
                        .removed
                        .iter()
                        .any(|group| group.identity == *current)
                    {
                        self.view = View::Leftovers;
                    }
                }
                self.inventory = inventory;
                self.message = Some((message, false));
            }
            Completed::Cleanup(Ok((inventory, report))) => {
                self.message = Some((
                    format!(
                        "{} folders recycled · {} registry keys removed",
                        report.recycled, report.registry_removed
                    ),
                    false,
                ));
                self.inventory = inventory;
                self.cleanup_report = Some(report);
            }
            Completed::Uninstall(Err(error)) | Completed::Cleanup(Err(error)) => {
                self.message = Some((error, true));
            }
        }
        if let Some(current) = &self.current {
            let found = match self.view {
                View::Installed => self
                    .inventory
                    .installed
                    .iter()
                    .any(|app| app.identity == *current),
                View::Leftovers => self
                    .inventory
                    .removed
                    .iter()
                    .any(|app| app.identity == *current),
            };
            if !found {
                self.current = None;
            }
        }
    }
}

fn app_row(ui: &mut Ui, app: &AppIdentity, icon: Option<&IconSource>, selected: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            format!("{} · {}", app.name, app.source.label()),
        )
    });
    let painter = ui.painter_at(rect);
    let fill = if selected {
        theme::AUDIO_SOFT_BG
    } else if response.hovered() || response.has_focus() {
        theme::CARD_BG_HOVER
    } else {
        theme::CARD_BG
    };
    painter.rect_filled(rect, 6.0, fill);
    let tile = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 23.0, rect.center().y),
        egui::Vec2::splat(28.0),
    );
    super::app_icons::paint(ui, tile, &app.name, icon);
    let label_x = tile.right() + 9.0;
    for (label, offset, size, color) in [
        (&*app.name, 5.0, 14.0, theme::TEXT_PRIMARY),
        (app.source.label(), 24.0, 11.0, theme::TEXT_SECONDARY),
    ] {
        let text = egui::WidgetText::from(RichText::new(label).size(size)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (rect.right() - label_x - 8.0).max(1.0),
            egui::TextStyle::Body,
        );
        painter.galley(egui::pos2(label_x, rect.top() + offset), text, color);
    }
    response.on_hover_text(&app.name).clicked()
}

fn info_card(ui: &mut Ui, app: &AppIdentity, version: &str, icon: Option<&IconSource>) {
    Frame::none()
        .fill(theme::CARD_BG)
        .rounding(theme::CARD_ROUNDING)
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                super::app_icons::show(ui, 34.0, &app.name, icon);
                ui.heading(&app.name);
            });
            let mut details = app.source.label().to_owned();
            for field in [&app.publisher, version] {
                if !field.is_empty() {
                    details.push_str(" · ");
                    details.push_str(field);
                }
            }
            ui.label(RichText::new(details).color(theme::TEXT_SECONDARY));
            if let Some(path) = &app.install_dir {
                ui.add(
                    egui::Label::new(path.display().to_string())
                        .wrap()
                        .selectable(true),
                );
            }
        });
    ui.add_space(8.0);
}

fn leftover_details(
    ui: &mut Ui,
    app: &RemovedApp,
    selected: &mut HashSet<LeftoverTarget>,
    ready: bool,
) -> bool {
    info_card(ui, &app.identity, "", None);
    ui.label("Select items to remove. Review folders for settings, downloads, and AI models you want to keep.");
    ui.add_space(4.0);
    let height = (ui.available_height() - 38.0).max(66.0);
    ScrollArea::vertical()
        .id_salt("app_leftovers")
        .max_height(height)
        .show(ui, |ui| {
            for item in &app.leftovers {
                let mut checked = selected.contains(&item.target);
                if ui
                    .add_enabled(ready, egui::Checkbox::new(&mut checked, item.label))
                    .changed()
                {
                    if checked {
                        selected.insert(item.target.clone());
                    } else {
                        selected.remove(&item.target);
                    }
                }
                ui.add(
                    egui::Label::new(RichText::new(item.location()).color(theme::TEXT_SECONDARY))
                        .wrap()
                        .selectable(true),
                );
                ui.add_space(4.0);
            }
        });
    ui.add_enabled(
        ready && !selected.is_empty(),
        Button::new("Clean selected…"),
    )
    .clicked()
}
