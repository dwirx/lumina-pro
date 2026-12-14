//! System utility backends for the Lumina Pro brand menu:
//! - Desktop Icons visibility query & instant toggle (`SHELLDLL_DefView`)
//! - Launch at Windows Startup (`HKCU\...\Run`)
//! - Network adapter, proxy and public connection details
//! - AI Tool Cleanup scanner & safe cache cleaner
//! - System Doctor multi-point health diagnostics
//! - GitHub Releases Update Checker & URL launcher

use std::fs;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::types::{format_bytes, AudioInfo, ControlMethod, MonitorInfo};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RELEASES_URL: &str = "https://github.com/dwirx/lumina-pro/releases";
#[cfg(not(windows))]
const LATEST_RELEASE_API: &str = "https://api.github.com/repos/dwirx/lumina-pro/releases/latest";
#[cfg(windows)]
const LATEST_RELEASE_API_PATH: &str = "/repos/dwirx/lumina-pro/releases/latest";

// ---------------------------------------------------------------------------
// 1. Desktop Icons Hidden / Toggle
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod desktop_icons {
    use std::ffi::c_void;
    use windows::core::w;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, FindWindowExW, FindWindowW, IsWindowVisible, SendMessageW, WM_COMMAND,
    };

    const TOGGLE_DESKTOP_ICONS_CMD: usize = 0x7402;

    unsafe extern "system" fn find_defview_in_worker(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if let Ok(def_view) = FindWindowExW(hwnd, HWND(std::ptr::null_mut()), w!("SHELLDLL_DefView"), None) {
            if !def_view.0.is_null() {
                let out = &mut *(lparam.0 as *mut isize);
                *out = def_view.0 as isize;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    fn find_shell_def_view() -> Option<HWND> {
        // SAFETY: `FindWindowW`/`FindWindowExW` accept static UTF-16 class literals and `found` outlives `EnumWindows`.
        unsafe {
            if let Ok(progman) = FindWindowW(w!("Progman"), None) {
                if !progman.0.is_null() {
                    if let Ok(def_view) =
                        FindWindowExW(progman, HWND(std::ptr::null_mut()), w!("SHELLDLL_DefView"), None)
                    {
                        if !def_view.0.is_null() {
                            return Some(def_view);
                        }
                    }
                }
            }
            let mut found: isize = 0;
            let _ = EnumWindows(
                Some(find_defview_in_worker),
                LPARAM((&mut found as *mut isize) as isize),
            );
            if found != 0 {
                Some(HWND(found as *mut c_void))
            } else {
                None
            }
        }
    }

    pub fn is_hidden() -> bool {
        if let Some(def_view) = find_shell_def_view() {
            // SAFETY: `def_view` was found by `find_shell_def_view` and Win32 validates HWNDs safely.
            unsafe {
                if let Ok(list_view) =
                    FindWindowExW(def_view, HWND(std::ptr::null_mut()), w!("SysListView32"), None)
                {
                    if !list_view.0.is_null() {
                        return !IsWindowVisible(list_view).as_bool();
                    }
                }
            }
        }
        // Fallback to registry HideIcons value.
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced") {
            let val: u32 = key.get_value("HideIcons").unwrap_or(0);
            return val != 0;
        }
        false
    }

    pub fn toggle() -> Result<bool, String> {
        let Some(def_view) = find_shell_def_view() else {
            return Err("Could not locate Windows desktop shell view (Explorer may not be running)".into());
        };
        // SAFETY: `def_view` is the desktop `SHELLDLL_DefView` handle and `WM_COMMAND` carries no pointers.
        unsafe {
            let _ = SendMessageW(
                def_view,
                WM_COMMAND,
                WPARAM(TOGGLE_DESKTOP_ICONS_CMD),
                LPARAM(0),
            );
        }
        Ok(is_hidden())
    }
}

#[cfg(not(windows))]
mod desktop_icons {
    pub fn is_hidden() -> bool {
        false
    }
    pub fn toggle() -> Result<bool, String> {
        Err("Desktop icon toggle is only supported on Windows".into())
    }
}

pub fn is_desktop_icons_hidden() -> bool {
    desktop_icons::is_hidden()
}

pub fn toggle_desktop_icons() -> Result<bool, String> {
    desktop_icons::toggle()
}

// ---------------------------------------------------------------------------
// 2. Open URL in default browser
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub fn open_url(url: &str) -> Result<(), String> {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let target = HSTRING::from(url);
    // SAFETY: `target` is a valid NUL-terminated UTF-16 `HSTRING` passed to `ShellExecuteW`.
    let result = unsafe {
        ShellExecuteW(
            HWND(std::ptr::null_mut()),
            w!("open"),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        Err(format!("Windows could not open {url}"))
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn open_url(_url: &str) -> Result<(), String> {
    Err("Opening URLs is only supported on Windows".into())
}

// ---------------------------------------------------------------------------
// 4. Network Info & Real Speed Test
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct NetworkInfo {
    pub adapter_name: String,
    pub ipv4: String,
    pub ipv6: String,
    pub gateway: String,
    pub dns_servers: String,
    pub link_speed: String,
    pub proxy: String,
}

#[allow(dead_code, reason = "Crate-internal convenience wrapper retained alongside hidden_program")]
pub(crate) fn hidden_command(program: &str) -> Command {
    hidden_program(Path::new(program))
}

pub(crate) fn hidden_program(program: &Path) -> Command {
    #[cfg(windows)]
    let resolved = {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
        let system_program = match program.to_str() {
            Some("powershell" | "powershell.exe") => Some(r"WindowsPowerShell\v1.0\powershell.exe"),
            Some("curl.exe") => Some("curl.exe"),
            _ => None,
        };
        system_program.and_then(|relative| {
            let mut buffer = [0u16; 1024];
            // SAFETY: `buffer` is a valid writable 1024-element UTF-16 slice passed to `GetSystemDirectoryW`.
            let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
            (length > 0 && length < buffer.len())
                .then(|| PathBuf::from(OsString::from_wide(&buffer[..length])).join(relative))
        })
    };
    #[cfg(windows)]
    let program = resolved.as_deref().unwrap_or(program);
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Formats a link speed in bits/sec into a concise Windows-style label (e.g. `"1 Gbps"`, `"866.7 Mbps"`).
fn format_link_speed(bps: u64) -> String {
    if bps == 0 || bps == u64::MAX {
        return "—".into();
    }
    const UNITS: [(&str, f64); 4] = [
        ("Tbps", 1_000_000_000_000.0),
        ("Gbps", 1_000_000_000.0),
        ("Mbps", 1_000_000.0),
        ("Kbps", 1_000.0),
    ];
    for (unit, div) in UNITS {
        if bps as f64 >= div {
            let val = bps as f64 / div;
            if (val - val.round()).abs() < 0.05 {
                return format!("{} {unit}", val.round() as u64);
            }
            return format!("{val:.1} {unit}");
        }
    }
    format!("{bps} bps")
}

#[cfg(windows)]
fn query_active_adapter_native() -> Option<NetworkInfo> {
    use std::ffi::c_void;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows::Win32::NetworkManagement::IpHelper::IF_TYPE_SOFTWARE_LOOPBACK;
    use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, IF_OPER_STATUS};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_SKIP_ANYCAST: u32 = 0x0002;
    const GAA_FLAG_SKIP_MULTICAST: u32 = 0x0004;
    const GAA_FLAG_INCLUDE_GATEWAYS: u32 = 0x0080;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SocketAddress {
        sockaddr: *const u8,
        sockaddr_length: i32,
    }

    #[repr(C)]
    struct AdapterAddrNode {
        _alignment: u64,
        next: *const AdapterAddrNode,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddressesHead {
        _alignment: u64,
        next: *const IpAdapterAddressesHead,
        _adapter_name: *const u8,
        first_unicast_address: *const AdapterAddrNode,
        _first_anycast_address: *const c_void,
        _first_multicast_address: *const c_void,
        first_dns_server_address: *const AdapterAddrNode,
        _dns_suffix: PWSTR,
        _description: PWSTR,
        friendly_name: PWSTR,
        _physical_address: [u8; 8],
        _physical_address_length: u32,
        _flags: u32,
        _mtu: u32,
        if_type: u32,
        oper_status: IF_OPER_STATUS,
        _ipv6_if_index: u32,
        _zone_indices: [u32; 16],
        _first_prefix: *const c_void,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        _first_wins_server_address: *const c_void,
        first_gateway_address: *const AdapterAddrNode,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            adapter_addresses: *mut c_void,
            size_pointer: *mut u32,
        ) -> u32;
    }

    // SAFETY: Caller must provide a `SocketAddress` populated by `GetAdaptersAddresses` pointing inside the live buffer.
    unsafe fn parse_sockaddr(sa: SocketAddress) -> Option<IpAddr> {
        let ptr = sa.sockaddr;
        let len = usize::try_from(sa.sockaddr_length).ok()?;
        if ptr.is_null() || len < 2 {
            return None;
        }
        let raw = std::slice::from_raw_parts(ptr, len);
        let family = u16::from_ne_bytes([raw[0], raw[1]]);
        if family == AF_INET && len >= 8 {
            Some(IpAddr::V4(Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7])))
        } else if family == AF_INET6 && len >= 24 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&raw[8..24]);
            Some(IpAddr::V6(Ipv6Addr::from(octets)))
        } else {
            None
        }
    }

    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
    let mut size: u32 = 16 * 1024;
    // Use `Vec<u64>` so the buffer is 8-byte aligned for `IpAdapterAddressesHead`.
    let mut buffer: Vec<u64> = Vec::new();
    let mut ok = false;
    for _ in 0..3 {
        if size == 0 || size > 4 * 1024 * 1024 {
            return None;
        }
        buffer.resize((size as usize).div_ceil(8), 0);
        // SAFETY: `buffer` is 8-byte aligned with capacity `>= size` bytes; `size` is a valid in/out pointer.
        let status = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                flags,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut size,
            )
        };
        if status == ERROR_SUCCESS.0 {
            ok = true;
            break;
        }
        if status != ERROR_BUFFER_OVERFLOW.0 {
            return None;
        }
    }
    if !ok || buffer.is_empty() {
        return None;
    }

    let mut fallback: Option<NetworkInfo> = None;
    let mut curr = buffer.as_ptr().cast::<IpAdapterAddressesHead>();
    while !curr.is_null() {
        // SAFETY: `curr` walks the linked list written by `GetAdaptersAddresses` inside the live `buffer`.
        let adapter = unsafe { &*curr };
        curr = adapter.next;

        if adapter.oper_status != IfOperStatusUp || adapter.if_type == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }

        let mut ipv4s = Vec::new();
        let mut ipv6s = Vec::new();
        let mut ua = adapter.first_unicast_address;
        while !ua.is_null() {
            // SAFETY: `ua` walks unicast entries owned by `buffer` while `buffer` stays alive.
            let entry = unsafe { &*ua };
            ua = entry.next;
            // SAFETY: `entry.address` was populated by `GetAdaptersAddresses` within `buffer`.
            if let Some(ip) = unsafe { parse_sockaddr(entry.address) } {
                match ip {
                    IpAddr::V4(v4) => ipv4s.push(v4.to_string()),
                    IpAddr::V6(v6) => ipv6s.push(v6.to_string()),
                }
            }
        }

        let mut gateways = Vec::new();
        let mut gw = adapter.first_gateway_address;
        while !gw.is_null() {
            // SAFETY: `gw` walks gateway entries owned by `buffer` while `buffer` stays alive.
            let entry = unsafe { &*gw };
            gw = entry.next;
            // SAFETY: `entry.address` was populated by `GetAdaptersAddresses` within `buffer`.
            if let Some(ip) = unsafe { parse_sockaddr(entry.address) } {
                gateways.push(ip.to_string());
            }
        }

        let mut dns_servers = Vec::new();
        let mut dns = adapter.first_dns_server_address;
        while !dns.is_null() {
            // SAFETY: `dns` walks DNS server entries owned by `buffer` while `buffer` stays alive.
            let entry = unsafe { &*dns };
            dns = entry.next;
            // SAFETY: `entry.address` was populated by `GetAdaptersAddresses` within `buffer`.
            if let Some(ip) = unsafe { parse_sockaddr(entry.address) } {
                dns_servers.push(ip.to_string());
            }
        }

        let adapter_name = if !adapter.friendly_name.is_null() {
            // SAFETY: `friendly_name` is a non-null NUL-terminated UTF-16 string inside `buffer`.
            unsafe { adapter.friendly_name.to_string() }
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "—".into())
        } else {
            "—".into()
        };

        let speed_bps = if adapter.transmit_link_speed > 0 && adapter.transmit_link_speed != u64::MAX
        {
            adapter.transmit_link_speed
        } else {
            adapter.receive_link_speed
        };

        let join_or_dash = |list: Vec<String>| {
            if list.is_empty() {
                "—".to_owned()
            } else {
                list.join(", ")
            }
        };

        let has_gateway = !gateways.is_empty();
        let info = NetworkInfo {
            adapter_name,
            ipv4: join_or_dash(ipv4s),
            ipv6: join_or_dash(ipv6s),
            gateway: join_or_dash(gateways),
            dns_servers: join_or_dash(dns_servers),
            link_speed: format_link_speed(speed_bps),
            proxy: String::new(),
        };

        if has_gateway {
            return Some(info);
        }
        if fallback.is_none() {
            fallback = Some(info);
        }
    }

    fallback
}

