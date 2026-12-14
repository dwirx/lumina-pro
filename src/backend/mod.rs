//! Smart Windows display brightness manager aggregating WMI, DDC/CI, and
//! Software Gamma Ramp fallback so every connected display is controllable.

pub mod activity {
    use std::sync::atomic::AtomicU64;
    pub static CLEANED_BYTES: AtomicU64 = AtomicU64::new(0);
    pub static REMOVED_APPS: AtomicU64 = AtomicU64::new(0);
    pub static OPTIMIZATIONS: AtomicU64 = AtomicU64::new(0);
}
pub mod sensors;
mod app_size;
pub mod apps;
pub mod audio;
pub mod background;
pub(crate) mod charging;
pub mod ddcci;
pub mod gamma;
pub(crate) mod local_storage;
pub mod network;
pub(crate) mod ollama;
pub mod optimize;
pub mod process_inspection;
pub mod speed_test;
pub mod status;
pub mod tools;
mod windows_http;
pub mod wmi;

pub use audio::AudioManager;

use std::collections::{HashMap, HashSet};

use crate::types::{BrightnessError, ControlMethod, MonitorInfo};

/// Applies a signed brightness delta to `current` (`0..=100`), clamping the result to `0..=100`.
pub fn apply_delta(current: u8, delta: i16) -> u8 {
    let next = (current as i16).saturating_add(delta);
    next.clamp(0, 100) as u8
}

/// Internal backend binding for each discovered monitor.
#[derive(Debug, Clone)]
enum MonitorBinding {
    Wmi {
        instance_name: String,
    },
    DdcCi {
        device_name: String,
        physical_index: usize,
        raw_min: u32,
        raw_max: u32,
    },
    SoftwareGamma {
        device_name: String,
    },
}

/// Metadata collected from GDI (`EnumDisplayMonitors` + `EnumDisplayDevicesW`).
#[derive(Debug, Clone)]
struct GdiDisplay {
    device_name: String,
    is_primary: bool,
    device_string: Option<String>,
    device_id: Option<String>,
    interface_id: Option<String>,
}

/// Aggregates Windows display brightness backends (WMI, DDC/CI, Software Gamma).
///
/// `BrightnessManager` is `Send` so it can be moved cleanly onto a dedicated
/// background worker thread in the GUI.
#[derive(Debug)]
pub struct BrightnessManager {
    monitors: Vec<MonitorInfo>,
    bindings: HashMap<String, MonitorBinding>,
    edid_cache: HashMap<String, String>,
    cached_topology: Option<Vec<String>>,
}

impl Default for BrightnessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrightnessManager {
    /// Creates a new `BrightnessManager` and immediately discovers connected displays.
    pub fn new() -> Self {
        let mut manager = Self {
            monitors: Vec::new(),
            bindings: HashMap::new(),
            edid_cache: HashMap::new(),
            cached_topology: None,
        };
        let _ = manager.refresh();
        manager
    }

    /// Re-enumerates connected displays across GDI, WMI, DDC/CI, and Software Gamma fallback.
    pub fn refresh(&mut self) -> Result<Vec<MonitorInfo>, BrightnessError> {
        let gdi_displays = platform::enumerate_gdi_displays();
        let mut topology: Vec<String> = gdi_displays
            .iter()
            .map(|g| {
                format!(
                    "{}|{}|{}",
                    g.device_name.to_ascii_lowercase(),
                    g.interface_id.as_deref().unwrap_or(""),
                    g.device_id.as_deref().unwrap_or("")
                )
            })
            .collect();
        topology.sort_unstable();

        let reuse_edid = self.cached_topology.as_ref() == Some(&topology);
        let (wmi_monitors, fresh_edid) = if reuse_edid {
            wmi::enumerate_monitors_with_edid(Some(&self.edid_cache))
        } else {
            wmi::enumerate_monitors_with_edid(None)
        };
        if let Some(map) = fresh_edid {
            self.edid_cache = map;
            self.cached_topology = Some(topology);
        }

        // Skip slow DDC/CI I2C probing on GDI displays that already match an internal WMI panel.
        let mut claimed_wmi: HashSet<usize> = HashSet::new();
        let mut skip_ddc_lower: HashSet<String> = HashSet::new();
        for gdi in &gdi_displays {
            if let Some(wmi_idx) = find_matching_wmi(gdi, &wmi_monitors, &claimed_wmi) {
                claimed_wmi.insert(wmi_idx);
                skip_ddc_lower.insert(gdi.device_name.to_ascii_lowercase());
            }
        }

        let has_non_wmi_gdi = gdi_displays
            .iter()
            .any(|g| !skip_ddc_lower.contains(&g.device_name.to_ascii_lowercase()));
        let ddc_monitors = if has_non_wmi_gdi {
            ddcci::enumerate_monitors_excluding(&skip_ddc_lower)
        } else {
            Vec::new()
        };

        let (monitors, bindings) =
            aggregate_displays(gdi_displays, wmi_monitors, ddc_monitors, &self.edid_cache);

        self.monitors = monitors;
        self.bindings = bindings;
        Ok(self.monitors.clone())
    }

