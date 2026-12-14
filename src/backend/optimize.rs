use std::path::PathBuf;
#[cfg(not(windows))]
use std::sync::atomic::AtomicBool;

pub const RETRIM_INTERVAL_DAYS: u64 = 7;
pub const IMAGE_CHECK_INTERVAL_DAYS: u64 = 30;

#[derive(Clone, Debug)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub struct StartupEntry {
    pub name: String,
    pub target: PathBuf,
    pub source: String,
    #[cfg(windows)]
    signature: String,
}

#[derive(Clone, Debug)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub struct TrimVolume {
    pub letter: String,
    #[cfg(windows)]
    identity: String,
}

pub struct OptimizePreview {
    pub elevated: bool,
    pub backup_directory: Option<PathBuf>,
    pub startup: Vec<StartupEntry>,
    pub startup_error: Option<String>,
    pub trim_volumes: Vec<TrimVolume>,
    pub trim_status: String,
    pub image_due: bool,
    pub image_status: String,
}

/// Fast, non-blocking snapshot of Windows health signals shown in the Optimize dashboard.
#[derive(Clone, Debug, Default)]
pub struct SystemDiagnostics {
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub memory_available_bytes: u64,
    pub memory_percent: f32,
    pub uptime_secs: u64,
    pub pending_reboot: bool,
    pub active_power_plan: Option<String>,
}

#[derive(Clone, Default)]
pub struct OptimizePlan {
    pub restart_shell: bool,
    pub refresh_icons: bool,
    pub flush_dns: bool,
    pub startup: Vec<StartupEntry>,
    pub trim_volumes: Vec<TrimVolume>,
    pub check_image: bool,
}

impl OptimizePlan {
    /// Low-disruption maintenance triggered directly by Quick Optimize.
    pub fn recommended() -> Self {
        Self {
            refresh_icons: true,
            flush_dns: true,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.restart_shell
            && !self.refresh_icons
            && !self.flush_dns
            && self.startup.is_empty()
            && self.trim_volumes.is_empty()
            && !self.check_image
    }
}

/// Extended optimization request wrapping [`OptimizePlan`] with additional safe native actions.
#[derive(Clone, Default)]
pub struct OptimizeRequest {
    pub plan: OptimizePlan,
    /// Safely trims idle working sets of current-user processes to reclaim available RAM.
    pub trim_memory: bool,
    /// Flushes the Windows IPv4/IPv6 ARP neighbor cache (requires Administrator).
    pub flush_arp_cache: bool,
}

impl OptimizeRequest {
    /// Safe one-click Quick Optimize bundle: icon cache refresh, native DNS flush, and RAM trim.
    pub fn quick_recommended() -> Self {
        Self {
            plan: OptimizePlan::recommended(),
            trim_memory: true,
            flush_arp_cache: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.plan.is_empty() && !self.trim_memory && !self.flush_arp_cache
    }

    /// Number of top-level steps that will execute for progress reporting.
    pub fn step_count(&self) -> usize {
        usize::from(self.plan.restart_shell)
            + usize::from(self.plan.refresh_icons)
            + usize::from(self.plan.flush_dns)
            + usize::from(self.trim_memory)
            + usize::from(self.flush_arp_cache)
            + usize::from(!self.plan.startup.is_empty())
            + usize::from(!self.plan.trim_volumes.is_empty())
            + usize::from(self.plan.check_image)
    }
}

/// Live step progress emitted by [`execute_request`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepProgress {
    /// 1-based index of the currently executing step.
    pub step_index: usize,
    /// Total number of steps in this run.
    pub total_steps: usize,
    pub label: &'static str,
}

impl StepProgress {
    /// Returns progress as a clamped `0.0..=1.0` fraction (NaN-safe).
    pub fn fraction(&self) -> f32 {
        if self.total_steps == 0 {
            return 0.0;
        }
        let completed = self.step_index.saturating_sub(1);
        (completed as f32 / self.total_steps as f32).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(windows, derive(serde::Deserialize))]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Outcome {
    Completed,
    Skipped,
    Failed,
}

#[derive(Clone, Debug)]
#[cfg_attr(windows, derive(serde::Deserialize))]
pub struct OperationResult {
    pub label: String,
    pub outcome: Outcome,
    pub detail: String,
}

impl OperationResult {
    fn new(label: impl Into<String>, outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            outcome,
            detail: detail.into(),
        }
    }
}

/// Rich per-action result emitted by [`execute_request`], including timing and reclaimed memory.
#[derive(Clone, Debug)]
pub struct DetailedOperationResult {
    pub result: OperationResult,
    pub duration_ms: u64,
    pub reclaimed_bytes: Option<u64>,
}

impl DetailedOperationResult {
    fn from_result(result: OperationResult, duration_ms: u64, reclaimed_bytes: Option<u64>) -> Self {
        Self {
            result,
            duration_ms,
            reclaimed_bytes,
        }
    }
}

#[cfg(windows)]
pub use native::{diagnose, execute_request, preview};
#[cfg(windows)]
#[allow(unused_imports, reason = "Backward-compatible execute re-export retained alongside execute_request")]
pub use native::execute;
#[cfg(windows)]
pub(crate) use native::powershell;

#[cfg(not(windows))]
pub fn diagnose() -> SystemDiagnostics {
    SystemDiagnostics::default()
}

#[cfg(not(windows))]
pub fn preview() -> Result<OptimizePreview, String> {
    Err("Optimize requires Windows.".into())
}

#[cfg(not(windows))]
pub fn execute(_: OptimizePlan, _: impl FnMut(&'static str), mut report: impl FnMut(OperationResult)) {
    report(OperationResult::new(
        "Optimize",
        Outcome::Skipped,
        "Optimize requires Windows.",
    ));
}

#[cfg(not(windows))]
pub fn execute_request(
    _: OptimizeRequest,
    _: Option<&AtomicBool>,
    _: impl FnMut(StepProgress),
    mut report: impl FnMut(DetailedOperationResult),
) {
    report(DetailedOperationResult::from_result(
        OperationResult::new("Optimize", Outcome::Skipped, "Optimize requires Windows."),
        0,
        None,
    ));
}

/// Expands `%VAR%` environment variables using the current process environment.
fn expand_env_vars(raw: &str) -> String {
    let mut parts = raw.split('%');
    let mut result = parts.next().unwrap_or_default().to_owned();
    while let Some(variable) = parts.next() {
        if let Some(rest) = parts.next() {
            if !variable.is_empty() {
                if let Ok(value) = std::env::var(variable) {
                    result.push_str(&value);
                } else {
                    result.push('%');
                    result.push_str(variable);
                    result.push('%');
                }
            } else {
                result.push_str("%%");
            }
            result.push_str(rest);
        } else {
            result.push('%');
            result.push_str(variable);
        }
    }
    result
}

/// Extracts the leading `.exe` or `.com` executable path from a Windows Run command string.
fn parse_run_executable(command: &str) -> Option<String> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let inner = &rest[..end];
        if inner.contains(['\r', '\n']) {
            return None;
        }
        let after = &rest[end + 1..];
        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            return None;
        }
        inner
    } else {
        let end = trimmed
            .find(char::is_whitespace)
            .unwrap_or(trimmed.len());
        let token = &trimmed[..end];
        if token.contains('"') {
            return None;
        }
        token
    };
    let lower = candidate.to_ascii_lowercase();
    if lower.ends_with(".exe") || lower.ends_with(".com") {
        Some(candidate.to_owned())
    } else {
        None
    }
}