/// Queries the active adapter and configured Windows proxy without contacting a remote service.
pub fn fetch_network_info() -> NetworkInfo {
    #[cfg(windows)]
    {
        let mut info = query_active_adapter_native().unwrap_or_else(|| NetworkInfo {
            adapter_name: "—".into(),
            ipv4: "—".into(),
            ipv6: "—".into(),
            gateway: "—".into(),
            dns_servers: "—".into(),
            link_speed: "—".into(),
            proxy: String::new(),
        });
        info.proxy = proxy_summary();
        info
    }
    #[cfg(not(windows))]
    {
        NetworkInfo {
            adapter_name: "—".into(),
            ipv4: "—".into(),
            ipv6: "—".into(),
            gateway: "—".into(),
            dns_servers: "—".into(),
            link_speed: "—".into(),
            proxy: proxy_summary(),
        }
    }
}

fn proxy_summary() -> String {
    let environment = [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    let mut details = Vec::new();
    #[cfg(windows)]
    {
        use windows::core::PWSTR;
        use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
        use windows::Win32::Networking::WinHttp::{
            WinHttpGetDefaultProxyConfiguration, WinHttpGetIEProxyConfigForCurrentUser,
            WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
            WINHTTP_PROXY_INFO,
        };

        fn configured_proxy(value: PWSTR) -> Option<String> {
            if value.is_null() {
                return None;
            }
            // SAFETY: `value` is a non-null NUL-terminated UTF-16 string returned by WinHTTP proxy APIs.
            let value = unsafe { value.to_string() }.ok()?;
            if value.trim().is_empty() {
                return None;
            }
            Some(format!("Manual proxy{}", proxy_hosts(&value)))
        }
        // SAFETY: Stack structs are zero-initialized and all WinHTTP-allocated strings are freed with `GlobalFree`.
        unsafe {
            let mut user = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
            if WinHttpGetIEProxyConfigForCurrentUser(&mut user).is_ok() {
                let mut modes = Vec::new();
                if let Some(manual) = configured_proxy(user.lpszProxy) {
                    modes.push(manual);
                }
                if !user.lpszAutoConfigUrl.is_null() {
                    modes.push("Setup script (PAC)".into());
                }
                if user.fAutoDetect.as_bool() {
                    modes.push("Automatic discovery".into());
                }
                details.push(format!(
                    "Windows user: {}",
                    if modes.is_empty() {
                        "Direct".into()
                    } else {
                        modes.join(", ")
                    }
                ));
            } else {
                details.push("Windows user: unavailable".into());
            }
            for value in [user.lpszProxy, user.lpszProxyBypass, user.lpszAutoConfigUrl] {
                if !value.is_null() {
                    let _ = GlobalFree(HGLOBAL(value.0.cast()));
                }
            }

            let mut system = WINHTTP_PROXY_INFO::default();
            if WinHttpGetDefaultProxyConfiguration(&mut system).is_ok() {
                let mode = if system.dwAccessType == WINHTTP_ACCESS_TYPE_NAMED_PROXY {
                    configured_proxy(system.lpszProxy).unwrap_or_else(|| "Manual proxy".into())
                } else {
                    "Direct".into()
                };
                details.push(format!("WinHTTP default: {mode}"));
            } else {
                details.push("WinHTTP default: unavailable".into());
            }
            for value in [system.lpszProxy, system.lpszProxyBypass] {
                if !value.is_null() {
                    let _ = GlobalFree(HGLOBAL(value.0.cast()));
                }
            }
        }
    }
    if environment {
        details.push("HTTP proxy environment variables set".into());
    }
    details.join(" · ")
}

fn proxy_hosts(value: &str) -> String {
    let hosts: Vec<_> = value
        .split(|character: char| character == ';' || character.is_ascii_whitespace())
        .filter_map(|entry| {
            let server = entry.split_once('=').map_or(entry, |(_, server)| server);
            let server = server
                .split_once("://")
                .map_or(server, |(_, server)| server);
            let server = server.rsplit('@').next()?.split(['/', '?', '#']).next()?;
            (!server.is_empty()
                && server.len() <= 100
                && server
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".-_:[]".contains(&byte)))
            .then_some(server)
        })
        .take(3)
        .collect();
    if hosts.is_empty() {
        String::new()
    } else {
        format!(" ({})", hosts.join(", "))
    }
}

