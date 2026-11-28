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
    job: Option<Receiver<Result<Inventory, String>>>,
    loaded: bool,
    filter: usize,
    pending: Option<Entry>,
    error: Option<String>,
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
        ui.horizontal_wrapped(|ui| {
            ui.heading("Startup");
            ui.label(self.data.entries.len().to_string());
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
            if self
                .data
                .entries
                .iter()
                .any(|e| e.reason == "Administrator rights required")
                && ui.button("Restart as administrator").clicked()
            {
                match crate::cleaner::relaunch_as_admin_for_tab(Some("startup")) {
                    Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
            if self.job.is_some() {
                ui.spinner();
            }
        });
        for note in &self.data.notes {
            ui.label(note);
        }
        if let Some(err) = &self.error {
            ui.colored_label(super::theme::STATUS_ERR, err);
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
        let query = query.trim().to_lowercase();
        let rows: Vec<_> = self
            .data
            .entries
            .iter()
            .filter(|e| {
                (self.filter == 0 || (e.kind == "Service") == (self.filter == 2))
                    && (query.is_empty()
                        || e.name.to_lowercase().contains(&query)
                        || e.details.to_lowercase().contains(&query))
            })
            .collect();
        if rows.is_empty() && self.job.is_none() {
            ui.label("No matching startup entries.");
        }
        egui::ScrollArea::vertical().show_rows(ui, 46.0, rows.len(), |ui, range| {
            for row in &rows[range] {
                ui.push_id((&row.kind, &row.id), |ui| {
                    ui.horizontal(|ui| {
                        let width = ui.available_width();
                        let (icon, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(30.0), egui::Sense::hover());
                        ui.painter().rect_filled(icon, 6.0, super::theme::CARD_BG);
                        if row.kind == "Service" {
                            super::theme::draw_sliders_icon(
                                ui.painter(),
                                icon.center(),
                                17.0,
                                super::theme::TEXT_SECONDARY,
                            );
                        } else {
                            super::theme::draw_monitor_icon(
                                ui.painter(),
                                icon.center(),
                                17.0,
                                super::theme::TEXT_SECONDARY,
                            );
                        }
                        ui.allocate_ui_with_layout(
                            egui::vec2((width - 95.0).max(80.0), 44.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(&row.name).strong())
                                        .truncate(),
                                )
                                .on_hover_text(&row.details);
                                ui.label(
                                    egui::RichText::new(&row.kind)
                                        .small()
                                        .color(super::theme::TEXT_SECONDARY),
                                );
                            },
                        );
                        let resp = ui
                            .add_enabled_ui(
                                row.editable && self.job.is_none() && self.pending.is_none(),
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
                                    let bg = if row.enabled && ui.is_enabled() {
                                        super::theme::STATUS_OK
                                    } else {
                                        ui.visuals().widgets.inactive.bg_fill
                                    };
                                    ui.painter().rect_filled(rect, 11.0, bg);
                                    if resp.has_focus() {
                                        ui.painter().rect_stroke(
                                            rect.expand(2.0),
                                            12.0,
                                            ui.visuals().selection.stroke,
                                        );
                                    }
                                    let x = if row.enabled {
                                        rect.right() - 11.0
                                    } else {
                                        rect.left() + 11.0
                                    };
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
                            self.pending = Some((*row).clone());
                        }
                        if !row.reason.is_empty() {
                            resp.on_hover_text(&row.reason);
                        }
                    });
                });
            }
        });
    }
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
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
