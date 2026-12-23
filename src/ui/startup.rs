use egui::{Context, Ui};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
#[derive(Clone)]
struct Entry {
    kind: String,
    id: String,
    name: String,
    details: String,
    enabled: bool,
    editable: bool,
    reason: String,
}
#[derive(Default)]
#[cfg_attr(windows, derive(serde::Deserialize))]
struct Inventory {
    entries: Vec<Entry>,
    notes: Vec<String>,
}

#[derive(Default)]
pub struct Startup {
    data: Inventory,
    inventory_generation: u64,
    job: Option<Receiver<Result<Inventory, String>>>,
    loaded: bool,
    filter: usize,
    enabled_filter: Option<bool>,
    pending: Option<Entry>,
    error: Option<String>,
    notice: Option<String>,
    cached_key: (u64, usize, usize, usize, Option<bool>),
    cached_query: String,
    cached_rows: Vec<usize>,
}

#[cfg(windows)]
fn scan(change: Option<Entry>) -> Result<Inventory, String> {
    let request = change
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| e.to_string())?;
    crate::backend::optimize::powershell(
        &[include_str!("../backend/startup.ps1")],
        request.as_ref(),
    )
}
#[cfg(not(windows))]
fn scan(_: Option<Entry>) -> Result<Inventory, String> {
    Err("Startup management requires Windows.".into())
}

