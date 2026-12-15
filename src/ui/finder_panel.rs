use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use egui::{Align, Layout, RichText, ScrollArea, Sense, Ui, Vec2};

use super::{storage_tab::card, theme};
use crate::cleaner::{
    self,
    finder::{self, Item, Mode, Options, Progress, ResultSet},
    DiskTree,
};
use crate::types::{format_bytes, CleanerError};

struct Job {
    stop: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    result: mpsc::Receiver<Result<ResultSet, CleanerError>>,
    options: Options,
}

pub(super) struct FinderPanel {
    mode: Mode,
    min_mb: u64,
    age_days: u64,
    search: String,
    job: Option<Job>,
    latest: Option<(Options, ResultSet)>,
    message: Option<(String, bool)>,
    /// Start as soon as the panel is shown (set by the Space explorer's "Verify by hash").
    autostart: bool,
}

impl FinderPanel {
    pub fn new() -> Self {
        Self {
            mode: Mode::default(),
            min_mb: 0,
            age_days: 90,
            search: String::new(),
            job: None,
            latest: None,
            message: None,
            autostart: false,
        }
    }

    /// Prepares an exact-duplicate search of files of at least `min_bytes` and runs it when the
    /// panel next shows (the Space explorer's likely copies, confirmed by hash).
    pub fn preset_exact(&mut self, min_bytes: u64) {
        if let Some(job) = self.job.take() {
            job.stop.store(true, Ordering::Relaxed);
        }
        self.mode = Mode::Exact;
        self.min_mb = min_bytes.div_ceil(1024 * 1024);
        self.autostart = true;
    }

    pub fn reset(&mut self) {
        if let Some(job) = self.job.take() {
            job.stop.store(true, Ordering::Relaxed);
        }
        self.latest = None;
        self.message = None;
    }

    fn options(&self) -> Options {
        Options {
            mode: self.mode,
            minimum_bytes: self.min_mb.saturating_mul(1024 * 1024),
            age_days: self.age_days,
        }
    }