    /// Returns the slice of currently known monitors.
    pub fn monitors(&self) -> &[MonitorInfo] {
        &self.monitors
    }

    /// Sets brightness (`0..=100`) for a single monitor identified by `monitor_id`.
    pub fn set_brightness(
        &mut self,
        monitor_id: &str,
        percent: u8,
    ) -> Result<u8, BrightnessError> {
        let applied = apply_monitor_brightness(&self.bindings, monitor_id, percent)?;

        if let Some(info) = self.monitors.iter_mut().find(|m| m.id == monitor_id) {
            info.brightness = applied;
        }

        Ok(applied)
    }

    /// Sets brightness (`0..=100`) on every detected monitor and returns per-monitor results.
    pub fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)> {
        let mut results = Vec::with_capacity(self.monitors.len());
        for info in &mut self.monitors {
            let res = apply_monitor_brightness(&self.bindings, &info.id, percent);
            if let Ok(applied) = res {
                info.brightness = applied;
            }
            results.push((info.id.clone(), res));
        }
        results
    }

    /// Adjusts a monitor's brightness by a signed `delta` (clamped to `0..=100`).
    pub fn adjust_brightness(
        &mut self,
        monitor_id: &str,
        delta: i16,
    ) -> Result<u8, BrightnessError> {
        let current = self
            .monitors
            .iter()
            .find(|m| m.id == monitor_id)
            .map(|m| m.brightness)
            .ok_or_else(|| BrightnessError::NotFound(monitor_id.to_string()))?;

        let target = apply_delta(current, delta);
        self.set_brightness(monitor_id, target)
    }

    /// Restores the linear identity gamma ramp (100%) on all displays controlled via
    /// `ControlMethod::SoftwareGamma`.
    pub fn reset_software_gamma(&mut self) -> Result<(), BrightnessError> {
        let gamma_targets: Vec<(String, String)> = self
            .monitors
            .iter()
            .filter(|m| m.method == ControlMethod::SoftwareGamma)
            .map(|m| (m.id.clone(), m.device_name.clone()))
            .collect();

        let mut errors = Vec::new();
        for (id, device_name) in gamma_targets {
            match gamma::reset_gamma_ramp(&device_name) {
                Ok(()) => {
                    if let Some(info) = self.monitors.iter_mut().find(|m| m.id == id) {
                        info.brightness = 100;
                    }
                }
                Err(err) => errors.push(format!("{id} ({device_name}): {err}")),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(BrightnessError::Backend(errors.join("; ")))
        }
    }
}

fn apply_monitor_brightness(
    bindings: &HashMap<String, MonitorBinding>,
    monitor_id: &str,
    percent: u8,
) -> Result<u8, BrightnessError> {
    if percent > 100 {
        return Err(BrightnessError::InvalidValue(percent));
    }

    let binding = bindings
        .get(monitor_id)
        .ok_or_else(|| BrightnessError::NotFound(monitor_id.to_string()))?;

    match binding {
        MonitorBinding::Wmi { instance_name } => wmi::set_brightness(instance_name, percent),
        MonitorBinding::DdcCi {
            device_name,
            physical_index,
            raw_min,
            raw_max,
        } => ddcci::set_brightness(device_name, *physical_index, *raw_min, *raw_max, percent),
        MonitorBinding::SoftwareGamma { device_name } => gamma::set_brightness(device_name, percent),
    }
}

fn is_generic_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("Generic PnP Monitor")
        || trimmed.eq_ignore_ascii_case("Generic Non-PnP Monitor")
        || trimmed.eq_ignore_ascii_case("Generic Monitor")
}

