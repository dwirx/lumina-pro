//! Internal/integrated display brightness control via Windows WMI (`root\WMI`).
//!
//! Uses `WmiMonitorBrightness` (read) and `WmiMonitorBrightnessMethods::WmiSetBrightness`
//! (write) over COM (`IWbemLocator` / `IWbemServices`), plus best-effort `WmiMonitorID`
//! friendly name lookup. Handles `RPC_E_CHANGED_MODE` and `RPC_E_TOO_LATE` cleanly
//! with RAII COM cleanup.

use std::collections::HashMap;

use crate::types::BrightnessError;

/// A laptop/integrated display discovered via `root\WMI` (`WmiMonitorBrightness`).
#[derive(Debug, Clone)]
pub struct WmiMonitor {
    /// Raw WMI `InstanceName` (e.g., `DISPLAY\AUO21ED\4&2d7a4f21&0&UID265988_0`).
    pub instance_name: String,
    /// Optional human-friendly EDID name from `WmiMonitorID`.
    pub friendly_name: Option<String>,
    /// Current brightness percentage (`0..=100`).
    pub brightness: u8,
}

/// Normalizes a WMI `InstanceName` or GDI device interface ID into a comparable key
/// so integrated displays can be matched cleanly without double-listing.
///
/// Examples:
/// - `DISPLAY\AUO21ED\4&2d7a4f21&0&UID265988_0` -> `display\auo21ed\4&2d7a4f21&0&uid265988`
/// - `\\?\DISPLAY#AUO21ED#4&2d7a4f21&0&UID265988#{e6f07b5f-...}` -> `display\auo21ed\4&2d7a4f21&0&uid265988`
pub fn normalize_instance_key(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_string();
    }
    if let Some(idx) = s.find("#{") {
        s.truncate(idx);
    }
    s = s.replace('#', "\\");
    // WMI appends an instance suffix like `_0` or `_1`.
    if let Some(pos) = s.rfind('_') {
        if s[pos + 1..].chars().all(|c| c.is_ascii_digit()) && !s[pos + 1..].is_empty() {
            s.truncate(pos);
        }
    }
    s
}