pub struct PublicNetwork {
    pub ip: String,
    pub isp: Option<String>,
    pub location: Option<String>,
}

pub fn lookup_public_network() -> Result<PublicNetwork, String> {
    use super::windows_http::{Client, Request};
    let client = Client::new().map_err(|error| format!("Public IP lookup: {error}"))?;
    let output = client.request(
        Request {
            host: "ipwho.is",
            path: "/?fields=success,ip,connection.isp,city,country",
            upload: None,
            limit: 16 * 1024,
            collect: true,
            timeout: Duration::from_secs(6),
        },
        &std::sync::atomic::AtomicBool::new(false),
    ).map_err(|error| format!("Public IP lookup: {error}"))?;
    let parse = || {
        if output.timed_out {
            return None;
        }
        let data: serde_json::Value = serde_json::from_slice(&output.body).ok()?;
        if data["success"].as_bool() != Some(true) {
            return None;
        }
        let ip = data["ip"]
            .as_str()?
            .parse::<std::net::IpAddr>()
            .ok()?
            .to_string();
        let value = |field: &serde_json::Value| {
            field
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let location: Vec<_> = [value(&data["city"]), value(&data["country"])]
            .into_iter()
            .flatten()
            .collect();
        Some(PublicNetwork {
            ip,
            isp: value(&data["connection"]["isp"]),
            location: (!location.is_empty()).then(|| location.join(", ")),
        })
    };
    parse().ok_or_else(|| "Public IP and ISP lookup is unavailable.".into())
}

fn measure_tcp_ping() -> Option<(f64, f64)> {
    let targets: [SocketAddr; 2] = [
        "1.1.1.1:443".parse().ok()?,
        "8.8.8.8:443".parse().ok()?,
    ];
    let mut samples = Vec::with_capacity(3);
    for addr in targets {
        for _ in 0..3 {
            let start = Instant::now();
            if TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).is_ok() {
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            } else if samples.is_empty() {
                // Fail fast on unreachable/offline endpoint instead of retrying 3 timeouts.
                break;
            }
        }
        if !samples.is_empty() {
            break;
        }
    }
    if samples.is_empty() {
        return None;
    }
    let avg = samples.iter().sum::<f64>() / samples.len() as f64;
    let jitter = if samples.len() >= 2 {
        let diffs: f64 = samples.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
        diffs / (samples.len() - 1) as f64
    } else {
        0.0
    };
    Some((avg, jitter))
}

// ---------------------------------------------------------------------------
// 5. AI Tool Cleanup Scanner & Safe Cleaner
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AiFolderBreakdown {
    pub path: PathBuf,
    pub label: String,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Clone)]
pub struct AiFileSample {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct AiToolTarget {
    pub id: String,
    pub name: String,
    pub category: &'static str,
    pub description: String,
    pub paths: Vec<PathBuf>,
    pub folder_details: Vec<AiFolderBreakdown>,
    pub top_files: Vec<AiFileSample>,
    pub bytes: u64,
    pub files: u64,
    pub default_selected: bool,
    pub is_model_cache: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AiCleanSummary {
    pub freed_bytes: u64,
    pub removed_files: u64,
    pub skipped_items: u64,
    pub duration_ms: u64,
    pub dry_run: bool,
}

/// Returns `(free_bytes, total_bytes)` for the Windows system drive if available,
/// querying it directly without enumerating sleeping or network drives.
pub fn system_drive_space() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let target = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\".into());
        let wide: Vec<u16> = target.encode_wide().chain([0]).collect();
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated UTF-16 and `free`/`total` are valid writable out-pointers.
        if unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut free),
                Some(&mut total),
                None,
            )
        }
        .is_ok()
            && total > 0
        {
            return Some((free.min(total), total));
        }
    }
    let drives = crate::cleaner::list_drives();
    drives
        .iter()
        .find(|d| d.root.to_ascii_uppercase().starts_with('C'))
        .or_else(|| drives.first())
        .map(|d| (d.free_bytes, d.total_bytes))
}

fn dir_stats(path: &Path) -> (u64, u64) {
    let (bytes, files, _) = dir_stats_with_samples(path, 0);
    (bytes, files)
}

