//! External monitor brightness control via Win32 DDC/CI (`dxva2` + `gdi32`).
//!
//! Uses an RAII guard around `PHYSICAL_MONITOR` handles so `DestroyPhysicalMonitors`
//! is always called on every exit path (no handle leaks).

use std::collections::HashSet;

use crate::types::BrightnessError;

/// Metadata for a DDC/CI-capable physical monitor attached to a GDI display device.
#[derive(Debug, Clone)]
pub struct DdcMonitor {
    /// GDI display device name (e.g., `\\.\DISPLAY1`).
    pub device_name: String,
    /// Index into the physical monitor array for this `HMONITOR`.
    pub physical_index: usize,
    /// Description reported by `PHYSICAL_MONITOR::szPhysicalMonitorDescription`.
    pub description: String,
    /// Raw hardware minimum brightness reported by DDC/CI.
    pub raw_min: u32,
    /// Raw hardware maximum brightness reported by DDC/CI.
    pub raw_max: u32,
    /// Normalized current brightness percentage (`0..=100`).
    pub brightness: u8,
}

/// Normalizes a raw DDC/CI brightness value within `[min, max]` to `0..=100`.
pub fn normalize_raw_to_percent(raw: u32, min: u32, max: u32) -> u8 {
    if max <= min {
        return 0;
    }
    let clamped = raw.clamp(min, max);
    let span = (max - min) as f64;
    let offset = (clamped - min) as f64;
    ((offset / span) * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Maps a `0..=100` percentage to a raw DDC/CI brightness value in `[min, max]`.
pub fn denormalize_percent_to_raw(percent: u8, min: u32, max: u32) -> u32 {
    if max <= min {
        return min;
    }
    let clamped = percent.min(100) as f64;
    let span = (max - min) as f64;
    let offset = (span * (clamped / 100.0)).round() as u32;
    (min.saturating_add(offset)).clamp(min, max)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::mem::size_of;
    use std::thread;
    use std::time::Duration;
    use windows::Win32::Devices::Display::{
        DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
        GetPhysicalMonitorsFromHMONITOR, SetMonitorBrightness, PHYSICAL_MONITOR,
    };
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };

    /// RAII guard that ensures `DestroyPhysicalMonitors` is always invoked.
    struct PhysicalMonitorsGuard {
        monitors: Vec<PHYSICAL_MONITOR>,
    }

    impl PhysicalMonitorsGuard {
        fn from_hmonitor(hmonitor: HMONITOR) -> Result<Self, BrightnessError> {
            let mut count: u32 = 0;
            // SAFETY: `hmonitor` is a valid monitor handle from `EnumDisplayMonitors`.
            unsafe {
                GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &mut count).map_err(|e| {
                    BrightnessError::Backend(format!(
                        "GetNumberOfPhysicalMonitorsFromHMONITOR failed: {e}"
                    ))
                })?;
            }

            if count == 0 {
                return Ok(Self {
                    monitors: Vec::new(),
                });
            }

            let mut monitors = vec![PHYSICAL_MONITOR::default(); count as usize];
            // SAFETY: `monitors` has exact length `count` returned above; `Drop` destroys them.
            unsafe {
                GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut monitors).map_err(|e| {
                    BrightnessError::Backend(format!(
                        "GetPhysicalMonitorsFromHMONITOR failed: {e}"
                    ))
                })?;
            }

            Ok(Self { monitors })
        }

        fn slice(&self) -> &[PHYSICAL_MONITOR] {
            &self.monitors
        }
    }

    impl Drop for PhysicalMonitorsGuard {
        fn drop(&mut self) {
            if !self.monitors.is_empty() {
                // SAFETY: All handles in `self.monitors` were obtained from
                // `GetPhysicalMonitorsFromHMONITOR` and have not been destroyed yet.
                let _ = unsafe { DestroyPhysicalMonitors(&self.monitors) };
            }
        }
    }

    struct EnumEntry {
        hmonitor: HMONITOR,
        device_name: String,
    }

    unsafe extern "system" fn enum_monitors_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let entries = &mut *(lparam.0 as *mut Vec<EnumEntry>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

        if GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>())
            .as_bool()
        {
            let device_name = utf16_null_terminated(&info.szDevice);
            entries.push(EnumEntry {
                hmonitor,
                device_name,
            });
        }

        BOOL(1)
    }

    fn utf16_null_terminated(slice: &[u16]) -> String {
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..len]).trim().to_string()
    }

    fn enumerate_hmonitors() -> Vec<EnumEntry> {
        let mut entries: Vec<EnumEntry> = Vec::new();
        let lparam = LPARAM((&mut entries as *mut Vec<EnumEntry>) as isize);
        // SAFETY: `entries` lives for the entire synchronous `EnumDisplayMonitors` call.
        let _ = unsafe { EnumDisplayMonitors(HDC::default(), None, Some(enum_monitors_proc), lparam) };
        entries
    }

    /// Probes connected Windows displays for DDC/CI brightness support, skipping any GDI
    /// `device_name` (lowercased) already handled by WMI to avoid unnecessary I2C timeouts.
    pub fn enumerate_ddcci_monitors(skip_devices_lower: &HashSet<String>) -> Vec<DdcMonitor> {
        let mut result = Vec::new();

        for entry in enumerate_hmonitors() {
            if !skip_devices_lower.is_empty()
                && skip_devices_lower.contains(&entry.device_name.to_ascii_lowercase())
            {
                continue;
            }
            let Ok(guard) = PhysicalMonitorsGuard::from_hmonitor(entry.hmonitor) else {
                continue;
            };

            for (idx, pm) in guard.slice().iter().enumerate() {
                let mut min: u32 = 0;
                let mut cur: u32 = 0;
                let mut max: u32 = 0;

                // SAFETY: `pm.hPhysicalMonitor` is owned by `guard` and valid here.
                let ok = unsafe {
                    GetMonitorBrightness(pm.hPhysicalMonitor, &mut min, &mut cur, &mut max)
                };

                if ok != 0 && max > min {
                    // Copy out of packed `PHYSICAL_MONITOR` to avoid creating an unaligned reference.
                    let raw_desc = pm.szPhysicalMonitorDescription;
                    let description = utf16_null_terminated(&raw_desc);
                    let brightness = normalize_raw_to_percent(cur, min, max);
                    result.push(DdcMonitor {
                        device_name: entry.device_name.clone(),
                        physical_index: idx,
                        description,
                        raw_min: min,
                        raw_max: max,
                        brightness,
                    });
                }
            }
        }

        result
    }

    /// Sets DDC/CI brightness (`0..=100`) for the monitor identified by `(device_name, physical_index)`.
    pub fn set_ddcci_brightness(
        device_name: &str,
        physical_index: usize,
        raw_min: u32,
        raw_max: u32,
        percent: u8,
    ) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }

        let target_entry = enumerate_hmonitors()
            .into_iter()
            .find(|e| e.device_name.eq_ignore_ascii_case(device_name))
            .ok_or_else(|| {
                BrightnessError::NotFound(format!("GDI display '{device_name}' not found"))
            })?;

        let guard = PhysicalMonitorsGuard::from_hmonitor(target_entry.hmonitor)?;
        let pm = guard.slice().get(physical_index).ok_or_else(|| {
            BrightnessError::NotFound(format!(
                "physical monitor index {physical_index} missing on '{device_name}'"
            ))
        })?;

        // Re-verify raw range if caller passed degenerate bounds; otherwise use cached bounds
        // to avoid an extra DDC/CI read roundtrip on every slider drag.
        let (min, max) = if raw_max > raw_min {
            (raw_min, raw_max)
        } else {
            let mut min = 0;
            let mut cur = 0;
            let mut max = 100;
            // SAFETY: `pm.hPhysicalMonitor` is valid while `guard` is alive.
            let ok = unsafe {
                GetMonitorBrightness(pm.hPhysicalMonitor, &mut min, &mut cur, &mut max)
            };
            if ok == 0 || max <= min {
                return Err(BrightnessError::Unsupported(format!(
                    "DDC/CI brightness range unavailable on '{device_name}'"
                )));
            }
            (min, max)
        };

        let raw_target = denormalize_percent_to_raw(percent, min, max);

        // SAFETY: `pm.hPhysicalMonitor` is valid while `guard` is alive.
        let mut ok = unsafe { SetMonitorBrightness(pm.hPhysicalMonitor, raw_target) };
        if ok == 0 {
            // Brief single retry for monitors that occasionally drop back-to-back I2C frames.
            thread::sleep(Duration::from_millis(15));
            // SAFETY: `pm.hPhysicalMonitor` remains valid while `guard` is alive.
            ok = unsafe { SetMonitorBrightness(pm.hPhysicalMonitor, raw_target) };
        }

        if ok == 0 {
            return Err(BrightnessError::Backend(format!(
                "SetMonitorBrightness failed for '{device_name}' (target raw={raw_target})"
            )));
        }

        Ok(percent)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn enumerate_ddcci_monitors(_skip_devices_lower: &HashSet<String>) -> Vec<DdcMonitor> {
        Vec::new()
    }

    pub fn set_ddcci_brightness(
        _device_name: &str,
        _physical_index: usize,
        _raw_min: u32,
        _raw_max: u32,
        percent: u8,
    ) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }
        Err(BrightnessError::Unsupported(
            "DDC/CI is only supported on Windows".into(),
        ))
    }
}

/// Enumerates all monitors supporting DDC/CI brightness control.
#[allow(dead_code, reason = "Public DDC/CI enumeration entry point retained alongside enumerate_monitors_excluding")]
pub fn enumerate_monitors() -> Vec<DdcMonitor> {
    platform::enumerate_ddcci_monitors(&HashSet::new())
}

/// Enumerates monitors supporting DDC/CI brightness control, excluding GDI device names
/// (ASCII-lowercased) that are already bound to another hardware backend such as WMI.
pub fn enumerate_monitors_excluding(skip_devices_lower: &HashSet<String>) -> Vec<DdcMonitor> {
    platform::enumerate_ddcci_monitors(skip_devices_lower)
}

/// Sets brightness (`0..=100`) on a DDC/CI monitor.
pub fn set_brightness(
    device_name: &str,
    physical_index: usize,
    raw_min: u32,
    raw_max: u32,
    percent: u8,
) -> Result<u8, BrightnessError> {
    platform::set_ddcci_brightness(device_name, physical_index, raw_min, raw_max, percent)
}
