use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use egui::{Align, Align2, Button, Context, Frame, Layout, Margin, RichText, ScrollArea, Ui};

use crate::backend::apps::{
    self, AppIdentity, AppInventory, AppSize, CleanupReport, InstalledApp, LeftoverTarget,
    RemovedApp, UninstallOutcome,
};
use crate::backend::local_storage::{Kind, LocalStorage};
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
    Uninstall(
        AppIdentity,
        Result<(AppInventory, UninstallOutcome), String>,
    ),
    Cleanup(AppInventory, Result<CleanupReport, String>),
}

struct SizeWorker {
    results: Receiver<(usize, Option<u64>)>,
    cancelled: Arc<AtomicBool>,
    priority: Arc<AtomicUsize>,
}

impl Drop for SizeWorker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct AppsTab {
    pub(super) storage: Option<LocalStorage>,
    startup: super::startup::Startup,
    startup_open: bool,
    inventory: AppInventory,
    view: View,
    largest_first: bool,
    sizes: Option<SizeWorker>,
    search: String,
    leftovers_search: String,
    startup_search: String,
    current: Option<AppIdentity>,
    selected: HashSet<LeftoverTarget>,
    confirmation: Option<Action>,
    worker: Option<Receiver<Completed>>,
    busy_text: String,
    loaded: bool,
    message: Option<(String, egui::Color32)>,
    cleanup_report: Option<CleanupReport>,
    inventory_generation: u64,
    sizes_generation: u64,
    cached_list_key: (u64, u64, View, bool, usize, usize),
    cached_list_query: String,
    cached_list_indices: Vec<usize>,
}

impl AppsTab {
    pub fn open_startup(&mut self) {
        self.startup_open = true;
    }