impl Startup {
    fn start(&mut self, ctx: &Context, change: Option<Entry>) {
        if self.job.is_some() {
            return;
        }
        self.loaded = true;
        self.error = None;
        self.notice = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.job = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(scan(change));
            ctx.request_repaint();
        });
    }
    pub fn refresh(&mut self, ctx: &Context) {
        self.start(ctx, None)
    }
    pub fn show(&mut self, ui: &mut Ui, query: &str) {
        if !self.loaded {
            self.refresh(ui.ctx());
        }
        if let Some(rx) = &self.job {
            match rx.try_recv() {
                Ok(Ok(mut inventory)) => {
                    inventory
                        .entries
                        .sort_by_cached_key(|row| row.name.to_lowercase());
                    self.data = inventory;
                    self.inventory_generation = self.inventory_generation.wrapping_add(1);
                    self.job = None;
                }
                Ok(Err(error)) => {
                    self.error = Some(error);
                    self.job = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Startup worker disconnected.".into());
                    self.job = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        ui.horizontal(|ui| {
            ui.heading("Startup");
            if self.job.is_some() {
                ui.spinner();
            } else if ui.small_button("Refresh").clicked() {
                self.refresh(ui.ctx());
            }
            if !self.data.entries.is_empty() {
                let enabled_cnt = self.data.entries.iter().filter(|e| e.enabled).count();
                let disabled_cnt = self.data.entries.len().saturating_sub(enabled_cnt);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{enabled_cnt} enabled · {disabled_cnt} disabled"
                        ))
                        .small()
                        .color(super::theme::TEXT_SECONDARY),
                    );
                });
            }
        });
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("startup_source")
                .selected_text(["All sources", "Scheduled tasks", "Services"][self.filter])
                .show_ui(ui, |ui| {
                    for (i, label) in ["All sources", "Scheduled tasks", "Services"]
                        .iter()
                        .enumerate()
                    {
                        ui.selectable_value(&mut self.filter, i, *label);
                    }
                });
            egui::ComboBox::from_id_salt("startup_state")
                .selected_text(match self.enabled_filter {
                    Some(true) => "Enabled",
                    Some(false) => "Disabled",
                    None => "All states",
                })
                .show_ui(ui, |ui| {
                    for (value, label) in [
                        (None, "All states"),
                        (Some(true), "Enabled"),
                        (Some(false), "Disabled"),
                    ] {
                        ui.selectable_value(&mut self.enabled_filter, value, label);
                    }
                });
            if self
                .data
                .entries
                .iter()
                .any(|e| e.reason == "Administrator rights required")
                && ui.button("Restart as administrator").clicked()
            {
                self.error = None;
                self.notice = None;
                match super::app::relaunch_as_admin(ui.ctx(), Some("startup")) {
                    Ok(()) => {
                        self.notice = Some("Launching elevated Lumina Pro…".into());
                    }
                    Err(crate::types::CleanerError::Cancelled) => {
                        self.notice = Some("Administrator elevation cancelled.".into());
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
        });
        if !self.data.notes.is_empty() {
            ui.collapsing("Startup inventory details", |ui| {
                for note in &self.data.notes {
                    ui.label(note);
                }
            });
        }
        if let Some(err) = &self.error {
            ui.colored_label(super::theme::STATUS_ERR, err);
        } else if let Some(notice) = &self.notice {
            ui.colored_label(super::theme::TEXT_SECONDARY, notice);
        }
        if let Some(entry) = self.pending.clone() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                let verb = if entry.enabled { "Disable" } else { "Enable" };
                ui.strong(format!("{verb} automatic startup for {}?", entry.name));
                ui.label(&entry.details);
                ui.horizontal(|ui| {
                    if ui.button(verb).clicked() {
                        self.pending = None;
                        self.start(ui.ctx(), Some(entry));
                    }
                    if ui.button("Cancel").clicked() {
                        self.pending = None;
                    }
                });
            });
        }
        let cache_key = (
            self.inventory_generation,
            self.data.entries.as_ptr() as usize,
            self.data.entries.len(),
            self.filter,
            self.enabled_filter,
        );
        if self.cached_key != cache_key || self.cached_query != query {
            let trimmed = query.trim().to_lowercase();
            self.cached_rows = self
                .data
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    (self.filter == 0 || (e.kind == "Service") == (self.filter == 2))
                        && self
                            .enabled_filter
                            .is_none_or(|enabled| enabled == e.enabled)
                        && (trimmed.is_empty()
                            || e.name.to_lowercase().contains(&trimmed)
                            || e.details.to_lowercase().contains(&trimmed))
                })
                .map(|(idx, _)| idx)
                .collect();
            self.cached_key = cache_key;
            self.cached_query.clear();
            self.cached_query.push_str(query);
        }
        let visible_len = self.cached_rows.len();
        if !self.data.entries.is_empty() {
            ui.weak(format!(
                "Showing {} of {} entries",
                visible_len,
                self.data.entries.len()
            ));
        }
        if visible_len == 0 && self.job.is_none() {
            ui.label("No matching startup entries.");
        }
        let mut next_pending: Option<Entry> = None;
        let cached_rows = &self.cached_rows;
        let entries = &self.data.entries;
        let job_busy = self.job.is_some();
        let has_pending = self.pending.is_some();
        egui::ScrollArea::vertical().show_rows(ui, 50.0, visible_len, |ui, range| {
            for &row_idx in &cached_rows[range] {
                let Some(row) = entries.get(row_idx) else {
                    continue;
                };
                ui.push_id((&row.kind, &row.id), |ui| {
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 50.0),
                        egui::Sense::hover(),
                    );
                    let body = rect.shrink2(egui::vec2(8.0, 0.0));
                    let center = body.center().y;
                    let icon = egui::Rect::from_center_size(
                        egui::pos2(body.left() + 16.0, center),
                        egui::Vec2::splat(32.0),
                    );
                    let toggle = egui::Rect::from_center_size(
                        egui::pos2(body.right() - 20.5, center),
                        egui::vec2(41.0, 22.0),
                    );
                    ui.painter().hline(
                        rect.x_range(),
                        rect.bottom(),
                        (1.0, super::theme::BORDER_SUBTLE),
                    );
                    ui.painter().rect_filled(icon, 7.0, super::theme::CARD_BG);
                    let draw = if row.kind == "Service" {
                        super::theme::draw_sliders_icon
                    } else {
                        super::theme::draw_monitor_icon
                    };
                    draw(
                        ui.painter(),
                        icon.center(),
                        17.0,
                        super::theme::TEXT_SECONDARY,
                    );
                    let label_rect = egui::Rect::from_min_max(
                        egui::pos2(icon.right() + 10.0, body.top()),
                        egui::pos2(toggle.left() - 10.0, body.bottom()),
                    );
                    let mut labels = ui.new_child(
                        egui::UiBuilder::new().max_rect(label_rect).layout(
                            egui::Layout::top_down(egui::Align::Min)
                                .with_main_align(egui::Align::Center),
                        ),
                    );
                    labels.spacing_mut().item_spacing.y = 1.0;
                    labels
                        .add(egui::Label::new(egui::RichText::new(&row.name).strong()).truncate())
                        .on_hover_text(&row.details);
                    labels.label(
                        egui::RichText::new(&row.kind)
                            .small()
                            .color(super::theme::TEXT_SECONDARY),
                    );
                    let mut switch_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(toggle)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    let resp = switch_ui
                        .add_enabled_ui(
                            row.editable && !job_busy && !has_pending,
                            |ui| {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(41.0, 22.0),
                                    egui::Sense::click(),
                                );
                                resp.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::Checkbox,
                                        ui.is_enabled(),
                                        row.enabled,
                                        &row.name,
                                    )
                                });
                                let progress = ui.ctx().animate_bool(
                                    ui.make_persistent_id(("startup_enabled", &row.kind, &row.id)),
                                    row.enabled,
                                );
                                let bg = ui
                                    .visuals()
                                    .widgets
                                    .inactive
                                    .bg_fill
                                    .lerp_to_gamma(super::theme::STATUS_OK, progress);
                                ui.painter().rect_filled(rect, 11.0, bg);
                                if resp.has_focus() {
                                    ui.painter().rect_stroke(
                                        rect.expand(2.0),
                                        12.0,
                                        ui.visuals().selection.stroke,
                                    );
                                }
                                let x = egui::lerp(
                                    (rect.left() + 11.0)..=(rect.right() - 11.0),
                                    progress,
                                );
                                ui.painter().circle_filled(
                                    egui::pos2(x, rect.center().y),
                                    7.0,
                                    egui::Color32::WHITE,
                                );
                                resp
                            },
                        )
                        .inner;
                    if resp.clicked() {
                        next_pending = Some(row.clone());
                    }
                    if !row.reason.is_empty() {
                        resp.on_disabled_hover_text(&row.reason);
                    }
                });
            }
        });
        if let Some(entry) = next_pending {
            self.pending = Some(entry);
        }
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    #[test]
    fn startup_names_and_switches_stay_in_their_columns() {
        let mut startup = Startup {
            loaded: true,
            ..Default::default()
        };
        for (id, name) in ["Short", "A very long service name ".repeat(12).as_str()]
            .iter()
            .enumerate()
        {
            startup.data.entries.push(Entry {
                kind: "Service".into(),
                id: id.to_string(),
                name: name.to_string(),
                details: String::new(),
                enabled: true,
                editable: true,
                reason: String::new(),
            });
        }
        for width in [420.0, 720.0, 1200.0] {
            let ctx = Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 500.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| startup.show(ui, ""));
            });
            let mut names = Vec::new();
            let mut switches = Vec::new();
            for shape in output.shapes {
                match shape.shape {
                    egui::Shape::Text(text)
                        if startup
                            .data
                            .entries
                            .iter()
                            .any(|entry| entry.name == text.galley.text()) =>
                    {
                        names.push(egui::Rect::from_min_size(text.pos, text.galley.size()));
                    }
                    egui::Shape::Circle(circle) if circle.radius == 7.0 => {
                        switches.push(circle.center)
                    }
                    _ => {}
                }
            }
            assert_eq!(names.len(), 2);
            assert_eq!(switches.len(), 2);
            assert_eq!(names[0].left(), names[1].left());
            assert_eq!(switches[0].x, switches[1].x);
            for (name, switch) in names.iter().zip(switches) {
                assert!(name.right() < switch.x - 30.0);
                assert!((name.center().y - switch.y).abs() < 20.0);
            }
        }
    }

    #[test]
    fn startup_filters_combine_with_search_and_report_the_visible_count() {
        let mut startup = Startup {
            loaded: true,
            filter: 2,
            enabled_filter: Some(false),
            ..Default::default()
        };
        for (name, kind, enabled) in [
            ("Sample disabled", "Service", false),
            ("Sample running", "Service", true),
            ("Sample task", "Scheduled task", false),
            ("Other service", "Service", false),
        ] {
            startup.data.entries.push(Entry {
                kind: kind.into(),
                id: name.into(),
                name: name.into(),
                details: String::new(),
                enabled,
                editable: true,
                reason: String::new(),
            });
        }
        let ctx = Context::default();
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| startup.show(ui, "sample"));
        });
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Showing 1 of 4 entries"));
        assert!(labels.contains(&"Sample disabled"));
        for hidden in ["Sample running", "Sample task", "Other service"] {
            assert!(!labels.contains(&hidden));
        }
    }

    const FIXTURE: &str = r#"