/// Formats a Windows Registry Editor 5.00 `.reg` backup file (UTF-16LE with BOM) for a single
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` string value.
fn format_reg_backup_utf16(run_key: &str, name: &str, reg_type: u32, raw_value: &str) -> Vec<u8> {
    let value_bytes: Vec<u8> = raw_value
        .encode_utf16()
        .chain(std::iter::once(0u16))
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut hex = String::with_capacity(value_bytes.len() * 3 + value_bytes.len() / 8);
    for (idx, byte) in value_bytes.iter().enumerate() {
        if idx > 0 {
            hex.push(',');
            if idx % 24 == 0 {
                hex.push_str("\\\r\n  ");
            }
        }
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    let escaped_name = name.replace('\\', "\\\\").replace('"', "\\\"");
    let content = format!(
        "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\{run_key}]\r\n\"{escaped_name}\"=hex({reg_type}):{hex}\r\n\r\n"
    );
    let mut out = Vec::with_capacity(2 + content.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]); // UTF-16LE BOM
    for unit in content.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

#[cfg(windows)]
mod native {
    use std::collections::HashMap;
    use std::ffi::{c_void, OsStr, OsString};
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::DeserializeOwned, Deserialize, Serialize};
    use windows::core::{w, GUID, Interface, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, BOOL, HANDLE, HLOCAL, RPC_E_CHANGED_MODE, WAIT_ABANDONED,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetFileAttributesW, MoveFileExW, FILE_ATTRIBUTE_OFFLINE,
        FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Power::{PowerGetActiveScheme, PowerReadFriendlyName};
    use windows::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, GetCurrentProcessId, IsProcessCritical, OpenProcess,
        OpenProcessToken, QueryFullProcessImageNameW, ReleaseMutex, TerminateProcess,
        WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_Startup, IShellLinkW, SHChangeNotify,
        SHGetKnownFolderPath, ShellLink, KF_FLAG_DEFAULT, SHCNE_ASSOCCHANGED, SHCNF_FLUSHNOWAIT,
        SHCNF_IDLIST, SLGP_RAWPATH,
    };
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, RegType};
    use winreg::RegKey;

    use super::{
        expand_env_vars, format_reg_backup_utf16, parse_run_executable, DetailedOperationResult,
        OperationResult, OptimizePlan, OptimizePreview, OptimizeRequest, Outcome, StartupEntry,
        StepProgress, SystemDiagnostics, TrimVolume, IMAGE_CHECK_INTERVAL_DAYS,
        RETRIM_INTERVAL_DAYS,
    };
    use crate::types::format_bytes;

    const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
    const DRIVE_FIXED: u32 = 3;
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const PS_PREFIX: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$json = [Console]::In.ReadToEnd()
if ($json) { $request = $json | ConvertFrom-Json }
"#;

    #[link(name = "dnsapi")]
    extern "system" {
        fn DnsFlushResolverCache() -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn K32EmptyWorkingSet(hprocess: HANDLE) -> i32;
        fn ProcessIdToSessionId(dwprocessid: u32, psessionid: *mut u32) -> i32;
    }

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an exclusively owned valid Win32 handle closed once on drop.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct StaGuard(bool);
    impl StaGuard {
        fn enter() -> bool {
            // SAFETY: Initializes STA COM on the current thread; paired with `CoUninitialize` on drop.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            hr != RPC_E_CHANGED_MODE && hr.is_ok()
        }
    }
    impl Drop for StaGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: `self.0` is true only when `CoInitializeEx` succeeded in `StaGuard::enter`.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn query_memory_status() -> Option<(u64, u64, u64)> {
        let mut mem = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: `mem.dwLength` is initialized to `size_of::<MEMORYSTATUSEX>()`.
        unsafe { GlobalMemoryStatusEx(&mut mem) }.ok()?;
        let total = mem.ullTotalPhys;
        let avail = mem.ullAvailPhys.min(total);
        let used = total.saturating_sub(avail);
        Some((used, total, avail))
    }

    fn has_pending_reboot() -> bool {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        hklm.open_subkey(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
        )
        .is_ok()
            || hklm
                .open_subkey(
                    r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
                )
                .is_ok()
    }

    fn query_active_power_plan() -> Option<String> {
        let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
        // SAFETY: `scheme_ptr` receives a `LocalAlloc`-allocated GUID freed below via `LocalFree`.
        let status = unsafe { PowerGetActiveScheme(None, &mut scheme_ptr) };
        if status.0 != 0 || scheme_ptr.is_null() {
            return None;
        }
        // SAFETY: Checked `status == 0` and `!scheme_ptr.is_null()` above.
        let scheme = unsafe { *scheme_ptr };
        // SAFETY: `scheme_ptr` was allocated by `PowerGetActiveScheme` and is freed once after copying.
        let _ = unsafe { LocalFree(HLOCAL(scheme_ptr.cast())) };

        let mut size: u32 = 0;
        // SAFETY: Querying required byte size with `None` buffer and valid `size` out-pointer.
        let _ = unsafe {
            PowerReadFriendlyName(None, Some(&scheme), None, None, None, &mut size)
        };
        if size == 0 || size > 4096 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` has exact writable capacity `size` matching the in/out `size` parameter.
        let status = unsafe {
            PowerReadFriendlyName(
                None,
                Some(&scheme),
                None,
                None,
                Some(buf.as_mut_ptr()),
                &mut size,
            )
        };
        if status.0 != 0 {
            return None;
        }
        let usable = (size as usize).min(buf.len()) / 2;
        let wide: Vec<u16> = buf[..usable * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        let name = String::from_utf16_lossy(&wide[..end]).trim().to_owned();
        (!name.is_empty()).then_some(name)
    }

    /// Collects instantaneous (<2ms) Windows diagnostics for the Optimize dashboard.
    pub fn diagnose() -> SystemDiagnostics {
        let (memory_used_bytes, memory_total_bytes, memory_available_bytes) =
            query_memory_status().unwrap_or((0, 0, 0));
        let memory_percent = if memory_total_bytes > 0 {
            ((memory_used_bytes as f64 / memory_total_bytes as f64) * 100.0).clamp(0.0, 100.0)
                as f32
        } else {
            0.0
        };
        // SAFETY: `GetTickCount64` has no preconditions and returns monotonic milliseconds since boot.
        let uptime_secs = unsafe { GetTickCount64() } / 1000;
        SystemDiagnostics {
            memory_used_bytes,
            memory_total_bytes,
            memory_available_bytes,
            memory_percent,
            uptime_secs,
            pending_reboot: has_pending_reboot(),
            active_power_plan: query_active_power_plan(),
        }
    }

    pub fn preview() -> Result<OptimizePreview, String> {
        let elevated = crate::cleaner::is_elevated();
        let directory = state_directory();
        let backup_directory = directory
            .as_ref()
            .ok()
            .map(|dir| dir.join("Startup Backups"));

        // Run native startup scan and elevated SSD eligibility check concurrently.
        let (startup_res, maintenance) = std::thread::scope(|s| {
            let startup_handle = s.spawn(preview_startup_native);
            let maintenance = if elevated {
                match directory.and_then(|dir| Ok((load_history(&dir)?, unix_now()?))) {
                    Ok((history, now)) => {
                        let (trim, status) = preview_trim(&history, now);
                        let image_due = due(history.image, now, IMAGE_CHECK_INTERVAL_DAYS);
                        let image_status = if image_due {
                            "Due for an image scan"
                        } else {
                            "Scanned within 30 days"
                        };
                        (trim, status, image_due, image_status.into())
                    }
                    Err(error) => (Vec::new(), error.clone(), false, error),
                }
            } else {
                let required = "Administrator access required for eligibility checks".to_owned();
                (Vec::new(), required.clone(), false, required)
            };
            let startup_res = startup_handle
                .join()
                .unwrap_or_else(|_| Err("Startup preview thread panicked.".into()));
            (startup_res, maintenance)
        });

        let (startup, startup_error) = match startup_res {
            Ok(entries) if backup_directory.is_some() => (entries, None),
            Ok(_) => (
                Vec::new(),
                Some("Local AppData is unavailable for startup backups.".into()),
            ),
            Err(error) => (Vec::new(), Some(error)),
        };
        let (trim_volumes, trim_status, image_due, image_status) = maintenance;
        Ok(OptimizePreview {
            elevated,
            backup_directory,
            startup,
            startup_error,
            trim_volumes,
            trim_status,
            image_due,
            image_status,
        })
    }

    #[allow(dead_code, reason = "Backward-compatible execute wrapper retained alongside execute_request")]
    pub fn execute(
        plan: OptimizePlan,
        mut started: impl FnMut(&'static str),
        mut report: impl FnMut(OperationResult),
    ) {
        execute_request(
            OptimizeRequest {
                plan,
                trim_memory: false,
                flush_arp_cache: false,
            },
            None,
            |progress| started(progress.label),
            |detailed| report(detailed.result),
        );
    }

    pub fn execute_request(
        request: OptimizeRequest,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(StepProgress),
        mut on_result: impl FnMut(DetailedOperationResult),
    ) {
        let _lock = match OptimizeLock::take() {
            Ok(lock) => lock,
            Err(error) => {
                on_result(DetailedOperationResult::from_result(
                    OperationResult::new("Optimize", Outcome::Skipped, error),
                    0,
                    None,
                ));
                return;
            }
        };

        let total_steps = request.step_count().max(1);
        let mut step_index = 0usize;
        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));

        let mut advance = |label: &'static str| -> bool {
            if is_cancelled() {
                return false;
            }
            step_index += 1;
            on_progress(StepProgress {
                step_index,
                total_steps,
                label,
            });
            true
        };

        if request.plan.restart_shell {
            if !advance("Restarting Start and Search") {
                return;
            }
            let started = Instant::now();
            let results = restart_shell_native();
            let elapsed = started.elapsed().as_millis() as u64;
            for result in results {
                on_result(DetailedOperationResult::from_result(result, elapsed, None));
            }
        }

        if request.plan.refresh_icons {
            if !advance("Refreshing Windows icons") {
                return;
            }
            let started = Instant::now();
            // SAFETY: `SHChangeNotify` with `SHCNE_ASSOCCHANGED` and null item pointers has no pointer preconditions.
            unsafe {
                SHChangeNotify(
                    SHCNE_ASSOCCHANGED,
                    SHCNF_IDLIST | SHCNF_FLUSHNOWAIT,
                    None,
                    None,
                )
            };
            on_result(DetailedOperationResult::from_result(
                OperationResult::new(
                    "Refresh icon cache",
                    Outcome::Completed,
                    "Sent the icon refresh request to Windows Explorer.",
                ),
                started.elapsed().as_millis() as u64,
                None,
            ));
        }

        if request.plan.flush_dns {
            if !advance("Clearing the DNS cache") {
                return;
            }
            let started = Instant::now();
            let res = operation_result("Refresh DNS cache", flush_dns());
            on_result(DetailedOperationResult::from_result(
                res,
                started.elapsed().as_millis() as u64,
                None,
            ));
        }

        if request.trim_memory {
            if !advance("Reclaiming idle app memory") {
                return;
            }
            on_result(trim_working_sets());
        }

        if request.flush_arp_cache {
            if !advance("Flushing ARP neighbor cache") {
                return;
            }
            let started = Instant::now();
            let res = flush_arp_cache();
            on_result(DetailedOperationResult::from_result(
                res,
                started.elapsed().as_millis() as u64,
                None,
            ));
        }

        if !request.plan.startup.is_empty() {
            if !advance("Cleaning broken startup entries") {
                return;
            }
            let started = Instant::now();
            match clean_startup_native(&request.plan.startup) {
                Ok(results) => {
                    let elapsed = started.elapsed().as_millis() as u64;
                    for result in results {
                        on_result(DetailedOperationResult::from_result(result, elapsed, None));
                    }
                }
                Err(error) => on_result(DetailedOperationResult::from_result(
                    OperationResult::new("Broken startup entries", Outcome::Failed, error),
                    started.elapsed().as_millis() as u64,
                    None,
                )),
            }
        }

        if !request.plan.trim_volumes.is_empty() || request.plan.check_image {
            run_maintenance(
                &request.plan,
                cancel,
                &mut |label| {
                    step_index += 1;
                    on_progress(StepProgress {
                        step_index,
                        total_steps,
                        label,
                    });
                },
                &mut on_result,
            );
        }
    }

    fn flush_dns() -> Result<String, String> {
        // SAFETY: `DnsFlushResolverCache` in `dnsapi.dll` takes no arguments and returns a Win32 BOOL.
        if unsafe { DnsFlushResolverCache() } != 0 {
            return Ok("Cleared the local Windows DNS resolver cache.".into());
        }
        // Fallback to `ipconfig.exe /flushdns` to surface any Windows-specific message.
        let system =
            crate::cleaner::windows_system_directory().map_err(|error| error.to_string())?;
        let output = Command::new(system.join("ipconfig.exe"))
            .arg("/flushdns")
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .map_err(|error| format!("Could not start Windows DNS maintenance. {error}"))?;
        if output.status.success() {
            return Ok("Cleared the local Windows DNS cache.".into());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != "Windows IP Configuration")
            .collect::<Vec<_>>()
            .join(" ");
        let mut message = if detail.is_empty() {
            format!("Windows DNS maintenance returned {}.", output.status)
        } else {
            detail.chars().take(400).collect()
        };
        if !crate::cleaner::is_elevated() {
            message.push_str(" Run Optimize as administrator if Windows requires elevation.");
        }
        Err(message)
    }

    fn flush_arp_cache() -> OperationResult {
        if !crate::cleaner::is_elevated() {
            return OperationResult::new(
                "Flush ARP neighbor cache",
                Outcome::Skipped,
                "Administrator access is required to flush the ARP cache.",
            );
        }
        let system = match crate::cleaner::windows_system_directory() {
            Ok(dir) => dir,
            Err(err) => {
                return OperationResult::new(
                    "Flush ARP neighbor cache",
                    Outcome::Failed,
                    err.to_string(),
                )
            }
        };
        match Command::new(system.join("netsh.exe"))
            .args(["interface", "ip", "delete", "arpcache"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
        {
            Ok(output) if output.status.success() => OperationResult::new(
                "Flush ARP neighbor cache",
                Outcome::Completed,
                "Cleared stale IPv4/IPv6 LAN neighbor cache entries.",
            ),
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stderr)
                    .trim()
                    .to_owned();
                let detail = if text.is_empty() {
                    String::from_utf8_lossy(&output.stdout).trim().to_owned()
                } else {
                    text
                };
                OperationResult::new(
                    "Flush ARP neighbor cache",
                    Outcome::Failed,
                    if detail.is_empty() {
                        format!("netsh returned {}.", output.status)
                    } else {
                        detail.chars().take(300).collect()
                    },
                )
            }
            Err(err) => OperationResult::new(
                "Flush ARP neighbor cache",
                Outcome::Failed,
                format!("Could not run netsh.exe: {err}"),
            ),
        }
    }

    fn is_protected_memory_process(name: &str) -> bool {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "system"
                | "registry"
                | "memory compression"
                | "secure system"
                | "smss.exe"
                | "csrss.exe"
                | "wininit.exe"
                | "winlogon.exe"
                | "services.exe"
                | "lsass.exe"
                | "lsaiso.exe"
                | "dwm.exe"
                | "fontdrvhost.exe"
                | "svchost.exe"
                | "audiodg.exe"
        )
    }

    fn trim_working_sets() -> DetailedOperationResult {
        let started = Instant::now();
        let before = query_memory_status();
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        let mut self_session = 0u32;
        // SAFETY: `self_session` is a valid writable `u32` out-pointer.
        let _ = unsafe { ProcessIdToSessionId(self_pid, &mut self_session) };

        // SAFETY: `CreateToolhelp32Snapshot` returns an owned snapshot handle wrapped immediately in `OwnedHandle`.
        let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
            Ok(handle) => OwnedHandle(handle),
            Err(err) => {
                return DetailedOperationResult::from_result(
                    OperationResult::new(
                        "Reclaim idle RAM",
                        Outcome::Failed,
                        format!("Could not enumerate running processes: {err}"),
                    ),
                    started.elapsed().as_millis() as u64,
                    None,
                );
            }
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut trimmed_count = 0usize;

        // SAFETY: `snapshot.0` is a live process snapshot and `entry.dwSize` matches `PROCESSENTRY32W`.
        if unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok() {
            loop {
                let pid = entry.th32ProcessID;
                if pid > 4 && pid != self_pid {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    if !is_protected_memory_process(&name) {
                        let mut session = u32::MAX;
                        // SAFETY: `session` is a valid writable `u32` out-pointer.
                        let same_session = unsafe { ProcessIdToSessionId(pid, &mut session) } != 0
                            && session == self_session;
                        if same_session {
                            // SAFETY: `OpenProcess` validates `pid` and the handle is wrapped in `OwnedHandle`.
                            if let Ok(proc_handle) = unsafe {
                                OpenProcess(
                                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA,
                                    false,
                                    pid,
                                )
                            } {
                                let proc_handle = OwnedHandle(proc_handle);
                                let mut critical = BOOL(0);
                                // SAFETY: `proc_handle.0` is a live process handle and `critical` is a valid out-pointer.
                                let is_crit =
                                    unsafe { IsProcessCritical(proc_handle.0, &mut critical) }
                                        .is_ok()
                                        && critical.as_bool();
                                // SAFETY: `proc_handle.0` is opened with `PROCESS_SET_QUOTA` and verified non-critical.
                                if !is_crit && unsafe { K32EmptyWorkingSet(proc_handle.0) } != 0 {
                                    trimmed_count += 1;
                                }
                            }
                        }
                    }
                }
                // SAFETY: `snapshot.0` and `entry` remain valid for subsequent process enumeration.
                if unsafe { Process32NextW(snapshot.0, &mut entry) }.is_err() {
                    break;
                }
            }
        }

        let after = query_memory_status();
        let reclaimed = match (before, after) {
            (Some((_, _, avail_before)), Some((_, _, avail_after))) => {
                avail_after.saturating_sub(avail_before)
            }
            _ => 0,
        };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let detail = match (before, after) {
            (Some((_, _, avail_before)), Some((_, _, avail_after))) if reclaimed > 0 => format!(
                "Trimmed idle working sets across {trimmed_count} app(s) · Reclaimed {} available RAM ({} → {} available).",
                format_bytes(reclaimed),
                format_bytes(avail_before),
                format_bytes(avail_after)
            ),
            _ if trimmed_count > 0 => format!(
                "Trimmed idle working sets across {trimmed_count} app(s) (memory was already compact)."
            ),
            _ => "No user background apps required working-set trimming.".into(),
        };

        DetailedOperationResult::from_result(
            OperationResult::new("Reclaim idle RAM", Outcome::Completed, detail),
            elapsed_ms,
            Some(reclaimed),
        )
    }

    fn process_user_sid(process: HANDLE) -> Option<Vec<u8>> {
        let mut token = HANDLE::default();
        // SAFETY: `process` is a valid process handle and `token` is wrapped in `OwnedHandle` on success.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
        let token = OwnedHandle(token);
        let mut needed = 0u32;
        // SAFETY: Sizing query with `None` buffer and valid `needed` out-pointer.
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
        if needed == 0 || needed > 16 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        // SAFETY: `buf` has exact writable capacity `needed` bytes for `TokenUser`.
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
        }
        .ok()?;
        Some(buf)
    }

    fn token_buf_same_user(a: &[u8], b: &[u8]) -> bool {
        if a.len() < size_of::<TOKEN_USER>() || b.len() < size_of::<TOKEN_USER>() {
            return false;
        }
        // SAFETY: `a` and `b` were populated by `GetTokenInformation(TokenUser)` and verified `>= size_of::<TOKEN_USER>()`.
        let sid_a = unsafe { std::ptr::read_unaligned(a.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: Same verified `TokenUser` buffer invariant for `b`.
        let sid_b = unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        if sid_a.0.is_null() || sid_b.0.is_null() {
            return false;
        }
        // SAFETY: Both `PSID` pointers are non-null and point into the live `a`/`b` buffers.
        unsafe { EqualSid(sid_a, sid_b) }.is_ok()
    }

    fn query_process_image(handle: HANDLE) -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `handle` is a live process handle and `buf` has writable capacity `len`.
        unsafe {
            QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
        }
        .ok()?;
        Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
    }

    fn restart_shell_native() -> Vec<OperationResult> {
        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let self_pid = unsafe { GetCurrentProcessId() };
        let mut self_session = 0u32;
        // SAFETY: `self_session` is a valid writable `u32` out-pointer.
        let has_session =
            unsafe { ProcessIdToSessionId(self_pid, &mut self_session) } != 0 && self_session > 0;
        // SAFETY: `GetCurrentProcess` returns the pseudo-handle for the current process.
        let self_token = process_user_sid(unsafe { GetCurrentProcess() });
        let system_apps = std::env::var_os("SystemRoot").map(|root| {
            let mut s = PathBuf::from(root)
                .join("SystemApps")
                .to_string_lossy()
                .to_ascii_lowercase();
            if !s.ends_with('\\') {
                s.push('\\');
            }
            s
        });

        let groups: [(&str, &[&str]); 2] = [
            ("Restart Start menu", &["StartMenuExperienceHost.exe"]),
            (
                "Restart Search",
                &["SearchHost.exe", "SearchApp.exe", "SearchUI.exe"],
            ),
        ];

        let (Some(self_token), Some(system_apps)) = (self_token, system_apps) else {
            return groups
                .iter()
                .map(|(label, _)| {
                    OperationResult::new(
                        *label,
                        Outcome::Skipped,
                        "Could not verify the current Windows session or SystemApps directory.",
                    )
                })
                .collect();
        };
        if !has_session {
            return groups
                .iter()
                .map(|(label, _)| {
                    OperationResult::new(
                        *label,
                        Outcome::Skipped,
                        "No interactive Windows user session was detected.",
                    )
                })
                .collect();
        }

        // SAFETY: `CreateToolhelp32Snapshot` returns an owned snapshot handle wrapped immediately in `OwnedHandle`.
        let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
            Ok(h) => OwnedHandle(h),
            Err(err) => {
                return groups
                    .iter()
                    .map(|(label, _)| {
                        OperationResult::new(
                            *label,
                            Outcome::Failed,
                            format!("Could not enumerate Windows processes: {err}"),
                        )
                    })
                    .collect();
            }
        };

        let mut running: Vec<(u32, String)> = Vec::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: `snapshot.0` is a live process snapshot and `entry.dwSize` matches `PROCESSENTRY32W`.
        if unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if groups
                    .iter()
                    .any(|(_, names)| names.iter().any(|n| n.eq_ignore_ascii_case(&name)))
                {
                    running.push((entry.th32ProcessID, name));
                }
                // SAFETY: `snapshot.0` and `entry` remain valid for subsequent iteration.
                if unsafe { Process32NextW(snapshot.0, &mut entry) }.is_err() {
                    break;
                }
            }
        }

        let mut results = Vec::with_capacity(groups.len());
        for (label, names) in groups {
            let mut details = Vec::new();
            let mut outcome = Outcome::Skipped;

            for (pid, proc_name) in &running {
                if !names.iter().any(|n| n.eq_ignore_ascii_case(proc_name)) {
                    continue;
                }
                let mut session = 0u32;
                // SAFETY: `session` is a valid writable `u32` out-pointer.
                if unsafe { ProcessIdToSessionId(*pid, &mut session) } == 0
                    || session != self_session
                {
                    continue;
                }
                // SAFETY: `OpenProcess` validates `pid` and the returned handle is wrapped in `OwnedHandle`.
                let Ok(handle) = (unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                        false,
                        *pid,
                    )
                }) else {
                    continue;
                };
                let handle = OwnedHandle(handle);
                let Some(proc_token) = process_user_sid(handle.0) else {
                    continue;
                };
                if !token_buf_same_user(&self_token, &proc_token) {
                    continue;
                }
                let Some(image) = query_process_image(handle.0) else {
                    continue;
                };
                let image_lower = image.to_string_lossy().to_ascii_lowercase();
                let leaf_matches = image
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|leaf| names.iter().any(|n| n.eq_ignore_ascii_case(leaf)));
                if !image_lower.starts_with(&system_apps) || !leaf_matches {
                    continue;
                }

                // SAFETY: `handle.0` is verified same-session, same-user-SID, and inside `%SystemRoot%\SystemApps\`.
                match unsafe { TerminateProcess(handle.0, 0) } {
                    Ok(()) => {
                        // SAFETY: `handle.0` was opened with `PROCESS_SYNCHRONIZE`.
                        if unsafe { WaitForSingleObject(handle.0, 4000) } == WAIT_OBJECT_0 {
                            details.push(format!(
                                "{proc_name} ended. Windows starts it again as needed."
                            ));
                            if outcome != Outcome::Failed {
                                outcome = Outcome::Completed;
                            }
                        } else {
                            outcome = Outcome::Failed;
                            details.push(format!(
                                "Windows did not report that {proc_name} exited within 4 seconds."
                            ));
                        }
                    }
                    Err(err) => {
                        outcome = Outcome::Failed;
                        details.push(format!("Could not restart {proc_name}: {err}"));
                    }
                }
            }

            if details.is_empty() {
                details.push(
                    "No matching Windows host was running under this user in the current session."
                        .into(),
                );
            }
            results.push(OperationResult::new(label, outcome, details.join(" ")));
        }
        results
    }

    fn wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn is_fixed_drive_path(path: &Path) -> bool {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        let Prefix::Disk(letter) = prefix.kind() else {
            return false;
        };
        let root: [u16; 4] = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: `root` is a NUL-terminated UTF-16 drive root (`X:\`).
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
    }

    fn get_missing_executable(raw_path: &str) -> Option<PathBuf> {
        let bytes = raw_path.as_bytes();
        if bytes.len() < 4
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || !matches!(bytes[2], b'\\' | b'/')
        {
            return None;
        }
        if raw_path.contains(['%', '*', '?']) || raw_path[2..].contains(':') {
            return None;
        }
        let path = PathBuf::from(raw_path.replace('/', "\\"));
        let ext = path.extension()?.to_str()?;
        if !ext.eq_ignore_ascii_case("exe") && !ext.eq_ignore_ascii_case("com") {
            return None;
        }
        if !is_fixed_drive_path(&path) {
            return None;
        }
        // If target exists (or fails for a reason other than NotFound), do not flag as broken.
        match fs::symlink_metadata(&path) {
            Ok(_) => return None,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound) => {}
            Err(_) => return None,
        }
        // Check existing ancestors for reparse points or offline attributes.
        for ancestor in path.ancestors().skip(1) {
            if ancestor.parent().is_none() {
                break;
            }
            let wide = wide_null(ancestor.as_os_str());
            // SAFETY: `wide` is a NUL-terminated UTF-16 path string.
            let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
            if attrs == INVALID_FILE_ATTRIBUTES {
                continue;
            }
            if attrs & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0 {
                return None;
            }
        }
        Some(path)
    }

    fn startup_folder_path() -> Option<PathBuf> {
        // SAFETY: `FOLDERID_Startup` is a standard known folder GUID; returned buffer is freed below via `CoTaskMemFree`.
        let wide =
            unsafe { SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None) }.ok()?;
        // SAFETY: `wide` is a non-null NUL-terminated UTF-16 string valid until `CoTaskMemFree`.
        let path = PathBuf::from(OsString::from_wide(unsafe { wide.as_wide() }));
        // SAFETY: `wide` was allocated by `SHGetKnownFolderPath` and is freed once after copying.
        unsafe { CoTaskMemFree(Some(wide.0.cast())) };
        if !is_fixed_drive_path(&path) || !path.is_dir() {
            return None;
        }
        for ancestor in path.ancestors() {
            if ancestor.parent().is_none() {
                break;
            }
            let w = wide_null(ancestor.as_os_str());
            // SAFETY: `w` is a NUL-terminated UTF-16 path string.
            let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
            if attrs == INVALID_FILE_ATTRIBUTES
                || attrs & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0
            {
                return None;
            }
        }
        Some(path)
    }

    fn resolve_lnk_target(path: &Path) -> Option<String> {
        let w = wide_null(path.as_os_str());
        // SAFETY: COM STA is initialized by caller's `StaGuard`, `w` is NUL-terminated UTF-16, and `raw` is a writable buffer.
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let persist: IPersistFile = link.cast().ok()?;
            persist.Load(PCWSTR(w.as_ptr()), STGM_READ).ok()?;
            let mut raw = [0u16; 4096];
            link.GetPath(&mut raw, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .ok()?;
            let len = raw.iter().position(|&c| c == 0)?;
            (len > 0).then(|| String::from_utf16_lossy(&raw[..len]))
        }
    }

    fn read_run_entry(key: &RegKey, name: &str) -> Option<StartupEntry> {
        if name.is_empty() || name.chars().any(char::is_control) {
            return None;
        }
        let raw_val = key.get_raw_value(name).ok()?;
        let kind_num: u32 = match raw_val.vtype {
            RegType::REG_SZ => 1,
            RegType::REG_EXPAND_SZ => 2,
            _ => return None,
        };
        let units: Vec<u16> = raw_val
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        let raw = String::from_utf16_lossy(&units[..end]);
        if raw.is_empty() || raw.len() > 4096 {
            return None;
        }
        let command = if kind_num == 2 {
            expand_env_vars(&raw)
        } else {
            raw.clone()
        };
        let exe_str = parse_run_executable(&command)?;
        let target = get_missing_executable(&exe_str)?;
        Some(StartupEntry {
            name: name.to_owned(),
            target,
            source: "Registry Run".into(),
            signature: format!("{kind_num}:{raw}"),
        })
    }

    fn read_startup_shortcut(path: &Path) -> Option<StartupEntry> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file()
            || meta.len() > 65_536
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        {
            return None;
        }
        let target_raw = resolve_lnk_target(path)?;
        let target = get_missing_executable(&target_raw)?;
        let bytes = fs::read(path).ok()?;
        if bytes.len() > 65_536 {
            return None;
        }
        let signature = blake3::hash(&bytes).to_hex().to_string();
        let name = path.file_name()?.to_str()?.to_owned();
        Some(StartupEntry {
            name,
            target,
            source: "Startup folder".into(),
            signature,
        })
    }

    fn preview_startup_native() -> Result<Vec<StartupEntry>, String> {
        let mut entries = Vec::new();
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ) {
            for item in key.enum_values().flatten() {
                if let Some(entry) = read_run_entry(&key, &item.0) {
                    entries.push(entry);
                }
            }
        }
        if let Some(startup_dir) = startup_folder_path() {
            let _sta = StaGuard(StaGuard::enter());
            if let Ok(read_dir) = fs::read_dir(&startup_dir) {
                for dir_entry in read_dir.flatten() {
                    let path = dir_entry.path();
                    if path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                    {
                        if let Some(entry) = read_startup_shortcut(&path) {
                            entries.push(entry);
                        }
                    }
                }
            }
        }
        Ok(entries)
    }

    fn write_verified_backup(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| format!("Could not create startup backup: {e}"))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("Could not write startup backup: {e}"))?;
        drop(file);
        let readback =
            fs::read(path).map_err(|e| format!("Could not verify startup backup: {e}"))?;
        if readback != bytes {
            let _ = fs::remove_file(path);
            return Err("The startup backup could not be verified.".into());
        }
        Ok(())
    }

    fn clean_startup_native(selected: &[StartupEntry]) -> Result<Vec<OperationResult>, String> {
        let backup_dir = state_directory()?.join("Startup Backups");
        check_local_path(&backup_dir)?;
        fs::create_dir_all(&backup_dir)
            .map_err(|e| format!("Could not prepare startup backup directory: {e}"))?;
        check_local_path(&backup_dir)?;

        let _sta = StaGuard(StaGuard::enter());
        let startup_dir = startup_folder_path();
        let mut results = Vec::with_capacity(selected.len());

        for (idx, item) in selected.iter().enumerate() {
            let label = format!("Startup: {}", item.name);
            let stamp = format!(
                "{}-{}-{idx}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );

            let outcome_res: Result<(Outcome, String), String> = if item.source == "Registry Run" {
                let hkcu = RegKey::predef(HKEY_CURRENT_USER);
                match hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_SET_VALUE) {
                    Ok(key) => match read_run_entry(&key, &item.name) {
                        Some(current)
                            if current.signature == item.signature
                                && current.target == item.target =>
                        {
                            let (kind_str, raw_val) = current
                                .signature
                                .split_once(':')
                                .ok_or_else(|| "Invalid startup signature.".to_owned())?;
                            let reg_type = kind_str
                                .parse::<u32>()
                                .map_err(|_| "Invalid registry value type.".to_owned())?;
                            let backup_path = backup_dir.join(format!("{stamp}.reg"));
                            let backup_bytes =
                                format_reg_backup_utf16(RUN_KEY, &current.name, reg_type, raw_val);
                            write_verified_backup(&backup_path, &backup_bytes)?;
                            // Re-verify immediately before deleting.
                            let latest = read_run_entry(&key, &item.name);
                            if latest.is_some_and(|l| {
                                l.signature == item.signature && l.target == item.target
                            }) {
                                key.delete_value(&item.name).map_err(|e| {
                                    format!(
                                        "Could not remove registry value: {e}. Backup path: {}",
                                        backup_path.display()
                                    )
                                })?;
                                Ok((
                                    Outcome::Completed,
                                    format!(
                                        "Removed after verifying backup at {}",
                                        backup_path.display()
                                    ),
                                ))
                            } else {
                                Ok((
                                    Outcome::Skipped,
                                    "The startup entry changed before removal.".into(),
                                ))
                            }
                        }
                        _ => Ok((
                            Outcome::Skipped,
                            "The startup entry changed or its executable became available.".into(),
                        )),
                    },
                    Err(e) => Err(format!("Could not open Registry Run key: {e}")),
                }
            } else if item.source == "Startup folder" {
                let Some(ref dir) = startup_dir else {
                    results.push(OperationResult::new(
                        label,
                        Outcome::Skipped,
                        "Startup folder is unavailable or redirected.",
                    ));
                    continue;
                };
                let is_single_lnk = Path::new(&item.name).file_name().and_then(|n| n.to_str())
                    == Some(item.name.as_str())
                    && Path::new(&item.name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
                if !is_single_lnk {
                    Err("Unexpected startup shortcut name.".into())
                } else {
                    let shortcut_path = dir.join(&item.name);
                    match read_startup_shortcut(&shortcut_path) {
                        Some(current)
                            if current.signature == item.signature
                                && current.target == item.target =>
                        {
                            let bytes = fs::read(&shortcut_path)
                                .map_err(|e| format!("Could not read shortcut: {e}"))?;
                            if blake3::hash(&bytes).to_hex().as_str() != item.signature {
                                Ok((
                                    Outcome::Skipped,
                                    "The startup shortcut changed before backup.".into(),
                                ))
                            } else {
                                let backup_path =
                                    backup_dir.join(format!("{stamp}-{}", item.name));
                                write_verified_backup(&backup_path, &bytes)?;
                                let latest = read_startup_shortcut(&shortcut_path);
                                if latest.is_some_and(|l| {
                                    l.signature == item.signature && l.target == item.target
                                }) {
                                    fs::remove_file(&shortcut_path).map_err(|e| {
                                        format!(
                                            "Could not delete shortcut: {e}. Backup path: {}",
                                            backup_path.display()
                                        )
                                    })?;
                                    Ok((
                                        Outcome::Completed,
                                        format!(
                                            "Removed after verifying backup at {}",
                                            backup_path.display()
                                        ),
                                    ))
                                } else {
                                    Ok((
                                        Outcome::Skipped,
                                        "The startup shortcut changed before removal.".into(),
                                    ))
                                }
                            }
                        }
                        _ => Ok((
                            Outcome::Skipped,
                            "The startup entry changed or its executable became available.".into(),
                        )),
                    }
                }
            } else {
                Ok((
                    Outcome::Skipped,
                    "Unknown startup entry source.".into(),
                ))
            };

            match outcome_res {
                Ok((outcome, detail)) => results.push(OperationResult::new(label, outcome, detail)),
                Err(detail) => results.push(OperationResult::new(label, Outcome::Failed, detail)),
            }
        }

        Ok(results)
    }

    fn operation_result(label: &str, result: Result<String, String>) -> OperationResult {
        match result {
            Ok(detail) => OperationResult::new(label, Outcome::Completed, detail),
            Err(detail) => OperationResult::new(label, Outcome::Failed, detail),
        }
    }

    #[derive(Default, Deserialize, Serialize)]
    struct History {
        trim: HashMap<String, u64>,
        image: Option<u64>,
    }

    #[derive(Deserialize)]
    struct StoragePreview {
        volumes: Vec<TrimVolume>,
        scheduled_trim: Option<u64>,
    }

    fn preview_trim(history: &History, now: u64) -> (Vec<TrimVolume>, String) {
        let data = match powershell::<StoragePreview>(&[STORAGE_FUNCTIONS, STORAGE_PREVIEW], None) {
            Ok(data) => data,
            Err(error) => {
                return (
                    Vec::new(),
                    format!("Storage eligibility unavailable. {error}"),
                )
            }
        };
        if data.volumes.is_empty() {
            return (
                Vec::new(),
                "No mounted fixed volume could be verified as an SSD.".into(),
            );
        }
        let due_volumes = data
            .volumes
            .into_iter()
            .filter(|volume| trim_due(volume, history, data.scheduled_trim, now))
            .collect::<Vec<_>>();
        let status = if due_volumes.is_empty() {
            "No verified SSD is due for retrim".to_owned()
        } else {
            let drives = due_volumes
                .iter()
                .map(|volume| volume.letter.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("Due on {drives}")
        };
        (due_volumes, status)
    }

    fn trim_due(volume: &TrimVolume, history: &History, scheduled: Option<u64>, now: u64) -> bool {
        let latest = history.trim.get(&volume.identity).copied().max(scheduled);
        due(latest, now, RETRIM_INTERVAL_DAYS)
    }

    fn due(latest: Option<u64>, now: u64, days: u64) -> bool {
        latest.is_none_or(|last| now.saturating_sub(last) >= days * SECONDS_PER_DAY)
    }

    fn run_maintenance(
        plan: &OptimizePlan,
        cancel: Option<&AtomicBool>,
        started: &mut impl FnMut(&'static str),
        report: &mut impl FnMut(DetailedOperationResult),
    ) {
        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if !crate::cleaner::is_elevated() {
            report(DetailedOperationResult::from_result(
                OperationResult::new(
                    "Scheduled maintenance",
                    Outcome::Skipped,
                    "Administrator access is required.",
                ),
                0,
                None,
            ));
            return;
        }
        let setup = state_directory().and_then(|dir| Ok((load_history(&dir)?, dir, unix_now()?)));
        let (mut history, directory, now) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                report(DetailedOperationResult::from_result(
                    OperationResult::new("Scheduled maintenance", Outcome::Skipped, error),
                    0,
                    None,
                ));
                return;
            }
        };
        if let Err(error) = save_history(&directory, &history) {
            report(DetailedOperationResult::from_result(
                OperationResult::new("Scheduled maintenance", Outcome::Skipped, error),
                0,
                None,
            ));
            return;
        }

        if !plan.trim_volumes.is_empty() && !is_cancelled() {
            started("Checking and retrimming eligible SSDs");
            let step_start = Instant::now();
            match powershell::<StoragePreview>(&[STORAGE_FUNCTIONS, STORAGE_PREVIEW], None) {
                Ok(data) => {
                    for requested in &plan.trim_volumes {
                        if is_cancelled() {
                            return;
                        }
                        let vol_start = Instant::now();
                        let label = format!("SSD retrim {}", requested.letter);
                        let current = data.volumes.iter().find(|volume| {
                            volume.identity == requested.identity
                                && volume.letter == requested.letter
                        });
                        if current.is_none_or(|volume| {
                            !trim_due(volume, &history, data.scheduled_trim, now)
                        }) {
                            report(DetailedOperationResult::from_result(
                                OperationResult::new(
                                    label,
                                    Outcome::Skipped,
                                    "The selected SSD changed or retrim is no longer due.",
                                ),
                                vol_start.elapsed().as_millis() as u64,
                                None,
                            ));
                            continue;
                        }
                        let input = serde_json::json!({
                            "identity": requested.identity,
                            "letter": requested.letter,
                            "interval_seconds": RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY,
                        });
                        let result = powershell::<OperationResult>(
                            &[STORAGE_FUNCTIONS, RETRIM],
                            Some(&input),
                        );
                        match result {
                            Ok(result) => {
                                if result.outcome == Outcome::Completed {
                                    history.trim.insert(
                                        requested.identity.clone(),
                                        unix_now().unwrap_or(now),
                                    );
                                    persist_history(&directory, &history, report);
                                }
                                report(DetailedOperationResult::from_result(
                                    result,
                                    vol_start.elapsed().as_millis() as u64,
                                    None,
                                ));
                            }
                            Err(error) => report(DetailedOperationResult::from_result(
                                OperationResult::new(label, Outcome::Failed, error),
                                vol_start.elapsed().as_millis() as u64,
                                None,
                            )),
                        }
                    }
                }
                Err(error) => report(DetailedOperationResult::from_result(
                    OperationResult::new("SSD retrim", Outcome::Skipped, error),
                    step_start.elapsed().as_millis() as u64,
                    None,
                )),
            }
        }
        if plan.check_image && !is_cancelled() {
            let img_start = Instant::now();
            if due(history.image, now, IMAGE_CHECK_INTERVAL_DAYS) {
                started("Scanning the Windows image");
                let result = powershell::<String>(&[SCAN_IMAGE], None);
                if result.is_ok() {
                    history.image = Some(unix_now().unwrap_or(now));
                    persist_history(&directory, &history, report);
                }
                report(DetailedOperationResult::from_result(
                    operation_result("Check Windows image", result),
                    img_start.elapsed().as_millis() as u64,
                    None,
                ));
            } else {
                report(DetailedOperationResult::from_result(
                    OperationResult::new(
                        "Check Windows image",
                        Outcome::Skipped,
                        "The Windows image was scanned within 30 days.",
                    ),
                    0,
                    None,
                ));
            }
        }
    }

    fn state_directory() -> Result<PathBuf, String> {
        // SAFETY: `SHGetKnownFolderPath` returns a NUL-terminated PWSTR that is copied and freed via `CoTaskMemFree`.
        let dir = unsafe {
            let wide = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)
                .map_err(|error| {
                    format!("Local AppData is unavailable for Optimize state. {error}")
                })?;
            let path = PathBuf::from(OsString::from_wide(wide.as_wide()));
            CoTaskMemFree(Some(wide.0.cast()));
            path.join("LuminaPro").join("Optimize")
        };
        check_local_path(&dir)?;
        Ok(dir)
    }

    fn check_local_path(path: &Path) -> Result<(), String> {
        if !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        {
            return Err("Optimize state needs a local Windows directory.".into());
        }
        for part in path.ancestors().filter(|part| part.has_root()) {
            match fs::symlink_metadata(part) {
                Ok(attributes)
                    if attributes.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 =>
                {
                    return Err(
                        "The Optimize state path contains a redirected Windows directory.".into(),
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Could not verify the Optimize state path. {error}"))
                }
            }
        }
        Ok(())
    }

    fn unix_now() -> Result<u64, String> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| time.as_secs())
            .map_err(|_| "The Windows clock could not be used for due checks.".into())
    }

    fn load_history(dir: &Path) -> Result<History, String> {
        let path = dir.join("maintenance.json");
        check_local_path(&path)?;
        match fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|_| "Maintenance history could not be read.".into()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(History::default()),
            Err(error) => Err(format!("Maintenance history is unavailable. {error}")),
        }
    }

    fn persist_history(
        dir: &Path,
        history: &History,
        report: &mut impl FnMut(DetailedOperationResult),
    ) {
        if let Err(error) = save_history(dir, history) {
            report(DetailedOperationResult::from_result(
                OperationResult::new("Save maintenance history", Outcome::Failed, error),
                0,
                None,
            ));
        }
    }

    fn save_history(dir: &Path, history: &History) -> Result<(), String> {
        let save = || -> anyhow::Result<()> {
            fs::create_dir_all(dir)?;
            check_local_path(dir).map_err(anyhow::Error::msg)?;
            let temp = dir.join(format!(
                "maintenance-{}-{}.pending",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            ));
            let final_path = dir.join("maintenance.json");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let write_res = (|| -> anyhow::Result<()> {
                serde_json::to_writer(&mut file, history)?;
                file.sync_all()?;
                drop(file);
                let temp_wide = temp
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>();
                let final_wide = final_path
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>();
                // SAFETY: `temp_wide` and `final_wide` are valid NUL-terminated UTF-16 paths.
                unsafe {
                    MoveFileExW(
                        PCWSTR(temp_wide.as_ptr()),
                        PCWSTR(final_wide.as_ptr()),
                        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                    )?;
                }
                Ok(())
            })();
            if write_res.is_err() {
                let _ = fs::remove_file(&temp);
            }
            write_res
        };
        save().map_err(|error| format!("The successful maintenance could not be recorded. {error}"))
    }

    struct OptimizeLock(HANDLE);

    impl OptimizeLock {
        fn take() -> Result<Self, String> {
            // SAFETY: Static UTF-16 mutex name; returned handle is owned and closed via `OptimizeLock::drop` or on error.
            let lock = unsafe { CreateMutexW(None, false, w!("Local\\LuminaPro.Optimize")) }
                .map_err(|error| format!("Could not check for another Optimize run. {error}"))?;
            // SAFETY: `lock` is a valid mutex handle returned by `CreateMutexW`.
            let status = unsafe { WaitForSingleObject(lock, 0) };
            if matches!(status, WAIT_OBJECT_0 | WAIT_ABANDONED) {
                Ok(Self(lock))
            } else {
                // SAFETY: `lock` is closed once on contention before returning `Err`.
                unsafe {
                    let _ = CloseHandle(lock);
                }
                Err("Another Optimize run is in progress or its lock is unavailable.".into())
            }
        }
    }

    impl Drop for OptimizeLock {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an acquired mutex handle owned by `OptimizeLock` and released/closed once on drop.
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub(crate) fn powershell<T: DeserializeOwned>(
        scripts: &[&str],
        input: Option<&serde_json::Value>,
    ) -> Result<T, String> {
        let shell_directory = crate::cleaner::windows_system_directory()
            .map_err(|error| error.to_string())?
            .join("WindowsPowerShell")
            .join("v1.0");
        let script = format!(
            "{PS_PREFIX}\ntry {{\n{}\n}} catch {{\n[Console]::Error.WriteLine($_.Exception.Message)\nexit 1\n}}",
            scripts.join("\n")
        );
        let bytes = script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut child = Command::new(shell_directory.join("powershell.exe"))
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &STANDARD.encode(bytes),
            ])
            .env("PSModulePath", shell_directory.join("Modules"))
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("Could not start Windows PowerShell. {error}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Windows PowerShell input pipe was unavailable.".to_owned())?;
        let sent = input.map_or(Ok(()), |input| serde_json::to_writer(&mut stdin, input));
        drop(stdin);
        let output = child
            .wait_with_output()
            .map_err(|error| format!("Could not receive the Windows result. {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let useful = stderr
                .lines()
                .find(|line| !line.trim().is_empty() && !line.starts_with("#< CLIXML"));
            return Err(match useful.filter(|line| !line.starts_with("<Objs")) {
                Some(line) => line.chars().take(400).collect(),
                None => format!("Windows PowerShell returned {}.", output.status),
            });
        }
        sent.map_err(|error| format!("Could not send the Windows selection. {error}"))?;
        let stdout = output
            .stdout
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .unwrap_or(&output.stdout);
        serde_json::from_slice(stdout)
            .map_err(|error| format!("Windows returned an unreadable result. {error}"))
    }

    const STORAGE_FUNCTIONS: &str = r#"
function Get-FixedSsdVolumes {
    $physical = @(Get-PhysicalDisk)
    foreach ($disk in @(Get-Disk)) {
        if (!$disk.UniqueId -or $disk.IsOffline -or $disk.IsReadOnly -or $disk.BusType -notin 'NVMe', 'SATA', 'SAS', 'ATA', 'RAID') { continue }
        $id = $disk.UniqueId.Trim()
        $physicalMatch = @($physical | Where-Object { $_.UniqueId -and $_.UniqueId.Trim() -eq $id })
        if ($physicalMatch.Count -ne 1 -or $physicalMatch[0].MediaType -ne 'SSD') { continue }
        foreach ($partition in @(Get-Partition -DiskNumber $disk.Number)) {
            if ([string]$partition.DriveLetter -notmatch '^[A-Z]$') { continue }
            $volume = Get-Volume -Partition $partition
            if ($volume.DriveType -ne 'Fixed' -or $volume.HealthStatus -ne 'Healthy' -or $volume.FileSystem -notin 'NTFS', 'ReFS' -or !$volume.UniqueId) { continue }
            [pscustomobject]@{ letter = ([string]$partition.DriveLetter + ':'); identity = ($id + '|' + $volume.UniqueId); volume = $volume }
        }
    }
}

function Get-RecentWindowsOptimization {
    try {
        $task = Get-ScheduledTask -TaskPath '\Microsoft\Windows\Defrag\' -TaskName 'ScheduledDefrag'
        if ($task.State -eq 'Running') { return [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
        $info = Get-ScheduledTaskInfo -TaskPath '\Microsoft\Windows\Defrag\' -TaskName 'ScheduledDefrag'
        if ($info.LastTaskResult -eq 0 -and $info.LastRunTime.Year -ge 2000) {
            return ([DateTimeOffset]$info.LastRunTime).ToUnixTimeSeconds()
        }
    } catch { }
}
"#;

    const STORAGE_PREVIEW: &str = r#"
$volumes = @(Get-FixedSsdVolumes | Select-Object letter, identity)
ConvertTo-Json -InputObject @{ volumes = $volumes; scheduled_trim = Get-RecentWindowsOptimization } -Compress
"#;

    const RETRIM: &str = r#"
$label = 'SSD retrim ' + $request.letter
$result = @{ label = $label; outcome = 'Skipped'; detail = 'The selected volume could no longer be verified as a fixed SSD.' }
$volumes = @(Get-FixedSsdVolumes | Where-Object { $_.identity -ceq $request.identity -and $_.letter -ceq $request.letter })
if ($volumes.Count -eq 1) {
    $last = Get-RecentWindowsOptimization
    if ($null -ne $last -and ([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $last) -lt $request.interval_seconds) {
        $result.detail = 'Windows maintenance started or completed recently. Retrim is no longer due.'
        ConvertTo-Json -InputObject $result -Compress
        return
    }
    Optimize-Volume -InputObject $volumes[0].volume -ReTrim -ErrorAction Stop | Out-Null
    $result.outcome = 'Completed'
    $result.detail = 'Windows completed the retrim.'
}
ConvertTo-Json -InputObject $result -Compress
"#;

    const SCAN_IMAGE: &str = r#"
$result = Repair-WindowsImage -Online -ScanHealth -ErrorAction Stop
if ($null -eq $result.ImageHealthState) { throw 'Windows did not return an image health state.' }
ConvertTo-Json -InputObject ('Windows image health: ' + $result.ImageHealthState) -Compress
"#;

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn maintenance_is_due_at_the_interval_and_after_first_launch() {
            let interval = IMAGE_CHECK_INTERVAL_DAYS * SECONDS_PER_DAY;
            let last = 1000;
            assert!(due(None, last, IMAGE_CHECK_INTERVAL_DAYS));
            assert!(!due(Some(last), last - 1, IMAGE_CHECK_INTERVAL_DAYS));
            assert!(!due(
                Some(last),
                last + interval - 1,
                IMAGE_CHECK_INTERVAL_DAYS
            ));
            assert!(due(Some(last), last + interval, IMAGE_CHECK_INTERVAL_DAYS));
        }

        #[test]
        fn a_recent_windows_run_skips_retrim_at_execution() {
            let fixture = r#"
function Get-FixedSsdVolumes { [pscustomobject]@{identity='fixture';letter='T:';volume='fixture'} }
function Get-RecentWindowsOptimization { [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
function Optimize-Volume { throw 'Unexpected retrim' }
"#;
            let input = serde_json::json!({"identity":"fixture", "letter":"T:", "interval_seconds":RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY});
            let result: OperationResult = powershell(&[fixture, RETRIM], Some(&input)).unwrap();
            assert!(result.outcome == Outcome::Skipped);
            assert!(result.detail.contains("no longer due"));
        }

        #[test]
        fn retrim_respects_the_more_recent_windows_or_app_run() {
            let volume = TrimVolume {
                letter: "C:".into(),
                identity: "disk:volume".into(),
            };
            let mut history = History::default();
            let now = RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY * 2;
            assert!(trim_due(&volume, &history, None, now));
            assert!(!trim_due(&volume, &history, Some(now - 1), now));
            history.trim.insert(volume.identity.clone(), now - 1);
            assert!(!trim_due(&volume, &history, Some(10), now));
        }

        #[test]
        fn diagnose_reads_valid_native_system_metrics() {
            let diag = diagnose();
            assert!(diag.memory_total_bytes > 0);
            assert!(diag.memory_available_bytes <= diag.memory_total_bytes);
            assert!((0.0..=100.0).contains(&diag.memory_percent));
            assert!(diag.uptime_secs > 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_run_executable_handles_quoted_unquoted_and_rejects_non_executables() {
        assert_eq!(
            parse_run_executable(r#""C:\Program Files\App\tool.exe" --minimized"#).as_deref(),
            Some(r"C:\Program Files\App\tool.exe")
        );
        assert_eq!(
            parse_run_executable(r"C:\Tools\helper.com /bg").as_deref(),
            Some(r"C:\Tools\helper.com")
        );
        assert_eq!(parse_run_executable(r"C:\Tools\script.bat"), None);
        assert_eq!(parse_run_executable(""), None);
    }

    #[test]
    fn expand_env_vars_expands_known_and_preserves_unknown() {
        let expanded = expand_env_vars("%SystemRoot%\\System32\\%LUMINA_UNKNOWN_VAR_XYZ%");
        assert!(expanded.contains("System32"));
        assert!(expanded.contains("%LUMINA_UNKNOWN_VAR_XYZ%"));
    }

    #[test]
    fn reg_backup_has_utf16le_bom_and_valid_header() {
        let bytes = format_reg_backup_utf16(
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            r#"My "App""#,
            1,
            r"C:\Missing\app.exe",
        );
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let text = String::from_utf16(&units).unwrap();
        assert!(text.starts_with("Windows Registry Editor Version 5.00"));
        assert!(text.contains(r#""My \"App\""=hex(1):"#));
    }

    #[test]
    fn optimize_request_and_step_progress_helpers_are_consistent() {
        let quick = OptimizeRequest::quick_recommended();
        assert!(!quick.is_empty());
        assert_eq!(quick.step_count(), 3);
        assert!(quick.plan.refresh_icons && quick.plan.flush_dns && quick.trim_memory);
        assert!(!quick.flush_arp_cache);

        let p0 = StepProgress {
            step_index: 1,
            total_steps: 4,
            label: "Step 1",
        };
        assert_eq!(p0.fraction(), 0.0);
        let p2 = StepProgress {
            step_index: 3,
            total_steps: 4,
            label: "Step 3",
        };
        assert!((p2.fraction() - 0.5).abs() < 1e-6);
        let p_zero = StepProgress {
            step_index: 0,
            total_steps: 0,
            label: "Empty",
        };
        assert_eq!(p_zero.fraction(), 0.0);
    }
}
