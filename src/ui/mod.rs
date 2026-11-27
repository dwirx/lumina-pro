pub mod app;
pub mod cleaner_tab;
pub mod theme;
pub mod treemap;
pub mod wiztree_view;

use anyhow::Result;

use crate::backend::{AudioManager, BrightnessManager};

/// Launches the Windows desktop GUI for Lumina Pro (Controls, CCleaner+, and WizTree Analyzer).
#[allow(dead_code)]
pub fn run_gui(brightness: BrightnessManager, audio: AudioManager) -> Result<()> {
    run_gui_with_tab(brightness, audio, None)
}

/// Launches the Windows desktop GUI, optionally opening directly onto a requested initial tab
/// (`"controls"`, `"cleaner"`, `"wiztree"`, or `"wiztree:<path>"`).
pub fn run_gui_with_tab(
    brightness: BrightnessManager,
    audio: AudioManager,
    initial_tab: Option<&str>,
) -> Result<()> {
    let initial_tab_owned = initial_tab.map(str::to_owned);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Lumina Pro - Controls, CCleaner & WizTree")
            .with_inner_size([900.0, 720.0])
            .with_min_inner_size([720.0, 560.0])
            .with_resizable(true)
            .with_icon(theme::build_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Lumina Pro - Controls, CCleaner & WizTree",
        options,
        Box::new(move |cc| {
            theme::apply_theme(&cc.egui_ctx);
            Ok(Box::new(app::BrightnessApp::new_with_tab(
                brightness,
                audio,
                cc.egui_ctx.clone(),
                initial_tab_owned.as_deref(),
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("Failed to launch Lumina GUI: {err}"))
}
