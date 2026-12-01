use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use egui::{Context, ScrollArea, Ui};

use crate::backend::local_storage::{Kind, LocalStorage};
use crate::cleaner::{open_in_explorer, project};
use crate::types::{format_bytes, CleanerError};

#[derive(Default)]
pub struct ProjectPurge {
    pub(super) storage: Option<LocalStorage>,
    path: String,
    scan: Option<project::ProjectScan>,
    selected: HashSet<PathBuf>,
    job: Option<mpsc::Receiver<Result<Completed, CleanerError>>>,
    cancel: Option<Arc<AtomicBool>>,
    confirming: bool,
    message: Option<String>,
    failures: Vec<String>,
}

enum Completed {
    Folder(Option<PathBuf>),
    Scan(project::ProjectScan),
    Recycled(Vec<(PathBuf, Result<(), CleanerError>)>),
}

impl ProjectPurge {
    pub fn is_busy(&self) -> bool {
        self.job.is_some() || self.confirming
    }

    fn start(
        &mut self,
        ctx: &Context,
        work: impl FnOnce() -> Result<Completed, CleanerError> + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        self.job = Some(receiver);
        thread::spawn(move || {
            let _ = sender.send(work());
            ctx.request_repaint();
        });
    }

    pub fn start_scan(&mut self, ctx: &Context) {
        if self.is_busy() || self.path.trim().is_empty() {
            return;
        }
        self.scan = None;
        self.selected.clear();
        self.message = None;
        self.failures.clear();
        let root = PathBuf::from(self.path.trim());
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.start(ctx, move || {
            project::scan(&root, &cancel).map(Completed::Scan)
        });
    }

