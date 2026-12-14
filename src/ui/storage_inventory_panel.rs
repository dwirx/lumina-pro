use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use egui::{Align, Layout, ProgressBar, RichText, ScrollArea, Sense, Ui};

use crate::cleaner::{
    self,
    storage_inventory::{self, Folder, Group, Inventory, Size, Source, Update},
};
use crate::types::{format_bytes, AdvisoryHogKind, DeepAnalysisSnapshot};

use super::{
    storage_tab::{card, path_label},
    theme,
};

pub enum Action {
    Analyze(PathBuf),
    Review { path: PathBuf, min_mb: u64 },
    Developer(&'static str),
}

struct Job {
    receiver: Receiver<Update>,
    cancel: Arc<AtomicBool>,
}

struct DeepAnalysisJob {
    receiver: Receiver<DeepAnalysisSnapshot>,
    cancel: Arc<AtomicBool>,
}

pub struct InventoryPanel {
    inventory: Option<Inventory>,
    inventory_generation: u64,
    job: Option<Job>,
    deep_job: Option<DeepAnalysisJob>,
    deep_analysis: Option<DeepAnalysisSnapshot>,
    advisory_expanded: bool,
    pub attempted: bool,
    issue: Option<String>,
    stopped: bool,
    group: Group,
    search: String,
    cached_filter_key: (u64, Group, bool),
    cached_filter_search: String,
    cached_folder_indices: Vec<usize>,
}

impl Default for InventoryPanel {
    fn default() -> Self {
        Self {
            inventory: None,
            inventory_generation: 0,
            job: None,
            deep_job: None,
            deep_analysis: None,
            advisory_expanded: false,
            attempted: false,
            issue: None,
            stopped: false,
            group: Group::Models,
            search: String::new(),
            cached_filter_key: (0, Group::Models, false),
            cached_filter_search: String::new(),
            cached_folder_indices: Vec::new(),
        }
    }
}

impl InventoryPanel {
    pub fn start(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        self.attempted = true;
        self.issue = None;
        self.stopped = false;
        let (send, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("lumina-storage-discovery".into())
            .spawn(move || {
                storage_inventory::discover(&worker_cancel, |event| {
                    if send.send(event).is_ok() {
                        worker_ctx.request_repaint();
                    }
                });
            }) {
            Ok(_) => self.job = Some(Job { receiver, cancel }),
            Err(error) => self.issue = Some(format!("Could not start detection. {error}")),
        }

        if let Some(prev) = self.deep_job.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        let (deep_tx, deep_rx) = mpsc::channel();
        let deep_cancel = Arc::new(AtomicBool::new(false));
        let deep_worker_cancel = Arc::clone(&deep_cancel);
        let deep_ctx = ctx.clone();
        let sys_root = cleaner::system_volume().map(PathBuf::from);
        if std::thread::Builder::new()
            .name("lumina-deep-analysis".into())
            .spawn(move || {
                let snapshot = cleaner::scan_deep_analysis(
                    sys_root.as_deref(),
                    None,
                    None,
                    Some(deep_worker_cancel.as_ref()),
                );
                let _ = deep_tx.send(snapshot);
                deep_ctx.request_repaint();
            })
            .is_ok()
        {
            self.deep_job = Some(DeepAnalysisJob {
                receiver: deep_rx,
                cancel: deep_cancel,
            });
        }
    }

    pub fn poll(&mut self) -> Option<String> {
        if let Some(deep) = &self.deep_job {
            match deep.receiver.try_recv() {
                Ok(snapshot) => {
                    let was_cancelled =
                        snapshot.cancelled || deep.cancel.load(Ordering::Relaxed);
                    self.deep_job = None;
                    if !was_cancelled {
                        self.deep_analysis = Some(snapshot);
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.deep_job = None;
                }
            }
        }

        while let Some(job) = &self.job {
            match job.receiver.try_recv() {
                Ok(Update::Found(result)) => {
                    if self.inventory.is_none()
                        && !result
                            .folders
                            .iter()
                            .any(|folder| folder.source.group() == self.group)
                    {
                        if let Some(group) = Group::ALL.into_iter().find(|group| {
                            result
                                .folders
                                .iter()
                                .any(|folder| folder.source.group() == *group)
                        }) {
                            self.group = group;
                        }
                    }
                    self.inventory = Some(result);
                    self.inventory_generation = self.inventory_generation.wrapping_add(1);
                }
                Ok(Update::Size { index, size }) => {
                    if let Some(folder) = self
                        .inventory
                        .as_mut()
                        .and_then(|inventory| inventory.folders.get_mut(index))
                    {
                        folder.size = size;
                        self.inventory_generation = self.inventory_generation.wrapping_add(1);
                    }
                }
                Ok(Update::Finished) => {
                    self.stopped = job.cancel.load(Ordering::Relaxed);
                    self.job = None;
                    self.inventory_generation = self.inventory_generation.wrapping_add(1);
                    if !self.stopped {
                        if let Some(result) = &self.inventory {
                            let (count, bytes) = result.measured();
                            return Some(format!(
                                "{} locations · {count} measured · {} logical size",
                                result.folders.len(),
                                format_bytes(bytes)
                            ));
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.job = None;
                    if let Some(inventory) = &mut self.inventory {
                        for folder in inventory
                            .folders
                            .iter_mut()
                            .filter(|folder| folder.size == Size::Pending)
                        {
                            folder.size = Size::Unavailable;
                        }
                    }
                    self.inventory_generation = self.inventory_generation.wrapping_add(1);
                    self.issue = Some(
                        "Storage detection ended before completing. Scan again to retry.".into(),
                    );
                }
            }
        }
        None
    }

    fn ensure_folder_cache(&mut self) {
        let finished = self.job.is_none();
        let key = (self.inventory_generation, self.group, finished);
        if self.cached_filter_key != key || self.cached_filter_search != self.search {
            self.cached_folder_indices.clear();
            if let Some(inventory) = &self.inventory {
                let search = self.search.trim().replace('/', "\\").to_lowercase();
                let mut indices: Vec<usize> = inventory
                    .folders
                    .iter()
                    .enumerate()
                    .filter(|(_, folder)| {
                        if search.is_empty() {
                            folder.source.group() == self.group
                        } else {
                            folder.source.name().to_lowercase().contains(&search)
                                || folder
                                    .source
                                    .path()
                                    .to_string_lossy()
                                    .to_lowercase()
                                    .contains(&search)
                        }
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if finished {
                    indices.sort_by_key(|&idx| match inventory.folders[idx].size {
                        Size::Measured(bytes) => (0, std::cmp::Reverse(bytes)),
                        Size::Pending => (1, std::cmp::Reverse(0)),
                        Size::Unavailable => (2, std::cmp::Reverse(0)),
                    });
                }
                self.cached_folder_indices = indices;
            }
            self.cached_filter_key = key;
            self.cached_filter_search.clone_from(&self.search);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<Action> {
        let mut action = None;
        self.show_metrics(ui, &mut action);
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Detected locations");
                if let Some(job) = &self.job {
                    ui.spinner();
                    ui.label(
                        RichText::new(if job.cancel.load(Ordering::Relaxed) {
                            "Stopping…"
                        } else {
                            "Detecting and measuring…"
                        })
                        .color(theme::TEXT_SECONDARY),
                    );
                    if ui
                        .add_enabled(
                            !job.cancel.load(Ordering::Relaxed),
                            egui::Button::new("Stop"),
                        )
                        .clicked()
                    {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                } else if ui.button("Scan again").clicked() {
                    self.start(ui.ctx());
                }
            });
            if let Some(issue) = &self.issue {
                ui.colored_label(theme::STATUS_ERR, issue);
            } else if self.stopped {
                ui.label(
                    RichText::new("Stopped. Available measurements are shown.")
                        .color(theme::TEXT_SECONDARY),
                );
            }
            if self.inventory.is_none() {
                if self.job.is_some() {
                    ui.label(
                        RichText::new("Checking standard locations and configured tool paths…")
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                return;
            }
            let mut open_folder = None;
            ui.horizontal_wrapped(|ui| {
                if let Some(inventory) = &self.inventory {
                    for group in Group::ALL {
                        let count = inventory
                            .folders
                            .iter()
                            .filter(|folder| folder.source.group() == group)
                            .count();
                        if ui
                            .selectable_label(
                                self.search.trim().is_empty() && self.group == group,
                                format!("{} · {count}", group.label()),
                            )
                            .clicked()
                        {
                            self.group = group;
                            self.search.clear();
                        }
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search all locations by name or path")
                        .desired_width((ui.available_width() - 52.0).clamp(150.0, 340.0)),
                );
                if !self.search.is_empty() && ui.small_button("Clear").clicked() {
                    self.search.clear();
                }
            });
            self.ensure_folder_cache();
            let search_empty = self.search.trim().is_empty();
            if self.cached_folder_indices.is_empty() {
                ui.label(
                    RichText::new(if search_empty {
                        "No known locations found in this category."
                    } else {
                        "No locations match this filter."
                    })
                    .color(theme::TEXT_SECONDARY),
                );
                return;
            }
            if let Some(inventory) = &self.inventory {
                ScrollArea::vertical()
                    .id_salt((
                        "storage-detected-folders",
                        if search_empty {
                            self.group.label()
                        } else {
                            "all"
                        },
                    ))
                    .max_height((ui.ctx().screen_rect().height() * 0.32).clamp(160.0, 280.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for &idx in &self.cached_folder_indices {
                            if let Some(folder) = inventory.folders.get(idx) {
                                show_location(ui, folder, &mut action, &mut open_folder);
                                ui.separator();
                            }
                        }
                    });
            }
            if let Some(path) = open_folder {
                if let Err(error) = cleaner::open_in_explorer(&path) {
                    self.issue = Some(error.to_string());
                }
            }
        });
        self.show_advisory_hogs(ui);
        action
    }

    fn show_advisory_hogs(&mut self, ui: &mut Ui) {
        let Some(snapshot) = &self.deep_analysis else {
            return;
        };
        if snapshot.advisory_hogs.is_empty() {
            return;
        }
        let mut open_path: Option<PathBuf> = None;
        let mut copy_path: Option<PathBuf> = None;
        let count = snapshot.advisory_hogs.len();
        let total = snapshot.total_advisory_bytes;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let chevron = if self.advisory_expanded { "▾" } else { "▸" };
                if ui
                    .selectable_label(
                        self.advisory_expanded,
                        RichText::new(format!("{chevron} Deep Advisory Space Hogs (Read-Only)"))
                            .strong()
                            .color(theme::ACCENT_LIGHT),
                    )
                    .clicked()
                {
                    self.advisory_expanded = !self.advisory_expanded;
                }
                ui.label(
                    RichText::new(format!(
                        "{count} {} · {} · Never auto-cleaned",
                        if count == 1 { "item" } else { "items" },
                        format_bytes(total)
                    ))
                    .small()
                    .color(theme::TEXT_SECONDARY),
                );
            });
            if self.advisory_expanded {
                ui.label(
                    RichText::new(
                        "System files, WSL/Docker virtual disks, and ML model stores. Inspect guidance before modifying manually.",
                    )
                    .small()
                    .color(theme::TEXT_SECONDARY),
                );
                ScrollArea::vertical()
                    .id_salt("storage-advisory-hogs")
                    .max_height(180.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for hog in &snapshot.advisory_hogs {
                            let kind_color = match hog.kind {
                                AdvisoryHogKind::WindowsSystemFile
                                | AdvisoryHogKind::WindowsUpgradeBackup => theme::ACCENT_LIGHT,
                                AdvisoryHogKind::WslVirtualDisk
                                | AdvisoryHogKind::DockerVirtualDisk
                                | AdvisoryHogKind::AndroidEmulatorImage => {
                                    theme::AUDIO_ACCENT_LIGHT
                                }
                                AdvisoryHogKind::MlModelStore => theme::CLEANER_ACCENT_LIGHT,
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(hog.kind.label())
                                        .small()
                                        .strong()
                                        .color(kind_color),
                                );
                                ui.label(RichText::new(&hog.name).strong());
                                ui.label(
                                    RichText::new(format_bytes(hog.size_bytes))
                                        .color(theme::TEXT_PRIMARY),
                                );
                                if ui.small_button("Open").clicked() {
                                    open_path = Some(hog.path.clone());
                                }
                                if ui.small_button("Copy").clicked() {
                                    copy_path = Some(hog.path.clone());
                                }
                            });
                            path_label(ui, &hog.path);
                            ui.label(
                                RichText::new(&hog.guidance)
                                    .small()
                                    .color(theme::TEXT_SECONDARY),
                            );
                            ui.separator();
                        }
                    });
            }
        });
        if let Some(path) = open_path {
            if let Err(error) = cleaner::open_in_explorer(&path) {
                self.issue = Some(error.to_string());
            }
        }
        if let Some(path) = copy_path {
            ui.ctx().copy_text(path.display().to_string());
        }
    }

    fn show_metrics(&self, ui: &mut Ui, action: &mut Option<Action>) {
        ui.columns(2, |columns| {
            card(&mut columns[0], |ui| {
                ui.set_min_height(96.0);
                ui.label(RichText::new("Windows drive").color(theme::TEXT_SECONDARY));
                if let Some(drive) = self
                    .inventory
                    .as_ref()
                    .and_then(|value| value.system_drive.as_ref())
                {
                    ui.label(
                        RichText::new(format!("{} free", format_bytes(drive.free_bytes)))
                            .size(22.0)
                            .strong(),
                    );
                    let used = drive.used_percent() / 100.0;
                    let color = if used >= 0.9 {
                        theme::ACCENT
                    } else {
                        theme::CLEANER_ACCENT
                    };
                    ui.add(
                        ProgressBar::new(used)
                            .fill(color)
                            .desired_width(ui.available_width()),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} used of {}",
                                format_bytes(drive.used_bytes),
                                format_bytes(drive.total_bytes)
                            ))
                            .small()
                            .color(theme::TEXT_SECONDARY),
                        );
                        if ui.small_button("Analyze disk").clicked() {
                            *action = Some(Action::Analyze(PathBuf::from(&drive.root)));
                        }
                    });
                    if let Some(deep) = &self.deep_analysis {
                        if deep.total_advisory_bytes > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} in {} advisory system/VM files (read-only)",
                                    format_bytes(deep.total_advisory_bytes),
                                    deep.advisory_hogs.len()
                                ))
                                .small()
                                .color(theme::ACCENT_LIGHT),
                            );
                        }
                    }
                } else {
                    ui.label(
                        RichText::new(if self.job.is_some() {
                            "Checking…"
                        } else {
                            "Unavailable"
                        })
                        .size(22.0),
                    );
                }
            });
            card(&mut columns[1], |ui| {
                ui.set_min_height(96.0);
                ui.label(RichText::new("Detected data across drives").color(theme::TEXT_SECONDARY));
                if let Some(result) = &self.inventory {
                    let (measured, bytes) = result.measured();
                    let total = result.folders.len();
                    let checked = result
                        .folders
                        .iter()
                        .filter(|folder| folder.size != Size::Pending)
                        .count();
                    let heading = if measured > 0 {
                        format_bytes(bytes)
                    } else if checked < total {
                        "Measuring…".into()
                    } else if total == 0 {
                        "No locations".into()
                    } else {
                        "Size unavailable".into()
                    };
                    ui.label(RichText::new(heading).size(22.0).strong());
                    if total > 0 {
                        ui.add(
                            ProgressBar::new(checked as f32 / total as f32)
                                .fill(theme::AUDIO_ACCENT)
                                .desired_width(ui.available_width()),
                        );
                    }
                    ui.label(
                        RichText::new(format!("{measured} of {total} measured · Logical size"))
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    );
                } else {
                    ui.label(
                        RichText::new(if self.job.is_some() {
                            "Checking…"
                        } else {
                            "Unavailable"
                        })
                        .size(22.0),
                    );
                }
            });
        });
    }
}