fn pick_friendly_name(
    edid_name: Option<&str>,
    gdi_name: Option<&str>,
    ddc_desc: Option<&str>,
    fallback: String,
) -> String {
    if let Some(name) = edid_name.map(str::trim).filter(|s| !is_generic_name(s)) {
        return name.to_string();
    }
    if let Some(name) = gdi_name.map(str::trim).filter(|s| !is_generic_name(s)) {
        return name.to_string();
    }
    if let Some(name) = ddc_desc.map(str::trim).filter(|s| !is_generic_name(s)) {
        return name.to_string();
    }
    if let Some(name) = gdi_name.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    if let Some(name) = ddc_desc.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    fallback
}

/// Matches a GDI display to an unclaimed WMI panel by normalized PNP instance key
/// or PNP vendor/model token to avoid double-listing integrated displays.
fn find_matching_wmi(
    gdi: &GdiDisplay,
    wmi_monitors: &[wmi::WmiMonitor],
    claimed_wmi: &HashSet<usize>,
) -> Option<usize> {
    // Pass 1: Exact normalized instance key match via `EDD_GET_DEVICE_INTERFACE_NAME`.
    if let Some(iface) = gdi.interface_id.as_deref() {
        let gdi_key = wmi::normalize_instance_key(iface);
        for (idx, wm) in wmi_monitors.iter().enumerate() {
            if claimed_wmi.contains(&idx) {
                continue;
            }
            if wmi::normalize_instance_key(&wm.instance_name) == gdi_key {
                return Some(idx);
            }
        }
    }

    // Pass 2: Match by PNP model token (e.g., `AUO21ED`) from `DeviceID` or `interface_id`.
    let gdi_token = gdi
        .interface_id
        .as_deref()
        .and_then(wmi::extract_pnp_model_token)
        .or_else(|| {
            gdi.device_id
                .as_deref()
                .and_then(wmi::extract_pnp_model_token)
        });

    if let Some(token) = gdi_token {
        for (idx, wm) in wmi_monitors.iter().enumerate() {
            if claimed_wmi.contains(&idx) {
                continue;
            }
            if wmi::extract_pnp_model_token(&wm.instance_name).as_deref() == Some(token.as_str()) {
                return Some(idx);
            }
        }
    }

    None
}