fn dir_stats_with_samples(path: &Path, max_samples: usize) -> (u64, u64, Vec<AiFileSample>) {
    if !crate::cleaner::is_plain_path(path) {
        return (0, 0, Vec::new());
    }
    #[cfg(windows)]
    {
        dir_stats_with_samples_win32(path, max_samples)
    }
    #[cfg(not(windows))]
    {
        dir_stats_with_samples_fallback(path, max_samples)
    }
}

#[cfg(windows)]
fn dir_stats_with_samples_win32(path: &Path, max_samples: usize) -> (u64, u64, Vec<AiFileSample>) {
    use rayon::prelude::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    struct FindHandle(HANDLE);
    impl Drop for FindHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an exclusively owned search handle from `FindFirstFileExW`.
            let _ = unsafe { FindClose(self.0) };
        }
    }

    fn insert_sample(
        samples: &mut Vec<AiFileSample>,
        max_samples: usize,
        dir: &Path,
        name_wide: &[u16],
        len: u64,
    ) {
        let name_os = OsString::from_wide(name_wide);
        let name = name_os.to_string_lossy().into_owned();
        let full = dir.join(&name_os);
        let pos = samples.partition_point(|s| s.bytes >= len);
        samples.insert(
            pos,
            AiFileSample {
                path: full,
                name,
                bytes: len,
            },
        );
        if samples.len() > max_samples {
            samples.truncate(max_samples);
        }
    }

    fn merge_samples(
        target: &mut Vec<AiFileSample>,
        incoming: Vec<AiFileSample>,
        max_samples: usize,
    ) {
        if max_samples == 0 || incoming.is_empty() {
            return;
        }
        for item in incoming {
            if target.len() < max_samples
                || target.last().is_some_and(|last| item.bytes > last.bytes)
            {
                let pos = target.partition_point(|s| s.bytes >= item.bytes);
                target.insert(pos, item);
                if target.len() > max_samples {
                    target.truncate(max_samples);
                }
            }
        }
    }

    fn to_extended_wide(path: &Path) -> Vec<u16> {
        let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
        let already = raw.len() >= 4
            && raw[0] == b'\\' as u16
            && raw[1] == b'\\' as u16
            && raw[2] == b'?' as u16
            && raw[3] == b'\\' as u16;
        let mut wide = Vec::with_capacity(raw.len() + 8);
        if !already {
            if raw.len() >= 2 && raw[0] == b'\\' as u16 && raw[1] == b'\\' as u16 {
                wide.extend_from_slice(&[
                    b'\\' as u16,
                    b'\\' as u16,
                    b'?' as u16,
                    b'\\' as u16,
                    b'U' as u16,
                    b'N' as u16,
                    b'C' as u16,
                    b'\\' as u16,
                ]);
                wide.extend_from_slice(&raw[2..]);
            } else {
                wide.extend_from_slice(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]);
                wide.extend_from_slice(&raw);
            }
        } else {
            wide.extend_from_slice(&raw);
        }
        while wide.len() > 7 && wide.last() == Some(&(b'\\' as u16)) {
            wide.pop();
        }
        wide
    }

    #[inline]
    fn is_dots(name: &[u16]) -> bool {
        (name[0] == b'.' as u16 && name[1] == 0)
            || (name[0] == b'.' as u16 && name[1] == b'.' as u16 && name[2] == 0)
    }

    fn scan_one_dir(
        dir: &Path,
        dir_wide: &[u16],
        max_samples: usize,
        samples: &mut Vec<AiFileSample>,
        pattern_buf: &mut Vec<u16>,
    ) -> (u64, u64, Vec<(PathBuf, Vec<u16>)>) {
        pattern_buf.clear();
        pattern_buf.extend_from_slice(dir_wide);
        if pattern_buf.last() != Some(&(b'\\' as u16)) {
            pattern_buf.push(b'\\' as u16);
        }
        pattern_buf.push(b'*' as u16);
        pattern_buf.push(0);

        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: `pattern_buf` is NUL-terminated UTF-16 and `data` is a valid out-pointer;
        // the returned handle is owned by `FindHandle`.
        let Ok(raw_handle) = (unsafe {
            FindFirstFileExW(
                PCWSTR(pattern_buf.as_ptr()),
                FindExInfoBasic,
                (&mut data as *mut WIN32_FIND_DATAW).cast(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        }) else {
            return (0, 0, Vec::new());
        };
        let handle = FindHandle(raw_handle);

        let mut bytes = 0u64;
        let mut files = 0u64;
        let mut subdirs = Vec::new();
        loop {
            if !is_dots(&data.cFileName) {
                let attrs = data.dwFileAttributes;
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                        let name_len = data
                            .cFileName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(data.cFileName.len());
                        let name_slice = &data.cFileName[..name_len];
                        let mut child_wide = Vec::with_capacity(dir_wide.len() + 1 + name_len);
                        child_wide.extend_from_slice(dir_wide);
                        if child_wide.last() != Some(&(b'\\' as u16)) {
                            child_wide.push(b'\\' as u16);
                        }
                        child_wide.extend_from_slice(name_slice);
                        subdirs.push((dir.join(OsString::from_wide(name_slice)), child_wide));
                    } else {
                        let len =
                            (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
                        bytes = bytes.saturating_add(len);
                        files = files.saturating_add(1);
                        // Zero filename/PathBuf allocation for regular files unless qualifying for top-N samples.
                        if max_samples > 0
                            && len > 0
                            && (samples.len() < max_samples
                                || samples.last().is_some_and(|s| len > s.bytes))
                        {
                            let name_len = data
                                .cFileName
                                .iter()
                                .position(|&c| c == 0)
                                .unwrap_or(data.cFileName.len());
                            insert_sample(samples, max_samples, dir, &data.cFileName[..name_len], len);
                        }
                    }
                }
            }
            // SAFETY: `handle.0` is an open search handle and `data` is a valid out-pointer.
            if let Err(err) = unsafe { FindNextFileW(handle.0, &mut data) } {
                let _ = err.code() == ERROR_NO_MORE_FILES.to_hresult();
                break;
            }
        }
        (bytes, files, subdirs)
    }

    fn walk_subtree(
        root: PathBuf,
        root_wide: Vec<u16>,
        max_samples: usize,
    ) -> (u64, u64, Vec<AiFileSample>) {
        let mut total_bytes = 0u64;
        let mut total_files = 0u64;
        let mut samples = Vec::with_capacity(max_samples.min(16));
        let mut pattern_buf = Vec::with_capacity(260);
        let mut stack = vec![(root, root_wide)];
        while let Some((dir, wide)) = stack.pop() {
            let (b, f, subdirs) =
                scan_one_dir(&dir, &wide, max_samples, &mut samples, &mut pattern_buf);
            total_bytes = total_bytes.saturating_add(b);
            total_files = total_files.saturating_add(f);
            stack.extend(subdirs);
        }
        (total_bytes, total_files, samples)
    }

    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0, Vec::new());
    };
    if crate::cleaner::is_reparse(&meta) {
        return (0, 0, Vec::new());
    }
    if meta.is_file() {
        let len = meta.len();
        let mut samples = Vec::new();
        if max_samples > 0 && len > 0 {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            samples.push(AiFileSample {
                path: path.to_path_buf(),
                name,
                bytes: len,
            });
        }
        return (len, 1, samples);
    }

    let root_wide = to_extended_wide(path);
    let mut samples = Vec::with_capacity(max_samples.min(16));
    let mut pattern_buf = Vec::with_capacity(root_wide.len() + 4);
    let (mut total_bytes, mut total_files, top_subdirs) =
        scan_one_dir(path, &root_wide, max_samples, &mut samples, &mut pattern_buf);

    if top_subdirs.len() >= 2 {
        let child_results: Vec<_> = top_subdirs
            .into_par_iter()
            .map(|(dir, wide)| walk_subtree(dir, wide, max_samples))
            .collect();
        for (b, f, sub_samples) in child_results {
            total_bytes = total_bytes.saturating_add(b);
            total_files = total_files.saturating_add(f);
            merge_samples(&mut samples, sub_samples, max_samples);
        }
    } else if let Some((dir, wide)) = top_subdirs.into_iter().next() {
        let (b, f, sub_samples) = walk_subtree(dir, wide, max_samples);
        total_bytes = total_bytes.saturating_add(b);
        total_files = total_files.saturating_add(f);
        merge_samples(&mut samples, sub_samples, max_samples);
    }

    (total_bytes, total_files, samples)
}