impl Drop for InventoryPanel {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(deep) = &self.deep_job {
            deep.cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn show_location(
    ui: &mut Ui,
    folder: &Folder,
    action: &mut Option<Action>,
    open_folder: &mut Option<PathBuf>,
) {
    let source = &folder.source;
    let path = source.path();
    let size = match folder.size {
        Size::Pending => "Measuring…".into(),
        Size::Measured(bytes) => format_bytes(bytes),
        Size::Unavailable => "Size unavailable".into(),
    };
    let id = ui.make_persistent_id(("storage-detected-location", path));
    let mut toggle = false;
    let mut header =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false)
            .show_header(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 120.0).max(90.0));
                    let title = ui.add(
                        egui::Label::new(RichText::new(source.name()).strong())
                            .truncate()
                            .sense(Sense::click()),
                    );
                    title.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, source.name())
                    });
                    toggle = title.clicked();
                    path_label(ui, path);
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let color = if matches!(folder.size, Size::Measured(_)) {
                        theme::AUDIO_ACCENT_LIGHT
                    } else {
                        theme::TEXT_SECONDARY
                    };
                    ui.label(RichText::new(&size).color(color));
                });
            });
    if toggle {
        header.toggle();
    }
    header.body(|ui| {
        ui.label(source.note());
        if let Size::Unavailable = folder.size {
            ui.label(
                RichText::new("Open in Analyze to inspect an inaccessible or larger folder.")
                    .small()
                    .color(theme::TEXT_SECONDARY),
            );
        }
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("Analyze size").clicked() {
                *action = Some(Action::Analyze(path.to_owned()));
            }
            if ui.small_button("Open folder").clicked() {
                *open_folder = Some(path.to_owned());
            }
            match source {
                Source::Provider(location) => {
                    if matches!(location.name, "PyTorch" | "Whisper")
                        && ui.small_button("Review downloads").clicked()
                    {
                        *action = Some(Action::Review {
                            path: path.to_owned(),
                            min_mb: 0,
                        });
                    }
                    if let Some(help) = location.help {
                        ui.hyperlink_to("Provider instructions", help);
                    }
                }
                Source::Developer { category, .. } => {
                    if ui.small_button("Open cleanup category").clicked() {
                        *action = Some(Action::Developer(category));
                    }
                }
                Source::Downloads(_) => {
                    if ui.small_button("Scan large files").clicked() {
                        *action = Some(Action::Review {
                            path: path.to_owned(),
                            min_mb: 100,
                        });
                    }
                }
            }
        });
    });
}
