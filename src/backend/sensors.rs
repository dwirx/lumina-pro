#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(windows, derive(serde::Deserialize))]
pub struct Sensors {
    pub battery_state: Option<String>,
    pub system_c: Option<f64>,
    pub gpu_c: Option<f64>,
    pub gpu_watts: Option<f64>,
    pub design_mwh: Option<u64>,
    pub full_mwh: Option<u64>,
}

#[cfg(not(windows))]
#[allow(dead_code, reason = "Fallback stub compiled only on non-Windows targets")]
pub fn latest() -> Sensors {
    Sensors::default()
}

#[cfg(windows)]
pub fn latest() -> Sensors {
    use std::{
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };
    #[derive(Default)]
    struct Cache {
        data: Sensors,
        last: Option<Instant>,
        busy: bool,
    }
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut state = cache.lock().unwrap_or_else(|e| e.into_inner());
    if !state.busy
        && state
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(30))
    {
        state.busy = true;
        let result = std::thread::Builder::new()
            .name("hardware-sensors".into())
            .spawn(move || {
                let sample = native::read_sensors();
                let mut state = cache.lock().unwrap_or_else(|e| e.into_inner());
                state.data = sample;
                state.busy = false;
                state.last = Some(Instant::now());
            });
        if result.is_err() {
            state.busy = false;
            state.last = Some(Instant::now());
        }
    }
    state.data.clone()
}

/// Parses `nvidia-smi --query-gpu=temperature.gpu,power.draw --format=csv,noheader,nounits`
/// stdout into `(max_gpu_temp_c, total_gpu_watts)`. Also accepts single-column temp-only rows.
fn parse_nvidia_smi_metrics(stdout: &str) -> (Option<f64>, Option<f64>) {
    let mut max_temp: Option<f64> = None;
    let mut total_watts = 0.0f64;
    let mut has_watts = false;
    for line in stdout.lines() {
        let mut parts = line.split(',');
        if let Some(temp_str) = parts.next() {
            let trimmed = temp_str.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 3
                && trimmed.bytes().all(|b| b.is_ascii_digit())
            {
                if let Ok(val) = trimmed.parse::<u16>() {
                    let c = f64::from(val);
                    if c > 0.0 && c < 150.0 {
                        max_temp = Some(max_temp.map_or(c, |prev| prev.max(c)));
                    }
                }
            }
        }
        if let Some(power_str) = parts.next() {
            let trimmed = power_str.trim();
            if let Ok(watts) = trimmed.parse::<f64>() {
                if watts.is_finite() && (0.5..=1_000.0).contains(&watts) {
                    total_watts += watts;
                    has_watts = true;
                }
            }
        }
    }
    (max_temp, has_watts.then_some(total_watts))
}

/// Converts a raw ACPI thermal zone reading (tenths of Kelvin) into Celsius if in `(0, 150)`.
fn acpi_deci_kelvin_to_celsius(raw: f64) -> Option<f64> {
    if !raw.is_finite() {
        return None;
    }
    let c = raw / 10.0 - 273.15;
    (c > 0.0 && c < 150.0).then_some(c)
}

/// Converts a raw Kelvin reading into Celsius if in `(0, 150)`.
fn kelvin_to_celsius(raw: f64) -> Option<f64> {
    if !raw.is_finite() {
        return None;
    }
    let c = raw - 273.15;
    (c > 0.0 && c < 150.0).then_some(c)
}

