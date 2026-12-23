//! Background execution helpers: Windows auto-start registry integration and single-instance GUI guard.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Win32 class name of the hidden system tray message window (`src/ui/status_tray.rs`).
#[allow(
    dead_code,
    reason = "Shared tray window class constant aligned with src/ui/status_tray.rs"
)]
pub const TRAY_WINDOW_CLASS_NAME: &str = "LuminaProStatusTray";

/// Main desktop window title used as a fallback target when locating another Lumina Pro instance.
pub const MAIN_WINDOW_TITLE: &str = "Lumina Pro";

/// Custom `WM_APP + 5` message posted to `LuminaProStatusTray` when a secondary GUI launch
/// requests restoring and focusing the already-running instance.
pub const WM_TRAY_ACTIVATE_MAIN: u32 = 0x8000 + 5;

/// Custom `WM_APP + 8` message posted to `LuminaProStatusTray` by a newly elevated instance
/// (`--elevated-relaunch`) as a safety net to ensure the exiting non-elevated instance quits
/// cleanly instead of hiding to the tray.
pub const WM_TRAY_QUIT_FOR_RELAUNCH: u32 = 0x8000 + 8;

/// Process-wide signal set immediately after an elevated relaunch (`ShellExecuteExW("runas")`)
/// succeeds, ensuring `BrightnessApp` bypasses `run_in_background` / close-to-tray interception
/// and exits cleanly on the same frame.
static RELAUNCH_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Marks this process as exiting for an elevated Administrator relaunch and immediately releases
/// the primary GUI single-instance mutex so the newly spawned elevated process can claim it
/// without waiting for UI/GPU teardown.
///
/// MUST only be called after the elevated child process has actually been launched (never when
/// the user cancels UAC).
pub fn request_relaunch_exit() {
    RELAUNCH_EXIT_REQUESTED.store(true, Ordering::Release);
    let _ = release_gui_instance_for_relaunch();
}

/// Returns `true` once [`request_relaunch_exit`] has been triggered in this process.
pub fn is_relaunch_exit_requested() -> bool {
    RELAUNCH_EXIT_REQUESTED.load(Ordering::Acquire)
}

const WIN32_WS_CHILD: u32 = 0x4000_0000;
const WIN32_WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WIN32_WS_EX_TOOLWINDOW: u32 = 0x0000_0080;

/// Returns `true` when an enumerated top-level window matches another process's Lumina Pro
/// main window (including when hidden in the tray with `SW_HIDE`), excluding self, child,
/// GPU dummy windows (e.g. `wgpu Device Class` / `NVOpenGLPbuffer` with `0x04C0_0000`),
/// and tool/overlay windows.
pub(crate) fn is_candidate_main_window(
    owner_pid: u32,
    current_pid: u32,
    title: &str,
    style: u32,
    ex_style: u32,
) -> bool {
    owner_pid != 0
        && owner_pid != current_pid
        && (style & WIN32_WS_CHILD) == 0
        && (style & WIN32_WS_OVERLAPPEDWINDOW) == WIN32_WS_OVERLAPPEDWINDOW
        && (ex_style & WIN32_WS_EX_TOOLWINDOW) == 0
        && title.trim() == MAIN_WINDOW_TITLE
}

/// Action taken by `main.rs` when the single-instance mutex reports another holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingInstanceAction {
    /// Another instance is running and either was activated or this launch is `--background`.
    ExitSilently,
    /// Foreground launch could not locate any tray or main window for the other holder;
    /// retry once and fall back to opening the GUI so the user is never locked out.
    RetryThenFallbackLaunch,
    /// An explicit `--elevated-relaunch` timed out waiting for the previous instance to exit;
    /// proceed directly to launching the elevated GUI instead of silently disappearing.
    LaunchAnyway,
}