fn aggregate_displays(
    gdi_displays: Vec<GdiDisplay>,
    wmi_monitors: Vec<wmi::WmiMonitor>,
    ddc_monitors: Vec<ddcci::DdcMonitor>,
    edid_names: &HashMap<String, String>,
) -> (Vec<MonitorInfo>, HashMap<String, MonitorBinding>) {
    let mut monitors = Vec::new();
    let mut bindings = HashMap::new();

    let mut claimed_wmi: HashSet<usize> = HashSet::new();
    let mut claimed_ddc: HashSet<usize> = HashSet::new();

    let mut wmi_counter = 0usize;
    let mut ddc_counter = 0usize;
    let mut gamma_counter = 0usize;

    // Pre-match GDI displays that have an explicit WMI match so we know which ones are internal.
    let mut explicit_wmi_for_gdi: Vec<Option<usize>> = vec![None; gdi_displays.len()];
    for (gdi_idx, gdi) in gdi_displays.iter().enumerate() {
        if let Some(wmi_idx) = find_matching_wmi(gdi, &wmi_monitors, &claimed_wmi) {
            explicit_wmi_for_gdi[gdi_idx] = Some(wmi_idx);
            claimed_wmi.insert(wmi_idx);
        }
    }

    // Group DDC/CI monitors by GDI device name (case-insensitive).
    let ddc_indices_for = |device_name: &str, claimed: &HashSet<usize>| -> Vec<usize> {
        ddc_monitors
            .iter()
            .enumerate()
            .filter(|(idx, d)| {
                !claimed.contains(idx) && d.device_name.eq_ignore_ascii_case(device_name)
            })
            .map(|(idx, _)| idx)
            .collect()
    };

    // If there is still an unclaimed WMI panel and a GDI display with NO DDC/CI and NO
    // conflicting PNP identity (i.e. GDI failed to report any PNP ID), pair them as a last resort.
    // Never pair two displays that report different PNP model tokens (e.g. an external HDMI TV
    // on GDI while the laptop lid is closed with an internal WMI panel).
    let unclaimed_wmi_indices: Vec<usize> = (0..wmi_monitors.len())
        .filter(|i| !claimed_wmi.contains(i))
        .collect();
    if !unclaimed_wmi_indices.is_empty() {
        let mut wmi_iter = unclaimed_wmi_indices.into_iter();
        for (gdi_idx, gdi) in gdi_displays.iter().enumerate() {
            if explicit_wmi_for_gdi[gdi_idx].is_some() {
                continue;
            }
            if !ddc_indices_for(&gdi.device_name, &claimed_ddc).is_empty() {
                continue;
            }
            let gdi_has_pnp_id = gdi
                .interface_id
                .as_deref()
                .and_then(wmi::extract_pnp_model_token)
                .or_else(|| {
                    gdi.device_id
                        .as_deref()
                        .and_then(wmi::extract_pnp_model_token)
                })
                .is_some();
            if gdi_has_pnp_id {
                continue;
            }
            if let Some(wmi_idx) = wmi_iter.next() {
                explicit_wmi_for_gdi[gdi_idx] = Some(wmi_idx);
                claimed_wmi.insert(wmi_idx);
            }
        }
    }

    for (gdi_idx, gdi) in gdi_displays.iter().enumerate() {
        let edid_name = gdi
            .interface_id
            .as_deref()
            .map(wmi::normalize_instance_key)
            .and_then(|k| edid_names.get(&k))
            .map(String::as_str);

        // 1. Prefer WMI for integrated panels.
        if let Some(wmi_idx) = explicit_wmi_for_gdi[gdi_idx] {
            let wm = &wmi_monitors[wmi_idx];
            let id = format!("wmi-{wmi_counter}");
            wmi_counter += 1;

            let name = pick_friendly_name(
                wm.friendly_name.as_deref().or(edid_name),
                gdi.device_string.as_deref(),
                None,
                format!("Internal Display {}", wmi_counter),
            );

            monitors.push(MonitorInfo {
                id: id.clone(),
                name,
                brightness: wm.brightness,
                min: 0,
                max: 100,
                method: ControlMethod::Wmi,
                is_primary: gdi.is_primary,
                device_name: gdi.device_name.clone(),
            });
            bindings.insert(
                id,
                MonitorBinding::Wmi {
                    instance_name: wm.instance_name.clone(),
                },
            );
            continue;
        }

        // 2. Next prefer DDC/CI hardware control for external monitors.
        let matching_ddc = ddc_indices_for(&gdi.device_name, &claimed_ddc);
        if !matching_ddc.is_empty() {
            for ddc_idx in matching_ddc {
                claimed_ddc.insert(ddc_idx);
                let dm = &ddc_monitors[ddc_idx];
                let id = format!("ddc-{ddc_counter}");
                ddc_counter += 1;

                let name = pick_friendly_name(
                    edid_name,
                    gdi.device_string.as_deref(),
                    Some(dm.description.as_str()),
                    format!("Display {}", gdi_idx + 1),
                );

                monitors.push(MonitorInfo {
                    id: id.clone(),
                    name,
                    brightness: dm.brightness,
                    min: 0,
                    max: 100,
                    method: ControlMethod::DdcCi,
                    is_primary: gdi.is_primary,
                    device_name: gdi.device_name.clone(),
                });
                bindings.insert(
                    id,
                    MonitorBinding::DdcCi {
                        device_name: dm.device_name.clone(),
                        physical_index: dm.physical_index,
                        raw_min: dm.raw_min,
                        raw_max: dm.raw_max,
                    },
                );
            }
            continue;
        }

        // 3. Fallback to Software Gamma Ramp so every connected display is controllable.
        let id = format!("gamma-{gamma_counter}");
        gamma_counter += 1;
        let current_brightness = gamma::get_brightness(&gdi.device_name).unwrap_or(100);
        let name = pick_friendly_name(
            edid_name,
            gdi.device_string.as_deref(),
            None,
            format!("Display {}", gdi_idx + 1),
        );

        monitors.push(MonitorInfo {
            id: id.clone(),
            name,
            brightness: current_brightness,
            min: 0,
            max: 100,
            method: ControlMethod::SoftwareGamma,
            is_primary: gdi.is_primary,
            device_name: gdi.device_name.clone(),
        });
        bindings.insert(
            id,
            MonitorBinding::SoftwareGamma {
                device_name: gdi.device_name.clone(),
            },
        );
    }

    // Include any remaining unclaimed WMI panels (e.g. if GDI didn't report them).
    for (idx, wm) in wmi_monitors.iter().enumerate() {
        if claimed_wmi.contains(&idx) {
            continue;
        }
        let id = format!("wmi-{wmi_counter}");
        wmi_counter += 1;
        let name = wm
            .friendly_name
            .clone()
            .filter(|s| !is_generic_name(s))
            .unwrap_or_else(|| {
                if let Some(token) = wmi::extract_pnp_model_token(&wm.instance_name) {
                    format!("Internal Display ({})", token.to_ascii_uppercase())
                } else {
                    format!("Internal Display {wmi_counter}")
                }
            });

        monitors.push(MonitorInfo {
            id: id.clone(),
            name,
            brightness: wm.brightness,
            min: 0,
            max: 100,
            method: ControlMethod::Wmi,
            is_primary: monitors.is_empty(),
            device_name: wm.instance_name.clone(),
        });
        bindings.insert(
            id,
            MonitorBinding::Wmi {
                instance_name: wm.instance_name.clone(),
            },
        );
    }

    // Put primary display first while preserving relative order for secondaries.
    monitors.sort_by_key(|m| !m.is_primary);

    (monitors, bindings)
}