#[cfg(not(windows))]
fn dir_stats_with_samples_fallback(
    path: &Path,
    max_samples: usize,
) -> (u64, u64, Vec<AiFileSample>) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut samples: Vec<AiFileSample> = Vec::with_capacity(max_samples.min(16));
    let mut stack = vec![path.to_path_buf()];

    let insert_sample = |p: PathBuf, len: u64, samples: &mut Vec<AiFileSample>| {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string());
        let pos = samples.partition_point(|s| s.bytes >= len);
        samples.insert(
            pos,
            AiFileSample {
                path: p,
                name,
                bytes: len,
            },
        );
        if samples.len() > max_samples {
            samples.truncate(max_samples);
        }
    };

    while let Some(dir) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if crate::cleaner::is_reparse(&meta) {
            continue;
        }
        if meta.is_file() {
            let len = meta.len();
            bytes = bytes.saturating_add(len);
            files = files.saturating_add(1);
            if max_samples > 0
                && len > 0
                && (samples.len() < max_samples || samples.last().is_some_and(|s| len > s.bytes))
            {
                insert_sample(dir, len, &mut samples);
            }
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(m) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if crate::cleaner::is_reparse(&m) {
                continue;
            }
            if m.is_dir() {
                stack.push(entry.path());
            } else if m.is_file() {
                let len = m.len();
                bytes = bytes.saturating_add(len);
                files = files.saturating_add(1);
                if max_samples > 0
                    && len > 0
                    && (samples.len() < max_samples
                        || samples.last().is_some_and(|s| len > s.bytes))
                {
                    insert_sample(entry.path(), len, &mut samples);
                }
            }
        }
    }
    (bytes, files, samples)
}

fn collect_existing(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    candidates
        .into_iter()
        .filter(|path| crate::cleaner::is_plain_path(path))
        .collect()
}

fn electron_ai_caches(base: &Path, include_vsix: bool) -> Vec<PathBuf> {
    let mut leaves = vec![
        "Cache",
        "CachedData",
        "GPUCache",
        "Code Cache",
        "DawnCache",
        "DawnGraphiteCache",
        "DawnWebGPUCache",
        "GrShaderCache",
        "ShaderCache",
        r"Service Worker\CacheStorage",
        "logs",
        r"Crashpad\reports",
    ];
    if include_vsix {
        leaves.push("CachedExtensionVSIXs");
    }
    leaves.into_iter().map(|rel| base.join(rel)).collect()
}

fn folder_short_label(path: &Path) -> String {
    let mut parts: Vec<String> = path
        .components()
        .rev()
        .take(2)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.reverse();
    parts.join("\\")
}

struct AiToolSpec {
    id: &'static str,
    name: &'static str,
    category: &'static str,
    description: &'static str,
    paths: Vec<PathBuf>,
    default_selected: bool,
    is_model_cache: bool,
}

