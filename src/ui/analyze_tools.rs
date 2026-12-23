use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use egui::{
    Align, Button, Checkbox, CursorIcon, Frame, Layout, Margin, RichText, Rounding, ScrollArea,
    Sense, Stroke, Ui, Vec2,
};

use crate::cleaner;
use crate::types::CleanerError;

use super::theme::{self, ActionStyle};

type RecycleResults = Vec<(PathBuf, Result<(), CleanerError>)>;
type FileUsers = Result<Vec<String>, CleanerError>;

#[derive(Clone, Copy)]
pub struct AnalyzeToolsOptions {
    pub selection_is_dir: bool,
    pub show_selection_bar: bool,
    pub show_file_use_bar: bool,
}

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
        options: AnalyzeToolsOptions,
    ) -> Vec<PathBuf> {
        let moved = self.poll();
        if self.busy() {
            Frame::none()
                .fill(theme::CLEANER_SOFT_BG)
                .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
                .rounding(Rounding::same(7.0))
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Moving items to Recycle Bin…")
                                .size(11.5)
                                .color(theme::CLEANER_ACCENT_LIGHT),
                        );
                    });
                });
            ui.add_space(4.0);
        }

        let available = !scan_active && !self.busy();
        if options.show_selection_bar && !self.selected.is_empty() {
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                .rounding(Rounding::same(7.0))
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{} selected", self.selected.len()))
                                .size(11.5)
                                .strong()
                                .color(theme::ACCENT_LIGHT),
                        );
                        if theme::action_button(
                            ui,
                            "Review Recycle Bin move",
                            Vec2::new(152.0, 22.0),
                            ActionStyle::EmeraldSubtle,
                            available,
                        )
                        .clicked()
                        {
                            self.review = self.selected.iter().cloned().collect();
                            self.review.sort();
                        }
                        if theme::action_button(
                            ui,
                            "Clear selection",
                            Vec2::new(96.0, 22.0),
                            ActionStyle::Neutral,
                            available,
                        )
                        .clicked()
                        {
                            self.selected.clear();
                            self.review.clear();
                            self.generation = self.generation.wrapping_add(1);
                        }
                    });
                });
            ui.add_space(4.0);
        }
        if available && !self.review.is_empty() {
            self.show_review(ui);
            ui.add_space(4.0);
        }
        if !self.recycle_errors.is_empty() {
            let mut dismiss = false;
            Frame::none()
                .fill(theme::MUTED_BG)
                .stroke(Stroke::new(1.0_f32, theme::MUTED_BORDER))
                .rounding(Rounding::same(7.0))
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} item(s) could not be moved to Recycle Bin",
                                self.recycle_errors.len()
                            ))
                            .size(11.5)
                            .strong()
                            .color(theme::STATUS_ERR),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::action_button(
                                ui,
                                "Dismiss",
                                Vec2::new(62.0, 20.0),
                                ActionStyle::Neutral,
                                true,
                            )
                            .clicked()
                            {
                                dismiss = true;
                            }
                        });
                    });
                    egui::CollapsingHeader::new(
                        RichText::new("Show details")
                            .size(11.0)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .id_salt("recycle_errors_header")
                    .show(ui, |ui| {
                        ScrollArea::vertical()
                            .id_salt("recycle_errors")
                            .max_height(75.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for error in &self.recycle_errors {
                                    ui.label(
                                        RichText::new(error)
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    );
                                }
                            });
                    });
                });
            if dismiss {
                self.recycle_errors.clear();
            }
            ui.add_space(4.0);
        }

        if let Some((title, description)) = cleaner::file_context(selection.unwrap_or(directory)) {
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::CLEANER_BORDER))
                .rounding(Rounding::same(7.0))
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(title)
                                .size(11.5)
                                .strong()
                                .color(theme::CLEANER_ACCENT_LIGHT),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(description)
                                    .size(11.0)
                                    .color(theme::TEXT_SECONDARY),
                            )
                            .truncate(),
                        )
                        .on_hover_text(description);
                    });
                });
            ui.add_space(4.0);
        }
        if options.show_file_use_bar {
            if let Some(path) = selection {
                self.show_file_use(ui, path, options.selection_is_dir);
            }
        }
        moved
    }

    /// Compact inline focused-item controls rendered right-aligned inside the Analyze mode bar
    /// when Space Explorer is active, avoiding vertical layout shifts on click / double-click.
    /// Returns `true` when the user clicked the focused item name to copy its full path.
    pub fn show_inline_file_use(&mut self, ui: &mut Ui, path: &Path, is_dir: bool) -> bool {
        let mut copy_clicked = false;
        let checking = self.users_job.is_some();
        let recyclable = cleaner::is_analyze_recyclable(path);

        // Drawn right-to-left inside the caller's right-aligned container.
        if !is_dir && ui.available_width() >= 90.0 {
            if checking {
                ui.label(
                    RichText::new("Checking…")
                        .size(10.5)
                        .color(theme::TEXT_SECONDARY),
                );
                ui.spinner();
            } else if theme::action_button(
                ui,
                "Check file use",
                Vec2::new(88.0, 22.0),
                ActionStyle::Neutral,
                true,
            )
            .on_hover_text("Check which Windows programs currently have this file open")
            .clicked()
            {
                let request = path.to_owned();
                self.users_job = Some((
                    path.to_owned(),
                    start_job(ui, move || cleaner::find_file_users(&request)),
                ));
                self.users = None;
            }
        }

        if ui.available_width() >= 54.0 {
            if let Some((checked, result)) = &self.users {
                if checked == path {
                    let (short_msg, full_msg, color) = match result {
                        Ok(owners) if owners.is_empty() => (
                            "No open handles".to_owned(),
                            "Windows reported no programs using this file".to_owned(),
                            theme::STATUS_OK,
                        ),
                        Ok(owners) => {
                            let full = format!("In use by {}", owners.join(", "));
                            (full.clone(), full, theme::ACCENT_LIGHT)
                        }
                        Err(error) => {
                            let full = error.to_string();
                            (full.clone(), full, theme::STATUS_ERR)
                        }
                    };
                    ui.add(
                        egui::Label::new(RichText::new(short_msg).size(10.5).color(color))
                            .truncate(),
                    )
                    .on_hover_text(full_msg);
                }
            }
        }

        if !recyclable && ui.available_width() >= 64.0 {
            theme::draw_pill_badge(
                ui,
                "View-only",
                theme::ACCENT_SOFT_BG,
                theme::ACCENT_BORDER,
                theme::ACCENT_LIGHT,
            );
        }

        if ui.available_width() >= 90.0 {
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            let resp = ui
                .add(
                    egui::Label::new(
                        RichText::new(name)
                            .size(11.0)
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate()
                    .sense(Sense::click()),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!("{}\nClick to copy path", path.display()));
            if resp.clicked() {
                ui.ctx().copy_text(path.display().to_string());
                copy_clicked = true;
            }
        }
        copy_clicked
    }

    /// Removes any recycled paths (and their descendants) from the active batch selection
    /// and clears stale file-use inspection results.
    pub fn purge_recycled(&mut self, moved: &[PathBuf]) {
        if moved.is_empty() {
            return;
        }
        let before = self.selected.len();
        self.selected
            .retain(|sel| !moved.iter().any(|m| is_same_or_descendant(sel, m)));
        if self.selected.len() != before {
            self.generation = self.generation.wrapping_add(1);
        }
        if self
            .users
            .as_ref()
            .is_some_and(|(checked, _)| moved.iter().any(|m| is_same_or_descendant(checked, m)))
        {
            self.users = None;
        }
    }

    fn show_review(&mut self, ui: &mut Ui) {
        Frame::none()
            .fill(theme::MUTED_BG)
            .stroke(Stroke::new(1.0_f32, theme::MUTED_BORDER))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(10.0, 8.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Move {} selected item(s) to Recycle Bin?",
                            self.review.len()
                        ))
                        .size(12.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                    );
                    if theme::action_button(
                        ui,
                        "Move to Recycle Bin",
                        Vec2::new(134.0, 24.0),
                        ActionStyle::DangerSolid,
                        true,
                    )
                    .clicked()
                    {
                        let paths = std::mem::take(&mut self.review);
                        self.recycle_errors.clear();
                        self.recycle_job =
                            Some(start_job(ui, move || cleaner::recycle_analyze_items(paths)));
                    }
                    if theme::action_button(
                        ui,
                        "Cancel",
                        Vec2::new(62.0, 24.0),
                        ActionStyle::Neutral,
                        true,
                    )
                    .clicked()
                    {
                        self.review.clear();
                    }
                });
                if !self.review.is_empty() {
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("recycle_review")
                        .max_height(72.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for path in &self.review {
                                let name = path.display().to_string();
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&name)
                                            .size(11.0)
                                            .color(theme::TEXT_SECONDARY),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(name);
                            }
                        });
                }
            });
    }

    fn show_file_use(&mut self, ui: &mut Ui, path: &Path, is_dir: bool) {
        ui.horizontal(|ui| {
            let checking = self.users_job.is_some();
            if checking {
                ui.spinner();
            }
            if !is_dir
                && ui
                    .add_enabled(!checking, Button::new("Check file use"))
                    .on_hover_text("Check which Windows programs currently have this file open")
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
                theme::draw_pill_badge(
                    ui,
                    "View-only",
                    theme::ACCENT_SOFT_BG,
                    theme::ACCENT_BORDER,
                    theme::ACCENT_LIGHT,
                );
            }
        });
        if let Some((checked, result)) = &self.users {
            if checked == path {
                let (message, color) = match result {
                    Ok(owners) if owners.is_empty() => (
                        "Windows reported no programs using this file".to_owned(),
                        theme::STATUS_OK,
                    ),
                    Ok(owners) => (format!("In use by {}", owners.join(", ")), theme::ACCENT_LIGHT),
                    Err(error) => (error.to_string(), theme::STATUS_ERR),
                };
                ui.add(
                    egui::Label::new(RichText::new(&message).size(11.0).color(color)).truncate(),
                )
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
                                moved.push(path);
                            }
                            Err(error) => self
                                .recycle_errors
                                .push(format!("{}: {error}", path.display())),
                        }
                    }
                    self.purge_recycled(&moved);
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

fn is_same_or_descendant(candidate: &Path, ancestor: &Path) -> bool {
    let normalize = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        if s.len() <= 3 && s.ends_with(":\\") {
            s
        } else {
            s.trim_end_matches('\\').to_owned()
        }
    };
    let c = normalize(candidate);
    let a = normalize(ancestor);
    c == a || (a.ends_with('\\') && c.starts_with(&a)) || c.starts_with(&format!("{a}\\"))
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
