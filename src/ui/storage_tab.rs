use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime};

use egui::{ComboBox, Frame, Margin, RichText, ScrollArea, Ui};

use super::storage_inventory_panel::{Action as InventoryAction, InventoryPanel};
use crate::backend::local_storage::{
    Change, Kind, LocalStorage, Preferences, Query, Snapshot, PAGE_SIZE, START_PAGES,
};
use crate::backend::ollama::{self, Model};
use crate::cleaner::{
    self,
    storage_review::{self, Filter, Review, ReviewCleanup, Scope},
};
use crate::types::{format_bytes, CleanerError, ScanProgress};
use crate::ui::theme;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Overview,
    Review,
    Activity(Kind),
    Preferences,
}

pub enum Navigate {
    Analyze(Option<PathBuf>),
    Developer(Option<&'static str>),
    Leftovers,
    Clean,
    DeepClean,
}

enum ReviewResult {
    Folder(Result<Option<PathBuf>, CleanerError>),
    Scan(Result<Review, CleanerError>),
    Cleanup(ReviewCleanup),
}

enum ReviewWork {
    Folder,
    Scan(Arc<AtomicBool>, Arc<Mutex<ScanProgress>>),
    Cleanup,
}

struct ReviewJob {
    result: Receiver<ReviewResult>,
    work: ReviewWork,
}

pub struct StorageTab {
    pub store: Option<LocalStorage>,
    storage_error: Option<String>,
    section: Section,
    preferences: Preferences,
    snapshot: Option<Snapshot>,
    pending: Option<Receiver<Result<Snapshot, String>>>,
    queried: bool,
    search: String,
    page: usize,
    clear_scan: bool,
    clear_log: bool,
    confirm_store: bool,
    message: Option<(String, bool)>,
    review: Option<Review>,
    review_job: Option<ReviewJob>,
    inventory: InventoryPanel,
    root: Option<PathBuf>,
    filter: Filter,
    min_mb: u64,
    days: u64,
    result_search: String,
    selected: HashSet<usize>,
    confirm_recycle: bool,
    skipped: Vec<(PathBuf, String)>,
    review_message: Option<(String, bool)>,
    models: Option<Vec<Model>>,
    model_job: Option<Receiver<Result<Vec<Model>, String>>>,
    model_removing: Option<String>,
    model_confirm: Option<Model>,
    model_message: Option<(String, bool)>,
    review_generation: u64,
    cached_review_key: (u64, usize),
    cached_review_search: String,
    cached_review_indices: Vec<usize>,
}

impl StorageTab {
    pub fn new(
        store: Option<LocalStorage>,
        preferences: Preferences,
        storage_error: Option<String>,
    ) -> Self {
        Self {
            store,
            storage_error,
            section: Section::Overview,
            preferences,
            snapshot: None,
            pending: None,
            queried: false,
            search: String::new(),
            page: 0,
            clear_scan: false,
            clear_log: false,
            confirm_store: false,
            message: None,
            review: None,
            review_job: None,
            inventory: InventoryPanel::default(),
            root: storage_review::downloads(),
            filter: Filter::LargeFiles,
            min_mb: 100,
            days: 0,
            result_search: String::new(),
            selected: HashSet::new(),
            confirm_recycle: false,
            skipped: Vec::new(),
            review_message: None,
            models: None,
            model_job: None,
            model_removing: None,
            model_confirm: None,
            model_message: None,
            review_generation: 0,
            cached_review_key: (0, 0),
            cached_review_search: String::new(),
            cached_review_indices: Vec::new(),
        }
    }

    pub fn reload_summary(&mut self) {
        if self.pending.is_none() {
            self.query(Change::Read);
        }
    }

    pub fn sync_background_preferences(&mut self, run_in_background: bool, start_minimized: bool) {
        self.preferences.run_in_background = run_in_background;
        self.preferences.start_minimized = start_minimized;
    }

    pub fn current_preferences(&self) -> Preferences {
        self.preferences.clone()
    }

    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    /// Keeps the Space explorer's view settings with the other preferences (saved by the caller).
    pub fn set_space_explorer(&mut self, settings: String) {
        self.preferences.space_explorer.clone_from(&settings);
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.preferences.space_explorer = settings;
        }
    }

    pub fn refresh(&mut self, ctx: &egui::Context) {
        self.reload_summary();
        if self.section == Section::Overview {
            self.inventory.start(ctx);
        }
    }