    pub fn open_leftovers(&mut self, ctx: &Context) {
        self.startup_open = false;
        if self.view != View::Leftovers {
            self.view = View::Leftovers;
            self.current = None;
            self.selected.clear();
        }
        self.refresh(ctx);
    }
    fn set_inventory(&mut self, inventory: AppInventory, ctx: &Context) {
        self.sizes = None;
        self.inventory = inventory;
        self.inventory_generation = self.inventory_generation.wrapping_add(1);
        let mut jobs: VecDeque<_> = self
            .inventory
            .installed
            .iter()
            .enumerate()
            .filter_map(|(i, app)| {
                matches!(app.size, AppSize::Pending)
                    .then(|| app.size_folder.clone().map(|path| (i, path)))
                    .flatten()
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let (tx, results) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let priority = Arc::new(AtomicUsize::new(usize::MAX));
        let worker = SizeWorker {
            results,
            cancelled: cancelled.clone(),
            priority: priority.clone(),
        };
        let ctx = ctx.clone();
        if std::thread::Builder::new()
            .name("app-sizes".into())
            .spawn(move || {
                while !cancelled.load(Ordering::Relaxed) && !jobs.is_empty() {
                    let selected = priority.load(Ordering::Relaxed);
                    let next = jobs.iter().position(|(i, _)| *i == selected).unwrap_or(0);
                    let Some((i, path)) = jobs.remove(next) else {
                        break;
                    };
                    let bytes = apps::folder_bytes(&path, &cancelled);
                    if tx.send((i, bytes)).is_err() {
                        break;
                    }
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
            })
            .is_ok()
        {
            self.sizes = Some(worker);
        } else {
            for app in &mut self.inventory.installed {
                if matches!(app.size, AppSize::Pending) {
                    app.size = AppSize::Unknown;
                }
            }
        }
    }

    fn poll_sizes(&mut self) {
        let mut updated = false;
        if let Some(worker) = &self.sizes {
            loop {
                match worker.results.try_recv() {
                    Ok((i, bytes)) => {
                        if let Some(app) = self.inventory.installed.get_mut(i) {
                            app.size = bytes.map_or(AppSize::Unknown, AppSize::Folder);
                            updated = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.sizes = None;
                        for app in &mut self.inventory.installed {
                            if matches!(app.size, AppSize::Pending) {
                                app.size = AppSize::Unknown;
                                updated = true;
                            }
                        }
                        break;
                    }
                }
            }
        }
        if updated {
            self.sizes_generation = self.sizes_generation.wrapping_add(1);
        }
    }

    pub fn refresh(&mut self, ctx: &Context) {
        if self.confirmation.is_some() {
            return;
        }
        if self.startup_open {
            self.startup.refresh(ctx);
            return;
        }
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
        if !self.loaded && !self.startup_open {
            self.refresh(ui.ctx());
        }
        self.poll_sizes();
        ui.add_enabled_ui(self.confirmation.is_none(), |ui| {
            self.toolbar(ui);
            if self.startup_open {
                self.startup.show(ui, &self.startup_search);
                return;
            }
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
                    if self.view == View::Installed {
                        ScrollArea::vertical()
                            .id_salt("installed_details")
                            .show(ui, |ui| self.details(ui));
                    } else {
                        self.details(ui);
                    }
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
                if ui
                    .selectable_label(!self.startup_open && self.view == view, label)
                    .clicked()
                    && (self.view != view || self.startup_open)
                {
                    if view == View::Leftovers {
                        self.open_leftovers(ui.ctx());
                    } else {
                        self.startup_open = false;
                        self.view = view;
                        self.current = None;
                        self.selected.clear();
                    }
                }
            }
            if ui.selectable_label(self.startup_open, "Startup").clicked() {
                self.startup_open = true;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(self.worker.is_none(), Button::new("Refresh"))
                    .clicked()
                {
                    self.refresh(ui.ctx());
                }
                ui.add(
                    egui::TextEdit::singleline(if self.startup_open {
                        &mut self.startup_search
                    } else if self.view == View::Leftovers {
                        &mut self.leftovers_search
                    } else {
                        &mut self.search
                    })
                    .desired_width(ui.available_width().clamp(60.0, 170.0))
                    .hint_text(if self.startup_open {
                        "Find a startup entry"
                    } else if self.view == View::Leftovers {
                        "Find an app or path"
                    } else {
                        "Find an app"
                    }),
                );
            });
        });
        ui.add_space(8.0);
    }

    fn feedback(&mut self, ui: &mut Ui) {
        let mut open_backup = None;
        if self.worker.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&self.busy_text);
            });
        }
        if let Some((message, color)) = &self.message {
            ui.colored_label(*color, message);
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
                if ui
                    .button("Open registry backups")
                    .on_hover_text(folder.display().to_string())
                    .clicked()
                {
                    open_backup = Some(folder.clone());
                }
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
        if let Some(folder) = open_backup {
            self.open_location(&folder);
        }
    }

    fn open_location(&mut self, path: &std::path::Path) {
        if let Err(error) = crate::cleaner::open_in_explorer(path) {
            self.message = Some((error.to_string(), theme::STATUS_ERR));
        }
    }

    fn app_list(&mut self, ui: &mut Ui) {
        if self.view == View::Installed {
            ui.checkbox(&mut self.largest_first, "Largest first");
        }
        let raw_query = match self.view {
            View::Installed => self.search.as_str(),
            View::Leftovers => self.leftovers_search.as_str(),
        };
        let cache_key = (
            self.inventory_generation,
            if self.view == View::Installed && self.largest_first {
                self.sizes_generation
            } else {
                0
            },
            self.view,
            self.largest_first,
            self.inventory.installed.len(),
            self.inventory.removed.len(),
        );
        if self.cached_list_key != cache_key || self.cached_list_query != raw_query {
            let query = raw_query.trim().to_lowercase();
            let matches = |app: &AppIdentity| {
                query.is_empty()
                    || app.name.to_lowercase().contains(&query)
                    || app.publisher.to_lowercase().contains(&query)
                    || app.source.label().to_lowercase().contains(&query)
            };
            let mut indices: Vec<usize> = match self.view {
                View::Installed => self
                    .inventory
                    .installed
                    .iter()
                    .enumerate()
                    .filter(|(_, app)| {
                        matches(&app.identity) || app.version.to_lowercase().contains(&query)
                    })
                    .map(|(idx, _)| idx)
                    .collect(),
                View::Leftovers => self
                    .inventory
                    .removed
                    .iter()
                    .enumerate()
                    .filter(|(_, app)| {
                        matches(&app.identity)
                            || app
                                .leftovers
                                .iter()
                                .any(|item| item.location().to_lowercase().contains(&query))
                    })
                    .map(|(idx, _)| idx)
                    .collect(),
            };
            if self.view == View::Installed && self.largest_first {
                let installed = &self.inventory.installed;
                indices.sort_by_cached_key(|&idx| {
                    std::cmp::Reverse(installed.get(idx).and_then(|app| match app.size {
                        AppSize::Reported(bytes) | AppSize::Folder(bytes) => Some(bytes),
                        _ => None,
                    }))
                });
            }
            self.cached_list_indices = indices;
            self.cached_list_key = cache_key;
            self.cached_list_query.clear();
            self.cached_list_query.push_str(raw_query);
        }
        if self.cached_list_indices.is_empty() {
            ui.label(if self.worker.is_some() {
                "Scanning…"
            } else if !raw_query.trim().is_empty() {
                "No matching apps."
            } else if self.view == View::Installed {
                "No installed apps were found."
            } else {
                "No leftovers found for tracked apps. Refresh Apps after uninstalling a program."
            });
            return;
        }
        let view = self.view;
        let indices = &self.cached_list_indices;
        let installed = &self.inventory.installed;
        let removed = &self.inventory.removed;
        let current = &mut self.current;
        let selected_leftovers = &mut self.selected;
        ScrollArea::vertical()
            .id_salt(("apps_list", view == View::Leftovers))
            .auto_shrink([false, false])
            .show_rows(ui, 44.0, indices.len(), |ui, range| {
                for &idx in &indices[range] {
                    let (app, entry, leftover_count) = match view {
                        View::Installed => {
                            let Some(entry) = installed.get(idx) else {
                                continue;
                            };
                            (&entry.identity, Some(entry), None)
                        }
                        View::Leftovers => {
                            let Some(entry) = removed.get(idx) else {
                                continue;
                            };
                            (&entry.identity, None, Some(entry.leftovers.len()))
                        }
                    };
                    let selected = current.as_ref() == Some(app);
                    if ui
                        .push_id((app.source, &app.key), |ui| {
                            app_row(ui, app, entry, leftover_count, selected)
                        })
                        .inner
                        && !selected
                    {
                        *current = Some(app.clone());
                        selected_leftovers.clear();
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
                let Some((index, entry)) = self
                    .inventory
                    .installed
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| entry.identity == *app)
                else {
                    return;
                };
                if let Some(worker) = &self.sizes {
                    worker.priority.store(index, Ordering::Relaxed);
                }
                info_card(ui, &entry.identity, Some(entry));
                if entry.uninstall_available {
                    if ui
                        .add_enabled(
                            self.worker.is_none(),
                            Button::new(
                                RichText::new("Uninstall…")
                                    .strong()
                                    .color(theme::STATUS_ERR),
                            ),
                        )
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
                match leftover_details(ui, entry, &mut self.selected, self.worker.is_none()) {
                    Some(LeftoverAction::Review) => {
                        let targets = entry
                            .leftovers
                            .iter()
                            .filter(|item| self.selected.contains(&item.target))
                            .map(|item| item.target.clone())
                            .collect();
                        self.confirmation = Some(Action::Cleanup(app.clone(), targets));
                    }
                    Some(LeftoverAction::Open(path)) => self.open_location(&path),
                    None => {}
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
        let (app, title, button) = match action {
            Action::Uninstall(app) => (app, "Confirm uninstall", "Uninstall"),
            Action::Cleanup(app, _) => (app, "Clean selected leftovers?", "Clean selected items"),
        };
        egui::Window::new(title)
            .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                Frame::none().inner_margin(Margin::same(16.0)).show(ui, |ui| {
                    ui.set_max_width(410.0);
                    let entry = self.inventory.installed.iter().find(|entry| &entry.identity == app);
                    ui.horizontal(|ui| {
                        super::app_icons::show(ui, 38.0, &app.name, entry.and_then(|e| e.icon.as_ref()));
                        ui.vertical(|ui| {
                            ui.add(egui::Label::new(RichText::new(&app.name).heading()).wrap());
                            let metadata = match entry.filter(|e| !e.version.is_empty()) {
                                Some(e) => format!("{} · Version {}", app.source.label(), e.version),
                                None => app.source.label().to_owned(),
                            };
                            ui.label(RichText::new(metadata).small().color(theme::TEXT_SECONDARY));
                        });
                    });
                    ui.separator();
                    match action {
                        Action::Uninstall(_) => {
                            let description = match app.source {
                                apps::AppSource::Store => "Windows will remove this Store package for the current user.",
                                apps::AppSource::ScoopUser | apps::AppSource::ScoopGlobal => "Scoop will uninstall this package. Global packages may require administrator approval.",
                                _ => "The app’s uninstaller will open. Follow its prompts to finish removal.",
                            };
                            ui.label(description);
                            ui.small("App data may be removed. You can review any detected leftovers afterward.");
                        }
                        Action::Cleanup(_, selected) => {
                            ui.label(format!(
                                "{} selected items. Files and folders go to the Recycle Bin. Registry keys are backed up before removal.",
                                selected.len()
                            ));
                            ScrollArea::vertical().max_height(145.0).show(ui, |ui| {
                                for target in selected {
                                    ui.add(egui::Label::new(RichText::new(target.location()).small()).wrap());
                                }
                            });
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
            if let Some(action) = self.confirmation.take() {
                self.message = None;
                self.cleanup_report = None;
                match action {
                    Action::Uninstall(app) => {
                        self.run(ctx, format!("Uninstalling {}…", app.name), move || {
                            let result = apps::uninstall(&app);
                            Completed::Uninstall(app, result)
                        })
                    }
                    Action::Cleanup(app, targets) => {
                        self.run(ctx, "Cleaning selected leftovers", move || {
                            let result = apps::cleanup(&app, &targets);
                            Completed::Cleanup(apps::refresh(), result)
                        })
                    }
                }
            }
        }
    }

    fn run(
        &mut self,
        ctx: &Context,
        busy: impl Into<String>,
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
                self.busy_text = busy.into();
                self.worker = Some(rx);
            }
            Err(error) => {
                self.message = Some((
                    format!("Could not start Apps task · {error}"),
                    theme::STATUS_ERR,
                ))
            }
        }
    }

    pub(super) fn poll(&mut self, ctx: &Context) {
        let Some(worker) = &self.worker else { return };
        let result = match worker.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                self.message = Some((
                    "The Apps task ended before returning a result.".into(),
                    theme::STATUS_ERR,
                ));
                return;
            }
        };
        self.worker = None;
        match result {
            Completed::Refresh(inventory) => self.set_inventory(inventory, ctx),
            Completed::Uninstall(app, Ok((inventory, outcome))) => {
                let has_leftovers = inventory.removed.iter().any(|group| group.identity == app);
                if has_leftovers
                    && outcome == UninstallOutcome::Removed
                    && self.view == View::Installed
                    && self.current.as_ref() == Some(&app)
                {
                    self.view = View::Leftovers;
                    self.leftovers_search.clear();
                }
                let (detail, color) = match outcome {
                    UninstallOutcome::Removed if has_leftovers => ("Removed. Leftovers are available for review.", theme::STATUS_OK),
                    UninstallOutcome::Removed => ("Removed.", theme::STATUS_OK),
                    UninstallOutcome::RestartRequired => ("A restart is required. Refresh Apps after restarting Windows.", theme::TEXT_SECONDARY),
                    UninstallOutcome::Cancelled => ("Uninstall cancelled.", theme::TEXT_SECONDARY),
                    UninstallOutcome::Unverified => ("Removal could not be confirmed. Refresh Apps after the uninstaller finishes.", theme::TEXT_SECONDARY),
                };
                if let Some(store) = &self.storage {
                    store.record(
                        Kind::Operation,
                        format!("Uninstall {}", app.name),
                        None,
                        detail,
                    );
                }
                self.set_inventory(inventory, ctx);
                self.message = Some((format!("{} · {detail}", app.name), color));
            }
            Completed::Cleanup(inventory, result) => {
                self.selected.clear();
                self.set_inventory(inventory, ctx);
                match result {
                    Ok(report) => {
                        let feedback = cleanup_feedback(&report);
                        if let Some(store) = &self.storage {
                            store.record(
                                Kind::Operation,
                                "App leftovers cleanup",
                                None,
                                feedback.0.clone(),
                            );
                        }
                        self.message = Some(feedback);
                        self.cleanup_report = Some(report);
                    }
                    Err(error) => {
                        if let Some(store) = &self.storage {
                            store.record(
                                Kind::Operation,
                                "App leftovers cleanup",
                                None,
                                "Cleanup failed. Open Apps for the error details.",
                            );
                        }
                        self.message = Some((error, theme::STATUS_ERR));
                    }
                }
            }
            Completed::Uninstall(app, Err(error)) => {
                if let Some(store) = &self.storage {
                    store.record(
                        Kind::Operation,
                        format!("Uninstall {}", app.name),
                        None,
                        "Uninstall failed.",
                    );
                }
                self.message = Some((format!("{} · {error}", app.name), theme::STATUS_ERR));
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
        let leftovers = self
            .inventory
            .removed
            .iter()
            .find(|entry| Some(&entry.identity) == self.current.as_ref());
        self.selected.retain(|target| {
            self.view == View::Leftovers
                && leftovers
                    .is_some_and(|entry| entry.leftovers.iter().any(|item| &item.target == target))
        });
    }
}

fn cleanup_feedback(report: &CleanupReport) -> (String, egui::Color32) {
    let processed = report.recycled + report.registry_removed;
    let skipped = report.skipped.len();
    if processed == 0 {
        let message = if skipped == 0 {
            "No items were removed.".into()
        } else {
            format!("No items were removed · {skipped} skipped")
        };
        return (message, theme::STATUS_ERR);
    }
    let summary = format!(
        "{} items recycled · {} registry keys removed",
        report.recycled, report.registry_removed
    );
    if skipped == 0 {
        (summary, theme::STATUS_OK)
    } else {
        (
            format!("{summary} · {skipped} skipped"),
            theme::ACCENT_LIGHT,
        )
    }
}

fn size_label(size: AppSize) -> String {
    match size {
        AppSize::Reported(bytes) | AppSize::Folder(bytes) => crate::types::format_bytes(bytes),
        AppSize::Pending => "Measuring…".into(),
        AppSize::Unknown => "Unavailable".into(),
    }
}

fn version_label(entry: &InstalledApp) -> &str {
    if entry.version.trim().is_empty() {
        "Unavailable"
    } else {
        &entry.version
    }
}

fn app_row(
    ui: &mut Ui,
    app: &AppIdentity,
    entry: Option<&InstalledApp>,
    leftover_count: Option<usize>,
    selected: bool,
) -> bool {
    let source = app.source.label();
    let subtitle = if let Some(entry) = entry {
        format!("{source} · Version {}", version_label(entry))
    } else if let Some(count) = leftover_count {
        format!(
            "{source} · {count} {}",
            if count == 1 { "item" } else { "items" }
        )
    } else {
        source.to_owned()
    };
    let size = entry.map(|e| size_label(e.size));
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            selected,
            format!(
                "{} · {} · {}",
                app.name,
                subtitle,
                size.as_deref().unwrap_or_default()
            ),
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
    super::app_icons::paint(ui, tile, &app.name, entry.and_then(|e| e.icon.as_ref()));
    let label_x = tile.right() + 9.0;
    let mut right = rect.right() - 8.0;
    if let Some(size) = &size {
        let drawn = painter.text(
            egui::pos2(right, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            size,
            egui::FontId::proportional(12.0),
            theme::TEXT_PRIMARY,
        );
        right = drawn.left() - 8.0;
    }
    for (label, offset, size, color) in [
        (&*app.name, 5.0, 14.0, theme::TEXT_PRIMARY),
        (subtitle.as_str(), 24.0, 11.0, theme::TEXT_SECONDARY),
    ] {
        let text = egui::WidgetText::from(RichText::new(label).size(size)).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (right - label_x).max(1.0),
            egui::TextStyle::Body,
        );
        painter.galley(egui::pos2(label_x, rect.top() + offset), text, color);
    }
    response
        .on_hover_text(format!("{}\n{}", app.name, subtitle))
        .clicked()
}

fn info_card(ui: &mut Ui, app: &AppIdentity, entry: Option<&InstalledApp>) {
    Frame::none()
        .fill(theme::CARD_BG)
        .rounding(theme::CARD_ROUNDING)
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                super::app_icons::show(ui, 34.0, &app.name, entry.and_then(|e| e.icon.as_ref()));
                ui.add(egui::Label::new(RichText::new(&app.name).heading()).wrap());
            });
            let mut details = app.source.label().to_owned();
            if !app.publisher.is_empty() {details.push_str(" · ");details.push_str(&app.publisher);}
            ui.label(RichText::new(details).color(theme::TEXT_SECONDARY));
            if let Some(entry) = entry {
                ui.separator();
                egui::Grid::new("installed_app_metadata").spacing([18.0, 5.0]).show(ui, |ui| {
                    ui.label("Version");
                    ui.add(egui::Label::new(version_label(entry)).selectable(true).wrap());
                    ui.end_row();
                    let label = match entry.size {
                        AppSize::Reported(_) => "Installer estimate",
                        AppSize::Folder(_) | AppSize::Pending => "Install folder size",
                        AppSize::Unknown => "Install size",
                    };
                    ui.label(label);
                    ui.label(size_label(entry.size)).on_hover_text("Folder sizes count regular files in the installation folder and skip linked folders. Unavailable sizes could not be determined.");
                    ui.end_row();
                });
            }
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

enum LeftoverAction {
    Review,
    Open(std::path::PathBuf),
}

fn update_leftover_selection(
    selected: &mut HashSet<LeftoverTarget>,
    app: &RemovedApp,
    target: &LeftoverTarget,
    checked: bool,
) {
    if checked {
        selected.extend(
            app.leftovers
                .iter()
                .map(|item| &item.target)
                .filter(|other| *other == target || target.contains(other))
                .cloned(),
        );
    } else {
        selected
            .retain(|other| other != target && !other.contains(target) && !target.contains(other));
    }
}

fn leftover_details(
    ui: &mut Ui,
    app: &RemovedApp,
    selected: &mut HashSet<LeftoverTarget>,
    ready: bool,
) -> Option<LeftoverAction> {
    info_card(ui, &app.identity, None);
    ui.label(RichText::new(format!("Leftover items ({})", app.leftovers.len())).strong());
    ui.label(
        RichText::new("Selecting a folder includes its contents.").color(theme::TEXT_SECONDARY),
    );
    ui.add_space(4.0);
    let height = (ui.available_height() - 54.0).max(0.0);
    let mut action = None;
    ScrollArea::vertical()
        .id_salt(("app_leftovers", app.identity.source, &app.identity.key))
        .auto_shrink([false, true])
        .max_height(height)
        .show(ui, |ui| {
            for item in &app.leftovers {
                ui.push_id(&item.target, |ui| {
                    let mut checked = selected.contains(&item.target);
                    let location = item.location();
                    Frame::none()
                        .fill(if checked {
                            theme::CLEANER_SOFT_BG
                        } else {
                            theme::CARD_BG
                        })
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            if checked {
                                theme::CLEANER_BORDER
                            } else {
                                theme::BORDER
                            },
                        ))
                        .rounding(6.0)
                        .inner_margin(Margin::same(8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .add_enabled(
                                        ready,
                                        egui::Checkbox::new(&mut checked, item.label),
                                    )
                                    .changed()
                                {
                                    update_leftover_selection(selected, app, &item.target, checked);
                                }
                                let open_target = match &item.target {
                                    LeftoverTarget::Folder(path) => Some(path.as_path()),
                                    LeftoverTarget::File(path) => path.parent(),
                                    LeftoverTarget::UserRegistry(_) => None,
                                };
                                if let Some(path) = open_target {
                                    if ui.small_button("Open folder").clicked() {
                                        action = Some(LeftoverAction::Open(path.to_path_buf()));
                                    }
                                }
                                if ui.small_button("Copy path").clicked() {
                                    ui.ctx().copy_text(location.clone());
                                }
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(location).small().color(theme::TEXT_SECONDARY),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                });
            }
        });
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(format!("{} selected", selected.len())).strong());
        if ui
            .add_enabled(ready && !selected.is_empty(), Button::new("Clear"))
            .clicked()
        {
            selected.clear();
        }
        if ui
            .add_enabled(
                ready && !selected.is_empty(),
                Button::new("Review cleanup…"),
            )
            .clicked()
        {
            action = Some(LeftoverAction::Review);
        }
    });
    action
}

#[cfg(test)]
mod uninstall_tests {
    use super::*;

    fn identity(name: &str) -> AppIdentity {
        AppIdentity {
            name: name.into(),
            key: name.into(),
            source: apps::AppSource::DesktopUser,
            publisher: String::new(),
            install_dir: None,
        }
    }

    #[test]
    fn refresh_shortcut_waits_for_uninstall_confirmation() {
        let mut tab = AppsTab {
            confirmation: Some(Action::Uninstall(identity("Example"))),
            ..Default::default()
        };
        tab.refresh(&Context::default());
        assert!(tab.worker.is_none());
        assert!(!tab.loaded);
    }

    #[test]
    fn completion_only_opens_leftovers_for_the_confirmed_app() {
        let target = identity("Uninstalled");
        for selected in [target.clone(), identity("Other")] {
            let (tx, rx) = mpsc::channel();
            let mut tab = AppsTab {
                worker: Some(rx),
                current: Some(selected.clone()),
                ..Default::default()
            };
            let inventory = AppInventory {
                removed: vec![RemovedApp {
                    identity: target.clone(),
                    leftovers: Vec::new(),
                }],
                installed: vec![InstalledApp {
                    identity: identity("Other"),
                    version: String::new(),
                    size: AppSize::Unknown,
                    size_folder: None,
                    uninstall_available: true,
                    icon: None,
                }],
                ..Default::default()
            };
            tx.send(Completed::Uninstall(
                target.clone(),
                Ok((inventory, UninstallOutcome::Removed)),
            ))
            .ok()
            .unwrap();
            tab.poll(&Context::default());
            assert_eq!(tab.view == View::Leftovers, selected == target);
            assert_eq!(tab.current, Some(selected));
            assert!(tab.message.unwrap().0.starts_with(&target.name));
        }
    }

    #[test]
    #[cfg(windows)]
    fn leftover_selection_tracks_nested_items_and_feedback_reports_partial_cleanup() {
        let parent = LeftoverTarget::Folder(r"C:\Data\Example Editor".into());
        let models = LeftoverTarget::Folder(r"C:\Data\Example Editor\Models".into());
        let profiles = LeftoverTarget::Folder(r"C:\Data\Example Editor\Profiles".into());
        let app = RemovedApp {
            identity: identity("Example Editor"),
            leftovers: [&parent, &models, &profiles]
                .into_iter()
                .map(|target| apps::Leftover {
                    target: target.clone(),
                    label: "App data",
                })
                .collect(),
        };
        let mut selection = HashSet::new();
        update_leftover_selection(&mut selection, &app, &parent, true);
        assert_eq!(selection.len(), 3);
        update_leftover_selection(&mut selection, &app, &models, false);
        assert_eq!(selection, HashSet::from([profiles]));

        let mut report = CleanupReport {
            skipped: vec!["Folder changed".into()],
            ..Default::default()
        };
        assert_eq!(cleanup_feedback(&report).1, theme::STATUS_ERR);
        report.recycled = 1;
        let (message, color) = cleanup_feedback(&report);
        assert_eq!(color, theme::ACCENT_LIGHT);
        assert!(message.contains("1 skipped"));
    }

    #[test]
    fn leftover_paths_and_review_fit_the_details_pane() {
        let context = Context::default();
        theme::apply_theme(&context);
        let app = RemovedApp {
            identity: identity("Example editor with a long display name"),
            leftovers: (0..12)
                .map(|index| apps::Leftover {
                    target: LeftoverTarget::Folder(std::path::PathBuf::from(format!(
                        r"C:\Users\Example\AppData\Roaming\ExampleEditor\VeryLongCacheDirectoryNameThatShouldWrapInsteadOfOverflowing\Entry{index}"
                    ))),
                    label: "Former installation folder",
                })
                .collect(),
        };
        for width in [320.0, 430.0, 600.0] {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 380.0));
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let max = ui.max_rect();
                        let mut selection = HashSet::from([app.leftovers[0].target.clone()]);
                        leftover_details(ui, &app, &mut selection, true);
                        assert!(
                            ui.min_rect().right() <= max.right() + 1.0,
                            "{:?}",
                            ui.min_rect()
                        );
                        assert!(
                            ui.min_rect().bottom() <= max.bottom() + 1.0,
                            "{:?}",
                            ui.min_rect()
                        );
                    });
                },
            );
            assert!(output.shapes.iter().any(|shape| match &shape.shape {
                egui::Shape::Text(text) => text.galley.text() == "Review cleanup…",
                _ => false,
            }));
        }
    }
}
