//! Windows system master volume & mute control via Windows Core Audio API
//! (`IMMDeviceEnumerator` -> `GetDefaultAudioEndpoint(eRender, eConsole)` ->
//! `IAudioEndpointVolume` + `IPropertyStore` `PKEY_Device_FriendlyName`).
//!
//! Resolves the current default audio output endpoint dynamically on every operation
//! so switching output devices (e.g. Speakers <-> Headphones <-> HDMI TV) works
//! seamlessly with zero stale COM pointers.

use crate::types::{AudioError, AudioInfo};

/// Converts a volume percentage (`0..=100`) to a Core Audio scalar in `[0.0, 1.0]`.
pub fn percent_to_scalar(percent: u8) -> f32 {
    (percent.min(100) as f32) / 100.0
}

/// Converts a Core Audio volume scalar (`0.0..=1.0`) to a rounded percentage (`0..=100`).
///
/// Uses nearest-integer rounding (never truncation) so `scalar_to_percent(percent_to_scalar(x)) == x`
/// for every `x` in `0..=100` with zero off-by-one drift.
pub fn scalar_to_percent(scalar: f32) -> u8 {
    if !scalar.is_finite() {
        return 0;
    }
    (scalar.clamp(0.0, 1.0) * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Applies a signed volume delta to `current` (`0..=100`), clamping the result to `0..=100`.
pub fn apply_delta(current: u8, delta: i16) -> u8 {
    (current as i16).saturating_add(delta).clamp(0, 100) as u8
}

/// Manages Windows master system audio volume and mute state for the active default
/// output endpoint.
///
/// `AudioManager` holds only plain Rust state (`Option<AudioInfo>`), so it is `Send`
/// and can be moved freely onto a dedicated background worker thread alongside
/// `BrightnessManager`.
#[derive(Debug)]
pub struct AudioManager {
    current: Option<AudioInfo>,
}

impl Default for AudioManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioManager {
    /// Creates a new `AudioManager` and probes the active Windows audio output device.
    pub fn new() -> Self {
        let mut manager = Self { current: None };
        let _ = manager.refresh();
        manager
    }

    /// Queries the current default audio render endpoint for its friendly name, volume, and mute state.
    pub fn refresh(&mut self) -> Result<AudioInfo, AudioError> {
        match platform::read_audio_info() {
            Ok(info) => {
                self.current = Some(info.clone());
                Ok(info)
            }
            Err(AudioError::NoDevice) => {
                self.current = None;
                Err(AudioError::NoDevice)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns the last known audio device state, if an output device was detected.
    pub fn info(&self) -> Option<&AudioInfo> {
        self.current.as_ref()
    }

    /// Sets master system volume (`0..=100`) on the active default audio output device.
    pub fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError> {
        if percent > 100 {
            return Err(AudioError::InvalidValue(percent));
        }
        match platform::write_volume(percent) {
            Ok(info) => {
                self.current = Some(info.clone());
                Ok(info)
            }
            Err(AudioError::NoDevice) => {
                self.current = None;
                Err(AudioError::NoDevice)
            }
            Err(err) => Err(err),
        }
    }

    /// Adjusts master system volume by a signed `delta`, reading the live volume first so
    /// external adjustments (e.g. taskbar or Fn keys) are respected.
    pub fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError> {
        let live = self.refresh()?;
        let target = apply_delta(live.volume, delta);
        self.set_volume(target)
    }

    /// Sets the mute state on the active default audio output device.
    pub fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError> {
        match platform::write_muted(muted) {
            Ok(info) => {
                self.current = Some(info.clone());
                Ok(info)
            }
            Err(AudioError::NoDevice) => {
                self.current = None;
                Err(AudioError::NoDevice)
            }
            Err(err) => Err(err),
        }
    }

    /// Toggles the mute state on the active default audio output device based on its live state.
    pub fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError> {
        let live = self.refresh()?;
        self.set_muted(!live.muted)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows::core::HRESULT;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{
        BOOL, ERROR_NOT_FOUND, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_E_DEVICE_INVALIDATED,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
        STGM_READ,
    };

    const FALLBACK_DEVICE_NAME: &str = "Default Audio Device";

    /// RAII COM initializer compatible with both MTA (`COINIT_MULTITHREADED`, shared with WMI)
    /// and STA (`RPC_E_CHANGED_MODE`, e.g. GUI threads). Calls `CoUninitialize` only if this
    /// guard actually initialized COM on the current thread.
    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Result<Self, AudioError> {
            // SAFETY: Thread-local COM initialization.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(AudioError::Backend(format!(
                    "CoInitializeEx failed with HRESULT 0x{:08X}",
                    hr.0 as u32
                )))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Matches a successful `CoInitializeEx` on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn is_no_device_hresult(code: HRESULT) -> bool {
        code == HRESULT::from_win32(ERROR_NOT_FOUND.0) || code == AUDCLNT_E_DEVICE_INVALIDATED
    }

    fn default_endpoint() -> Result<(ComGuard, IMMDevice, IAudioEndpointVolume), AudioError> {
        let com = ComGuard::init()?;

        // SAFETY: COM is initialized on this thread by `com`.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| {
                AudioError::Backend(format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))
            })?;

        // SAFETY: `enumerator` is a valid COM pointer.
        let device: IMMDevice = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| {
                if is_no_device_hresult(e.code()) {
                    AudioError::NoDevice
                } else {
                    AudioError::Backend(format!("GetDefaultAudioEndpoint failed: {e}"))
                }
            })?;

        // SAFETY: `device` is a valid `IMMDevice`.
        let volume: IAudioEndpointVolume =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| {
                if is_no_device_hresult(e.code()) {
                    AudioError::NoDevice
                } else {
                    AudioError::Backend(format!(
                        "IMMDevice::Activate(IAudioEndpointVolume) failed: {e}"
                    ))
                }
            })?;

        Ok((com, device, volume))
    }

    fn read_friendly_name(device: &IMMDevice) -> String {
        // SAFETY: Opening read-only property store on a valid `IMMDevice`.
        let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
            return FALLBACK_DEVICE_NAME.to_string();
        };

        // SAFETY: `windows_core::PROPVARIANT` automatically calls `PropVariantClear` on `Drop`.
        let Ok(prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
            return FALLBACK_DEVICE_NAME.to_string();
        };

        let name = prop.to_string();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            FALLBACK_DEVICE_NAME.to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn snapshot(device: &IMMDevice, endpoint: &IAudioEndpointVolume) -> Result<AudioInfo, AudioError> {
        let device_name = read_friendly_name(device);

        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume`.
        let scalar = unsafe { endpoint.GetMasterVolumeLevelScalar() }.map_err(|e| {
            if is_no_device_hresult(e.code()) {
                AudioError::NoDevice
            } else {
                AudioError::Backend(format!("GetMasterVolumeLevelScalar failed: {e}"))
            }
        })?;

        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume`.
        let muted = unsafe { endpoint.GetMute() }
            .map_err(|e| {
                if is_no_device_hresult(e.code()) {
                    AudioError::NoDevice
                } else {
                    AudioError::Backend(format!("GetMute failed: {e}"))
                }
            })?
            .as_bool();

        Ok(AudioInfo {
            device_name,
            volume: scalar_to_percent(scalar),
            muted,
        })
    }

    pub fn read_audio_info() -> Result<AudioInfo, AudioError> {
        let (_com, device, endpoint) = default_endpoint()?;
        snapshot(&device, &endpoint)
    }

    pub fn write_volume(percent: u8) -> Result<AudioInfo, AudioError> {
        let (_com, device, endpoint) = default_endpoint()?;
        let scalar = percent_to_scalar(percent);

        // SAFETY: `endpoint` is valid; null event context GUID is permitted by Core Audio API.
        unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) }.map_err(|e| {
            if is_no_device_hresult(e.code()) {
                AudioError::NoDevice
            } else {
                AudioError::Backend(format!("SetMasterVolumeLevelScalar failed: {e}"))
            }
        })?;

        snapshot(&device, &endpoint)
    }

    pub fn write_muted(muted: bool) -> Result<AudioInfo, AudioError> {
        let (_com, device, endpoint) = default_endpoint()?;

        // SAFETY: `endpoint` is valid; null event context GUID is permitted by Core Audio API.
        unsafe { endpoint.SetMute(BOOL::from(muted), std::ptr::null()) }.map_err(|e| {
            if is_no_device_hresult(e.code()) {
                AudioError::NoDevice
            } else {
                AudioError::Backend(format!("SetMute failed: {e}"))
            }
        })?;

        snapshot(&device, &endpoint)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn read_audio_info() -> Result<AudioInfo, AudioError> {
        Err(AudioError::NoDevice)
    }

    pub fn write_volume(_percent: u8) -> Result<AudioInfo, AudioError> {
        Err(AudioError::NoDevice)
    }

    pub fn write_muted(_muted: bool) -> Result<AudioInfo, AudioError> {
        Err(AudioError::NoDevice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn audio_manager_is_send() {
        assert_send::<AudioManager>();
    }

    #[test]
    fn scalar_percent_round_trip_has_zero_drift() {
        for p in 0u8..=100 {
            let scalar = percent_to_scalar(p);
            assert!(
                (0.0..=1.0).contains(&scalar),
                "scalar out of bounds for {p}%: {scalar}"
            );
            let back = scalar_to_percent(scalar);
            assert_eq!(back, p, "round-trip drift for {p}% (scalar={scalar})");
        }
    }

    #[test]
    fn scalar_to_percent_clamps_invalid_and_edge_floats() {
        assert_eq!(scalar_to_percent(-0.5), 0);
        assert_eq!(scalar_to_percent(0.0), 0);
        assert_eq!(scalar_to_percent(0.29999998), 30);
        assert_eq!(scalar_to_percent(0.504), 50);
        assert_eq!(scalar_to_percent(0.505), 51);
        assert_eq!(scalar_to_percent(1.0), 100);
        assert_eq!(scalar_to_percent(1.5), 100);
        assert_eq!(scalar_to_percent(f32::NAN), 0);
        assert_eq!(scalar_to_percent(f32::INFINITY), 0);
        assert_eq!(scalar_to_percent(f32::NEG_INFINITY), 0);

        assert_eq!(percent_to_scalar(150), 1.0);
    }

    #[test]
    fn volume_delta_clamps_to_valid_range() {
        assert_eq!(apply_delta(50, 5), 55);
        assert_eq!(apply_delta(50, -5), 45);
        assert_eq!(apply_delta(98, 10), 100);
        assert_eq!(apply_delta(3, -10), 0);
        assert_eq!(apply_delta(0, i16::MIN), 0);
        assert_eq!(apply_delta(100, i16::MAX), 100);
    }

    #[test]
    fn set_volume_rejects_values_above_100() {
        let mut manager = AudioManager { current: None };
        assert_eq!(manager.set_volume(101), Err(AudioError::InvalidValue(101)));
        assert_eq!(manager.set_volume(255), Err(AudioError::InvalidValue(255)));
    }
}