#[cfg(windows)]
mod platform {
    use super::GdiDisplay;
    use std::mem::size_of;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HDC, HMONITOR,
        MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY,
    };

    fn utf16_null_terminated(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len]).trim().to_string()
    }

    unsafe extern "system" fn enum_gdi_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let displays = &mut *(lparam.0 as *mut Vec<GdiDisplay>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

        if GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>())
            .as_bool()
        {
            let device_name = utf16_null_terminated(&info.szDevice);
            let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

            let device_hstr = HSTRING::from(&device_name);

            // Query friendly monitor string and PNP DeviceID.
            let mut dd = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let (device_string, device_id) =
                if EnumDisplayDevicesW(PCWSTR(device_hstr.as_ptr()), 0, &mut dd, 0).as_bool() {
                    let s = utf16_null_terminated(&dd.DeviceString);
                    let id = utf16_null_terminated(&dd.DeviceID);
                    (
                        if s.is_empty() { None } else { Some(s) },
                        if id.is_empty() { None } else { Some(id) },
                    )
                } else {
                    (None, None)
                };

            // Query device interface name for deterministic WMI InstanceName matching.
            let mut dd_iface = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            let interface_id = if EnumDisplayDevicesW(
                PCWSTR(device_hstr.as_ptr()),
                0,
                &mut dd_iface,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
            .as_bool()
            {
                let id = utf16_null_terminated(&dd_iface.DeviceID);
                if id.is_empty() {
                    None
                } else {
                    Some(id)
                }
            } else {
                None
            };

            displays.push(GdiDisplay {
                device_name,
                is_primary,
                device_string,
                device_id,
                interface_id,
            });
        }

        BOOL(1)
    }

    pub fn enumerate_gdi_displays() -> Vec<GdiDisplay> {
        let mut displays: Vec<GdiDisplay> = Vec::new();
        let lparam = LPARAM((&mut displays as *mut Vec<GdiDisplay>) as isize);
        // SAFETY: `displays` lives for the entire synchronous `EnumDisplayMonitors` call.
        let _ = unsafe { EnumDisplayMonitors(HDC::default(), None, Some(enum_gdi_proc), lparam) };
        displays
    }
}

#[cfg(not(windows))]
mod platform {
    use super::GdiDisplay;

    pub fn enumerate_gdi_displays() -> Vec<GdiDisplay> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn brightness_manager_is_send() {
        assert_send::<BrightnessManager>();
    }