/// Scans installed AI coding tools & desktop assistants for safe reclaimable caches/logs
/// with per-folder breakdown and largest file samples.
pub fn scan_ai_tools() -> Vec<AiToolTarget> {
    let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);

    let mut defs: Vec<AiToolSpec> = Vec::new();
    let mut push = |id, name, category, description, paths, default_selected, is_model_cache| {
        defs.push(AiToolSpec {
            id,
            name,
            category,
            description,
            paths,
            default_selected,
            is_model_cache,
        });
    };

    if let Some(ref r) = roaming {
        push(
            "cursor",
            "Cursor IDE",
            "AI IDE",
            "Electron, Dawn/GPU shader caches, cached data, VSIXs, crash reports & logs",
            collect_existing(electron_ai_caches(&r.join("Cursor"), true)),
            true,
            false,
        );
        push(
            "windsurf",
            "Windsurf IDE",
            "AI IDE",
            "Electron, Dawn/GPU shader caches, cached data, VSIXs & Codeium logs",
            collect_existing({
                let mut v = electron_ai_caches(&r.join("Windsurf"), true);
                if let Some(ref p) = profile {
                    v.push(p.join(r".codeium\windsurf\logs"));
                }
                v
            }),
            true,
            false,
        );
        push(
            "antigravity",
            "Antigravity / Gemini",
            "AI IDE",
            "App caches, GPU/Dawn caches, logs, temp files & browser recordings",
            collect_existing({
                let mut v = electron_ai_caches(&r.join("Antigravity"), true);
                if let Some(ref p) = profile {
                    v.push(p.join(r".gemini\antigravity\browser_recordings"));
                    v.push(p.join(r".gemini\tmp"));
                }
                v
            }),
            true,
            false,
        );
        push(
            "claude",
            "Claude Desktop & Code",
            "AI Desktop",
            "Electron caches, GPU cache, debug logs & old Squirrel installer packages",
            collect_existing({
                let mut v = electron_ai_caches(&r.join("Claude"), false);
                if let Some(ref p) = profile {
                    v.push(p.join(r".claude\debug"));
                }
                if let Some(ref l) = local {
                    v.push(l.join(r"AnthropicClaude\packages"));
                }
                v
            }),
            true,
            false,
        );
        push(
            "vscode-ai",
            "VS Code & Copilot",
            "AI IDE",
            "VS Code / Insiders caches, GPU cache, cached extension VSIXs & logs",
            collect_existing({
                let mut v = electron_ai_caches(&r.join("Code"), true);
                v.extend(electron_ai_caches(&r.join("Code - Insiders"), true));
                v
            }),
            true,
            false,
        );
        push(
            "trae",
            "Trae IDE",
            "AI IDE",
            "Electron caches, GPU shader cache, cached data & logs",
            collect_existing(electron_ai_caches(&r.join("Trae"), true)),
            true,
            false,
        );
        push(
            "lmstudio",
            "LM Studio",
            "Local LLM",
            "Electron cache, GPU cache, crash reports & runtime logs (keeps downloaded models)",
            collect_existing({
                let mut v = electron_ai_caches(&r.join("LM Studio"), false);
                if let Some(ref p) = profile {
                    v.push(p.join(r".cache\lm-studio\logs"));
                }
                v
            }),
            true,
            false,
        );
        push(
            "ai-desktop-clients",
            "AI Desktop Clients (Jan / Cherry / Perplexity / Msty)",
            "AI Desktop",
            "Electron, GPU/shader & Service Worker caches for desktop AI chat apps",
            collect_existing({
                let mut v = Vec::new();
                for app in ["Jan", "anythingllm-desktop", "CherryStudio", "Perplexity", "Msty"] {
                    v.extend(electron_ai_caches(&r.join(app), false));
                }
                v
            }),
            true,
            false,
        );
    }

    // CLI Coding Agents & IDE AI Extensions (logs & regenerable caches only — never sessions/auth)
    {
        let mut agent_paths = Vec::new();
        if let Some(ref p) = profile {
            agent_paths.push(p.join(r".codex\log"));
            agent_paths.push(p.join(r".cache\opencode"));
        }
        if let Some(ref l) = local {
            agent_paths.push(l.join(r"opencode\log"));
            agent_paths.push(l.join(r"github-copilot\logs"));
            agent_paths.push(l.join(r"TabNine\logs"));
        }
        if let Some(ref r) = roaming {
            agent_paths.push(r.join(r"Code\User\globalStorage\saoudrizwan.claude-dev\cache"));
            agent_paths.push(r.join(r"Code\User\globalStorage\rooveterinaryinc.roo-cline\cache"));
        }
        push(
            "ai-cli-agents",
            "AI CLI Agents & Extensions (Codex / OpenCode / Copilot / Cline)",
            "AI Agent",
            "CLI agent runtime logs and regenerable extension caches (keeps auth & history)",
            collect_existing(agent_paths),
            true,
            false,
        );
    }

    if let Some(ref l) = local {
        // ChatGPT Desktop (Windows Store package)
        let mut chatgpt_paths = Vec::new();
        if let Ok(entries) = fs::read_dir(l.join("Packages")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with("openai.chatgpt-desktop") {
                    let pkg = entry.path();
                    chatgpt_paths.push(pkg.join("TempState"));
                    chatgpt_paths.extend(electron_ai_caches(
                        &pkg.join(r"LocalCache\Roaming\ChatGPT"),
                        false,
                    ));
                }
            }
        }
        push(
            "chatgpt-desktop",
            "ChatGPT Desktop",
            "AI Desktop",
            "Windows Store ChatGPT app cache, GPU cache, temp state & logs",
            collect_existing(chatgpt_paths),
            true,
            false,
        );

        // Ollama logs + incomplete partial downloads (never touches finished models!)
        let mut ollama_paths = vec![l.join(r"Ollama\logs")];
        if let Some(ref p) = profile {
            let blobs_dir = p.join(r".ollama\models\blobs");
            if let Ok(entries) = fs::read_dir(&blobs_dir) {
                for entry in entries.flatten() {
                    let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if fname.contains("-partial") {
                        ollama_paths.push(entry.path());
                    }
                }
            }
        }
        push(
            "ollama-logs",
            "Ollama Logs & Partial Blobs",
            "Local LLM",
            "Server logs & broken partial model downloads (completed models are safe)",
            collect_existing(ollama_paths),
            true,
            false,
        );

        // Zed & Continue logs
        let mut zed_paths = vec![l.join(r"Zed\logs")];
        if let Some(ref p) = profile {
            zed_paths.push(p.join(r".continue\logs"));
        }
        push(
            "zed-continue",
            "Zed & Continue Logs",
            "AI IDE",
            "Editor & AI assistant runtime logs",
            collect_existing(zed_paths),
            true,
            false,
        );

        push(
            "python-ai-cache",
            "Python AI / Pip, UV & Triton Cache",
            "ML Cache",
            "Cached wheels, HTTP packages & Triton kernel caches (re-downloaded/rebuilt if needed)",
            collect_existing({
                let mut v = vec![
                    l.join(r"pip\cache"),
                    l.join(r"pip\http-v2"),
                    l.join(r"uv\cache"),
                    l.join(r"triton\cache"),
                ];
                if let Some(ref p) = profile {
                    v.push(p.join(r".triton\cache"));
                    v.push(p.join(r".cache\pip"));
                    v.push(p.join(r".cache\uv"));
                }
                v
            }),
            false,
            false,
        );
    }

    if let Some(ref p) = profile {
        push(
            "huggingface",
            "Hugging Face Hub Cache",
            "Model Cache",
            "Downloaded LLM/diffusion weights, Xet & snapshot caches (re-download required if cleaned)",
            collect_existing(vec![
                p.join(r".cache\huggingface\hub"),
                p.join(r".cache\huggingface\assets"),
                p.join(r".cache\huggingface\xet"),
            ]),
            false,
            true,
        );
        push(
            "torch-whisper",
            "PyTorch, Whisper & ONNX Model Cache",
            "Model Cache",
            "Cached PyTorch Hub, Whisper, CLIP & ONNX model weights (re-download required if cleaned)",
            collect_existing(vec![
                p.join(r".cache\torch"),
                p.join(r".cache\whisper"),
                p.join(r".cache\clip"),
                p.join(r".cache\onnxruntime"),
            ]),
            false,
            true,
        );
    }

    use rayon::prelude::*;

    let mut targets: Vec<AiToolTarget> = defs
        .into_par_iter()
        .filter(|spec| !spec.paths.is_empty())
        .map(|spec| {
            let mut total_bytes = 0u64;
            let mut total_files = 0u64;
            let mut folder_details = Vec::with_capacity(spec.paths.len());
            let mut all_samples: Vec<AiFileSample> = Vec::new();

            for path in &spec.paths {
                let (b, f, samples) = dir_stats_with_samples(path, 8);
                total_bytes = total_bytes.saturating_add(b);
                total_files = total_files.saturating_add(f);
                folder_details.push(AiFolderBreakdown {
                    path: path.clone(),
                    label: folder_short_label(path),
                    bytes: b,
                    files: f,
                });
                all_samples.extend(samples);
            }

            folder_details.sort_by_key(|folder| std::cmp::Reverse(folder.bytes));
            all_samples.sort_by_key(|sample| std::cmp::Reverse(sample.bytes));
            all_samples.truncate(8);

            AiToolTarget {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                category: spec.category,
                description: spec.description.to_owned(),
                paths: spec.paths,
                folder_details,
                top_files: all_samples,
                bytes: total_bytes,
                files: total_files,
                default_selected: spec.default_selected && total_bytes > 0,
                is_model_cache: spec.is_model_cache,
            }
        })
        .collect();

    targets.sort_by_key(|target| std::cmp::Reverse(target.bytes));
    targets
}

/// Cleans selected AI targets through the same handle-based engine used by Clean.
pub fn clean_ai_tools(
    targets: &[AiToolTarget],
    selected_ids: &[String],
    dry_run: bool,
) -> AiCleanSummary {
    let categories: Vec<_> = targets
        .iter()
        .filter(|target| selected_ids.contains(&target.id))
        .map(|target| crate::types::CleanCategory {
            id: target.id.clone(),
            name: target.name.clone(),
            description: target.description.clone(),
            group: crate::types::CleanGroup::BrowsersApps,
            open_path: PathBuf::new(),
            paths: target.paths.clone(),
            size_bytes: target.bytes,
            file_count: target.files,
            volume_bytes: Vec::new(),
            scan_note: None,
            top_items: Vec::new(),
            is_advanced: !target.default_selected,
            is_recycle_bin: false,
            requires_admin_hint: false,
        })
        .collect();
    let result = crate::cleaner::clean_categories(&categories, selected_ids, dry_run, None);
    if !dry_run && result.freed_bytes > 0 {
        crate::backend::activity::CLEANED_BYTES.fetch_add(result.freed_bytes, Ordering::Relaxed);
    }
    AiCleanSummary {
        freed_bytes: result.freed_bytes,
        removed_files: result.deleted_files,
        skipped_items: result.skipped_files,
        duration_ms: result.duration_ms,
        dry_run,
    }
}

