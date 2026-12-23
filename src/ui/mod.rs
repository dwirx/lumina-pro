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

/// Options controlling how the desktop GUI starts (initial tab & background tray launch).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GuiLaunchOptions {
    pub initial_tab: Option<String>,
    pub start_hidden: bool,
}

/// Launches the Windows desktop GUI for Lumina Pro.
#[expect(
    dead_code,
    reason = "convenience entry point kept alongside run_gui_with_options"
)]
pub fn run_gui(brightness: BrightnessManager, audio: AudioManager) -> Result<()> {
    run_gui_with_options(brightness, audio, GuiLaunchOptions::default())
}

/// Launches the Windows desktop GUI, optionally opening directly onto a requested initial tab
/// (`"controls"`, `"clean"`, `"apps"`, `"optimize"`, `"analyze"`, `"status"`, `"network"`, or `"storage"`).
#[expect(
    dead_code,
    reason = "backward-compatible wrapper kept alongside run_gui_with_options"
)]
pub fn run_gui_with_tab(
    brightness: BrightnessManager,
    audio: AudioManager,
    initial_tab: Option<&str>,
) -> Result<()> {
    run_gui_with_options(
        brightness,
        audio,
        GuiLaunchOptions {
            initial_tab: initial_tab.map(str::to_owned),
            start_hidden: false,
        },
    )
}

/// Launches the Windows desktop GUI with full [`GuiLaunchOptions`] (including background tray start).
#[allow(
    dead_code,
    reason = "eager hardware-init GUI entry point kept alongside run_gui_deferred"
)]
pub fn run_gui_with_options(
    brightness: BrightnessManager,
    audio: AudioManager,
    launch: GuiLaunchOptions,
) -> Result<()> {
    let options = build_native_options(launch.start_hidden);

    eframe::run_native(
        "Lumina Pro",
        options,
        Box::new(move |cc| {
            theme::apply_theme(&cc.egui_ctx);
            Ok(Box::new(app::BrightnessApp::new_with_options(
                brightness,
                audio,
                cc.egui_ctx.clone(),
                launch,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("Failed to launch Lumina GUI: {err}"))
}

/// Launches the Windows desktop GUI immediately while initializing display & audio hardware
/// asynchronously on the background control worker (eliminates 1.5-2.5s cold-start delay).
pub fn run_gui_deferred(launch: GuiLaunchOptions) -> Result<()> {
    let options = build_native_options(launch.start_hidden);

    eframe::run_native(
        "Lumina Pro",
        options,
        Box::new(move |cc| {
            theme::apply_theme(&cc.egui_ctx);
            Ok(Box::new(app::BrightnessApp::new_deferred(
                cc.egui_ctx.clone(),
                launch,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("Failed to launch Lumina GUI: {err}"))
}

fn choose_wgpu_backends(has_primary_adapter: bool) -> eframe::wgpu::Backends {
    if has_primary_adapter {
        eframe::wgpu::Backends::PRIMARY
    } else {
        eframe::wgpu::Backends::GL
    }
}

/// Selects safe `wgpu` backends without loading NVIDIA's OpenGL ICD (`nvoglv64.dll`) alongside
/// Vulkan/DX12, preventing driver access violations (`0xc0000005`) on multi-GPU / hybrid systems.
fn preferred_wgpu_backends() -> eframe::wgpu::Backends {
    if let Some(env_backends) = eframe::wgpu::util::backend_bits_from_env() {
        return env_backends;
    }
    let instance = eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let has_primary = !instance
        .enumerate_adapters(eframe::wgpu::Backends::PRIMARY)
        .is_empty();
    choose_wgpu_backends(has_primary)
}

fn build_native_options(start_hidden: bool) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Lumina Pro")
        .with_inner_size([900.0, 720.0])
        .with_min_inner_size([720.0, 560.0])
        .with_resizable(true)
        .with_icon(theme::build_app_icon());
    if start_hidden {
        viewport = viewport.with_visible(false);
    }
    eframe::NativeOptions {
        viewport,
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            supported_backends: preferred_wgpu_backends(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::choose_wgpu_backends;
    use eframe::wgpu::Backends;

    #[test]
    fn choose_wgpu_backends_never_combines_primary_and_gl() {
        let primary = choose_wgpu_backends(true);
        assert_eq!(primary, Backends::PRIMARY);
        assert!(!primary.contains(Backends::GL));

        let fallback = choose_wgpu_backends(false);
        assert_eq!(fallback, Backends::GL);
        assert!(!fallback.intersects(Backends::PRIMARY));
    }
}
