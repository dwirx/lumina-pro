//! Software gamma ramp brightness fallback using Win32 GDI (`CreateDCW` +
//! `GetDeviceGammaRamp` / `SetDeviceGammaRamp`).
//!
//! Uses a safe minimum luminance floor (`MIN_GAMMA_SCALE`) so slider 0% dims
//! the screen noticeably without ever turning it completely black.

use crate::types::BrightnessError;

/// Minimum LUT signal multiplier at 0% brightness (`0.50`, corresponding to ~22%
/// physical sRGB luminance at gamma 2.2).
///
/// Windows GDI (`SetDeviceGammaRamp`) enforces a kernel safety check rejecting ramps
/// whose entries deviate by more than `0x8000` (32768) from the linear identity
/// (`ramp[255] < 32512`). Using `0.50` (`ramp[255] = 32768`) guarantees smooth
/// operation across the full `0..=100%` slider range on stock Windows 10/11 without
/// requiring registry hacks, while preventing the user from ever blacking out the screen.
pub const MIN_GAMMA_SCALE: f64 = 0.50;

/// Number of entries per RGB channel in a Windows GDI gamma ramp.
pub const GAMMA_RAMP_ENTRIES: usize = 256;

/// Windows GDI gamma ramp layout: 3 channels (Red, Green, Blue) x 256 `u16` entries.
#[repr(C)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GammaRamp {
    pub red: [u16; GAMMA_RAMP_ENTRIES],
    pub green: [u16; GAMMA_RAMP_ENTRIES],
    pub blue: [u16; GAMMA_RAMP_ENTRIES],
}

/// Converts a brightness percentage (`0..=100`) to a safe gamma luminance scale
/// in `[MIN_GAMMA_SCALE, 1.0]`.
pub fn percent_to_scale(percent: u8) -> f64 {
    let clamped = percent.min(100) as f64;
    MIN_GAMMA_SCALE + (1.0 - MIN_GAMMA_SCALE) * (clamped / 100.0)
}

/// Builds a linear GDI gamma ramp for the given brightness percentage (`0..=100`).
///
/// - At `100%`, produces the exact linear identity ramp (`i * 257`, spanning `0..=65535`).
/// - At `0%`, scales linearly by `MIN_GAMMA_SCALE` (15% floor) so the display stays readable.
/// - Strictly monotonically non-decreasing across all 256 entries.
pub fn build_gamma_ramp(percent: u8) -> GammaRamp {
    let clamped = percent.min(100);
    let scale = percent_to_scale(clamped);
    let mut channel = [0u16; GAMMA_RAMP_ENTRIES];

    for (i, slot) in channel.iter_mut().enumerate() {
        if clamped == 100 {
            // Exact identity mapping across full 16-bit range (0..=65535).
            *slot = (i as u32 * 257) as u16;
        } else {
            let scaled = ((i as f64) * 257.0 * scale).round().clamp(0.0, 65535.0);
            *slot = scaled as u16;
        }
    }

    GammaRamp {
        red: channel,
        green: channel,
        blue: channel,
    }
}

/// Builds the linear identity gamma ramp (100% brightness).
pub fn identity_gamma_ramp() -> GammaRamp {
    build_gamma_ramp(100)
}