/// Decides how GUI startup should react to [`InstanceLock::AlreadyRunning`].
pub fn resolve_existing_instance_action(
    activated_existing: bool,
    start_hidden: bool,
    elevated_relaunch: bool,
) -> ExistingInstanceAction {
    if elevated_relaunch {
        ExistingInstanceAction::LaunchAnyway
    } else if activated_existing || start_hidden {
        ExistingInstanceAction::ExitSilently
    } else {
        ExistingInstanceAction::RetryThenFallbackLaunch
    }
}

/// Encodes an optional `--tab <TAB>` selector into a `WPARAM` value for [`WM_TRAY_ACTIVATE_MAIN`].
pub fn encode_tab_wparam(tab: Option<&str>) -> usize {
    let Some(raw) = tab.map(str::trim) else {
        return 0;
    };
    if raw.eq_ignore_ascii_case("controls") {
        1
    } else if raw.eq_ignore_ascii_case("clean") || raw.eq_ignore_ascii_case("cleaner") {
        2
    } else if raw.eq_ignore_ascii_case("apps") {
        3
    } else if raw.eq_ignore_ascii_case("optimize") {
        4
    } else if raw.eq_ignore_ascii_case("analyze")
        || raw.eq_ignore_ascii_case("explorer")
        || raw.eq_ignore_ascii_case("wiztree")
        || raw
            .split_once(':')
            .is_some_and(|(prefix, _)| {
                prefix.eq_ignore_ascii_case("analyze")
                    || prefix.eq_ignore_ascii_case("explorer")
                    || prefix.eq_ignore_ascii_case("wiztree")
            })
    {
        5
    } else if raw.eq_ignore_ascii_case("status") {
        6
    } else if raw.eq_ignore_ascii_case("charging") || raw.eq_ignore_ascii_case("power") {
        7
    } else if raw.eq_ignore_ascii_case("network") {
        8
    } else if raw.eq_ignore_ascii_case("storage") {
        9
    } else if raw.eq_ignore_ascii_case("system-cleanup") {
        10
    } else if raw.eq_ignore_ascii_case("project-purge")
        || raw.eq_ignore_ascii_case("purge")
        || raw.eq_ignore_ascii_case("clean:project-purge")
    {
        11
    } else if raw.eq_ignore_ascii_case("startup") || raw.eq_ignore_ascii_case("apps:startup") {
        12
    } else if raw.eq_ignore_ascii_case("network:applications") {
        13
    } else {
        0
    }
}

/// Decodes a `WPARAM` value from [`WM_TRAY_ACTIVATE_MAIN`] back to a tab name (`None` = keep current tab).
#[allow(
    dead_code,
    reason = "Shared IPC decoder paired with encode_tab_wparam for status_tray.rs and unit tests"
)]
pub fn decode_tab_wparam(code: usize) -> Option<&'static str> {
    match code {
        1 => Some("controls"),
        2 => Some("clean"),
        3 => Some("apps"),
        4 => Some("optimize"),
        5 => Some("analyze"),
        6 => Some("status"),
        7 => Some("charging"),
        8 => Some("network"),
        9 => Some("storage"),
        10 => Some("system-cleanup"),
        11 => Some("project-purge"),
        12 => Some("startup"),
        13 => Some("network:applications"),
        _ => None,
    }
}

/// Formats the Windows `Run` registry value for `LuminaPro`, safely quoting the executable path
/// and appending `--background` when `start_minimized` is enabled.
pub fn format_auto_start_command(exe_path: &Path, start_minimized: bool) -> String {
    let quoted = format!("\"{}\"", exe_path.display());
    if start_minimized {
        format!("{quoted} --background")
    } else {
        quoted
    }
}