// ---------------------------------------------------------------------------
// 6. System Doctor Multi-Point Health Diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSeverity {
    Pass,
    Warning,
    Issue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorAction {
    OpenClean,
    OpenOptimize,
    OpenApps,
    OpenControls,
    ElevateAdmin,
}

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub title: String,
    pub summary: String,
    pub severity: CheckSeverity,
    pub action: Option<(DoctorAction, &'static str)>,
}

#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub health_score: u8,
    pub checks: Vec<DoctorCheck>,
}

#[cfg(windows)]
fn query_memory_percent() -> Option<(f32, u64, u64)> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `mem.dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()`.
    unsafe { GlobalMemoryStatusEx(&mut mem).ok()? };
    let total = mem.ullTotalPhys;
    let avail = mem.ullAvailPhys;
    let used = total.saturating_sub(avail);
    let pct = if total > 0 {
        (used as f64 / total as f64 * 100.0) as f32
    } else {
        0.0
    };
    Some((pct, used, total))
}

#[cfg(not(windows))]
fn query_memory_percent() -> Option<(f32, u64, u64)> {
    None
}

#[cfg(windows)]
fn has_pending_reboot() -> bool {
    let hklm = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
    let cbs = hklm
        .open_subkey(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending")
        .is_ok();
    let wu = hklm
        .open_subkey(r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired")
        .is_ok();
    cbs || wu
}

#[cfg(not(windows))]
fn has_pending_reboot() -> bool {
    false
}

/// Runs an 8-point Windows system health diagnostic and returns a scored report.
pub fn run_doctor(monitors: Vec<MonitorInfo>, audio: Option<AudioInfo>) -> DoctorReport {
    let mut checks = Vec::with_capacity(8);
    let mut score: i32 = 100;

    // Run independent I/O- and network-bound checks concurrently so Doctor completes fast.
    let (sys_drive, (dns_ok, ping_ok), (temp_bytes, temp_files)) = std::thread::scope(|s| {
        let net_handle = s.spawn(|| {
            let dns = ("cloudflare.com", 443).to_socket_addrs().is_ok();
            let ping = measure_tcp_ping();
            (dns, ping)
        });
        let temp_handle = s.spawn(|| {
            let temp_dir = std::env::temp_dir();
            dir_stats(&temp_dir)
        });
        let sys_drive = system_drive_space().map(|(free, total)| {
            let root = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
            (root, free, total)
        });
        let net = net_handle.join().unwrap_or((false, None));
        let temp = temp_handle.join().unwrap_or((0, 0));
        (sys_drive, net, temp)
    });

    // 1. System Drive C: Free Space
    if let Some((root, free_bytes, total_bytes)) = sys_drive {
        let free_pct = if total_bytes > 0 {
            (free_bytes as f64 / total_bytes as f64) * 100.0
        } else {
            0.0
        };
        let (sev, action) = if free_pct < 10.0 {
            score -= 22;
            (CheckSeverity::Issue, Some((DoctorAction::OpenClean, "Open Clean")))
        } else if free_pct < 20.0 {
            score -= 10;
            (CheckSeverity::Warning, Some((DoctorAction::OpenClean, "Open Clean")))
        } else {
            (CheckSeverity::Pass, None)
        };
        checks.push(DoctorCheck {
            title: format!("System Drive ({})", root.trim_end_matches('\\')),
            summary: format!(
                "{} free of {} ({free_pct:.1}% available)",
                format_bytes(free_bytes),
                format_bytes(total_bytes)
            ),
            severity: sev,
            action,
        });
    }

    // 2. Memory Pressure
    if let Some((pct, used, total)) = query_memory_percent() {
        let (sev, action) = if pct >= 88.0 {
            score -= 18;
            (CheckSeverity::Issue, Some((DoctorAction::OpenApps, "Review Startup")))
        } else if pct >= 75.0 {
            score -= 8;
            (CheckSeverity::Warning, Some((DoctorAction::OpenApps, "Review Startup")))
        } else {
            (CheckSeverity::Pass, None)
        };
        checks.push(DoctorCheck {
            title: "Memory Pressure".into(),
            summary: format!(
                "{pct:.0}% used ({} / {})",
                format_bytes(used),
                format_bytes(total)
            ),
            severity: sev,
            action,
        });
    }

    // 3. Display & Brightness Control
    if monitors.is_empty() {
        score -= 12;
        checks.push(DoctorCheck {
            title: "Display Drivers".into(),
            summary: "No controllable displays detected".into(),
            severity: CheckSeverity::Issue,
            action: Some((DoctorAction::OpenControls, "Open Controls")),
        });
    } else {
        let gamma_only = monitors
            .iter()
            .filter(|m| m.method == ControlMethod::SoftwareGamma)
            .count();
        let (sev, summary) = if gamma_only == monitors.len() {
            score -= 5;
            (
                CheckSeverity::Warning,
                format!(
                    "{} display(s) using Software Gamma fallback (DDC/CI may be disabled in monitor OSD)",
                    monitors.len()
                ),
            )
        } else {
            (
                CheckSeverity::Pass,
                format!(
                    "{} display(s) active with hardware brightness support",
                    monitors.len()
                ),
            )
        };
        checks.push(DoctorCheck {
            title: "Display Drivers".into(),
            summary,
            severity: sev,
            action: None,
        });
    }

    // 4. Audio Output
    match audio {
        Some(a) if a.muted => {
            checks.push(DoctorCheck {
                title: "Audio Output".into(),
                summary: format!("{} is currently muted ({}%)", a.device_name, a.volume),
                severity: CheckSeverity::Warning,
                action: Some((DoctorAction::OpenControls, "Unmute")),
            });
        }
        Some(a) => {
            checks.push(DoctorCheck {
                title: "Audio Output".into(),
                summary: format!("{} active at {}%", a.device_name, a.volume),
                severity: CheckSeverity::Pass,
                action: None,
            });
        }
        None => {
            score -= 10;
            checks.push(DoctorCheck {
                title: "Audio Output".into(),
                summary: "No active audio output endpoint detected".into(),
                severity: CheckSeverity::Issue,
                action: Some((DoctorAction::OpenControls, "Check Audio")),
            });
        }
    }

    // 5. Network & DNS Connectivity
    match (dns_ok, ping_ok) {
        (true, Some((ms, _))) => {
            checks.push(DoctorCheck {
                title: "Network & DNS".into(),
                summary: format!("Online · DNS resolving · Latency {ms:.0} ms"),
                severity: CheckSeverity::Pass,
                action: None,
            });
        }
        (false, Some((ms, _))) => {
            score -= 10;
            checks.push(DoctorCheck {
                title: "Network & DNS".into(),
                summary: format!("Reachable ({ms:.0} ms) but DNS resolution failed"),
                severity: CheckSeverity::Warning,
                action: Some((DoctorAction::OpenOptimize, "Flush DNS")),
            });
        }
        _ => {
            score -= 15;
            checks.push(DoctorCheck {
                title: "Network & DNS".into(),
                summary: "Offline or blocked from reaching external hosts".into(),
                severity: CheckSeverity::Issue,
                action: Some((DoctorAction::OpenOptimize, "Open Optimize")),
            });
        }
    }

    // 6. User Temp Folder Bloat
    let (sev, action) = if temp_bytes >= 2 * 1024 * 1024 * 1024 {
        score -= 12;
        (CheckSeverity::Issue, Some((DoctorAction::OpenClean, "Clean Temp")))
    } else if temp_bytes >= 500 * 1024 * 1024 {
        score -= 5;
        (CheckSeverity::Warning, Some((DoctorAction::OpenClean, "Clean Temp")))
    } else {
        (CheckSeverity::Pass, None)
    };
    checks.push(DoctorCheck {
        title: "Temporary Files".into(),
        summary: format!("{} across {temp_files} files in %TEMP%", format_bytes(temp_bytes)),
        severity: sev,
        action,
    });

    // 7. Pending Windows Reboot
    if has_pending_reboot() {
        score -= 8;
        checks.push(DoctorCheck {
            title: "Windows Update Reboot".into(),
            summary: "A Windows restart is pending to finish system updates".into(),
            severity: CheckSeverity::Warning,
            action: None,
        });
    } else {
        checks.push(DoctorCheck {
            title: "Windows Update Reboot".into(),
            summary: "No pending system restart detected".into(),
            severity: CheckSeverity::Pass,
            action: None,
        });
    }

    // 8. Privilege Level
    if crate::cleaner::is_elevated() {
        checks.push(DoctorCheck {
            title: "Administrator Access".into(),
            summary: "Running elevated · Direct NTFS $MFT turbo scan & full cleanup enabled".into(),
            severity: CheckSeverity::Pass,
            action: None,
        });
    } else {
        checks.push(DoctorCheck {
            title: "Administrator Access".into(),
            summary: "Standard user mode · Elevate for NTFS $MFT turbo scan & Windows Update cleanup".into(),
            severity: CheckSeverity::Warning,
            action: Some((DoctorAction::ElevateAdmin, "Run as Admin")),
        });
    }

    DoctorReport {
        health_score: score.clamp(0, 100) as u8,
        checks,
    }
}

// ---------------------------------------------------------------------------
// 7. Check for Updates (GitHub Releases)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct UpdateCheckResult {
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: String,
    pub release_notes: String,
    pub status_message: String,
}

/// Parses a version like `"v0.2.0-beta.3"` or `"0.3.0"` into comparable `(major, minor, patch, is_stable, pre_num)`.
pub fn parse_version_tuple(raw: &str) -> (u32, u32, u32, bool, u32) {
    let trimmed = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (trimmed, None),
    };
    let mut parts = core.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let is_stable = pre.is_none();
    let pre_num = pre
        .and_then(|p| p.rsplit('.').next())
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor, patch, is_stable, pre_num)
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    parse_version_tuple(latest) > parse_version_tuple(current)
}