$script:fixture=[pscustomobject]@{TaskPath='\Fixture\';TaskName='Example';Triggers=@([pscustomobject]@{CimClass=[pscustomobject]@{CimClassName='MSFT_TaskLogonTrigger'}});Actions=@([pscustomobject]@{Execute='fixture.exe'});Settings=[pscustomobject]@{Enabled=$request.initial}}
function Get-ScheduledTask {param($TaskPath,$TaskName) $script:fixture}
function Disable-ScheduledTask {param($InputObject) $InputObject.Settings.Enabled=$false}
function Enable-ScheduledTask {param($InputObject) $InputObject.Settings.Enabled=$true}
function Get-CimInstance {param($ClassName,$OperationTimeoutSec) @()}
function Invoke-CimMethod {throw 'unexpected service mutation'}
"#;
    fn fixture(initial: bool, expected: bool) -> Result<Inventory, String> {
        let request = serde_json::json!({"kind":"Scheduled task","id":r"\Fixture\Example","details":r"\Fixture\Example  fixture.exe","enabled":expected,"initial":initial});
        crate::backend::optimize::powershell(
            &[FIXTURE, include_str!("../backend/startup.ps1")],
            Some(&request),
        )
    }
    #[test]
    fn toggles_fixture_and_rejects_a_stale_selection() {
        for initial in [true, false] {
            let result = fixture(initial, initial).unwrap();
            assert_eq!(result.entries.len(), 1);
            assert_ne!(result.entries[0].enabled, initial);
        }
        assert!(fixture(false, true).is_err());
    }
}