/// Extracts the PNP monitor vendor/product token (second segment), e.g. `auo21ed`
/// from `DISPLAY\AUO21ED\...` or `MONITOR\AUO21ED\{...}`.
pub fn extract_pnp_model_token(raw: &str) -> Option<String> {
    let normalized = raw.trim().trim_start_matches(r"\\?\").replace('#', "\\");
    let mut parts = normalized.split('\\').filter(|p| !p.is_empty());
    let _prefix = parts.next()?;
    let model = parts.next()?;
    if model.is_empty() {
        None
    } else {
        Some(model.to_ascii_lowercase())
    }
}

/// Escapes a WMI `InstanceName` for use inside a WMI object path string literal.
pub fn escape_wmi_path_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Validates and computes a bounded 1D `SAFEARRAY` element count without signed `i32` overflow.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Used by Windows WMI EDID SAFEARRAY decoding and cross-platform unit tests")
)]
fn safe_array_len(lbound: i32, ubound: i32) -> Option<usize> {
    const MAX_EDID_ELEMENTS: i64 = 4096;
    if ubound < lbound {
        return None;
    }
    let len = i64::from(ubound) - i64::from(lbound) + 1;
    (1..=MAX_EDID_ELEMENTS).contains(&len).then_some(len as usize)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use windows::core::{BSTR, HSTRING, VARIANT};
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, RPC_E_TOO_LATE, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
        RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE, SAFEARRAY,
    };
    use windows::Win32::System::Ole::{
        SafeArrayAccessData, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
    };
    use windows::Win32::System::Variant::{VT_ARRAY, VT_I2, VT_I4, VT_UI1, VT_UI2, VT_UI4};
    use windows::Win32::System::Wmi::{
        IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
        WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE,
    };

    /// Standard Win32 `rpcdce.h` authentication constants for `CoSetProxyBlanket`.
    const RPC_C_AUTHN_WINNT: u32 = 10;
    const RPC_C_AUTHZ_NONE: u32 = 0;

    /// RAII COM initializer that handles `RPC_E_CHANGED_MODE` gracefully and only
    /// calls `CoUninitialize` if this guard actually initialized COM on the thread.
    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Result<Self, BrightnessError> {
            // SAFETY: Thread-local COM initialization.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                // Thread already initialized COM in STA (e.g. GUI thread). WMI works in STA too;
                // do not uninitialize COM on drop.
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(BrightnessError::Backend(format!(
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

    fn connect_root_wmi() -> Result<(ComGuard, IWbemServices), BrightnessError> {
        use std::sync::OnceLock;

        let com = ComGuard::init()?;

        // Initialize process-wide COM security once; `RPC_E_TOO_LATE` is normal if already set.
        static COM_SECURITY: OnceLock<Result<(), String>> = OnceLock::new();
        let sec_res = COM_SECURITY.get_or_init(|| {
            // SAFETY: Standard WMI COM security setup with default credentials.
            match unsafe {
                CoInitializeSecurity(
                    None,
                    -1,
                    None,
                    None,
                    RPC_C_AUTHN_LEVEL_DEFAULT,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                    None,
                )
            } {
                Ok(()) => Ok(()),
                Err(err) if err.code() == RPC_E_TOO_LATE => Ok(()),
                Err(err) => Err(format!("CoInitializeSecurity failed: {err}")),
            }
        });
        if let Err(msg) = sec_res {
            return Err(BrightnessError::Backend(msg.clone()));
        }

        // SAFETY: COM is initialized by `com`.
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.map_err(|e| {
                BrightnessError::Backend(format!("CoCreateInstance(WbemLocator) failed: {e}"))
            })?;

        let namespace = BSTR::from(r"ROOT\WMI");
        // SAFETY: `locator` is valid and `namespace` is a valid BSTR.
        let services: IWbemServices = unsafe {
            locator.ConnectServer(
                &namespace,
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
        }
        .map_err(|e| BrightnessError::Unsupported(format!("ConnectServer(ROOT\\WMI) failed: {e}")))?;

        // SAFETY: Sets impersonation blanket on the `IWbemServices` proxy.
        unsafe {
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                None,
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
        }
        .map_err(|e| BrightnessError::Backend(format!("CoSetProxyBlanket failed: {e}")))?;

        Ok((com, services))
    }

    fn get_string_prop(obj: &IWbemClassObject, name: &str) -> Option<String> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object; `VARIANT` cleans itself on drop.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };
        BSTR::try_from(&val).ok().map(|b| b.to_string())
    }

    fn get_u8_prop(obj: &IWbemClassObject, name: &str) -> Option<u8> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };

        // SAFETY: Union field reads are guarded by the exact `vt` discriminant.
        unsafe {
            let raw = val.as_raw();
            let vt = raw.Anonymous.Anonymous.vt;
            if vt == VT_UI1.0 {
                return Some(raw.Anonymous.Anonymous.Anonymous.bVal);
            }
            if vt == VT_UI2.0 {
                return u8::try_from(raw.Anonymous.Anonymous.Anonymous.uiVal).ok();
            }
            if vt == VT_I2.0 {
                return u8::try_from(raw.Anonymous.Anonymous.Anonymous.iVal).ok();
            }
            if vt == VT_UI4.0 {
                return u8::try_from(raw.Anonymous.Anonymous.Anonymous.ulVal).ok();
            }
            if vt == VT_I4.0 {
                return u8::try_from(raw.Anonymous.Anonymous.Anonymous.lVal).ok();
            }
        }

        if let Ok(v) = u32::try_from(&val) {
            return u8::try_from(v).ok();
        }
        if let Ok(v) = i32::try_from(&val) {
            return u8::try_from(v).ok();
        }
        None
    }

    fn get_bool_prop(obj: &IWbemClassObject, name: &str) -> Option<bool> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };
        bool::try_from(&val).ok()
    }

    /// Reads `WmiMonitorID.UserFriendlyName` (a SAFEARRAY of `u16`/`i32` code points)
    /// into a trimmed Rust `String`.
    fn get_edid_name_prop(obj: &IWbemClassObject, name: &str) -> Option<String> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };

        // Inspect raw VARIANT SAFEARRAY safely.
        // SAFETY: Reading union fields guarded by `vt` check; `val` owns the SAFEARRAY.
        unsafe {
            let raw = val.as_raw();
            let vt = raw.Anonymous.Anonymous.vt;
            if (vt & VT_ARRAY.0) == 0 {
                return None;
            }
            let elem_vt = vt & !VT_ARRAY.0;
            let raw_psa = raw.Anonymous.Anonymous.Anonymous.parray;
            if raw_psa.is_null() {
                return None;
            }
            // Both `windows_core::imp::bindings::SAFEARRAY` and `Win32::System::Com::SAFEARRAY`
            // represent the identical Win32 `SAFEARRAY` ABI struct.
            let psa = raw_psa.cast::<SAFEARRAY>().cast_const();

            let lbound = SafeArrayGetLBound(psa, 1).ok()?;
            let ubound = SafeArrayGetUBound(psa, 1).ok()?;
            let len = safe_array_len(lbound, ubound)?;

            let mut data_ptr: *mut c_void = std::ptr::null_mut();
            SafeArrayAccessData(psa, &mut data_ptr).ok()?;

            let decoded = if !data_ptr.is_null() {
                if elem_vt == VT_I4.0 {
                    let slice = std::slice::from_raw_parts(data_ptr.cast::<i32>(), len);
                    let u16s: Vec<u16> = slice
                        .iter()
                        .take_while(|&&c| c > 0)
                        .filter_map(|&c| u16::try_from(c).ok())
                        .collect();
                    String::from_utf16_lossy(&u16s).trim().to_string()
                } else if elem_vt == VT_UI2.0 {
                    let slice = std::slice::from_raw_parts(data_ptr.cast::<u16>(), len);
                    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                    String::from_utf16_lossy(&slice[..end]).trim().to_string()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };

            let _ = SafeArrayUnaccessData(psa);

            if decoded.is_empty() {
                None
            } else {
                Some(decoded)
            }
        }
    }

    fn query_friendly_names_with_services(services: &IWbemServices) -> HashMap<String, String> {
        let mut map = HashMap::new();
        // SAFETY: `services` is a connected `IWbemServices` proxy and WQL strings are valid BSTRs.
        let enumerator = unsafe {
            services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT InstanceName, UserFriendlyName, Active FROM WmiMonitorID"),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        };

        let Ok(enumerator) = enumerator else {
            return map;
        };

        loop {
            let mut objects: [Option<IWbemClassObject>; 1] = [None];
            let mut returned: u32 = 0;
            // SAFETY: `objects` has capacity 1 and `returned` is valid.
            let hr = unsafe { enumerator.Next(5000, &mut objects, &mut returned) };
            if hr.is_err() || returned == 0 {
                break;
            }
            if let Some(obj) = objects[0].take() {
                if get_bool_prop(&obj, "Active") == Some(false) {
                    continue;
                }
                if let (Some(inst), Some(name)) = (
                    get_string_prop(&obj, "InstanceName"),
                    get_edid_name_prop(&obj, "UserFriendlyName"),
                ) {
                    map.insert(normalize_instance_key(&inst), name);
                }
            }
        }

        map
    }

    /// Queries `WmiMonitorID` in `root\WMI` for EDID user-friendly monitor names,
    /// keyed by `normalize_instance_key(InstanceName)`.
    pub fn query_edid_friendly_names() -> HashMap<String, String> {
        let Ok((_com, services)) = connect_root_wmi() else {
            return HashMap::new();
        };
        query_friendly_names_with_services(&services)
    }

    /// Enumerates active WMI brightness-capable displays from `WmiMonitorBrightness`.
    /// When `cached_edid` is `Some`, reuses those friendly names without re-querying `WmiMonitorID`.
    pub fn enumerate_wmi_monitors_with_edid(
        cached_edid: Option<&HashMap<String, String>>,
    ) -> (Vec<WmiMonitor>, Option<HashMap<String, String>>) {
        let Ok((_com, services)) = connect_root_wmi() else {
            return (Vec::new(), None);
        };

        let fresh_edid = if cached_edid.is_none() {
            Some(query_friendly_names_with_services(&services))
        } else {
            None
        };
        let names_ref = cached_edid.or(fresh_edid.as_ref());
        let mut monitors = Vec::new();

        // SAFETY: `services` is a connected `IWbemServices` proxy and WQL strings are valid BSTRs.
        let enumerator = unsafe {
            services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(
                    "SELECT InstanceName, CurrentBrightness, Active FROM WmiMonitorBrightness",
                ),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        };

        let Ok(enumerator) = enumerator else {
            return (monitors, fresh_edid);
        };

        loop {
            let mut objects: [Option<IWbemClassObject>; 1] = [None];
            let mut returned: u32 = 0;
            // SAFETY: `objects` has capacity 1 and `returned` is valid.
            let hr = unsafe { enumerator.Next(5000, &mut objects, &mut returned) };
            if hr.is_err() || returned == 0 {
                break;
            }
            if let Some(obj) = objects[0].take() {
                if get_bool_prop(&obj, "Active") == Some(false) {
                    continue;
                }
                let Some(instance_name) = get_string_prop(&obj, "InstanceName") else {
                    continue;
                };
                let brightness = get_u8_prop(&obj, "CurrentBrightness")
                    .unwrap_or(100)
                    .min(100);
                let key = normalize_instance_key(&instance_name);
                let friendly_name = names_ref.and_then(|map| map.get(&key).cloned());

                monitors.push(WmiMonitor {
                    instance_name,
                    friendly_name,
                    brightness,
                });
            }
        }

        (monitors, fresh_edid)
    }

    /// Enumerates active WMI brightness-capable displays from `WmiMonitorBrightness`.
    pub fn enumerate_wmi_monitors() -> (Vec<WmiMonitor>, HashMap<String, String>) {
        let (monitors, edid) = enumerate_wmi_monitors_with_edid(None);
        (monitors, edid.unwrap_or_default())
    }

    /// Sets brightness (`0..=100`) on a WMI display using
    /// `WmiMonitorBrightnessMethods::WmiSetBrightness(Timeout=0, Brightness=percent)`.
    pub fn set_wmi_brightness(instance_name: &str, percent: u8) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }

        let (_com, services) = connect_root_wmi()?;

        let mut class_obj: Option<IWbemClassObject> = None;
        // SAFETY: `services` is a valid WMI proxy.
        unsafe {
            services.GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut class_obj),
                None,
            )
        }
        .map_err(|e| {
            BrightnessError::Unsupported(format!(
                "GetObject(WmiMonitorBrightnessMethods) failed: {e}"
            ))
        })?;

        let class_obj = class_obj.ok_or_else(|| {
            BrightnessError::Unsupported("WmiMonitorBrightnessMethods class unavailable".into())
        })?;

        let mut in_params_def: Option<IWbemClassObject> = None;
        // SAFETY: `class_obj` is valid; out-params pointer is null because we don't need it.
        unsafe {
            class_obj.GetMethod(
                &HSTRING::from("WmiSetBrightness"),
                0,
                &mut in_params_def,
                std::ptr::null_mut(),
            )
        }
        .map_err(|e| {
            BrightnessError::Backend(format!("GetMethod(WmiSetBrightness) failed: {e}"))
        })?;

        let in_params_def = in_params_def.ok_or_else(|| {
            BrightnessError::Backend("WmiSetBrightness input parameters definition missing".into())
        })?;

        // SAFETY: `in_params_def` is valid.
        let in_params = unsafe { in_params_def.SpawnInstance(0) }.map_err(|e| {
            BrightnessError::Backend(format!("SpawnInstance(WmiSetBrightness) failed: {e}"))
        })?;

        // WMI COM `IWbemClassObject::Put` expects OLE Automation `VT_I4` (`i32`) for `CIM_UINT32`
        // (`Timeout`) and `VT_UI1` (`u8`) for `CIM_UINT8` (`Brightness`).
        let timeout_var = VARIANT::from(0i32);
        let brightness_var = VARIANT::from(percent);

        // SAFETY: Setting standard WMI method parameters (`Timeout: uint32`, `Brightness: uint8`).
        unsafe {
            in_params
                .Put(&HSTRING::from("Timeout"), 0, &timeout_var, 0)
                .map_err(|e| BrightnessError::Backend(format!("Put(Timeout) failed: {e}")))?;
            in_params
                .Put(&HSTRING::from("Brightness"), 0, &brightness_var, 0)
                .map_err(|e| BrightnessError::Backend(format!("Put(Brightness) failed: {e}")))?;
        }

        let escaped = escape_wmi_path_value(instance_name);
        let object_path = format!("WmiMonitorBrightnessMethods.InstanceName=\"{escaped}\"");

        // SAFETY: Executing `WmiSetBrightness` on the target instance path.
        unsafe {
            services.ExecMethod(
                &BSTR::from(object_path),
                &BSTR::from("WmiSetBrightness"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &in_params,
                None,
                None,
            )
        }
        .map_err(|e| BrightnessError::Backend(format!("ExecMethod(WmiSetBrightness) failed: {e}")))?;

        Ok(percent)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn query_edid_friendly_names() -> HashMap<String, String> {
        HashMap::new()
    }

    pub fn enumerate_wmi_monitors_with_edid(
        _cached_edid: Option<&HashMap<String, String>>,
    ) -> (Vec<WmiMonitor>, Option<HashMap<String, String>>) {
        (Vec::new(), None)
    }

    pub fn enumerate_wmi_monitors() -> (Vec<WmiMonitor>, HashMap<String, String>) {
        (Vec::new(), HashMap::new())
    }

    pub fn set_wmi_brightness(_instance_name: &str, percent: u8) -> Result<u8, BrightnessError> {
        if percent > 100 {
            return Err(BrightnessError::InvalidValue(percent));
        }
        Err(BrightnessError::Unsupported(
            "WMI brightness is only supported on Windows".into(),
        ))
    }
}