#[cfg(windows)]
mod native {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{BSTR, HSTRING, VARIANT};
    use windows::Devices::Power::Battery;
    use windows::System::Power::BatteryStatus;
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, RPC_E_TOO_LATE, S_FALSE, S_OK};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeSecurity, CoSetProxyBlanket, CLSCTX_INPROC_SERVER,
        EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    use windows::Win32::System::Variant::{
        VT_BSTR, VT_I2, VT_I4, VT_I8, VT_R4, VT_R8, VT_UI1, VT_UI2, VT_UI4, VT_UI8,
    };
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
    use windows::Win32::System::Wmi::{
        IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
        WBEM_FLAG_RETURN_IMMEDIATELY,
    };

    use super::{acpi_deci_kelvin_to_celsius, kelvin_to_celsius, parse_nvidia_smi_metrics, Sensors};

    const RPC_C_AUTHN_WINNT: u32 = 10;
    const RPC_C_AUTHZ_NONE: u32 = 0;

    /// RAII guard for WinRT + COM MTA on the background sensor thread.
    struct WinRtComGuard {
        should_uninit: bool,
    }

    impl WinRtComGuard {
        fn init() -> Option<Self> {
            // SAFETY: Called on a dedicated background sensor thread; paired with `RoUninitialize` on drop.
            let res = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            match res {
                Ok(()) => Some(Self {
                    should_uninit: true,
                }),
                Err(err) if err.code() == S_FALSE || err.code() == S_OK => Some(Self {
                    should_uninit: true,
                }),
                Err(err) if err.code() == RPC_E_CHANGED_MODE => Some(Self {
                    should_uninit: false,
                }),
                Err(_) => None,
            }
        }
    }

    impl Drop for WinRtComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: `should_uninit` is true only when this guard successfully initialized WinRT/COM.
                unsafe { RoUninitialize() };
            }
        }
    }

    fn init_com_security_once() {
        static INIT: OnceLock<()> = OnceLock::new();
        INIT.get_or_init(|| {
            // SAFETY: Process-wide COM security initialization invoked at most once via `OnceLock`.
            let res = unsafe {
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
            };
            if let Err(err) = res {
                let _ = err.code() == RPC_E_TOO_LATE;
            }
        });
    }

    fn create_locator() -> Option<IWbemLocator> {
        init_com_security_once();
        // SAFETY: COM is initialized on this thread by `WinRtComGuard` and `WbemLocator` is a standard CLSID.
        unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.ok()
    }

    fn connect_namespace(locator: &IWbemLocator, namespace: &str) -> Option<IWbemServices> {
        let ns = BSTR::from(namespace);
        // SAFETY: `locator` is a valid COM pointer and all BSTR parameters are valid.
        let services: IWbemServices = unsafe {
            locator.ConnectServer(
                &ns,
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
        }
        .ok()?;
        // SAFETY: `services` is a live `IWbemServices` COM proxy returned by `ConnectServer`.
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
        .ok()?;
        Some(services)
    }

    fn exec_wql(
        services: &IWbemServices,
        query: &str,
        mut on_row: impl FnMut(&IWbemClassObject),
    ) {
        // SAFETY: `services` is a connected `IWbemServices` proxy and WQL strings are valid BSTRs.
        let Ok(enumerator) = (unsafe {
            services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        }) else {
            return;
        };
        loop {
            let mut objects: [Option<IWbemClassObject>; 1] = [None];
            let mut returned: u32 = 0;
            // SAFETY: `objects` has capacity 1 and `returned` is a valid writable out-pointer.
            let hr = unsafe { enumerator.Next(3000, &mut objects, &mut returned) };
            if hr.is_err() || returned == 0 {
                break;
            }
            if let Some(obj) = objects[0].take() {
                on_row(&obj);
            }
        }
    }

    fn get_string_prop(obj: &IWbemClassObject, name: &str) -> Option<String> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object and `val` is a default-initialized `VARIANT` out-pointer.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };
        BSTR::try_from(&val).ok().map(|b| b.to_string())
    }

    fn get_f64_prop(obj: &IWbemClassObject, name: &str) -> Option<f64> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object and `val` is a default-initialized `VARIANT` out-pointer.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };
        // SAFETY: Each union arm read below is guarded by its matching `vt` discriminant.
        unsafe {
            let raw = val.as_raw();
            let vt = raw.Anonymous.Anonymous.vt;
            let anon = &raw.Anonymous.Anonymous.Anonymous;
            if vt == VT_R8.0 {
                Some(anon.dblVal)
            } else if vt == VT_R4.0 {
                Some(f64::from(anon.fltVal))
            } else if vt == VT_I4.0 {
                Some(f64::from(anon.lVal))
            } else if vt == VT_UI4.0 {
                Some(f64::from(anon.ulVal))
            } else if vt == VT_I2.0 {
                Some(f64::from(anon.iVal))
            } else if vt == VT_UI2.0 {
                Some(f64::from(anon.uiVal))
            } else if vt == VT_UI1.0 {
                Some(f64::from(anon.bVal))
            } else if vt == VT_I8.0 {
                Some(anon.llVal as f64)
            } else if vt == VT_UI8.0 {
                Some(anon.ullVal as f64)
            } else if vt == VT_BSTR.0 {
                BSTR::try_from(&val).ok()?.to_string().trim().parse::<f64>().ok()
            } else {
                None
            }
        }
    }

    fn get_u64_prop(obj: &IWbemClassObject, name: &str) -> Option<u64> {
        let mut val = VARIANT::default();
        let prop = HSTRING::from(name);
        // SAFETY: `obj` is a valid WMI object and `val` is a default-initialized `VARIANT` out-pointer.
        unsafe { obj.Get(&prop, 0, &mut val, None, None).ok()? };
        // SAFETY: Each union arm read below is guarded by its matching `vt` discriminant.
        unsafe {
            let raw = val.as_raw();
            let vt = raw.Anonymous.Anonymous.vt;
            let anon = &raw.Anonymous.Anonymous.Anonymous;
            if vt == VT_UI4.0 {
                Some(u64::from(anon.ulVal))
            } else if vt == VT_I4.0 {
                u64::try_from(anon.lVal).ok()
            } else if vt == VT_UI8.0 {
                Some(anon.ullVal)
            } else if vt == VT_I8.0 {
                u64::try_from(anon.llVal).ok()
            } else if vt == VT_UI2.0 {
                Some(u64::from(anon.uiVal))
            } else if vt == VT_I2.0 {
                u64::try_from(anon.iVal).ok()
            } else if vt == VT_UI1.0 {
                Some(u64::from(anon.bVal))
            } else if vt == VT_BSTR.0 {
                BSTR::try_from(&val).ok()?.to_string().trim().parse::<u64>().ok()
            } else {
                None
            }
        }
    }

    fn read_winrt_battery() -> (Option<String>, Option<u64>, Option<u64>, bool) {
        let Ok(agg) = Battery::AggregateBattery() else {
            return (None, None, None, false);
        };
        let Ok(report) = agg.GetReport() else {
            return (None, None, None, false);
        };
        let status = report.Status().ok();
        let not_present = status == Some(BatteryStatus::NotPresent);
        let state = status.and_then(|s| match s {
            BatteryStatus::NotPresent => Some("NotPresent".to_owned()),
            BatteryStatus::Discharging => Some("Discharging".to_owned()),
            BatteryStatus::Idle => Some("Idle".to_owned()),
            BatteryStatus::Charging => Some("Charging".to_owned()),
            _ => None,
        });
        let design = report
            .DesignCapacityInMilliwattHours()
            .and_then(|v| v.Value())
            .ok()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        let full = report
            .FullChargeCapacityInMilliwattHours()
            .and_then(|v| v.Value())
            .ok()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        match (design, full) {
            (Some(d), Some(f)) => (state, Some(d), Some(f), not_present),
            _ => (state, None, None, not_present),
        }
    }

    fn read_wmi_battery(root_wmi: &IWbemServices) -> Option<(u64, u64)> {
        let mut design_map: HashMap<String, u64> = HashMap::new();
        exec_wql(
            root_wmi,
            "SELECT InstanceName, DesignedCapacity FROM BatteryStaticData",
            |obj| {
                if let (Some(inst), Some(cap)) = (
                    get_string_prop(obj, "InstanceName"),
                    get_u64_prop(obj, "DesignedCapacity"),
                ) {
                    if cap > 0 && cap < u64::from(u32::MAX) {
                        design_map.entry(inst).or_insert(cap);
                    }
                }
            },
        );
        if design_map.is_empty() {
            return None;
        }
        let mut total_design = 0u64;
        let mut total_full = 0u64;
        exec_wql(
            root_wmi,
            "SELECT InstanceName, FullChargedCapacity FROM BatteryFullChargedCapacity",
            |obj| {
                if let (Some(inst), Some(full)) = (
                    get_string_prop(obj, "InstanceName"),
                    get_u64_prop(obj, "FullChargedCapacity"),
                ) {
                    if full > 0 && full < u64::from(u32::MAX) {
                        if let Some(&design) = design_map.get(&inst) {
                            total_design = total_design.saturating_add(design);
                            total_full = total_full.saturating_add(full);
                        }
                    }
                }
            },
        );
        (total_design > 0 && total_full > 0).then_some((total_design, total_full))
    }

    fn read_acpi_thermal_c(root_wmi: &IWbemServices) -> Option<f64> {
        let mut max_c: Option<f64> = None;
        exec_wql(
            root_wmi,
            "SELECT CurrentTemperature FROM MSAcpi_ThermalZoneTemperature",
            |obj| {
                if let Some(c) = get_f64_prop(obj, "CurrentTemperature")
                    .and_then(acpi_deci_kelvin_to_celsius)
                {
                    max_c = Some(max_c.map_or(c, |prev| prev.max(c)));
                }
            },
        );
        max_c
    }

    fn read_perf_thermal_c(locator: &IWbemLocator) -> Option<f64> {
        let cimv2 = connect_namespace(locator, r"ROOT\CIMV2")?;
        let mut max_c: Option<f64> = None;
        exec_wql(
            &cimv2,
            "SELECT Temperature FROM Win32_PerfFormattedData_Counters_ThermalZoneInformation",
            |obj| {
                if let Some(c) = get_f64_prop(obj, "Temperature").and_then(kelvin_to_celsius) {
                    max_c = Some(max_c.map_or(c, |prev| prev.max(c)));
                }
            },
        );
        max_c
    }

    fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
        if needle.is_empty() || needle.len() > haystack.len() {
            return needle.is_empty();
        }
        haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
    }

    fn read_hwmonitor_gpu(locator: &IWbemLocator) -> (Option<f64>, Option<f64>) {
        struct MonitorNsCache {
            namespace: Option<&'static str>,
            checked_at: Instant,
        }
        static NS_CACHE: OnceLock<Mutex<Option<MonitorNsCache>>> = OnceLock::new();
        let cache_mutex = NS_CACHE.get_or_init(|| Mutex::new(None));

        let cached_ns = {
            let guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().and_then(|c| {
                if c.namespace.is_some() || c.checked_at.elapsed() < Duration::from_secs(300) {
                    Some(c.namespace)
                } else {
                    None
                }
            })
        };

        let (ns_used, services) = match cached_ns {
            Some(Some(ns)) => match connect_namespace(locator, ns) {
                Some(svc) => (Some(ns), Some(svc)),
                None => {
                    // Namespace disappeared (app closed); clear cache for next cycle.
                    let mut guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(MonitorNsCache {
                        namespace: None,
                        checked_at: Instant::now(),
                    });
                    (None, None)
                }
            },
            Some(None) => return (None, None),
            None => {
                let mut found = (None, None);
                for ns in [r"ROOT\LibreHardwareMonitor", r"ROOT\OpenHardwareMonitor"] {
                    if let Some(svc) = connect_namespace(locator, ns) {
                        found = (Some(ns), Some(svc));
                        break;
                    }
                }
                let mut guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(MonitorNsCache {
                    namespace: found.0,
                    checked_at: Instant::now(),
                });
                found
            }
        };

        let _ = ns_used;
        let Some(services) = services else {
            return (None, None);
        };
        let mut max_gpu_c: Option<f64> = None;
        let mut max_gpu_w: Option<f64> = None;
        exec_wql(
            &services,
            "SELECT Identifier, Name, SensorType, Value FROM Sensor WHERE SensorType = 'Temperature' OR SensorType = 'Power'",
            |obj| {
                let Some(ident) = get_string_prop(obj, "Identifier") else {
                    return;
                };
                if !contains_ignore_ascii_case(&ident, "/gpu") {
                    return;
                }
                let Some(sensor_type) = get_string_prop(obj, "SensorType") else {
                    return;
                };
                let Some(name) = get_string_prop(obj, "Name") else {
                    return;
                };
                let Some(val) = get_f64_prop(obj, "Value") else {
                    return;
                };
                if !val.is_finite() {
                    return;
                }
                if sensor_type.eq_ignore_ascii_case("Temperature") {
                    if (contains_ignore_ascii_case(&name, "Core")
                        || contains_ignore_ascii_case(&name, "GPU Temperature"))
                        && val > 0.0
                        && val < 150.0
                    {
                        max_gpu_c = Some(max_gpu_c.map_or(val, |prev| prev.max(val)));
                    }
                } else if sensor_type.eq_ignore_ascii_case("Power")
                    && (contains_ignore_ascii_case(&name, "Package")
                        || contains_ignore_ascii_case(&name, "GPU Power")
                        || contains_ignore_ascii_case(&name, "Board")
                        || contains_ignore_ascii_case(&name, "Total")
                        || contains_ignore_ascii_case(&name, "Core"))
                    && (0.5..=1_000.0).contains(&val)
                {
                    max_gpu_w = Some(max_gpu_w.map_or(val, |prev| prev.max(val)));
                }
            },
        );
        (max_gpu_c, max_gpu_w)
    }

    fn nvidia_smi_path() -> Option<&'static PathBuf> {
        static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
        PATH.get_or_init(|| {
            let mut buffer = [0u16; 1024];
            // SAFETY: `buffer` is a valid writable 1024-element UTF-16 slice passed to `GetSystemDirectoryW`.
            let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
            if len == 0 || len >= buffer.len() {
                return None;
            }
            let candidate =
                PathBuf::from(OsString::from_wide(&buffer[..len])).join("nvidia-smi.exe");
            candidate.is_file().then_some(candidate)
        })
        .as_ref()
    }

    fn read_nvidia_smi_gpu() -> (Option<f64>, Option<f64>) {
        use std::io::Read as _;

        let Some(path) = nvidia_smi_path() else {
            return (None, None);
        };
        let Ok(mut child) = Command::new(path)
            .args([
                "--query-gpu=temperature.gpu,power.draw",
                "--format=csv,noheader,nounits",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
        else {
            return (None, None);
        };

        // Bounded 3-second wait so a hung Optimus/GPU driver can never wedge the sensors worker.
        let deadline = Instant::now() + Duration::from_secs(3);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let Some(status) = status else {
            return (None, None);
        };
        if !status.success() {
            return (None, None);
        }
        let mut stdout = String::new();
        if let Some(pipe) = child.stdout.take() {
            let _ = pipe.take(8192).read_to_string(&mut stdout);
        }
        parse_nvidia_smi_metrics(&stdout)
    }

    pub fn read_sensors() -> Sensors {
        let _guard = WinRtComGuard::init();

        let (battery_state, mut design_mwh, mut full_mwh, battery_not_present) = read_winrt_battery();
        let mut system_c = None;
        let mut gpu_c = None;
        let mut gpu_watts = None;

        if let Some(locator) = create_locator() {
            if let Some(root_wmi) = connect_namespace(&locator, r"ROOT\WMI") {
                system_c = read_acpi_thermal_c(&root_wmi);
                if (design_mwh.is_none() || full_mwh.is_none()) && !battery_not_present {
                    if let Some((d, f)) = read_wmi_battery(&root_wmi) {
                        design_mwh = Some(d);
                        full_mwh = Some(f);
                    }
                }
            }
            if system_c.is_none() {
                system_c = read_perf_thermal_c(&locator);
            }
            let (hw_c, hw_w) = read_hwmonitor_gpu(&locator);
            gpu_c = hw_c;
            gpu_watts = hw_w;
        }

        if gpu_c.is_none() || gpu_watts.is_none() {
            let (nv_c, nv_w) = read_nvidia_smi_gpu();
            gpu_c = gpu_c.or(nv_c);
            gpu_watts = gpu_watts.or(nv_w);
        }

        Sensors {
            battery_state,
            system_c,
            gpu_c,
            gpu_watts,
            design_mwh,
            full_mwh,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_temperatures_and_power_and_ignores_garbage() {
        assert_eq!(parse_nvidia_smi_metrics("54\r\n62\r\n"), (Some(62.0), None));
        assert_eq!(parse_nvidia_smi_metrics("  47 \n"), (Some(47.0), None));
        assert_eq!(
            parse_nvidia_smi_metrics("58, 24.50\r\n64, 15.25\r\n"),
            (Some(64.0), Some(39.75))
        );
        assert_eq!(
            parse_nvidia_smi_metrics("51, [N/A]\r\n"),
            (Some(51.0), None)
        );
        assert_eq!(
            parse_nvidia_smi_metrics("0, -5.0\n150, 2500.0\n999, NaN\nN/A\n"),
            (None, None)
        );
        assert_eq!(parse_nvidia_smi_metrics(""), (None, None));
    }

    #[test]
    fn converts_thermal_readings_to_celsius_with_bounds() {
        let c = acpi_deci_kelvin_to_celsius(3182.0).unwrap();
        assert!((c - 45.05).abs() < 1e-6);
        assert_eq!(acpi_deci_kelvin_to_celsius(2731.5), None); // 0°C excluded
        assert_eq!(acpi_deci_kelvin_to_celsius(5000.0), None); // > 150°C excluded
        assert_eq!(acpi_deci_kelvin_to_celsius(f64::NAN), None);

        let k = kelvin_to_celsius(315.15).unwrap();
        assert!((k - 42.0).abs() < 1e-6);
        assert_eq!(kelvin_to_celsius(200.0), None);
        assert_eq!(kelvin_to_celsius(500.0), None);
    }
}
