use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use egui::{RichText, Ui};

use crate::backend::charging::{DataAction, Monitor};

use super::{card, muted, theme, ACCENT};

enum Confirmation {
    Import(PathBuf),
    Clear,
}

type PickerReply = Result<Option<PathBuf>, String>;
type DataReply = Result<String, String>;

#[derive(Default)]
pub(super) struct DataPanel {
    picker: Option<(bool, Receiver<PickerReply>)>,
    pending: Option<(bool, Receiver<DataReply>)>,
    confirmation: Option<Confirmation>,
    reset_settings: bool,
    message: Option<(bool, String)>,
}

impl DataPanel {
    pub fn show(
        &mut self,
        ui: &mut Ui,
        monitor: Option<&Monitor>,
        available: bool,
        all_time: crate::backend::charging::Totals,
    ) -> bool {
        let replaced = self.poll(monitor);
        let busy = self.picker.is_some() || self.pending.is_some();
        if busy {
            ui.ctx().request_repaint_after(Duration::from_millis(350));
        }
        card(ui, |ui| {
            ui.label(RichText::new("Charging data & backups").strong());
            muted(
                ui,
                "SQLite stores your tariff, auto-calibration, daily history, and AC sessions on this PC.",
            );
            if all_time.seconds > 0 || all_time.kwh() > 0.0 {
                egui::Frame::none()
                    .fill(theme::SURFACE_ALT)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .rounding(egui::Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(8.0, 5.0))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("All-time recorded:")
                                    .small()
                                    .strong()
                                    .color(theme::TEXT_SECONDARY),
                            );
                            ui.label(
                                RichText::new(super::rupiah(all_time.rupiah))
                                    .small()
                                    .strong()
                                    .color(ACCENT),
                            );
                            muted(
                                ui,
                                format!(
                                    "· {} · {} on AC · {:.2} kg CO₂",
                                    super::energy(all_time.kwh()),
                                    super::duration(all_time.seconds),
                                    crate::backend::charging::co2_kg(all_time.kwh()),
                                ),
                            );
                        });
                    });
            }
            ui.add_enabled_ui(available && !busy && self.confirmation.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Export backup…").clicked() {
                        self.choose(ui.ctx(), true);
                    }
                    if ui.button("Import backup…").clicked() {
                        self.choose(ui.ctx(), false);
                    }
                    if ui
                        .button(RichText::new("Clear data…").color(theme::STATUS_ERR))
                        .clicked()
                    {
                        self.reset_settings = false;
                        self.confirmation = Some(Confirmation::Clear);
                    }
                });
            });
            muted(ui, "A JSON backup includes history and charging settings. Imports replace the current charging data.");
            if let Some(confirmation) = self.confirmation.as_ref() {
                let is_clear = matches!(confirmation, Confirmation::Clear);
                ui.separator();
                match confirmation {
                    Confirmation::Import(path) => {
                        ui.label(RichText::new("Replace with this backup?").strong());
                        muted(ui, path.display().to_string());
                    }
                    Confirmation::Clear => {
                        ui.label(
                            RichText::new(
                                "Permanently clear charging history and the saved session?",
                            )
                            .strong(),
                        );
                        ui.checkbox(&mut self.reset_settings, "Reset charging settings");
                        muted(
                            ui,
                            "Recording can start a new history while the charger is connected.",
                        );
                    }
                }
                ui.horizontal(|ui| {
                    let label = if is_clear {
                        "Clear now"
                    } else {
                        "Replace data"
                    };
                    if ui
                        .button(RichText::new(label).color(theme::STATUS_ERR))
                        .clicked()
                    {
                        if let Some(confirmation) = self.confirmation.take() {
                            let action = match confirmation {
                                Confirmation::Clear => DataAction::Clear {
                                    reset_settings: self.reset_settings,
                                },
                                Confirmation::Import(path) => DataAction::Import(path),
                            };
                            self.start(monitor, action);
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirmation = None;
                    }
                });
            }
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    muted(
                        ui,
                        if self.picker.is_some() {
                            "Waiting for a file selection…"
                        } else {
                            "Working with charging data…"
                        },
                    );
                });
            }
            if let Some((success, message)) = &self.message {
                ui.label(RichText::new(message).color(if *success {
                    ACCENT
                } else {
                    theme::STATUS_ERR
                }));
            }
        });
        replaced
    }

    fn choose(&mut self, ctx: &egui::Context, save: bool) {
        let (tx, rx) = mpsc::channel();
        // SAFETY: `GetForegroundWindow` takes no pointers and returns either a valid HWND or null.
        let owner =
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize;
        let ctx = ctx.clone();
        self.message = None;
        if let Err(error) = std::thread::Builder::new()
            .name("lumina-backup-dialog".into())
            .spawn(move || {
                let _ = tx.send(pick_backup(save, owner).map_err(|error| error.to_string()));
                ctx.request_repaint();
            })
        {
            self.message = Some((false, error.to_string()));
        } else {
            self.picker = Some((save, rx));
        }
    }

    fn start(&mut self, monitor: Option<&Monitor>, action: DataAction) {
        self.message = None;
        if let Some(monitor) = monitor {
            let replaced = matches!(
                &action,
                DataAction::Import(_)
                    | DataAction::Clear {
                        reset_settings: true
                    }
            );
            self.pending = Some((replaced, monitor.data(action)));
        }
    }

    fn poll(&mut self, monitor: Option<&Monitor>) -> bool {
        if let Some((save, reply)) = &self.picker {
            let save = *save;
            match reply.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.picker = None;
                    match result
                        .unwrap_or_else(|_| Err("The file picker closed unexpectedly.".into()))
                    {
                        Ok(Some(path)) if save => self.start(monitor, DataAction::Export(path)),
                        Ok(Some(path)) => self.confirmation = Some(Confirmation::Import(path)),
                        Ok(None) => {}
                        Err(error) => self.message = Some((false, error)),
                    }
                }
            }
        }
        if let Some((replaced, reply)) = &self.pending {
            let replaced = *replaced;
            match reply.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.pending = None;
                    let message = match result
                        .unwrap_or_else(|_| Err("Local storage stopped unexpectedly.".into()))
                    {
                        Ok(message) => (true, message),
                        Err(error) => (false, error),
                    };
                    let changed = replaced && message.0;
                    self.message = Some(message);
                    return changed;
                }
            }
        }
        false
    }
}

fn pick_backup(save: bool, owner: isize) -> windows::core::Result<Option<PathBuf>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::{w, Interface};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog,
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
        SIGDN_FILESYSPATH,
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: Paired 1-to-1 with `CoInitializeEx` succeeding directly above on this thread.
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: Initializes STA COM on this dialog thread, runs `IFileDialog` COM methods,
    // and frees `SIGDN_FILESYSPATH` with `CoTaskMemFree` before `Apartment::drop` uninitializes COM.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let dialog: IFileDialog = if save {
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.cast()?
        } else {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.cast()?
        };
        let options = if save {
            FOS_OVERWRITEPROMPT
        } else {
            FOS_FILEMUSTEXIST
        };
        dialog
            .SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | options)?;
        dialog.SetDefaultExtension(w!("json"))?;
        if save {
            dialog.SetTitle(w!("Export Lumina charging backup"))?;
            dialog.SetFileName(w!("lumina-charging.json"))?;
        } else {
            dialog.SetTitle(w!("Import Lumina charging backup"))?;
        }
        if let Err(error) = dialog.Show(HWND(owner as _)) {
            return if error.code().0 as u32 == 0x800704c7 {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}