/// Outcome of attempting to claim the primary GUI single-instance lock.
pub enum InstanceLock {
    /// This process is the primary GUI instance; keep the guard alive until GUI exit.
    Primary(#[allow(dead_code, reason = "RAII guard held for the lifetime of the primary GUI process")] SingleInstanceGuard),
    /// Another GUI instance is already running.
    AlreadyRunning {
        /// Whether an existing Lumina Pro tray or main window was located and notified.
        activated_existing: bool,
    },
}

#[cfg(windows)]
pub use windows_impl::{
    acquire_gui_instance, acquire_gui_instance_for_elevated_relaunch, is_auto_start_enabled,
    release_gui_instance_for_relaunch, set_auto_start, sync_auto_start_args, SingleInstanceGuard,
};

#[cfg(not(windows))]
pub struct SingleInstanceGuard;

#[cfg(not(windows))]
pub fn is_auto_start_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_auto_start(_enabled: bool, _start_minimized: bool) -> anyhow::Result<()> {
    anyhow::bail!("Windows auto-start is only supported on Windows.")
}

#[cfg(not(windows))]
pub fn sync_auto_start_args(_start_minimized: bool) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn acquire_gui_instance(_initial_tab: Option<&str>, _activate_existing: bool) -> InstanceLock {
    InstanceLock::Primary(SingleInstanceGuard)
}

#[cfg(not(windows))]
pub fn acquire_gui_instance_for_elevated_relaunch() -> InstanceLock {
    InstanceLock::Primary(SingleInstanceGuard)
}

#[cfg(not(windows))]
pub fn release_gui_instance_for_relaunch() -> bool {
    false
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, Result};
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, WPARAM,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, EnumWindows, FindWindowW, GetWindowLongW,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, PostMessageW, SetForegroundWindow,
        ShowWindowAsync, GWL_EXSTYLE, GWL_STYLE, SW_RESTORE, SW_SHOW, WM_NULL,
    };
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
    use winreg::RegKey;

    use super::{
        encode_tab_wparam, format_auto_start_command, is_candidate_main_window, InstanceLock,
        TRAY_WINDOW_CLASS_NAME, WM_TRAY_ACTIVATE_MAIN, WM_TRAY_QUIT_FOR_RELAUNCH,
    };

    const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE_NAME: &str = "LuminaPro";
    const SINGLE_INSTANCE_MUTEX: &str = r"Local\LuminaPro.SingleInstance.v1";
    const RELAUNCH_HANDOFF_TIMEOUT: Duration = Duration::from_millis(3500);
    const RELAUNCH_HANDOFF_POLL: Duration = Duration::from_millis(25);

    /// Owns the live `SINGLE_INSTANCE_MUTEX` handle for the primary GUI process so
    /// [`release_gui_instance_for_relaunch`] can release it immediately after spawning an
    /// elevated child, without risking double-close in [`SingleInstanceGuard::drop`].
    static PRIMARY_MUTEX_HANDLE: AtomicIsize = AtomicIsize::new(0);

    /// RAII wrapper over the Windows named mutex representing the primary GUI instance.
    pub struct SingleInstanceGuard {
        is_global: bool,
        local_handle: AtomicIsize,
    }

    impl SingleInstanceGuard {
        fn global(handle: HANDLE) -> Self {
            let prev = PRIMARY_MUTEX_HANDLE.swap(handle.0 as isize, Ordering::AcqRel);
            if prev != 0 {
                // SAFETY: `prev` was an owned mutex handle stored by an earlier primary acquisition.
                let _ = unsafe { CloseHandle(HANDLE(prev as *mut c_void)) };
            }
            Self {
                is_global: true,
                local_handle: AtomicIsize::new(0),
            }
        }

        fn local(handle: HANDLE) -> Self {
            Self {
                is_global: false,
                local_handle: AtomicIsize::new(handle.0 as isize),
            }
        }

        /// Releases this guard's underlying mutex handle early. Safe to call multiple times.
        #[cfg(test)]
        pub(super) fn release_now(&self) -> bool {
            if self.is_global {
                release_gui_instance_for_relaunch()
            } else {
                let raw = self.local_handle.swap(0, Ordering::AcqRel);
                if raw != 0 {
                    // SAFETY: `raw` is an exclusively owned mutex handle swapped out once.
                    let _ = unsafe { CloseHandle(HANDLE(raw as *mut c_void)) };
                    true
                } else {
                    false
                }
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if self.is_global {
                let _ = release_gui_instance_for_relaunch();
            } else {
                let raw = self.local_handle.swap(0, Ordering::AcqRel);
                if raw != 0 {
                    // SAFETY: `raw` is an exclusively owned mutex handle created by `CreateMutexW`,
                    // closed once when the guard drops.
                    let _ = unsafe { CloseHandle(HANDLE(raw as *mut c_void)) };
                }
            }
        }
    }

    /// Immediately releases the primary GUI single-instance mutex handle held by this process.
    /// Safe to call multiple times (at most one `CloseHandle` is ever executed).
    pub fn release_gui_instance_for_relaunch() -> bool {
        let raw = PRIMARY_MUTEX_HANDLE.swap(0, Ordering::AcqRel);
        if raw != 0 {
            // SAFETY: `raw` was stored by `SingleInstanceGuard::global` and atomically swapped out once.
            let _ = unsafe { CloseHandle(HANDLE(raw as *mut c_void)) };
            true
        } else {
            false
        }
    }

    /// Returns `true` when `HKCU\...\Run\LuminaPro` is configured to launch on Windows sign-in.
    pub fn is_auto_start_enabled() -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok(key) = hkcu.open_subkey_with_flags(RUN_KEY_PATH, KEY_READ) else {
            return false;
        };
        key.get_value::<String, _>(RUN_VALUE_NAME)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    }

    /// Enables or disables starting Lumina Pro on Windows sign-in (current user, no Admin needed).
    pub fn set_auto_start(enabled: bool, start_minimized: bool) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if enabled {
            let exe = std::env::current_exe().context("Locate current lumina-pro executable")?;
            anyhow::ensure!(exe.is_absolute(), "Current executable path must be absolute");
            let command = format_auto_start_command(&exe, start_minimized);
            let (key, _) = hkcu
                .create_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE)
                .context("Open Windows Run registry key")?;
            key.set_value(RUN_VALUE_NAME, &command)
                .context("Write LuminaPro auto-start registry entry")?;
        } else {
            match hkcu.open_subkey_with_flags(RUN_KEY_PATH, KEY_SET_VALUE) {
                Ok(key) => match key.delete_value(RUN_VALUE_NAME) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(err).context("Remove LuminaPro auto-start registry entry");
                    }
                },
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err).context("Open Windows Run registry key"),
            }
        }
        Ok(())
    }

    /// Updates the existing `Run` command line with/without `--background` if auto-start is enabled.
    pub fn sync_auto_start_args(start_minimized: bool) -> Result<()> {
        if is_auto_start_enabled() {
            set_auto_start(true, start_minimized)?;
        }
        Ok(())
    }

    /// Acquires the named GUI single-instance mutex. If another GUI instance is already running
    /// and `activate_existing` is `true`, notifies its hidden tray window to restore and focus.
    pub fn acquire_gui_instance(initial_tab: Option<&str>, activate_existing: bool) -> InstanceLock {
        acquire_named_mutex_internal(SINGLE_INSTANCE_MUTEX, true, initial_tab, activate_existing)
    }

    /// Acquires the primary GUI single-instance mutex during an `--elevated-relaunch` handoff.
    ///
    /// Unlike [`acquire_gui_instance`], this NEVER focuses the previous non-elevated instance and
    /// exits. Instead, if the exiting instance still holds the mutex for a few milliseconds, it
    /// posts [`WM_TRAY_QUIT_FOR_RELAUNCH`] as a safety net and retries in a bounded loop until
    /// ownership transfers cleanly.
    pub fn acquire_gui_instance_for_elevated_relaunch() -> InstanceLock {
        acquire_named_mutex_for_relaunch(
            SINGLE_INSTANCE_MUTEX,
            true,
            RELAUNCH_HANDOFF_TIMEOUT,
            RELAUNCH_HANDOFF_POLL,
            true,
        )
    }

    #[cfg(test)]
    pub(super) fn acquire_named_mutex(
        mutex_name: &str,
        initial_tab: Option<&str>,
        activate_existing: bool,
    ) -> InstanceLock {
        acquire_named_mutex_internal(mutex_name, false, initial_tab, activate_existing)
    }

    fn acquire_named_mutex_internal(
        mutex_name: &str,
        is_global: bool,
        initial_tab: Option<&str>,
        activate_existing: bool,
    ) -> InstanceLock {
        let wide_name = HSTRING::from(mutex_name);
        // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 `HSTRING`; returned handle is
        // either wrapped in `SingleInstanceGuard` or closed immediately below.
        let Ok(handle) = (unsafe { CreateMutexW(None, false, &wide_name) }) else {
            return InstanceLock::Primary(SingleInstanceGuard::local(HANDLE::default()));
        };
        // SAFETY: `GetLastError` reads this thread's Win32 error set immediately by `CreateMutexW`.
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` is our duplicate handle to the existing mutex; close before returning.
            let _ = unsafe { CloseHandle(handle) };
            let activated_existing = if activate_existing {
                activate_running_instance(initial_tab)
            } else {
                false
            };
            return InstanceLock::AlreadyRunning { activated_existing };
        }
        let guard = if is_global {
            SingleInstanceGuard::global(handle)
        } else {
            SingleInstanceGuard::local(handle)
        };
        InstanceLock::Primary(guard)
    }

    pub(super) fn acquire_named_mutex_for_relaunch(
        mutex_name: &str,
        is_global: bool,
        timeout: Duration,
        poll_interval: Duration,
        signal_tray: bool,
    ) -> InstanceLock {
        let wide_name = HSTRING::from(mutex_name);
        let class_name = HSTRING::from(TRAY_WINDOW_CLASS_NAME);
        let current_pid = std::process::id();
        let deadline = Instant::now() + timeout;
        let step = poll_interval.max(Duration::from_millis(5));
        let mut attempt = 0usize;

        loop {
            // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 `HSTRING`.
            let Ok(handle) = (unsafe { CreateMutexW(None, false, &wide_name) }) else {
                return InstanceLock::Primary(SingleInstanceGuard::local(HANDLE::default()));
            };
            // SAFETY: `GetLastError` reads the error set immediately by `CreateMutexW`.
            let last_err = unsafe { GetLastError() };
            if last_err != ERROR_ALREADY_EXISTS {
                let guard = if is_global {
                    SingleInstanceGuard::global(handle)
                } else {
                    SingleInstanceGuard::local(handle)
                };
                return InstanceLock::Primary(guard);
            }
            // SAFETY: `handle` is a duplicate reference to the existing mutex; close before retrying.
            let _ = unsafe { CloseHandle(handle) };

            if signal_tray && attempt.is_multiple_of(10) {
                let _ = try_signal_tray_quit_for_relaunch(&class_name, current_pid);
            }

            if Instant::now() >= deadline {
                return InstanceLock::AlreadyRunning {
                    activated_existing: false,
                };
            }
            attempt = attempt.saturating_add(1);
            thread::sleep(step);
        }
    }

    fn try_signal_tray_quit_for_relaunch(class_name: &HSTRING, current_pid: u32) -> bool {
        // SAFETY: `class_name` is a valid NUL-terminated UTF-16 `HSTRING`.
        let Ok(hwnd) = (unsafe { FindWindowW(class_name, PCWSTR::null()) }) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let mut target_pid = 0u32;
        // SAFETY: `hwnd` was returned by `FindWindowW` and `target_pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut target_pid)) };
        if target_pid == 0 || target_pid == current_pid {
            return false;
        }
        // SAFETY: `hwnd` is another Lumina Pro instance's hidden tray window; posting
        // `WM_TRAY_QUIT_FOR_RELAUNCH` triggers its clean exit path (bypassing close-to-tray).
        unsafe { PostMessageW(hwnd, WM_TRAY_QUIT_FOR_RELAUNCH, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    struct OtherMainSearch {
        current_pid: u32,
        found: Option<(HWND, u32)>,
    }

    // SAFETY: Invoked synchronously by Win32 `EnumWindows` with `lparam` pointing to a live
    // `OtherMainSearch` struct on the caller's stack.
    unsafe extern "system" fn enum_other_main_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        let state = &mut *(lparam.0 as *mut OtherMainSearch);
        let mut owner_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut owner_pid));
        if owner_pid == 0 || owner_pid == state.current_pid {
            return BOOL(1);
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (style & super::WIN32_WS_CHILD) != 0
            || (style & super::WIN32_WS_OVERLAPPEDWINDOW) != super::WIN32_WS_OVERLAPPEDWINDOW
            || (ex_style & super::WIN32_WS_EX_TOOLWINDOW) != 0
        {
            return BOOL(1);
        }
        let mut title_buf = [0u16; 64];
        let len = GetWindowTextW(hwnd, &mut title_buf);
        if len <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title_buf[..len as usize]);
        if is_candidate_main_window(owner_pid, state.current_pid, &title, style, ex_style) {
            state.found = Some((hwnd, owner_pid));
            return BOOL(0);
        }
        BOOL(1)
    }

    fn try_activate_tray_window(class_name: &HSTRING, tab_wparam: usize, current_pid: u32) -> bool {
        // SAFETY: `class_name` is a valid NUL-terminated UTF-16 `HSTRING`.
        let Ok(hwnd) = (unsafe { FindWindowW(class_name, PCWSTR::null()) }) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let mut target_pid = 0u32;
        // SAFETY: `hwnd` was returned by `FindWindowW` and `target_pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut target_pid)) };
        if target_pid == 0 || target_pid == current_pid {
            return false;
        }
        // SAFETY: Grants foreground activation permission to the primary instance PID.
        let _ = unsafe { AllowSetForegroundWindow(target_pid) };
        // SAFETY: `hwnd` is the tray message window; `WM_TRAY_ACTIVATE_MAIN` carries only an integer tab code.
        unsafe { PostMessageW(hwnd, WM_TRAY_ACTIVATE_MAIN, WPARAM(tab_wparam), LPARAM(0)) }.is_ok()
    }

    fn try_activate_other_main_window(current_pid: u32) -> bool {
        let mut search = OtherMainSearch {
            current_pid,
            found: None,
        };
        let lparam = LPARAM((&mut search as *mut OtherMainSearch) as isize);
        // SAFETY: `search` lives on the stack for the entire synchronous `EnumWindows` call.
        let _ = unsafe { EnumWindows(Some(enum_other_main_window_proc), lparam) };
        let Some((hwnd, target_pid)) = search.found else {
            return false;
        };
        // SAFETY: Grants foreground activation permission to the owning Lumina Pro process.
        let _ = unsafe { AllowSetForegroundWindow(target_pid) };
        // SAFETY: `hwnd` was discovered for another process's Lumina Pro main window; uses
        // non-blocking `ShowWindowAsync` and `PostMessageW(WM_NULL)` to restore and wake winit.
        unsafe {
            let cmd = if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindowAsync(hwnd, cmd);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        }
        true
    }

    fn activate_running_instance(initial_tab: Option<&str>) -> bool {
        let tab_wparam = encode_tab_wparam(initial_tab);
        let class_name = HSTRING::from(TRAY_WINDOW_CLASS_NAME);
        let current_pid = std::process::id();

        // Brief retry in case the primary instance was just launched moments ago and is still
        // registering its hidden tray message window. Prefer tray IPC on early attempts so
        // `--tab` selection is preserved, then also fall back to direct main-window activation
        // if no tray window exists.
        for attempt in 0..12 {
            if try_activate_tray_window(&class_name, tab_wparam, current_pid) {
                return true;
            }
            if attempt >= 3 && try_activate_other_main_window(current_pid) {
                return true;
            }
            if attempt < 11 {
                thread::sleep(Duration::from_millis(30));
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn tab_wparam_round_trips_all_supported_tabs() {
        assert_eq!(encode_tab_wparam(None), 0);
        assert_eq!(decode_tab_wparam(0), None);
        for (name, expected_code) in [
            ("controls", 1),
            ("clean", 2),
            ("apps", 3),
            ("optimize", 4),
            ("analyze", 5),
            ("status", 6),
            ("charging", 7),
            ("network", 8),
            ("storage", 9),
            ("system-cleanup", 10),
            ("project-purge", 11),
            ("startup", 12),
            ("network:applications", 13),
        ] {
            let code = encode_tab_wparam(Some(name));
            assert_eq!(code, expected_code, "tab {name}");
            assert_eq!(decode_tab_wparam(code), Some(name));
            assert_eq!(
                encode_tab_wparam(Some(&name.to_ascii_uppercase())),
                expected_code
            );
        }
        // Aliases map to canonical codes.
        assert_eq!(encode_tab_wparam(Some("cleaner")), 2);
        assert_eq!(encode_tab_wparam(Some("wiztree")), 5);
        assert_eq!(encode_tab_wparam(Some(r"analyze:D:\Projects")), 5);
        assert_eq!(encode_tab_wparam(Some("power")), 7);
        assert_eq!(encode_tab_wparam(Some("purge")), 11);
        assert_eq!(encode_tab_wparam(Some("clean:project-purge")), 11);
        assert_eq!(encode_tab_wparam(Some("apps:startup")), 12);
        assert_eq!(encode_tab_wparam(Some("unknown-tab")), 0);
        assert_eq!(decode_tab_wparam(999), None);
    }

    #[test]
    fn format_auto_start_command_quotes_paths_with_spaces_and_background_flag() {
        let exe = PathBuf::from(r"C:\Program Files\Lumina Pro\lumina-pro.exe");
        assert_eq!(
            format_auto_start_command(&exe, false),
            r#""C:\Program Files\Lumina Pro\lumina-pro.exe""#
        );
        assert_eq!(
            format_auto_start_command(&exe, true),
            r#""C:\Program Files\Lumina Pro\lumina-pro.exe" --background"#
        );
    }

    #[cfg(windows)]
    #[test]
    fn single_instance_mutex_blocks_second_holder_and_releases_on_drop() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!(r"Local\LuminaPro.TestSingleInstance.{}.{stamp}", std::process::id());

        let first = windows_impl::acquire_named_mutex(&name, None, false);
        assert!(matches!(first, InstanceLock::Primary(_)));

        let second = windows_impl::acquire_named_mutex(&name, Some("status"), false);
        assert!(matches!(
            second,
            InstanceLock::AlreadyRunning {
                activated_existing: false
            }
        ));

        drop(first);

        let third = windows_impl::acquire_named_mutex(&name, None, false);
        assert!(matches!(third, InstanceLock::Primary(_)));
    }

    #[test]
    fn candidate_main_window_filters_self_toolwindows_child_and_wrong_titles() {
        const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
        const WS_VISIBLE: u32 = 0x1000_0000;
        const WINIT_MAIN_STYLE: u32 = 0x06CF_0000;
        const WGPU_DUMMY_STYLE: u32 = 0x04C0_0000;

        // Hidden-in-tray top-level Lumina Pro window in another process matches (both raw and winit style).
        assert!(is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW,
            0
        ));
        assert!(is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WINIT_MAIN_STYLE,
            0
        ));
        // Visible Lumina Pro window in another process also matches.
        assert!(is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            0
        ));
        // GPU dummy windows (e.g. `wgpu Device Class` / `NVOpenGLPbuffer` with 0x04C0_0000) are rejected.
        assert!(!is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WGPU_DUMMY_STYLE,
            0
        ));
        // Same process or PID 0 is excluded.
        assert!(!is_candidate_main_window(
            100,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW,
            0
        ));
        assert!(!is_candidate_main_window(
            0,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW,
            0
        ));
        // Toolwindows (tray window / floating overlays) and child windows are excluded.
        assert!(!is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW,
            WIN32_WS_EX_TOOLWINDOW
        ));
        assert!(!is_candidate_main_window(
            200,
            100,
            "Lumina Pro",
            WS_OVERLAPPEDWINDOW | WIN32_WS_CHILD,
            0
        ));
        // Unrelated titles are excluded.
        assert!(!is_candidate_main_window(
            200,
            100,
            "Lumina Pro Status",
            WS_OVERLAPPEDWINDOW,
            0
        ));
        assert!(!is_candidate_main_window(
            200,
            100,
            "",
            WS_OVERLAPPEDWINDOW,
            0
        ));
    }

    #[cfg(windows)]
    #[test]
    fn elevated_relaunch_handoff_waits_for_previous_holder_release() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!(r"Local\LuminaPro.TestRelaunchHandoff.{}.{stamp}", std::process::id());

        let first = windows_impl::acquire_named_mutex(&name, None, false);
        let guard = match first {
            InstanceLock::Primary(g) => Arc::new(Mutex::new(Some(g))),
            InstanceLock::AlreadyRunning { .. } => panic!("expected initial mutex acquisition"),
        };

        let releaser = Arc::clone(&guard);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            if let Some(g) = releaser.lock().unwrap().as_ref() {
                assert!(g.release_now(), "expected first early release to close handle");
                assert!(!g.release_now(), "second early release must be an idempotent no-op");
            }
        });

        let acquired = windows_impl::acquire_named_mutex_for_relaunch(
            &name,
            false,
            Duration::from_secs(2),
            Duration::from_millis(15),
            false,
        );
        handle.join().unwrap();
        assert!(
            matches!(acquired, InstanceLock::Primary(_)),
            "elevated relaunch should acquire mutex once previous instance releases it"
        );
    }

    #[cfg(windows)]
    #[test]
    fn elevated_relaunch_handoff_respects_timeout_without_hanging() {
        use std::time::Duration;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!(r"Local\LuminaPro.TestRelaunchTimeout.{}.{stamp}", std::process::id());

        let _holder = windows_impl::acquire_named_mutex(&name, None, false);
        assert!(matches!(_holder, InstanceLock::Primary(_)));

        let res = windows_impl::acquire_named_mutex_for_relaunch(
            &name,
            false,
            Duration::from_millis(50),
            Duration::from_millis(10),
            false,
        );
        assert!(matches!(
            res,
            InstanceLock::AlreadyRunning {
                activated_existing: false
            }
        ));
    }

    #[test]
    fn existing_instance_policy_exits_when_activated_or_background_and_recovers_otherwise() {
        assert_eq!(
            resolve_existing_instance_action(true, false, false),
            ExistingInstanceAction::ExitSilently
        );
        assert_eq!(
            resolve_existing_instance_action(true, true, false),
            ExistingInstanceAction::ExitSilently
        );
        assert_eq!(
            resolve_existing_instance_action(false, true, false),
            ExistingInstanceAction::ExitSilently
        );
        assert_eq!(
            resolve_existing_instance_action(false, false, false),
            ExistingInstanceAction::RetryThenFallbackLaunch
        );
        // Elevated relaunch never silently exits into an old non-elevated instance.
        assert_eq!(
            resolve_existing_instance_action(false, false, true),
            ExistingInstanceAction::LaunchAnyway
        );
        assert_eq!(
            resolve_existing_instance_action(true, true, true),
            ExistingInstanceAction::LaunchAnyway
        );
    }
}
