use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use egui::{Button, Frame, Margin, RichText, ScrollArea, Ui};

use crate::cleaner::system_cleanup::{self, Action, Report};
use crate::types::{format_bytes, CleanerError};
use crate::ui::theme;

type Job = (Action, Receiver<Result<Report, CleanerError>>);

#[derive(Default)]
pub(super) struct SystemCleanup {
    job: Option<Job>,
    started_at: Option<Instant>,
    report: Option<Result<Report, CleanerError>>,
    confirming: bool,
    disk_cleanup_error: Option<String>,
}

pub(super) enum Navigation {
    Back,
    Elevate,
}

impl SystemCleanup {
    pub(super) fn report(&self) -> Option<&Result<Report, CleanerError>> {
        self.report.as_ref()
    }

    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn poll(&mut self) -> Option<Action> {
        let (action, receiver) = self.job.as_ref()?;
        let result = match receiver.try_recv() {
            Ok(report) => report,
            Err(TryRecvError::Disconnected) => Err(CleanerError::Io(
                "Windows servicing stopped before returning a report.".into(),
            )),
            Err(TryRecvError::Empty) => return None,
        };
        let action = *action;
        self.report = Some(result);
        self.job = None;
        self.started_at = None;
        Some(action)
    }

    fn start(&mut self, ui: &Ui, action: Action) {
        self.confirming = false;
        let (send, receive) = mpsc::channel();
        let ctx = ui.ctx().clone();
        match std::thread::Builder::new()
            .name("windows-servicing".into())
            .spawn(move || {
                let _ = send.send(system_cleanup::run(action));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.report = None;
                self.started_at = Some(Instant::now());
                self.job = Some((action, receive));
            }
            Err(error) => {
                self.started_at = None;
                self.report = Some(Err(CleanerError::Io(error.to_string())));
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        elevated: bool,
        available: bool,
    ) -> Option<Navigation> {
        let mut navigation = None;
        let idle = available && !self.busy() && !self.confirming;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!self.busy(), Button::new("Back to Clean"))
                .clicked()
            {
                self.confirming = false;
                navigation = Some(Navigation::Back);
            }
            ui.heading("System Cleanup");
            if elevated {
                ui.colored_label(theme::CLEANER_ACCENT_LIGHT, "Administrator active");
            } else if ui
                .add_enabled(idle, Button::new("Run as Administrator"))
                .clicked()
            {
                navigation = Some(Navigation::Elevate);
            }
        });
        ui.separator();

        ScrollArea::vertical().id_salt("system_cleanup_panel").show(ui, |ui| {
            ui.strong("Windows component store");
            ui.label("Analyze WinSxS to see its actual size, reclaimable packages, and Windows’ recommendation. Cleanup uses Windows servicing to remove superseded components.");
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(idle && elevated, Button::new("Analyze component store"))
                    .on_disabled_hover_text("Requires Administrator and an idle cleaner.")
                    .clicked() {
                    self.start(ui, Action::Analyze);
                }
                if ui.add_enabled(idle && elevated, Button::new("Review component cleanup…"))
                    .on_disabled_hover_text("Requires Administrator and an idle cleaner.")
                    .clicked() {
                    self.confirming = true;
                }
            });
            if self.confirming {
                Frame::none().fill(theme::MUTED_BG).inner_margin(Margin::same(10.0)).show(ui, |ui| {
                    ui.strong("Run Windows component cleanup?");
                    ui.label("Windows will remove superseded components. Servicing can take several minutes and may report that a restart is required.");
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() {
                            self.confirming = false;
                        }
                        if ui.add_enabled(available && elevated && self.confirming, Button::new(RichText::new("Start component cleanup").color(theme::ACCENT_LIGHT))).clicked() {
                            self.start(ui, Action::Cleanup);
                        }
                    });
                });
            }
            if let Some((action, _)) = self.job.as_ref() {
                let elapsed = self
                    .started_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                let elapsed_str = if elapsed >= 60 {
                    format!("{}m {:02}s", elapsed / 60, elapsed % 60)
                } else {
                    format!("{elapsed}s")
                };
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(match action {
                        Action::Analyze => {
                            format!("Windows is analyzing the component store… ({elapsed_str})")
                        }
                        Action::Cleanup => {
                            format!("Windows is servicing the component store… ({elapsed_str})")
                        }
                    });
                });
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            if let Some(report) = &self.report {
                match report {
                    Ok(report) => show_report(ui, report),
                    Err(error) => { ui.colored_label(theme::STATUS_ERR, error.to_string()); }
                }
            }
            ui.separator();
            ui.strong("Windows Disk Cleanup");
            ui.label("Review Windows Update cleanup and previous Windows installations when Windows offers them. Removing a previous installation removes that rollback option.");
            if ui.add_enabled(idle && !self.busy() && !self.confirming, Button::new("Open Windows Disk Cleanup…")).clicked() {
                self.disk_cleanup_error = crate::cleaner::open_windows_disk_cleanup().err().map(|error| error.to_string());
            }
            if let Some(error) = &self.disk_cleanup_error {
                ui.colored_label(theme::STATUS_ERR, error);
            }
        });
        navigation
    }
}

fn show_report(ui: &mut Ui, report: &Report) {
    let (label, color) = if report.restart_required() {
        (
            "Completed · Windows requests a restart".into(),
            theme::ACCENT_LIGHT,
        )
    } else if report.succeeded() {
        (
            match report.action {
                Action::Analyze => "Analysis complete",
                Action::Cleanup => "Component cleanup complete",
            }
            .into(),
            theme::STATUS_OK,
        )
    } else {
        (
            format!("DISM did not complete · 0x{:08X}", report.code as u32),
            theme::STATUS_ERR,
        )
    };
    ui.colored_label(color, label);
    if report.action == Action::Analyze && report.succeeded() {
        for (label, value) in report.analysis_fields() {
            ui.label(format!("{label} · {value}"));
        }
    }
    if let Some(space) = &report.system_space {
        ui.label(format!(
            "{} free · {} → {} ({})",
            space.root,
            format_bytes(space.before),
            format_bytes(space.after),
            space.free_space_change()
        ))
        .on_hover_text("Observed change in drive free space during servicing.");
    }
    if !report.output.is_empty() {
        ui.collapsing("DISM report", |ui| {
            if ui.button("Copy report").clicked() {
                ui.ctx().copy_text(report.output.clone());
            }
            ui.add(
                egui::Label::new(RichText::new(&report.output).monospace().small())
                    .wrap()
                    .selectable(true),
            );
        });
    }
}
