use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use egui::{Button, Checkbox, Frame, Margin, RichText, ScrollArea, Ui};

use crate::cleaner;
use crate::types::CleanerError;

use super::theme;

type RecycleResults = Vec<(PathBuf, Result<(), CleanerError>)>;
type FileUsers = Result<Vec<String>, CleanerError>;

#[derive(Default)]
pub struct AnalyzeTools {
    selected: HashSet<PathBuf>,
    review: Vec<PathBuf>,
    recycle_job: Option<Receiver<RecycleResults>>,
    recycle_errors: Vec<String>,
    users_job: Option<(PathBuf, Receiver<FileUsers>)>,
    users: Option<(PathBuf, FileUsers)>,
    /// Bumped on every selection change so other views (the Space explorer) can mirror it.
    generation: u64,
}

impl AnalyzeTools {
    pub fn busy(&self) -> bool {
        self.recycle_job.is_some()
    }

    pub fn reset(&mut self) {
        self.selected.clear();
        self.generation = self.generation.wrapping_add(1);
        self.review.clear();
        self.recycle_errors.clear();
        self.users = None;
    }

    pub fn review_one(&mut self, path: PathBuf) {
        self.review = vec![path];
    }

    /// Opens the usual Recycle Bin confirmation for several items at once.
    pub fn review_many(&mut self, mut paths: Vec<PathBuf>) {
        paths.sort();
        paths.dedup();
        self.review = paths;
    }

    /// Items waiting in the Recycle Bin confirmation.
    #[cfg(test)]
    pub fn reviewing(&self) -> &[PathBuf] {
        &self.review
    }

    pub fn selection_generation(&self) -> u64 {
        self.generation
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self.selected.iter().cloned().collect();
        v.sort();
        v
    }

    /// Replaces the selection (from another view of the same scan).
    pub fn set_selection(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.selected = paths.into_iter().collect();
        self.review.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn checkbox(&mut self, ui: &mut Ui, path: &Path, safe: bool, enabled: bool) -> bool {
        let mut selected = self.selected.contains(path);
        let changed = ui
            .add_enabled(safe && enabled, Checkbox::without_text(&mut selected))
            .on_hover_text(if safe {
                "Select for batch move"
            } else {
                "View-only Windows path"
            })
            .changed();
        if changed {
            if selected {
                self.selected.insert(path.to_owned());
            } else {
                self.selected.remove(path);
            }
            self.review.clear();
            self.generation = self.generation.wrapping_add(1);
        }
        changed
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        selection: Option<&Path>,
        directory: &Path,
        scan_active: bool,
    ) -> Vec<PathBuf> {
        let moved = self.poll();
        if self.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Moving items to Recycle Bin…");
            });
        }

        let available = !scan_active && !self.busy();
        if !self.selected.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("{} selected", self.selected.len())).strong());
                if ui
                    .add_enabled(available, Button::new("Review Recycle Bin move"))
                    .clicked()
                {
                    self.review = self.selected.iter().cloned().collect();
                    self.review.sort();
                }
                if ui
                    .add_enabled(available, Button::new("Clear selection"))
                    .clicked()
                {
                    self.selected.clear();
                    self.review.clear();
                    self.generation = self.generation.wrapping_add(1);
                }
            });
        }
        if available && !self.review.is_empty() {
            self.show_review(ui);
        }
        if !self.recycle_errors.is_empty() {
            egui::CollapsingHeader::new(format!("{} skipped items", self.recycle_errors.len()))
                .show(ui, |ui| {
                    ScrollArea::vertical()
                        .id_salt("recycle_errors")
                        .max_height(75.0)
                        .show(ui, |ui| {
                            for error in &self.recycle_errors {
                                ui.label(error);
                            }
                        });
                });
        }

        if let Some((title, description)) = cleaner::file_context(selection.unwrap_or(directory)) {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(title)
                        .strong()
                        .color(theme::CLEANER_ACCENT_LIGHT),
                );
                ui.add(egui::Label::new(description).truncate())
                    .on_hover_text(description);
            });
        }
        if let Some(path) = selection {
            self.show_file_use(ui, path);
        }
        moved
    }

    fn show_review(&mut self, ui: &mut Ui) {
        Frame::none()
            .fill(theme::MUTED_BG)
            .inner_margin(Margin::same(8.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "Move {} selected item(s) to Recycle Bin?",
                        self.review.len()
                    ));
                    if ui.button("Move to Recycle Bin").clicked() {
                        let paths = std::mem::take(&mut self.review);
                        self.recycle_errors.clear();
                        self.recycle_job =
                            Some(start_job(ui, move || cleaner::recycle_analyze_items(paths)));
                    }
                    if ui.button("Cancel").clicked() {
                        self.review.clear();
                    }
                });
                ScrollArea::vertical()
                    .id_salt("recycle_review")
                    .max_height(72.0)
                    .show(ui, |ui| {
                        for path in &self.review {
                            let name = path.display().to_string();
                            ui.add(egui::Label::new(&name).truncate())
                                .on_hover_text(name);
                        }
                    });
            });
    }

    fn show_file_use(&mut self, ui: &mut Ui, path: &Path) {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.users_job.is_none(), Button::new("Check file use"))
                .clicked()
            {
                let request = path.to_owned();
                self.users_job = Some((
                    path.to_owned(),
                    start_job(ui, move || cleaner::find_file_users(&request)),
                ));
                self.users = None;
            }
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            ui.add(egui::Label::new(name).truncate())
                .on_hover_text(path.display().to_string());
            if !cleaner::is_analyze_recyclable(path) {
                ui.label("View-only");
            }
        });
        if let Some((checked, result)) = &self.users {
            if checked == path {
                let message = match result {
                    Ok(owners) if owners.is_empty() => {
                        "Windows reported no programs using this file".to_owned()
                    }
                    Ok(owners) => format!("In use by {}", owners.join(", ")),
                    Err(error) => error.to_string(),
                };
                ui.add(egui::Label::new(&message).truncate())
                    .on_hover_text(message);
            }
        }
    }

    fn poll(&mut self) -> Vec<PathBuf> {
        if let Some((path, receiver)) = &self.users_job {
            match receiver.try_recv() {
                Ok(result) => {
                    self.users = Some((path.clone(), result));
                    self.users_job = None;
                }
                Err(TryRecvError::Disconnected) => self.users_job = None,
                Err(TryRecvError::Empty) => {}
            }
        }

        let mut moved = Vec::new();
        if let Some(receiver) = &self.recycle_job {
            match receiver.try_recv() {
                Ok(results) => {
                    self.recycle_job = None;
                    for (path, result) in results {
                        match result {
                            Ok(()) => {
                                if self.selected.remove(&path) {
                                    self.generation = self.generation.wrapping_add(1);
                                }
                                moved.push(path);
                            }
                            Err(error) => self
                                .recycle_errors
                                .push(format!("{}: {error}", path.display())),
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.recycle_job = None;
                    self.recycle_errors
                        .push("Recycle worker stopped before reporting results".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        moved
    }
}

fn start_job<T: Send + 'static>(
    ui: &Ui,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    let ctx = ui.ctx().clone();
    thread::spawn(move || {
        let _ = sender.send(operation());
        ctx.request_repaint();
    });
    receiver
}