    #[test]
    fn ddcci_normalization_and_clamping() {
        assert_eq!(ddcci::normalize_raw_to_percent(0, 0, 100), 0);
        assert_eq!(ddcci::normalize_raw_to_percent(50, 0, 100), 50);
        assert_eq!(ddcci::normalize_raw_to_percent(100, 0, 100), 100);

        // Non-standard hardware range (e.g. 20..=220)
        assert_eq!(ddcci::normalize_raw_to_percent(20, 20, 220), 0);
        assert_eq!(ddcci::normalize_raw_to_percent(120, 20, 220), 50);
        assert_eq!(ddcci::normalize_raw_to_percent(220, 20, 220), 100);

        // Out-of-bounds raw values clamp safely
        assert_eq!(ddcci::normalize_raw_to_percent(5, 20, 220), 0);
        assert_eq!(ddcci::normalize_raw_to_percent(500, 20, 220), 100);
        assert_eq!(ddcci::normalize_raw_to_percent(50, 50, 50), 0);

        // Reverse conversion
        assert_eq!(ddcci::denormalize_percent_to_raw(0, 20, 220), 20);
        assert_eq!(ddcci::denormalize_percent_to_raw(50, 20, 220), 120);
        assert_eq!(ddcci::denormalize_percent_to_raw(100, 20, 220), 220);
        assert_eq!(ddcci::denormalize_percent_to_raw(150, 20, 220), 220);
    }

    #[test]
    fn gamma_ramp_identity_floor_and_monotonicity() {
        // 100% produces exact linear identity ramp (0..=65535)
        let full = gamma::build_gamma_ramp(100);
        assert_eq!(full.red[0], 0);
        assert_eq!(full.red[255], 65535);
        assert_eq!(full.red, full.green);
        assert_eq!(full.green, full.blue);
        assert_eq!(full, gamma::identity_gamma_ramp());
        assert_eq!(gamma::estimate_percent_from_ramp(&full), 100);

        // 0% maintains safe luminance floor AND satisfies Windows GDI SetDeviceGammaRamp's
        // kernel deviation limit (ramp[255] >= 32512 so 0..=100% never fails on stock Windows).
        let floor = gamma::build_gamma_ramp(0);
        assert_eq!(floor.red[0], 0);
        let expected_top = (255.0 * 257.0 * gamma::MIN_GAMMA_SCALE).round() as u16;
        assert_eq!(floor.red[255], expected_top);
        assert!(
            floor.red[255] >= 32512,
            "floor ramp must satisfy Windows GDI SetDeviceGammaRamp range and keep screen visible"
        );
        assert_eq!(gamma::estimate_percent_from_ramp(&floor), 0);

        // Monotonic curve and exact zero-drift round-trip across ALL percentages 0..=100
        for pct in 0u8..=100 {
            let ramp = gamma::build_gamma_ramp(pct);
            for w in ramp.red.windows(2) {
                assert!(
                    w[1] >= w[0],
                    "ramp not monotonic at {pct}%: {} -> {}",
                    w[0],
                    w[1]
                );
            }
            let estimated = gamma::estimate_percent_from_ramp(&ramp);
            assert_eq!(
                estimated, pct,
                "round-trip estimate drift for {pct}%: got {estimated}%"
            );
        }

        // Windows default linear identity ramp (i << 8, ending at 65280) also reads as 100%
        let mut win_default = [0u16; gamma::GAMMA_RAMP_ENTRIES];
        for (i, slot) in win_default.iter_mut().enumerate() {
            *slot = (i as u16) << 8;
        }
        let win_default_ramp = gamma::GammaRamp {
            red: win_default,
            green: win_default,
            blue: win_default,
        };
        assert_eq!(gamma::estimate_percent_from_ramp(&win_default_ramp), 100);

        // Higher brightness always produces >= top ramp entry
        let r25 = gamma::build_gamma_ramp(25);
        let r75 = gamma::build_gamma_ramp(75);
        assert!(r75.red[255] > r25.red[255]);
    }

    #[test]
    fn delta_adjustment_clamps_to_valid_range() {
        assert_eq!(apply_delta(50, 10), 60);
        assert_eq!(apply_delta(50, -10), 40);
        assert_eq!(apply_delta(95, 20), 100);
        assert_eq!(apply_delta(5, -20), 0);
        assert_eq!(apply_delta(0, -100), 0);
        assert_eq!(apply_delta(100, 100), 100);
        assert_eq!(apply_delta(50, i16::MIN), 0);
        assert_eq!(apply_delta(50, i16::MAX), 100);
    }