pub fn check_for_updates() -> UpdateCheckResult {
    let current = APP_VERSION.to_owned();

    #[cfg(windows)]
    let response_body =
        super::windows_http::Client::github_api_get(LATEST_RELEASE_API_PATH, Duration::from_secs(8))
            .ok();

    #[cfg(not(windows))]
    let response_body = hidden_command("curl.exe")
        .args([
            "-s",
            "--max-time",
            "8",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: LuminaPro-Updater",
            LATEST_RELEASE_API,
        ])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| out.stdout);

    match response_body {
        Some(body_bytes) => {
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                if let Some(tag) = json.get("tag_name").and_then(|v| v.as_str()) {
                    let html_url = json
                        .get("html_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or(RELEASES_URL)
                        .to_owned();
                    let body = json
                        .get("body")
                        .and_then(|v| v.as_str())
                        .unwrap_or("No release notes provided.")
                        .to_owned();
                    let newer = is_newer_version(&current, tag);
                    let status_message = if newer {
                        format!("A new version ({tag}) is available!")
                    } else {
                        format!("You're up to date (v{current}).")
                    };
                    return UpdateCheckResult {
                        latest_version: Some(tag.to_owned()),
                        update_available: newer,
                        release_url: html_url,
                        release_notes: body,
                        status_message,
                    };
                }
            }
            UpdateCheckResult {
                latest_version: None,
                update_available: false,
                release_url: RELEASES_URL.to_owned(),
                release_notes: String::new(),
                status_message: format!("Running v{current}. No published GitHub release found yet."),
            }
        }
        None => UpdateCheckResult {
            latest_version: None,
            update_available: false,
            release_url: RELEASES_URL.to_owned(),
            release_notes: String::new(),
            status_message: "Could not reach GitHub Releases. Check your internet connection.".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_prerelease_and_stable() {
        assert!(is_newer_version("0.2.0-beta.3", "0.2.0-beta.4"));
        assert!(is_newer_version("0.2.0-beta.3", "v0.2.0"));
        assert!(is_newer_version("0.2.0-beta.3", "v0.3.0"));
        assert!(!is_newer_version("0.2.0-beta.3", "v0.2.0-beta.3"));
        assert!(!is_newer_version("0.2.0-beta.3", "v0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-beta.9"));
    }

    #[test]
    fn format_link_speed_handles_zero_max_and_units() {
        assert_eq!(format_link_speed(0), "—");
        assert_eq!(format_link_speed(u64::MAX), "—");
        assert_eq!(format_link_speed(1_000_000_000), "1 Gbps");
        assert_eq!(format_link_speed(866_700_000), "866.7 Mbps");
        assert_eq!(format_link_speed(100_000_000), "100 Mbps");
        assert_eq!(format_link_speed(100_000), "100 Kbps");
        assert_eq!(format_link_speed(500), "500 bps");
    }

    #[test]
    fn dir_stats_with_samples_measures_parallel_subtrees_and_top_files() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "lumina-ai-stats-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("sub_a")).unwrap();
        fs::create_dir_all(root.join("sub_b\\nested")).unwrap();
        fs::write(root.join("small.bin"), vec![1u8; 10]).unwrap();
        fs::write(root.join("sub_a\\medium.bin"), vec![2u8; 250]).unwrap();
        fs::write(root.join("sub_b\\nested\\largest.bin"), vec![3u8; 1024]).unwrap();
        fs::write(root.join("sub_b\\second.bin"), vec![4u8; 512]).unwrap();

        let (bytes, files, samples) = dir_stats_with_samples(&root, 2);
        assert_eq!(bytes, 10 + 250 + 1024 + 512);
        assert_eq!(files, 4);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].name, "largest.bin");
        assert_eq!(samples[0].bytes, 1024);
        assert_eq!(samples[1].name, "second.bin");
        assert_eq!(samples[1].bytes, 512);

        // Single-file path works directly too (used by Ollama partial blobs).
        let (f_bytes, f_count, f_samples) =
            dir_stats_with_samples(&root.join("sub_b\\second.bin"), 4);
        assert_eq!(f_bytes, 512);
        assert_eq!(f_count, 1);
        assert_eq!(f_samples.len(), 1);
        assert_eq!(f_samples[0].name, "second.bin");

        // Zero-sample mode skips sample collection while preserving exact totals.
        let (z_bytes, z_files) = dir_stats(&root);
        assert_eq!(z_bytes, 10 + 250 + 1024 + 512);
        assert_eq!(z_files, 4);

        fs::remove_dir_all(&root).unwrap();
    }
}