/// Enumerates WMI brightness monitors alongside an EDID friendly-name lookup map.
#[allow(dead_code, reason = "Public WMI enumeration convenience wrapper retained alongside enumerate_monitors_with_edid")]
pub fn enumerate_monitors() -> (Vec<WmiMonitor>, HashMap<String, String>) {
    platform::enumerate_wmi_monitors()
}

/// Enumerates WMI brightness monitors, skipping the `WmiMonitorID` EDID query when
/// `cached_edid` is provided.
pub fn enumerate_monitors_with_edid(
    cached_edid: Option<&HashMap<String, String>>,
) -> (Vec<WmiMonitor>, Option<HashMap<String, String>>) {
    platform::enumerate_wmi_monitors_with_edid(cached_edid)
}

/// Queries EDID user-friendly monitor names from `WmiMonitorID` (best-effort).
#[allow(dead_code, reason = "Public EDID name query helper retained for standalone callers")]
pub fn query_edid_friendly_names() -> HashMap<String, String> {
    platform::query_edid_friendly_names()
}

/// Sets brightness (`0..=100`) on a WMI monitor by `InstanceName`.
pub fn set_brightness(instance_name: &str, percent: u8) -> Result<u8, BrightnessError> {
    platform::set_wmi_brightness(instance_name, percent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_array_len_rejects_inverted_overflowing_and_excessive_bounds() {
        assert_eq!(safe_array_len(0, 0), Some(1));
        assert_eq!(safe_array_len(0, 12), Some(13));
        assert_eq!(safe_array_len(5, 4), None);
        assert_eq!(safe_array_len(i32::MIN, i32::MAX), None);
        assert_eq!(safe_array_len(0, 10_000), None);
        assert_eq!(safe_array_len(0, 4095), Some(4096));
    }
}