    fn start(&mut self, ui: &Ui, index: Arc<DiskTree>) {
        self.message = None;
        self.latest = None;
        self.search.clear();
        let options = self.options();
        let stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Progress {
            phase: "Preparing disk index",
            ..Progress::default()
        }));
        let work_stop = Arc::clone(&stop);
        let work_progress = Arc::clone(&progress);
        let (send, result) = mpsc::channel();
        let ctx = ui.ctx().clone();
        match std::thread::Builder::new()
            .name("lumina-file-finder".into())
            .spawn(move || {
                let output = finder::run(&index, options, &work_stop, |update| {
                    if let Ok(mut progress) = work_progress.lock() {
                        *progress = update;
                    }
                });
                let _ = send.send(output);
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    stop,
                    progress,
                    result,
                    options,
                })
            }
            Err(error) => {
                self.message = Some((format!("Could not start the finder. {error}"), true))
            }
        }
    }

    pub fn poll(&mut self) -> Option<String> {
        let job = self.job.as_ref()?;
        let options = job.options;
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(CleanerError::Io(
                "The finder stopped unexpectedly. Try again.".into(),
            )),
        };
        self.job = None;
        match result {
            Ok(result) => {
                let detail = format!(
                    "{} · {} {} · {} skipped{}",
                    options.mode.label(),
                    result.matches,
                    if result.matches == 1 {
                        "match"
                    } else {
                        "matches"
                    },
                    result.skipped,
                    if result.limited {
                        " · Result or input limit reached"
                    } else {
                        ""
                    }
                );
                self.latest = Some((options, result));
                Some(detail)
            }
            Err(CleanerError::Cancelled) => {
                self.message = Some(("Search stopped.".into(), false));
                None
            }
            Err(error) => {
                self.message = Some((error.to_string(), true));
                None
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, index: &Arc<DiskTree>, scanning: bool) {
        if self.autostart && !scanning && self.job.is_none() {
            self.autostart = false;
            self.start(ui, Arc::clone(index));
        }
        ui.add_space(5.0);
        ui.horizontal(|ui| {
            let (icon, _) = ui.allocate_exact_size(Vec2::splat(35.0), Sense::hover());
            ui.painter().rect_filled(icon, 9.0, theme::CLEANER_SOFT_BG);
            theme::draw_file_icon(
                ui.painter(),
                icon.center(),
                19.0,
                theme::CLEANER_ACCENT_LIGHT,
            );
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Duplicate & Similar File Finder")
                        .size(19.0)
                        .strong(),
                );
                path_line(ui, index.root());
            });
        });
        ui.add_space(7.0);
        self.show_controls(ui, index, scanning);

        if let Some((message, error)) = &self.message {
            ui.colored_label(
                if *error {
                    theme::STATUS_ERR
                } else {
                    theme::TEXT_SECONDARY
                },
                message,
            );
        }
        if self.job.is_some() {
            self.show_progress(ui);
            return;
        }
        let Some((options, result)) = &self.latest else {
            if scanning {
                ui.weak("The file finder will be ready after Analyze finishes indexing.");
            }
            return;
        };
        if *options != self.options() {
            ui.weak("Run the search to apply these settings.");
            return;
        }
        let mut explorer = None;
        show_results(ui, *options, result, &mut self.search, &mut explorer);
        if let Some(path) = explorer {
            if let Err(error) = cleaner::open_in_explorer(&path) {
                self.message = Some((error.to_string(), true));
            } else {
                self.message = None;
            }
        }
    }

    fn show_controls(&mut self, ui: &mut Ui, index: &Arc<DiskTree>, scanning: bool) {
        let idle = self.job.is_none() && !scanning;
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Search mode");
                ui.label(
                    RichText::new(format!(
                        "{} files in index · {}",
                        index.total_files(),
                        index.engine()
                    ))
                    .small()
                    .color(theme::TEXT_SECONDARY),
                );
            });
            ui.add_enabled_ui(idle, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for mode in Mode::ALL {
                        if ui
                            .selectable_value(&mut self.mode, mode, mode.label())
                            .changed()
                        {
                            self.min_mb = if mode == Mode::Large { 100 } else { 0 };
                            self.message = None;
                        }
                    }
                })
            });
            ui.label(
                RichText::new(self.mode.description())
                    .small()
                    .color(theme::TEXT_SECONDARY),
            );
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if theme::action_button(
                    ui,
                    "Find matches",
                    Vec2::new(108.0, 27.0),
                    theme::ActionStyle::EmeraldSolid,
                    idle,
                )
                .clicked()
                {
                    self.start(ui, Arc::clone(index));
                }
                ui.add_enabled_ui(idle, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if matches!(self.mode, Mode::Exact | Mode::Large | Mode::Old) {
                            ui.label("Minimum size");
                            ui.add(
                                egui::DragValue::new(&mut self.min_mb)
                                    .range(0..=1_000_000)
                                    .suffix(" MB"),
                            );
                        }
                        if self.mode == Mode::Old {
                            ui.label("Modified at least");
                            ui.add(
                                egui::DragValue::new(&mut self.age_days)
                                    .range(1..=3650)
                                    .suffix(" days ago"),
                            );
                        }
                    })
                });
            });
        });
    }

    fn show_progress(&self, ui: &mut Ui) {
        if let Some(job) = &self.job {
            let current = job
                .progress
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default();
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    let stopping = job.stop.load(Ordering::Relaxed);
                    let count = if current.total == 0 {
                        current.checked.to_string()
                    } else {
                        format!("{} / {}", current.checked, current.total)
                    };
                    if stopping {
                        ui.label("Stopping…");
                    } else {
                        ui.label(format!("{} · {count}", current.phase));
                    }
                    if ui
                        .add_enabled(!stopping, egui::Button::new("Stop search"))
                        .clicked()
                    {
                        job.stop.store(true, Ordering::Relaxed);
                    }
                });
            });
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
    }
}