    pub fn show(&mut self, ui: &mut Ui, can_purge: bool) {
        ui.add_enabled_ui(!self.is_busy(), |ui| {
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 164.0).max(100.0);
                let path = ui.add_sized(
                    [width, 28.0],
                    egui::TextEdit::singleline(&mut self.path).hint_text(r"E:\Projects\my-project"),
                );
                if path.changed() {
                    self.scan = None;
                    self.selected.clear();
                    self.message = None;
                    self.failures.clear();
                }
                if ui.button("Browse…").clicked() {
                    self.start(ui.ctx(), || project::pick_folder().map(Completed::Folder));
                }
                if ui
                    .add_enabled(!self.path.trim().is_empty(), egui::Button::new("Scan"))
                    .clicked()
                    || (path.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                {
                    self.start_scan(ui.ctx());
                }
            });
        });
        ui.label("Find generated builds and dependencies inside the selected workspace.");
        if self.job.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                if let Some(cancel) = &self.cancel {
                    ui.label("Scanning project folders…");
                    if ui
                        .add_enabled(
                            !cancel.load(Ordering::Relaxed),
                            egui::Button::new("Cancel scan"),
                        )
                        .clicked()
                    {
                        cancel.store(true, Ordering::Relaxed);
                    }
                } else {
                    ui.label("Working…");
                }
            });
        }
        if let Some(message) = &self.message {
            ui.label(message);
        }
        let Some(scan) = &self.scan else { return };
        if scan.limited {
            ui.label("The scan reached its folder limit. Select a smaller workspace for a complete scan.");
        }
        if scan.artifacts.is_empty() {
            ui.label("No supported project artifacts found.");
            return;
        }

        let enabled = !self.is_busy();
        let mut selected_bytes = 0u64;
        ScrollArea::vertical()
            .id_salt("project-artifacts")
            .max_height((ui.available_height() - 65.0).max(80.0))
            .show_rows(ui, 46.0, scan.artifacts.len(), |ui, visible| {
                ui.add_enabled_ui(enabled, |ui| {
                    for item in &scan.artifacts[visible] {
                        ui.push_id(&item.path, |ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width(), 46.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let mut selected = self.selected.contains(&item.path);
                                    if ui.checkbox(&mut selected, "").changed() {
                                        if selected {
                                            self.selected.insert(item.path.clone());
                                        } else {
                                            self.selected.remove(&item.path);
                                        }
                                    }
                                    let width = (ui.available_width() - 64.0).max(40.0);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(width, 36.0),
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.set_width(width);
                                            let relative = item
                                                .path
                                                .strip_prefix(Path::new(self.path.trim()))
                                                .unwrap_or(&item.path);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(
                                                        relative.display().to_string(),
                                                    )
                                                    .strong(),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(item.path.display().to_string());
                                            ui.small(format!(
                                                "{}  ·  {}  ·  {} files",
                                                item.kind,
                                                format_bytes(item.bytes),
                                                item.files
                                            ));
                                        },
                                    );
                                    if ui.button("Open").clicked() {
                                        if let Err(error) = open_in_explorer(&item.path) {
                                            self.message = Some(error.to_string());
                                        }
                                    }
                                },
                            );
                        });
                    }
                });
            });
        for item in &scan.artifacts {
            if self.selected.contains(&item.path) {
                selected_bytes = selected_bytes.saturating_add(item.bytes);
            }
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(enabled, egui::Button::new("Select all"))
                .clicked()
            {
                self.selected = scan
                    .artifacts
                    .iter()
                    .map(|item| item.path.clone())
                    .collect();
            }
            if ui
                .add_enabled(
                    enabled && !self.selected.is_empty(),
                    egui::Button::new("Clear selection"),
                )
                .clicked()
            {
                self.selected.clear();
            }
            ui.label(format!(
                "{} selected · {}",
                self.selected.len(),
                format_bytes(selected_bytes)
            ));
            if ui
                .add_enabled(
                    enabled && can_purge && !self.selected.is_empty(),
                    egui::Button::new("Move to Recycle Bin…"),
                )
                .clicked()
            {
                self.confirming = true;
            }
        });
        if self.confirming {
            let mut recycle = false;
            let mut open = true;
            egui::Window::new("Recycle selected project artifacts?")
                .id(egui::Id::new("confirm_project_purge"))
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label(format!(
                        "Move {} generated folders to the Recycle Bin.",
                        self.selected.len()
                    ));
                    ui.label("You may need to rebuild the project or reinstall dependencies.");
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            self.confirming = false;
                        }
                        recycle = ui
                            .add_enabled(can_purge, egui::Button::new("Move to Recycle Bin"))
                            .clicked();
                    });
                });
            self.confirming &= open;
            if recycle {
                self.confirming = false;
                self.failures.clear();
                let root = PathBuf::from(self.path.trim());
                let paths = scan
                    .artifacts
                    .iter()
                    .filter(|item| self.selected.contains(&item.path))
                    .map(|item| item.path.clone())
                    .collect();
                self.start(ui.ctx(), move || {
                    Ok(Completed::Recycled(project::recycle(&root, paths)))
                });
            }
        }
        if !self.failures.is_empty() {
            ui.collapsing("Skipped artifacts", |ui| {
                for failure in &self.failures {
                    ui.label(failure);
                }
            });
        }
    }

    pub(super) fn poll(&mut self) {
        let Some(receiver) = &self.job else { return };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(CleanerError::Io(
                "Project task stopped unexpectedly.".into(),
            )),
        };
        self.job = None;
        self.cancel = None;
        match result {
            Ok(Completed::Folder(Some(path))) => {
                self.path = path.display().to_string();
                self.scan = None;
                self.selected.clear();
                self.message = None;
                self.failures.clear();
            }
            Ok(Completed::Folder(None)) => {}
            Ok(Completed::Scan(scan)) => {
                if let Some(store) = &self.storage {
                    let bytes = scan.artifacts.iter().fold(0_u64, |sum, item| sum.saturating_add(item.bytes));
                    let completeness = if scan.limited { " · Scan limit reached" } else { "" };
                    store.record(Kind::Scan, "Project Purge", Some(Path::new(self.path.trim())),
                        format!("{} artifact folders · {}{completeness}", scan.artifacts.len(), format_bytes(bytes)));
                }
                self.scan = Some(scan);
            }
            Ok(Completed::Recycled(results)) => {
                let mut moved = HashSet::new();
                for (path, outcome) in results {
                    match outcome {
                        Ok(()) => {
                            moved.insert(path);
                        }
                        Err(error) => self.failures.push(format!("{} · {error}", path.display())),
                    }
                }
                if let Some(scan) = &mut self.scan {
                    scan.artifacts
                        .retain(|artifact| !moved.contains(&artifact.path));
                }
                self.selected.retain(|path| !moved.contains(path));
                self.message = Some(format!(
                    "{} moved to the Recycle Bin · {} skipped",
                    moved.len(),
                    self.failures.len()
                ));
                if let (Some(store), Some(message)) = (&self.storage, &self.message) {
                    store.record(Kind::Operation, "Project Purge cleanup", Some(Path::new(self.path.trim())), message.clone());
                }
            }
            Err(error) => self.message = Some(error.to_string()),
        }
    }
}

impl Drop for ProjectPurge {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}