    fn query(&mut self, change: Change) {
        if let Some(store) = &self.store {
            let kind = match self.section {
                Section::Activity(kind) => kind,
                _ => Kind::Scan,
            };
            self.pending = Some(store.request(
                Query {
                    kind,
                    search: self.search.clone(),
                    page: self.page,
                },
                change,
            ));
            self.queried = true;
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(detail) = self.inventory.poll() {
            if let Some(store) = &self.store {
                store.record(Kind::Scan, "Automatic storage detection", None, detail);
            }
            if self.section == Section::Overview {
                self.reload_summary();
            }
        }
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(Ok(snapshot)) => {
                    self.pending = None;
                    if let Some(notice) = &snapshot.notice {
                        self.preferences = snapshot.preferences.clone();
                        self.message = Some((notice.clone(), false));
                    }
                    if self.page != 0 && self.page * PAGE_SIZE >= snapshot.matches {
                        self.page = 0;
                        self.query(Change::Read);
                    } else {
                        self.snapshot = Some(snapshot);
                    }
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    self.message = Some((error, true));
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.message = Some(("The local database worker closed.".into(), true));
                }
            }
        }
        if let Some(error) = self
            .store
            .as_ref()
            .and_then(LocalStorage::take_record_error)
        {
            self.message = Some((format!("Could not record activity. {error}"), true));
        }
        if let Some(job) = &self.review_job {
            match job.result.try_recv() {
                Ok(result) => {
                    self.review_job = None;
                    self.handle_review_result(result);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.review_job = None;
                    self.review_message =
                        Some(("The review worker closed unexpectedly.".into(), true));
                }
            }
        }
        if let Some(job) = &self.model_job {
            let result = match job.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => {
                    Some(Err("The Ollama worker closed unexpectedly.".into()))
                }
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.model_job = None;
                let removed = self.model_removing.take();
                if let (Some(store), Some(name)) = (&self.store, &removed) {
                    store.record(
                        Kind::Operation,
                        "Remove Ollama model",
                        None,
                        if result.is_ok() {
                            format!("{name} · Removed")
                        } else {
                            format!("{name} · Removal unconfirmed")
                        },
                    );
                }
                match result {
                    Ok(models) => {
                        self.models = Some(models);
                        if let Some(name) = removed {
                            self.inventory.attempted = false;
                            self.model_message = Some((
                                format!("Removed {name}. Shared layers in use can remain on disk."),
                                false,
                            ));
                        }
                    }
                    Err(error) => {
                        self.models = None;
                        self.model_message = Some((error, true));
                    }
                }
            }
        }
    }

    fn handle_review_result(&mut self, result: ReviewResult) {
        match result {
            ReviewResult::Folder(Ok(Some(path))) => self.root = Some(path),
            ReviewResult::Folder(Ok(None)) => {}
            ReviewResult::Folder(Err(error)) => {
                self.review_message = Some((error.to_string(), true))
            }
            ReviewResult::Scan(Ok(review)) => {
                if let Some(store) = &self.store {
                    store.record(
                        Kind::Scan,
                        format!("Storage · {}", review.scope.filter.label()),
                        Some(&review.scope.root),
                        format!(
                            "Scanned {} {} · {} measured · Found {}{}",
                            review.scanned,
                            if review.scanned == 1 { "file" } else { "files" },
                            format_bytes(review.bytes),
                            review.files.len(),
                            if review.truncated { " shown" } else { "" }
                        ),
                    );
                }
                self.review = Some(review);
                self.review_generation = self.review_generation.wrapping_add(1);
                self.reload_summary();
            }
            ReviewResult::Scan(Err(error)) => {
                let cancelled = error == CleanerError::Cancelled;
                self.review_message = Some((
                    if cancelled {
                        "Scan stopped.".into()
                    } else {
                        error.to_string()
                    },
                    !cancelled,
                ));
            }
            ReviewResult::Cleanup(report) => {
                if !report.recycled.is_empty() {
                    self.inventory.attempted = false;
                }
                let detail = format!(
                    "{} moved to Recycle Bin · {} selected data moved · {} skipped",
                    report.recycled.len(),
                    format_bytes(report.bytes),
                    report.skipped.len()
                );
                if let Some(review) = &mut self.review {
                    if let Some(store) = &self.store {
                        store.record(
                            Kind::Operation,
                            "Recycle reviewed files",
                            Some(&review.scope.root),
                            detail.clone(),
                        );
                    }
                    let removed: HashSet<_> = report.recycled.into_iter().collect();
                    review.files.retain(|row| !removed.contains(&row.item.path));
                    self.review_generation = self.review_generation.wrapping_add(1);
                    // The displayed scan totals describe the scan, so leave them available for comparison.
                }
                self.selected.clear();
                self.review_message = Some((detail, !report.skipped.is_empty()));
                self.skipped = report.skipped;
                self.reload_summary();
            }
        }
    }

    fn pick_folder(&mut self, ctx: &egui::Context) {
        let owner = current_dialog_owner();
        let (tx, result) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("lumina-storage-folder".into())
            .spawn(move || {
                let _ = tx.send(ReviewResult::Folder(
                    cleaner::project::pick_folder_with_owner(owner),
                ));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.review_job = Some(ReviewJob {
                    result,
                    work: ReviewWork::Folder,
                });
                self.review_message = None;
            }
            Err(error) => {
                self.review_message =
                    Some((format!("Could not open the folder picker. {error}"), true))
            }
        }
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        let Some(root) = self.root.clone() else {
            return;
        };
        let scope = Scope {
            root,
            filter: self.filter,
            min_mb: self.min_mb,
            days: self.days,
        };
        let (tx, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let worker_cancel = Arc::clone(&cancel);
        let worker_progress = Arc::clone(&progress);
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("lumina-storage-review".into())
            .spawn(move || {
                let _ = tx.send(ReviewResult::Scan(storage_review::scan(
                    scope,
                    worker_progress,
                    worker_cancel,
                )));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.review_job = Some(ReviewJob {
                    result,
                    work: ReviewWork::Scan(cancel, progress),
                });
                self.review_message = None;
                self.review = None;
                self.result_search.clear();
                self.selected.clear();
                self.skipped.clear();
            }
            Err(error) => {
                self.review_message = Some((format!("Could not start scan. {error}"), true))
            }
        }
    }

    fn start_recycle(&mut self, ctx: &egui::Context) {
        let Some(review) = &self.review else { return };
        let files: Vec<_> = review
            .files
            .iter()
            .enumerate()
            .filter(|(index, _)| self.selected.contains(index))
            .filter_map(|(_, file)| storage_review::removal_target(file))
            .collect();
        if files.is_empty() {
            return;
        }
        let (tx, result) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new()
            .name("lumina-storage-recycle".into())
            .spawn(move || {
                let _ = tx.send(ReviewResult::Cleanup(storage_review::recycle(files)));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.review_job = Some(ReviewJob {
                    result,
                    work: ReviewWork::Cleanup,
                });
                self.skipped.clear();
                self.review_message = None;
            }
            Err(error) => {
                self.review_message = Some((format!("Could not start cleanup. {error}"), true))
            }
        }
    }

    fn start_ollama(&mut self, ctx: &egui::Context, remove: Option<Model>) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let removing = remove.as_ref().map(|model| model.name.clone());
        match std::thread::Builder::new()
            .name("lumina-ollama".into())
            .spawn(move || {
                let result = match remove {
                    Some(model) => ollama::remove(&model),
                    None => ollama::list(),
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.model_job = Some(rx);
                self.model_removing = removing;
                self.model_message = None;
            }
            Err(error) => {
                self.model_message =
                    Some((format!("Could not start the Ollama task. {error}"), true))
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<Navigate> {
        if !self.queried && self.pending.is_none() && self.store.is_some() {
            self.query(Change::Read);
        }
        let mut navigate = None;
        ui.horizontal(|ui| {
            let (icon, _) = ui.allocate_exact_size(egui::Vec2::splat(42.0), egui::Sense::hover());
            ui.painter().rect_filled(icon, 11.0, theme::CLEANER_SOFT_BG);
            theme::draw_drive_icon(
                ui.painter(),
                icon.center(),
                24.0,
                theme::CLEANER_ACCENT_LIGHT,
            );
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Local Storage")
                        .size(23.0)
                        .color(theme::CLEANER_ACCENT_LIGHT),
                );
                let subtitle = self.snapshot.as_ref().map_or_else(
                    || "SQLite · Local activity".into(),
                    |s| {
                        format!(
                            "SQLite {} · {} scans · {} operations",
                            format_bytes(s.bytes),
                            s.scans,
                            s.operations
                        )
                    },
                );
                ui.label(RichText::new(subtitle).color(theme::TEXT_SECONDARY));
            });
        });
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            for (section, label) in [
                (Section::Overview, "Overview"),
                (Section::Review, "File scan"),
                (Section::Activity(Kind::Scan), Kind::Scan.label()),
                (Section::Activity(Kind::Operation), Kind::Operation.label()),
                (Section::Preferences, "Preferences"),
            ] {
                if ui
                    .add_enabled_ui(
                        self.pending.is_none()
                            && !self.confirm_store
                            && !self.confirm_recycle
                            && self.model_confirm.is_none(),
                        |ui| ui.selectable_label(self.section == section, label),
                    )
                    .inner
                    .clicked()
                    && self.section != section
                {
                    self.section = section;
                    self.page = 0;
                    self.search.clear();
                    self.message = None;
                    self.query(Change::Read);
                }
            }
        });
        ui.add_space(8.0);
        if let Some(error) = &self.storage_error {
            ui.colored_label(theme::STATUS_ERR, format!("SQLite unavailable. {error}"));
        }
        if let Some((message, error)) = &self.message {
            ui.colored_label(
                if *error {
                    theme::STATUS_ERR
                } else {
                    theme::STATUS_OK
                },
                message,
            );
        }
        ScrollArea::vertical()
            .id_salt((
                "storage-content",
                match self.section {
                    Section::Overview => "overview",
                    Section::Review => "files",
                    Section::Activity(kind) => kind.label(),
                    Section::Preferences => "preferences",
                },
            ))
            .auto_shrink([false, false])
            .show(ui, |ui| match self.section {
                Section::Overview => navigate = self.overview_ui(ui),
                Section::Review => self.review_ui(ui),
                Section::Activity(kind) => self.activity_ui(ui, kind, &mut navigate),
                Section::Preferences => self.preferences_ui(ui),
            });
        navigate
    }

    fn activity_ui(&mut self, ui: &mut Ui, kind: Kind, navigate: &mut Option<Navigate>) {
        if self.store.is_none() {
            return;
        }
        ui.horizontal(|ui| {
            let search = ui.add_enabled(
                self.pending.is_none(),
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Action, result or path")
                    .desired_width(220.0),
            );
            let submit =
                search.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui
                .add_enabled(self.pending.is_none(), egui::Button::new("Search"))
                .clicked()
                || submit
            {
                self.page = 0;
                self.query(Change::Read);
            }
            if ui
                .add_enabled(self.pending.is_none(), egui::Button::new("Reload"))
                .clicked()
            {
                self.query(Change::Read);
            }
        });
        if self.pending.is_some() {
            ui.spinner();
            return;
        }
        let Some(snapshot) = self.snapshot.as_ref().filter(|s| s.kind == kind) else {
            return;
        };
        let recording = match kind {
            Kind::Scan => snapshot.preferences.scans,
            Kind::Operation => snapshot.preferences.operations,
        };
        if !recording {
            ui.label(
                RichText::new("Recording is paused. You can change this in Preferences.")
                    .color(theme::TEXT_SECONDARY),
            );
        }
        if snapshot.entries.is_empty() {
            ui.label(if self.search.trim().is_empty() {
                "No recorded activity yet."
            } else {
                "No matching records."
            });
            return;
        }
        let mut next_page = self.page;
        ui.horizontal(|ui| {
            ui.label(format!(
                "{}–{} of {}",
                self.page * PAGE_SIZE + 1,
                self.page * PAGE_SIZE + snapshot.entries.len(),
                snapshot.matches
            ));
            if ui
                .add_enabled(self.page > 0, egui::Button::new("Previous"))
                .clicked()
            {
                next_page -= 1;
            }
            if ui
                .add_enabled(
                    (self.page + 1) * PAGE_SIZE < snapshot.matches,
                    egui::Button::new("Next"),
                )
                .clicked()
            {
                next_page += 1;
            }
        });
        for entry in &snapshot.entries {
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(&entry.title).strong());
                    ui.label(
                        RichText::new(&entry.date)
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    );
                });
                ui.label(&entry.detail);
                if let Some(path) = &entry.path {
                    path_label(ui, path);
                    if kind == Kind::Scan && ui.small_button("Open in Analyze").clicked() {
                        *navigate = Some(Navigate::Analyze(Some(path.clone())));
                    }
                }
            });
        }
        if next_page != self.page {
            self.page = next_page;
            self.query(Change::Read);
        }
    }

    fn preferences_ui(&mut self, ui: &mut Ui) {
        let Some(store) = &self.store else { return };
        let path = store.path().to_owned();
        let pending = self.pending.is_some();
        card(ui, |ui| {
            ui.label(RichText::new("Recording and retention").strong());
            ui.add_enabled_ui(!pending && !self.confirm_store, |ui| {
                ui.checkbox(&mut self.preferences.scans, "Record scan history")
                    .on_hover_text("Also keeps one size snapshot per drive per day for the Space explorer's Change over time (the last six, within the retention period).");
                ui.checkbox(&mut self.preferences.operations, "Record operation logs");
                ui.horizontal_wrapped(|ui| {
                    ui.label("Keep activity");
                    ComboBox::from_id_salt("storage-retention").selected_text(format!("{} days", self.preferences.keep_days)).show_ui(ui, |ui| {
                        for days in [30, 90, 365] {
                            ui.selectable_value(&mut self.preferences.keep_days, days, format!("{days} days"));
                        }
                    });
                    ui.label("Open Lumina on");
                    let label = START_PAGES.iter().find(|(page, _)| *page == self.preferences.start_page).map_or("Controls", |(_, label)| *label);
                    ComboBox::from_id_salt("storage-start-page").selected_text(label).show_ui(ui, |ui| {
                        for (page, label) in START_PAGES {
                            ui.selectable_value(&mut self.preferences.start_page, (*page).to_owned(), *label);
                        }
                    });
                });
                ui.label(RichText::new("Saving removes records older than the retention period. Up to 2,000 records are kept in each section.").small().color(theme::TEXT_SECONDARY));
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(self.snapshot.as_ref().is_some_and(|s| s.preferences != self.preferences), egui::Button::new("Save preferences")).clicked() {
                        self.query(Change::Save(self.preferences.clone()));
                    }
                    if ui.add_enabled(self.preferences != self.preferences.restore_recording_defaults(), egui::Button::new("Restore defaults")).on_hover_text("Loads the defaults for review. Save preferences to apply them. Space explorer and background settings stay.").clicked() {
                        self.preferences = self.preferences.restore_recording_defaults();
                    }
                });
            });
        });
        card(ui, |ui| {
            ui.label(RichText::new("Clean local data").strong());
            path_label(ui, &path);
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled(
                    !pending && !self.confirm_store,
                    egui::Checkbox::new(&mut self.clear_scan, Kind::Scan.label()),
                );
                ui.add_enabled(
                    !pending && !self.confirm_store,
                    egui::Checkbox::new(&mut self.clear_log, Kind::Operation.label()),
                );
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !pending && !self.confirm_store && (self.clear_scan || self.clear_log),
                        egui::Button::new("Review records to clear"),
                    )
                    .clicked()
                {
                    self.confirm_store = true;
                }
                if ui
                    .add_enabled(
                        !pending && !self.confirm_store,
                        egui::Button::new("Compact SQLite"),
                    )
                    .on_hover_text("Reclaims unused space in Lumina’s database.")
                    .clicked()
                {
                    self.query(Change::Compact);
                }
                if ui.button("Open data folder").clicked() {
                    if let Some(parent) = path.parent() {
                        if let Err(error) = cleaner::open_in_explorer(parent) {
                            self.message = Some((error.to_string(), true));
                        }
                    }
                }
            });
            if self.confirm_store {
                ui.colored_label(
                    theme::CLEANER_ACCENT_LIGHT,
                    "Permanently clear all records in the selected sections?",
                );
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.confirm_store = false;
                    }
                    if ui.button("Clear selected records").clicked() {
                        self.confirm_store = false;
                        let scans = std::mem::take(&mut self.clear_scan);
                        let operations = std::mem::take(&mut self.clear_log);
                        if scans {
                            // Space explorer snapshots are scan history too; delete off the UI thread.
                            if let Some(base) = spacemap::snapshot::base_dir() {
                                let _ = std::thread::Builder::new()
                                    .name("lumina-clear-snapshots".into())
                                    .spawn(move || spacemap::snapshot::clear_all(&base));
                            }
                        }
                        self.query(Change::Clear { scans, operations });
                    }
                });
            }
        });
        if pending {
            ui.spinner();
        }
    }

    fn review_ui(&mut self, ui: &mut Ui) {
        let running = self.review_job.is_some();
        let locked = running || self.confirm_recycle;
        card(ui, |ui| {
            ui.label(RichText::new("Find old or large files").strong());
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!locked, egui::Button::new("Choose folder"))
                    .clicked()
                {
                    self.pick_folder(ui.ctx());
                }
                if ui
                    .add_enabled(!locked, egui::Button::new("Downloads"))
                    .clicked()
                {
                    self.root = storage_review::downloads();
                }
                if ui
                    .add_enabled(!locked, egui::Button::new("System drive"))
                    .clicked()
                {
                    self.root = cleaner::system_volume().map(PathBuf::from);
                }
            });
            let mut path = self
                .root
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
            let field = ui.add_enabled(
                !locked,
                egui::TextEdit::singleline(&mut path)
                    .hint_text(r"Local path, e.g. C:\Users\You\Downloads")
                    .desired_width(ui.available_width()),
            );
            if field.changed() {
                self.root = (!path.trim().is_empty()).then(|| PathBuf::from(path.trim()));
            }
            let enter = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            ui.add_enabled_ui(!locked, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ComboBox::from_id_salt("storage-review-filter")
                        .selected_text(self.filter.label())
                        .show_ui(ui, |ui| {
                            for filter in Filter::ALL {
                                if ui
                                    .selectable_value(&mut self.filter, filter, filter.label())
                                    .changed()
                                {
                                    self.min_mb =
                                        if filter == Filter::LargeFiles { 100 } else { 0 };
                                    self.days = match filter {
                                        Filter::LargeFiles => 0,
                                        Filter::Installers => 90,
                                        Filter::Logs => 30,
                                    };
                                }
                            }
                        });
                    ui.label("Min size");
                    ui.add(
                        egui::DragValue::new(&mut self.min_mb)
                            .range(0..=1_000_000)
                            .suffix(" MB"),
                    );
                    ui.label("Last modified at least");
                    ui.add(
                        egui::DragValue::new(&mut self.days)
                            .range(0..=3650)
                            .suffix(" days ago"),
                    );
                    let click = ui
                        .add_enabled(self.root.is_some(), egui::Button::new("Scan folder"))
                        .clicked();
                    if !locked && self.root.is_some() && (click || enter) {
                        self.start_scan(ui.ctx());
                    }
                });
            });
            if let Some(job) = &self.review_job {
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    match &job.work {
                        ReviewWork::Folder => {
                            ui.label("Choose a folder in the Windows dialog.");
                        }
                        ReviewWork::Cleanup => {
                            ui.label("Moving selected files to Recycle Bin…");
                        }
                        ReviewWork::Scan(cancel, progress) => {
                            let scanned = progress.lock().map(|p| p.clone()).unwrap_or_default();
                            ui.label(format!(
                                "Scanning · {} files · {} folders · {}",
                                scanned.files_scanned,
                                scanned.dirs_scanned,
                                format_bytes(scanned.bytes_scanned)
                            ));
                            if ui
                                .add_enabled(
                                    !cancel.load(Ordering::Relaxed),
                                    egui::Button::new("Stop scan"),
                                )
                                .clicked()
                            {
                                cancel.store(true, Ordering::Relaxed);
                            }
                            ui.ctx().request_repaint_after(Duration::from_millis(200));
                        }
                    }
                });
            }
        });
        if let Some((message, error)) = &self.review_message {
            ui.colored_label(
                if *error {
                    theme::STATUS_ERR
                } else {
                    theme::STATUS_OK
                },
                message,
            );
        }
        if !self.skipped.is_empty() {
            egui::CollapsingHeader::new(format!("Skipped files ({})", self.skipped.len())).show(
                ui,
                |ui| {
                    for (path, reason) in &self.skipped {
                        path_label(ui, path);
                        ui.small(reason);
                    }
                },
            );
        }
        self.review_results(ui);
    }

    fn overview_ui(&mut self, ui: &mut Ui) -> Option<Navigate> {
        if !self.inventory.attempted {
            self.inventory.start(ui.ctx());
        }
        let mut navigate = match self.inventory.show(ui) {
            Some(InventoryAction::Analyze(path)) => Some(Navigate::Analyze(Some(path))),
            Some(InventoryAction::Developer(category)) => Some(Navigate::Developer(Some(category))),
            Some(InventoryAction::Review { path, min_mb })
                if self.review_job.is_none() && !self.confirm_recycle =>
            {
                self.root = Some(path);
                self.filter = Filter::LargeFiles;
                self.min_mb = min_mb;
                self.days = 0;
                self.section = Section::Review;
                self.start_scan(ui.ctx());
                ui.ctx().request_repaint();
                None
            }
            Some(InventoryAction::Review { .. }) => {
                self.section = Section::Review;
                ui.ctx().request_repaint();
                None
            }
            None => None,
        };
        card(ui, |ui| {
            ui.strong("Cleanup and review");
            ui.horizontal_wrapped(|ui| {
                for (label, target) in [
                    ("Developer caches", Navigate::Developer(None)),
                    ("App leftovers", Navigate::Leftovers),
                    ("Deep Cleaner 2.0", Navigate::DeepClean),
                    ("Windows and app cleanup", Navigate::Clean),
                    ("Disk usage map", Navigate::Analyze(None)),
                ] {
                    if ui.button(label).clicked() {
                        navigate = Some(target);
                    }
                }
            });
            ui.collapsing("Review old app data by folder", |ui| {
                ui.label(
                    "Use the app name to identify data from software you recognize as uninstalled.",
                );
                ui.horizontal_wrapped(|ui| {
                    for (name, folder) in [
                        ("Local AppData", "LOCALAPPDATA"),
                        ("Roaming AppData", "APPDATA"),
                    ] {
                        if let Some(path) = std::env::var_os(folder) {
                            if ui.small_button(name).clicked() {
                                navigate = Some(Navigate::Analyze(Some(PathBuf::from(path))));
                            }
                        }
                    }
                });
            });
        });
        card(ui, |ui| {
            let header =
                egui::CollapsingHeader::new("Manage Ollama models").id_salt("storage-ollama");
            header
                .open(self.model_confirm.as_ref().map(|_| true))
                .show(ui, |ui| self.ollama_ui(ui));
        });
        navigate
    }

    fn ollama_ui(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.model_job.is_none() && self.model_confirm.is_none(),
                    egui::Button::new("Load Ollama models"),
                )
                .clicked()
            {
                self.start_ollama(ui.ctx(), None);
            }
            if self.model_job.is_some() {
                ui.spinner();
            }
        });
        if let Some((message, error)) = &self.model_message {
            ui.colored_label(
                if *error {
                    theme::STATUS_ERR
                } else {
                    theme::STATUS_OK
                },
                message,
            );
        }
        if let Some(model) = self.model_confirm.as_ref() {
            ui.colored_label(
                theme::CLEANER_ACCENT_LIGHT,
                format!("Permanently remove {} from Ollama?", model.name),
            );
            ui.horizontal_wrapped(|ui| {
                if ui.button("Cancel").clicked() {
                    self.model_confirm = None;
                }
                if ui.button("Remove model").clicked() {
                    if let Some(model) = self.model_confirm.take() {
                        self.start_ollama(ui.ctx(), Some(model));
                    }
                }
            });
        }
        if let Some(models) = &self.models {
            if models.is_empty() {
                ui.label("No models are installed on the local Ollama server.");
            }
            ScrollArea::vertical()
                .id_salt("storage-ollama-models")
                .max_height(145.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for model in models {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(&model.name);
                            ui.label(
                                RichText::new(format_bytes(model.size))
                                    .color(theme::TEXT_SECONDARY),
                            );
                            if ui
                                .add_enabled(
                                    self.model_job.is_none()
                                        && self.model_confirm.is_none()
                                        && !model.digest.is_empty(),
                                    egui::Button::new("Review removal"),
                                )
                                .clicked()
                            {
                                self.model_confirm = Some(model.clone());
                            }
                        });
                    }
                });
        }
    }

    fn review_results(&mut self, ui: &mut Ui) {
        let Some(review) = &self.review else { return };
        let running = self.review_job.is_some();
        let stale = self.root.as_ref() != Some(&review.scope.root)
            || self.filter != review.scope.filter
            || self.min_mb != review.scope.min_mb
            || self.days != review.scope.days;
        if stale {
            self.selected.clear();
        }
        let selection_enabled = !running && !stale && !self.confirm_recycle;
        let match_word = if review.files.len() == 1 {
            "match"
        } else {
            "matches"
        };
        let mut start = false;
        card(ui, |ui| {
            ui.label(
                RichText::new(format!(
                    "{} · {} {match_word}{}",
                    review.scope.filter.label(),
                    review.files.len(),
                    if review.truncated {
                        " shown (largest first)"
                    } else {
                        ""
                    }
                ))
                .strong(),
            );
            path_label(ui, &review.scope.root);
            if stale {
                ui.colored_label(
                    theme::CLEANER_ACCENT_LIGHT,
                    "Scan again to apply the current folder and filters.",
                );
            }
            ui.label(
                RichText::new(format!(
                    "Scanned {} {} · {} measured · ≥ {} MB · ≥ {} days",
                    review.scanned,
                    if review.scanned == 1 { "file" } else { "files" },
                    format_bytes(review.bytes),
                    review.scope.min_mb,
                    review.scope.days
                ))
                .color(theme::TEXT_SECONDARY),
            );
            if review.files.is_empty() {
                ui.label("No files match these filters.");
                return;
            }
            let bytes: u64 = self
                .selected
                .iter()
                .filter_map(|&index| review.files.get(index).map(|row| row.item.size_bytes))
                .fold(0u64, u64::saturating_add);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        selection_enabled && !self.selected.is_empty(),
                        egui::Button::new(format!("Review selected ({})", self.selected.len())),
                    )
                    .clicked()
                {
                    self.confirm_recycle = true;
                }
                if ui
                    .add_enabled(
                        selection_enabled && !self.selected.is_empty(),
                        egui::Button::new("Clear selection"),
                    )
                    .clicked()
                {
                    self.selected.clear();
                }
                ui.label(format!("{} selected", format_bytes(bytes)));
                ui.add_enabled(
                    !self.confirm_recycle,
                    egui::TextEdit::singleline(&mut self.result_search)
                        .hint_text("Filter results")
                        .desired_width(145.0),
                );
            });
            if self.confirm_recycle {
                ui.colored_label(
                    theme::CLEANER_ACCENT_LIGHT,
                    "Move the selected files to Recycle Bin? Empty the bin to recover disk space.",
                );
                egui::ScrollArea::vertical()
                    .id_salt("storage-review-confirmation")
                    .max_height(110.0)
                    .show(ui, |ui| {
                        for (index, row) in review.files.iter().enumerate() {
                            if self.selected.contains(&index) {
                                path_label(ui, &row.item.path);
                            }
                        }
                    });
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        self.confirm_recycle = false;
                    }
                    if ui.button("Move selected to Recycle Bin").clicked() {
                        self.confirm_recycle = false;
                        start = true;
                    }
                });
            }
            let now = storage_review::unix_date(SystemTime::now());
            let cache_key = (self.review_generation, review.files.len());
            if self.cached_review_key != cache_key || self.cached_review_search != self.result_search {
                let search = self.result_search.trim().replace('/', "\\").to_lowercase();
                self.cached_review_indices = review
                    .files
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| {
                        search.is_empty()
                            || row
                                .item
                                .path
                                .to_string_lossy()
                                .to_lowercase()
                                .contains(&search)
                    })
                    .map(|(index, _)| index)
                    .collect();
                self.cached_review_key = cache_key;
                self.cached_review_search.clone_from(&self.result_search);
            }
            let filtered_indices = &self.cached_review_indices;
            if filtered_indices.is_empty() {
                ui.label("No results match this search.");
            } else {
                ScrollArea::vertical()
                    .id_salt("storage-review-results")
                    .max_height(310.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, 44.0, filtered_indices.len(), |ui, range| {
                        for &index in &filtered_indices[range] {
                            let Some(row) = review.files.get(index) else {
                                continue;
                            };
                            let mut selected = self.selected.contains(&index);
                            ui.push_id(index, |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), 44.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.separator();
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add_enabled(
                                                    selection_enabled
                                                        && !self.confirm_recycle
                                                        && !start
                                                        && row.selectable(),
                                                    egui::Checkbox::without_text(&mut selected),
                                                )
                                                .on_disabled_hover_text(
                                                    "This file is protected, inaccessible, or changed since scan.",
                                                )
                                                .changed()
                                            {
                                                if selected {
                                                    self.selected.insert(index);
                                                } else {
                                                    self.selected.remove(&index);
                                                }
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&row.item.name).strong(),
                                                )
                                                .truncate(),
                                            );
                                            ui.label(format_bytes(row.item.size_bytes));
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} days old",
                                                    now.saturating_sub(row.item.modified_unix)
                                                        / 86_400
                                                ))
                                                .small()
                                                .color(theme::TEXT_SECONDARY),
                                            );
                                        });
                                        path_label(ui, &row.item.path);
                                    },
                                );
                            });
                        }
                    });
            }
        });
        if start {
            self.start_recycle(ui.ctx());
        }
    }
}

fn current_dialog_owner() -> isize {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };
        // SAFETY: `GetForegroundWindow` and `GetWindowThreadProcessId` take no aliasing pointers
        // and safely handle a null HWND if no foreground window exists.
        unsafe {
            let window = GetForegroundWindow();
            let mut process = 0;
            GetWindowThreadProcessId(window, Some(&mut process));
            if process == std::process::id() {
                return window.0 as isize;
            }
        }
    }
    0
}

impl Drop for StorageTab {
    fn drop(&mut self) {
        if let Some(ReviewJob {
            work: ReviewWork::Scan(cancel, _),
            ..
        }) = &self.review_job
        {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) fn path_label(ui: &mut Ui, path: &std::path::Path) {
    let path = path.display().to_string();
    ui.add(egui::Label::new(RichText::new(&path).small().color(theme::TEXT_SECONDARY)).truncate())
        .on_hover_text(path);
}

pub(super) fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(theme::SURFACE_ALT)
        .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
        .rounding(theme::CARD_ROUNDING)
        .inner_margin(Margin::same(11.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
    ui.add_space(6.0);
}