    #[test]
    fn wmi_instance_matching_avoids_double_listing() {
        let gdi_displays = vec![
            GdiDisplay {
                device_name: r"\\.\DISPLAY1".into(),
                is_primary: true,
                device_string: Some("Generic PnP Monitor".into()),
                device_id: Some(r"MONITOR\AUO21ED\{4d36e96e}\0001".into()),
                interface_id: Some(
                    r"\\?\DISPLAY#AUO21ED#4&2d7a4f21&0&UID265988#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                        .into(),
                ),
            },
            GdiDisplay {
                device_name: r"\\.\DISPLAY2".into(),
                is_primary: false,
                device_string: Some("Generic PnP Monitor".into()),
                device_id: Some(r"MONITOR\DELA123\{4d36e96e}\0002".into()),
                interface_id: Some(
                    r"\\?\DISPLAY#DELA123#5&1111&0&UID123#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                        .into(),
                ),
            },
            GdiDisplay {
                device_name: r"\\.\DISPLAY3".into(),
                is_primary: false,
                device_string: Some("Virtual Display".into()),
                device_id: None,
                interface_id: None,
            },
        ];

        let wmi_monitors = vec![wmi::WmiMonitor {
            instance_name: r"DISPLAY\AUO21ED\4&2d7a4f21&0&UID265988_0".into(),
            friendly_name: Some("Built-in OLED".into()),
            brightness: 65,
        }];

        let ddc_monitors = vec![ddcci::DdcMonitor {
            device_name: r"\\.\DISPLAY2".into(),
            physical_index: 0,
            description: "Generic PnP Monitor".into(),
            raw_min: 0,
            raw_max: 100,
            brightness: 80,
        }];

        let mut edid = HashMap::new();
        edid.insert(
            wmi::normalize_instance_key(r"DISPLAY\DELA123\5&1111&0&UID123_0"),
            "Dell U2723QE".into(),
        );

        let (monitors, bindings) =
            aggregate_displays(gdi_displays, wmi_monitors, ddc_monitors, &edid);

        assert_eq!(monitors.len(), 3, "internal display must not be double-listed");
        assert_eq!(bindings.len(), 3);

        assert_eq!(monitors[0].method, ControlMethod::Wmi);
        assert_eq!(monitors[0].name, "Built-in OLED");
        assert_eq!(monitors[0].brightness, 65);
        assert!(monitors[0].is_primary);

        assert_eq!(monitors[1].method, ControlMethod::DdcCi);
        assert_eq!(monitors[1].name, "Dell U2723QE");
        assert_eq!(monitors[1].brightness, 80);

        assert_eq!(monitors[2].method, ControlMethod::SoftwareGamma);
        assert_eq!(monitors[2].name, "Virtual Display");
    }

    #[test]
    fn distinct_external_display_is_not_misbound_to_internal_wmi_panel() {
        // Simulates a laptop with lid closed driving an external TV/monitor without DDC/CI:
        // GDI sees only the external display (GSM0001) while WMI still reports the internal panel (NCP002D).
        let gdi_displays = vec![GdiDisplay {
            device_name: r"\\.\DISPLAY1".into(),
            is_primary: true,
            device_string: Some("Generic PnP Monitor".into()),
            device_id: Some(r"MONITOR\GSM0001\{4d36e96e}\0001".into()),
            interface_id: Some(
                r"\\?\DISPLAY#GSM0001#5&39cc7119&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
                    .into(),
            ),
        }];

        let wmi_monitors = vec![wmi::WmiMonitor {
            instance_name: r"DISPLAY\NCP002D\5&2e0e194d&1&UID256_0".into(),
            friendly_name: None,
            brightness: 41,
        }];

        let mut edid = HashMap::new();
        edid.insert(
            wmi::normalize_instance_key(r"DISPLAY\GSM0001\5&39cc7119&0&UID4352_0"),
            "LG TV".into(),
        );

        let (monitors, bindings) = aggregate_displays(gdi_displays, wmi_monitors, Vec::new(), &edid);

        assert_eq!(monitors.len(), 2);
        assert_eq!(bindings.len(), 2);

        // Primary external display gets SoftwareGamma (not misbound to internal WMI panel)
        assert_eq!(monitors[0].name, "LG TV");
        assert_eq!(monitors[0].method, ControlMethod::SoftwareGamma);
        assert!(monitors[0].is_primary);

        // Internal laptop panel remains accessible as WMI
        assert_eq!(monitors[1].name, "Internal Display (NCP002D)");
        assert_eq!(monitors[1].method, ControlMethod::Wmi);
        assert_eq!(monitors[1].brightness, 41);
        assert!(!monitors[1].is_primary);
    }
}
