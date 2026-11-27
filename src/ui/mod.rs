pub mod app;
pub mod cleaner_tab;
pub mod theme;
pub mod treemap;
pub mod wiztree_view;

use anyhow::Result;

use crate::backend::{AudioManager, BrightnessManager};

/// Launches the Windows desktop GUI for Lumina Pro (Controls, CCleaner+, and WizTree Analyzer).
pub fn run_gui(brightness: BrightnessManager, audio: AudioManager) -> Result<()> {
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
            Ok(Box::new(app::BrightnessApp::new(
                brightness,
                audio,
                cc.egui_ctx.clone(),
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("Failed to launch Lumina GUI: {err}"))
}