/// Estimates a `0..=100` brightness percentage from an existing GDI gamma ramp.
///
/// Accounts for both `i * 256` (Windows default identity max `65280`) and
/// `i * 257` (full 16-bit identity max `65535`) so unmodified displays report `100%`
/// and every value produced by `build_gamma_ramp(p)` round-trips to `p` with zero drift.
pub fn estimate_percent_from_ramp(ramp: &GammaRamp) -> u8 {
    // Windows default unmodified linear ramp ends at 255 * 256 = 65280, while
    // `build_gamma_ramp(100)` ends at 255 * 257 = 65535. Treat >= 65280 on all
    // channels as full 100% brightness.
    if ramp.red[255] >= 65280 && ramp.green[255] >= 65280 && ramp.blue[255] >= 65280 {
        return 100;
    }

    let avg_top =
        (ramp.red[255] as f64 + ramp.green[255] as f64 + ramp.blue[255] as f64) / 3.0;
    let scale = (avg_top / 65535.0).clamp(MIN_GAMMA_SCALE, 1.0);
    let normalized = (scale - MIN_GAMMA_SCALE) / (1.0 - MIN_GAMMA_SCALE);
    (normalized * 100.0).round().clamp(0.0, 100.0) as u8
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC};
    use windows::Win32::UI::ColorSystem::{GetDeviceGammaRamp, SetDeviceGammaRamp};

    /// RAII guard for a Win32 GDI device context (`HDC`) created via `CreateDCW`.
    struct DcGuard(HDC);

    impl DcGuard {
        fn open(device_name: &str) -> Result<Self, BrightnessError> {
            let driver = HSTRING::from("DISPLAY");
            let device = HSTRING::from(device_name);
            // SAFETY: `driver` and `device` are valid null-terminated UTF-16 strings
            // for the duration of the call; `DeleteDC` is called in `Drop`.
            let hdc = unsafe {
                CreateDCW(
                    PCWSTR(driver.as_ptr()),
                    PCWSTR(device.as_ptr()),
                    PCWSTR::null(),
                    None,
                )
            };
            if hdc.is_invalid() {
                return Err(BrightnessError::Backend(format!(
                    "CreateDCW failed for display '{device_name}'"
                )));
            }
            Ok(Self(hdc))
        }

        fn hdc(&self) -> HDC {
            self.0
        }
    }

    impl Drop for DcGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was created by `CreateDCW` and is owned exclusively by this guard.
                let _ = unsafe { DeleteDC(self.0) };
            }
        }
    }

    pub fn read_gamma_brightness(device_name: &str) -> Result<u8, BrightnessError> {
        let dc = DcGuard::open(device_name)?;
        let mut ramp = GammaRamp {
            red: [0; GAMMA_RAMP_ENTRIES],
            green: [0; GAMMA_RAMP_ENTRIES],
            blue: [0; GAMMA_RAMP_ENTRIES],
        };

        // SAFETY: `ramp` is a `#[repr(C)]` struct of 3x256 `u16` values as required by GDI.
        let ok = unsafe { GetDeviceGammaRamp(dc.hdc(), (&mut ramp as *mut GammaRamp).cast::<c_void>()) };
        if !ok.as_bool() {
            return Err(BrightnessError::Unsupported(format!(
                "GetDeviceGammaRamp failed for '{device_name}'"
            )));
        }

        Ok(estimate_percent_from_ramp(&ramp))
    }

    pub fn write_gamma_brightness(device_name: &str, percent: u8) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }

        let dc = DcGuard::open(device_name)?;
        let ramp = build_gamma_ramp(percent);

        // SAFETY: `ramp` is a valid `#[repr(C)]` 3x256 `u16` array.
        let ok = unsafe { SetDeviceGammaRamp(dc.hdc(), (&ramp as *const GammaRamp).cast::<c_void>()) };
        if !ok.as_bool() {
            return Err(BrightnessError::Backend(format!(
                "SetDeviceGammaRamp failed for '{device_name}'"
            )));
        }

        Ok(percent)
    }

    pub fn reset_gamma_ramp(device_name: &str) -> Result<(), BrightnessError> {
        let dc = DcGuard::open(device_name)?;
        let ramp = identity_gamma_ramp();

        // SAFETY: `ramp` is a valid `#[repr(C)]` 3x256 `u16` array.
        let ok = unsafe { SetDeviceGammaRamp(dc.hdc(), (&ramp as *const GammaRamp).cast::<c_void>()) };
        if !ok.as_bool() {
            return Err(BrightnessError::Backend(format!(
                "SetDeviceGammaRamp (reset) failed for '{device_name}'"
            )));
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn read_gamma_brightness(_device_name: &str) -> Result<u8, BrightnessError> {
        Err(BrightnessError::Unsupported(
            "Software gamma is only supported on Windows".into(),
        ))
    }

    pub fn write_gamma_brightness(_device_name: &str, percent: u8) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }
        Err(BrightnessError::Unsupported(
            "Software gamma is only supported on Windows".into(),
        ))
    }

    pub fn reset_gamma_ramp(_device_name: &str) -> Result<(), BrightnessError> {
        Err(BrightnessError::Unsupported(
            "Software gamma is only supported on Windows".into(),
        ))
    }
}

/// Reads the current brightness percentage inferred from a display's GDI gamma ramp.
pub fn get_brightness(device_name: &str) -> Result<u8, BrightnessError> {
    platform::read_gamma_brightness(device_name)
}

/// Applies a software gamma ramp corresponding to `percent` (`0..=100`) on `device_name`.
pub fn set_brightness(device_name: &str, percent: u8) -> Result<u8, BrightnessError> {
    platform::write_gamma_brightness(device_name, percent)
}

/// Restores the linear identity gamma ramp (100% brightness) on `device_name`.
pub fn reset_gamma_ramp(device_name: &str) -> Result<(), BrightnessError> {
    platform::reset_gamma_ramp(device_name)
}