fn show_results(
    ui: &mut Ui,
    options: Options,
    result: &ResultSet,
    search: &mut String,
    explorer: &mut Option<PathBuf>,
) {
    card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            let match_label = match (options.mode, result.matches == 1) {
                (Mode::Exact, true) => "verified group",
                (Mode::Exact, false) => "verified groups",
                (Mode::Images | Mode::Video | Mode::Music, true) => "similar pair",
                (Mode::Images | Mode::Video | Mode::Music, false) => "similar pairs",
                (_, true) => "result",
                (_, false) => "results",
            };
            ui.label(
                RichText::new(format!("{} {match_label}", result.matches))
                    .size(15.0)
                    .strong(),
            );
            if options.mode == Mode::Exact {
                ui.label(
                    RichText::new(format!(
                        "{} estimated reclaimable · {} {} excluded",
                        format_bytes(result.possible_bytes),
                        result.aliases,
                        if result.aliases == 1 {
                            "hard-link alias"
                        } else {
                            "hard-link aliases"
                        }
                    ))
                    .color(theme::CLEANER_ACCENT_LIGHT),
                );
            }
            if result.skipped != 0 {
                ui.label(format!("{} skipped", result.skipped));
            }
            if result.limited {
                ui.label("Input or display limit reached");
            }
        });
        if result.groups.is_empty() && result.items.is_empty() {
            ui.weak("No matches for this search.");
            return;
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(search)
                    .hint_text("Search displayed results by name or path")
                    .desired_width((ui.available_width() - 56.0).clamp(160.0, 340.0)),
            );
            if !search.is_empty() && ui.small_button("Clear").clicked() {
                search.clear();
            }
        });
    });
    if result.groups.is_empty() && result.items.is_empty() {
        return;
    }
    let query = search.trim().replace('/', "\\").to_lowercase();
    ScrollArea::vertical()
        .id_salt(("file-finder-results", options.mode.label()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut visible = 0;
            for group in &result.groups {
                if !group.members.iter().any(|file| matches_path(file, &query)) {
                    continue;
                }
                visible += 1;
                let name = group.members[0]
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let metadata = group.similarity.map_or_else(
                    || {
                        format!(
                            "{} files · {} reclaimable",
                            group.members.len(),
                            format_bytes(group.possible_bytes)
                        )
                    },
                    |score| format!("{score}% fingerprint match"),
                );
                card(ui, |ui| {
                    let id = ui.make_persistent_id((
                        "finder-group",
                        options.mode.label(),
                        &group.members[0].path,
                        &group.members[1].path,
                    ));
                    let mut toggle = false;
                    let mut header =
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            id,
                            false,
                        )
                        .show_header(ui, |ui| {
                            let width = (ui.available_width() - 190.0).max(36.0);
                            let title = ui
                                .allocate_ui_with_layout(
                                    Vec2::new(width, 23.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_width(width);
                                        ui.add(
                                            egui::Label::new(RichText::new(name.as_ref()).strong())
                                                .truncate()
                                                .sense(Sense::click()),
                                        )
                                        .on_hover_text(name.as_ref())
                                    },
                                )
                                .inner;
                            title.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    true,
                                    name.as_ref(),
                                )
                            });
                            toggle = title.clicked();
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(&metadata)
                                        .small()
                                        .color(theme::AUDIO_ACCENT_LIGHT),
                                );
                            });
                        });
                    if toggle {
                        header.toggle();
                    }
                    header.body_unindented(|ui| {
                        ui.separator();
                        for (index, file) in group.members.iter().enumerate() {
                            if index > 0 {
                                ui.separator();
                            }
                            show_item(ui, file, explorer);
                        }
                    });
                });
            }
            for file in &result.items {
                if !matches_path(file, &query) {
                    continue;
                }
                visible += 1;
                show_item(ui, file, explorer);
                ui.separator();
            }
            if visible == 0 {
                ui.label("No results match this filter.");
            }
        });
}

impl Drop for FinderPanel {
    fn drop(&mut self) {
        self.reset();
    }
}

fn show_item(ui: &mut Ui, file: &Item, explorer: &mut Option<PathBuf>) {
    ui.horizontal(|ui| {
        let leaf = file.path.file_name().unwrap_or_default().to_string_lossy();
        let width = (ui.available_width() - 236.0).max(42.0);
        ui.allocate_ui_with_layout(
            Vec2::new(width, 21.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_width(width);
                ui.add(egui::Label::new(RichText::new(leaf.as_ref()).strong()).truncate())
                    .on_hover_text(leaf.as_ref());
            },
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.small_button("Copy path").clicked() {
                ui.ctx().copy_text(file.path.display().to_string());
            }
            if ui.small_button("Show in Explorer").clicked() {
                *explorer = Some(file.path.clone());
            }
            if file.bytes > 0 {
                ui.label(RichText::new(format_bytes(file.bytes)).color(theme::AUDIO_ACCENT_LIGHT));
            }
        });
    });
    ui.horizontal_wrapped(|ui| {
        if file.links > 1 {
            ui.label(
                RichText::new(format!("{} hard links", file.links))
                    .small()
                    .color(theme::TEXT_SECONDARY),
            );
        }
        path_line(ui, &file.path);
    });
    if !file.detail.is_empty() {
        ui.add(
            egui::Label::new(
                RichText::new(&file.detail)
                    .small()
                    .color(theme::TEXT_SECONDARY),
            )
            .truncate(),
        )
        .on_hover_text(&file.detail);
    }
}

fn path_line(ui: &mut Ui, path: &Path) {
    let label = path.display().to_string();
    ui.add(egui::Label::new(RichText::new(&label).small().color(theme::TEXT_SECONDARY)).truncate())
        .on_hover_text(label);
}

fn matches_path(item: &Item, query: &str) -> bool {
    query.is_empty() || item.path.to_string_lossy().to_lowercase().contains(query)
}
