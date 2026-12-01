mod analyze_tools;
pub mod app;
mod app_icons;
mod apps_tab;
mod brand_menu;
mod charging_panel;
pub mod cleaner_tab;
mod finder_panel;
mod network_tab;
mod optimize_tab;
mod planet;
mod project_purge;
mod startup;
mod status_tab;
mod status_tray;
mod storage_inventory_panel;
mod storage_tab;
pub mod theme;
pub mod treemap;
pub mod wiztree_view;

use anyhow::Result;

use crate::backend::{AudioManager, BrightnessManager};

/// Launches the Windows desktop GUI for Lumina Pro.
#[allow(dead_code)]
pub fn run_gui(brightness: BrightnessManager, audio: AudioManager) -> Result<()> {
    run_gui_with_tab(brightness, audio, None)
}

/// Launches the Windows desktop GUI, optionally opening directly onto a requested initial tab
/// (`"controls"`, `"clean"`, `"apps"`, `"optimize"`, `"analyze"`, `"status"`, `"network"`, or `"storage"`).
pub fn run_gui_with_tab(
    brightness: BrightnessManager,
    audio: AudioManager,
    initial_tab: Option<&str>,
) -> Result<()> {
    let initial_tab_owned = initial_tab.map(str::to_owned);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Lumina Pro")
            .with_inner_size([900.0, 720.0])
            .with_min_inner_size([720.0, 560.0])
            .with_resizable(true)
            .with_icon(theme::build_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Lumina Pro",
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
