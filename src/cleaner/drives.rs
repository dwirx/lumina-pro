use std::path::{Path, PathBuf};

use crate::cleaner::scanner::normalize_display_path;
use crate::cleaner::targets::is_protected_root;
use crate::types::{CleanerError, DriveInfo};

#[cfg(windows)]
const DRIVE_REMOVABLE: u32 = 2;
#[cfg(windows)]
const DRIVE_FIXED: u32 = 3;
#[cfg(windows)]
const DRIVE_REMOTE: u32 = 4;
#[cfg(windows)]
const DRIVE_CDROM: u32 = 5;
#[cfg(windows)]
const DRIVE_RAMDISK: u32 = 6;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Strips the Win32 extended-length prefix (`\\?\` or `\\?\UNC\`) for user-facing display
/// and `explorer.exe` / Shell API invocation.
pub(crate) fn strip_extended_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Enumerates all mounted Windows logical drives using Win32 Storage APIs,
/// sorted with `C:\` first, then fixed drives, then other drives alphabetically.
#[cfg(windows)]
pub fn list_drives() -> Vec<DriveInfo> {
    list_drives_impl(false)
}

#[cfg(windows)]
pub(super) fn list_fixed_drives() -> Vec<DriveInfo> {
    list_drives_impl(true)
}

/// Fast enumeration of fixed local drive roots (e.g. `"C:\\"`, `"D:\\"`) without querying
/// volume labels or free-space counters.
#[cfg(windows)]
pub(super) fn list_fixed_drive_roots() -> Vec<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDriveStringsW};

    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a writable UTF-16 slice passed by length to `GetLogicalDriveStringsW`.
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 || len > buf.len() {
        return Vec::new();
    }
    let mut roots = Vec::new();
    for slice in buf[..len].split(|&c| c == 0) {
        if slice.is_empty() || slice.len() > 8 {
            continue;
        }
        let mut root_w = [0u16; 9];
        root_w[..slice.len()].copy_from_slice(slice);
        // SAFETY: `root_w` is zero-initialized with length 9 and `slice.len() <= 8`, so it is NUL-terminated UTF-16.
        if unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) } == DRIVE_FIXED {
            roots.push(String::from_utf16_lossy(slice));
        }
    }
    roots
}

#[cfg(windows)]
fn list_drives_impl(fixed_only: bool) -> Vec<DriveInfo> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
    };

    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a writable UTF-16 slice passed by length to `GetLogicalDriveStringsW`.
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 || len > buf.len() {
        return Vec::new();
    }

    let mut drives = Vec::new();
    for slice in buf[..len].split(|&c| c == 0) {
        if slice.is_empty() {
            continue;
        }
        let root = String::from_utf16_lossy(slice);
        let mut root_w: Vec<u16> = slice.to_vec();
        root_w.push(0);
        let pcw = PCWSTR(root_w.as_ptr());

        // SAFETY: `pcw` points to NUL-terminated UTF-16 drive root `root_w`.
        let dtype = unsafe { GetDriveTypeW(pcw) };
        if fixed_only && dtype != DRIVE_FIXED {
            continue;
        }
        let (drive_type, default_label) = match dtype {
            DRIVE_FIXED => ("Fixed", "Local Disk"),
            DRIVE_REMOVABLE => ("Removable", "Removable Disk"),
            DRIVE_REMOTE => ("Network", "Network Drive"),
            DRIVE_CDROM => ("Optical", "Optical Drive"),
            DRIVE_RAMDISK => ("RAM Disk", "RAM Disk"),
            _ => continue,
        };

        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        // SAFETY: `pcw` is NUL-terminated UTF-16 and all three out-parameters point to stack `u64`s.
        let space_ok = unsafe {
            GetDiskFreeSpaceExW(
                pcw,
                Some(&mut free_avail),
                Some(&mut total_bytes),
                Some(&mut total_free),
            )
        }
        .is_ok();

        if !space_ok || total_bytes == 0 {
            continue;
        }

        let mut vol_name = [0u16; 261];
        // SAFETY: `pcw` is NUL-terminated UTF-16 and `vol_name` is a writable 261-unit UTF-16 out-buffer.
        let label =
            if unsafe { GetVolumeInformationW(pcw, Some(&mut vol_name), None, None, None, None) }
                .is_ok()
            {
                let nul_pos = vol_name
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(vol_name.len());
                let s = String::from_utf16_lossy(&vol_name[..nul_pos])
                    .trim()
                    .to_string();
                if s.is_empty() {
                    default_label.to_string()
                } else {
                    s
                }
            } else {
                default_label.to_string()
            };

        let free_bytes = free_avail.min(total_bytes);
        let used_bytes = total_bytes.saturating_sub(free_bytes);

        drives.push(DriveInfo {
            root,
            label,
            drive_type: drive_type.to_string(),
            total_bytes,
            free_bytes,
            used_bytes,
        });
    }

    drives.sort_by(|a, b| {
        let rank = |d: &DriveInfo| -> (u8, String) {
            let tier = if d.root.eq_ignore_ascii_case("C:\\") {
                0
            } else if d.drive_type == "Fixed" {
                1
            } else {
                2
            };
            (tier, d.root.to_ascii_uppercase())
        };
        rank(a).cmp(&rank(b))
    });

    drives
}

#[cfg(not(windows))]
pub fn list_drives() -> Vec<DriveInfo> {
    Vec::new()
}

#[cfg(not(windows))]
pub(super) fn list_fixed_drives() -> Vec<DriveInfo> {
    Vec::new()
}

#[cfg(not(windows))]
pub(super) fn list_fixed_drive_roots() -> Vec<String> {
    Vec::new()
}

#[cfg(windows)]
pub(crate) fn windows_system_directory() -> Result<PathBuf, CleanerError> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = vec![0; 32_768];
    // SAFETY: `buffer` is a valid writable UTF-16 slice passed by length to `GetSystemDirectoryW`.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err(CleanerError::Io("Windows system directory is unavailable.".into()));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
}

pub(super) fn volume_root(path: &Path) -> Option<String> {
    use std::path::{Component, Prefix};

    if path.has_root() {
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            if let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind() {
                return Some(format!("{}:\\", char::from(letter).to_ascii_uppercase()));
            }
        }
    }
    None
}

pub(crate) fn system_volume() -> Option<String> {
    #[cfg(windows)]
    {
        let system = windows_system_directory().ok()?;
        volume_root(&system)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Fast single-drive free-space lookup (e.g. `"C:\\"`), used to report refreshed free space
/// immediately after cleanup.
#[cfg(windows)]
pub(crate) fn drive_free_bytes(root: &str) -> Option<u64> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut root_w: Vec<u16> = root.encode_utf16().collect();
    root_w.push(0);
    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: `root_w` is NUL-terminated UTF-16 and all out-pointers refer to valid stack `u64`s.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(root_w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total_bytes),
            Some(&mut total_free),
        )
    }
    .is_ok();
    if ok && total_bytes > 0 {
        Some(free_avail.min(total_bytes))
    } else {
        None
    }
}

#[cfg(not(windows))]
pub(crate) fn drive_free_bytes(_root: &str) -> Option<u64> {
    None
}

/// Returns `true` when the current process is running with Windows Administrator elevation
/// (enabling direct NTFS `$MFT` Turbo scanning and full system cache cleanup).
///
/// Cached for the lifetime of the process since a Windows process token's elevation state
/// cannot change after process creation.
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use std::sync::OnceLock;
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(query_process_elevation)
}

#[cfg(windows)]
fn query_process_elevation() -> bool {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned process token handle opened by `OpenProcessToken`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns the current process pseudo-handle and `token` is a valid out-param.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let _guard = TokenGuard(token);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len: u32 = 0;
    // SAFETY: `token` is a live `TOKEN_QUERY` handle and `elevation` is sized to `size_of::<TOKEN_ELEVATION>()`.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok();

    ok && elevation.TokenIsElevated != 0
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// Quotes a single CLI argument following Windows `CommandLineToArgvW` / MSVC CRT rules,
/// properly doubling backslashes that precede embedded quotes or the closing quote (such as
/// trailing backslashes on Windows drive roots like `analyze:D:\My Folder\`).
#[cfg(any(windows, test))]
fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '"'));
    if !needs_quotes {
        return arg.to_owned();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push(ch);
                backslashes = 0;
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Returns `true` when `arg` is a startup/background/relaunch flag that must be stripped
/// when relaunching interactively as Administrator.
#[cfg(any(windows, test))]
fn is_stripped_relaunch_flag(arg: &str) -> bool {
    arg.eq_ignore_ascii_case("--background")
        || arg.eq_ignore_ascii_case("--minimized")
        || arg.eq_ignore_ascii_case("--startup")
        || arg.eq_ignore_ascii_case("--elevated-relaunch")
}

/// Formats CLI arguments to forward when relaunching with UAC Administrator elevation:
/// - strips `--background`, `--minimized`, `--startup`, and any prior `--elevated-relaunch`
///   so the elevated window always opens visibly in the foreground
/// - deduplicates/replaces `--tab <TAB>` / `--tab=<TAB>` so the elevated window reopens on
///   the exact tab or sub-view the user was working in
/// - appends `--elevated-relaunch` so the new elevated process performs clean single-instance
///   handoff instead of focusing the exiting non-elevated instance
/// - quotes arguments safely per Windows `CommandLineToArgvW` rules.
#[cfg(any(windows, test))]
fn build_relaunch_params(existing_args: &[String], target_tab: Option<&str>) -> String {
    let mut forwarded: Vec<String> = Vec::with_capacity(existing_args.len() + 3);
    let mut preserved_tab: Option<String> = None;
    let mut expect_tab_value = false;

    for arg in existing_args {
        if expect_tab_value {
            expect_tab_value = false;
            let trimmed = arg.trim();
            if !trimmed.is_empty() {
                preserved_tab = Some(trimmed.to_owned());
            }
            continue;
        }
        if is_stripped_relaunch_flag(arg) {
            continue;
        }
        if arg.eq_ignore_ascii_case("--tab") {
            expect_tab_value = true;
            continue;
        }
        if arg.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("--tab=")) {
            let trimmed = arg[6..].trim();
            if !trimmed.is_empty() {
                preserved_tab = Some(trimmed.to_owned());
            }
            continue;
        }
        forwarded.push(arg.clone());
    }

    forwarded.push("--elevated-relaunch".to_owned());

    let effective_tab = target_tab
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or(preserved_tab);

    if let Some(tab) = effective_tab {
        forwarded.push("--tab".to_owned());
        forwarded.push(tab);
    }

    forwarded
        .into_iter()
        .map(|arg| quote_windows_arg(&arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extracts a Win32 error code from a `FACILITY_WIN32` (`0x8007xxxx`) `HRESULT`.
#[cfg(any(windows, test))]
fn win32_code_from_hresult(hresult: i32) -> Option<u32> {
    let bits = hresult as u32;
    if (bits & 0xFFFF_0000) == 0x8007_0000 {
        Some(bits & 0xFFFF)
    } else {
        None
    }
}

/// Maps a Win32 error code returned by `ShellExecuteExW("runas")` into a user-friendly [`CleanerError`].
#[cfg(any(windows, test))]
fn classify_shell_execute_win32_error(code: u32) -> CleanerError {
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_PATH_NOT_FOUND: u32 = 3;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_CANCELLED: u32 = 1223;

    match code {
        ERROR_CANCELLED => CleanerError::Cancelled,
        ERROR_ACCESS_DENIED => CleanerError::Io(
            "Administrator elevation was denied by Windows policy or permissions.".into(),
        ),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => {
            CleanerError::Io("Could not locate lumina-pro.exe for Administrator relaunch.".into())
        }
        other => CleanerError::Io(format!(
            "Administrator relaunch failed (Windows error {other})."
        )),
    }
}

/// Relaunches the current executable with UAC Administrator elevation (`ShellExecuteExW` `"runas"`),
/// preserving the working directory and opening directly to `target_tab` (e.g. `"clean"`,
/// `"system-cleanup"`, `"project-purge"`, `"analyze"`, `"optimize"`, `"startup"`,
/// `"network:applications"`).
///
/// On `Ok(())`, immediately releases the primary GUI single-instance mutex and sets the
/// process-wide relaunch-exit signal so the current non-elevated instance exits cleanly without
/// getting intercepted by `run_in_background` / close-to-tray.
///
/// On `Err(CleanerError::Cancelled)` (user clicked No/Cancel on UAC) or any other error, the
/// current instance remains untouched and keeps its single-instance lock.
#[cfg(windows)]
pub fn relaunch_as_admin_for_tab(target_tab: Option<&str>) -> Result<(), CleanerError> {
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
    };

    if is_elevated() {
        return Err(CleanerError::Io(
            "Lumina Pro is already running with Administrator privileges.".into(),
        ));
    }

    let exe = std::env::current_exe()
        .map_err(|e| CleanerError::Io(format!("failed to locate current executable: {e}")))?;
    let exe_clean = strip_extended_prefix(&exe);

    let work_dir = std::env::current_dir()
        .ok()
        .map(|p| strip_extended_prefix(&p))
        .filter(|p| p.is_dir())
        .or_else(|| exe_clean.parent().map(Path::to_path_buf));

    let existing: Vec<String> = std::env::args().skip(1).collect();
    let params_joined = build_relaunch_params(&existing, target_tab);

    let verb_w: Vec<u16> = "runas\0".encode_utf16().collect();
    let mut file_w: Vec<u16> = exe_clean.to_string_lossy().encode_utf16().collect();
    file_w.push(0);

    let params_w: Vec<u16> = if params_joined.is_empty() {
        Vec::new()
    } else {
        let mut v: Vec<u16> = params_joined.encode_utf16().collect();
        v.push(0);
        v
    };
    let params_pcw = if params_w.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(params_w.as_ptr())
    };

    let dir_w: Vec<u16> = match work_dir {
        Some(dir) => {
            let mut v: Vec<u16> = dir.to_string_lossy().encode_utf16().collect();
            v.push(0);
            v
        }
        None => Vec::new(),
    };
    let dir_pcw = if dir_w.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(dir_w.as_ptr())
    };

    // Parent the UAC prompt to our own foreground window when available so consent.exe centers
    // over Lumina Pro rather than flashing unfocused on the taskbar.
    // SAFETY: `GetForegroundWindow`, `GetCurrentProcessId`, and `GetWindowThreadProcessId` are
    // read-only Win32 queries with valid stack out-pointers.
    let parent_hwnd = unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            if fg_pid == GetCurrentProcessId() {
                fg
            } else {
                HWND::default()
            }
        } else {
            HWND::default()
        }
    };

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: parent_hwnd,
        lpVerb: PCWSTR(verb_w.as_ptr()),
        lpFile: PCWSTR(file_w.as_ptr()),
        lpParameters: params_pcw,
        lpDirectory: dir_pcw,
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY: All `PCWSTR` buffers (`verb_w`, `file_w`, `params_w`, `dir_w`) are NUL-terminated
    // UTF-16 slices alive for the full synchronous duration of `ShellExecuteExW`.
    match unsafe { ShellExecuteExW(&mut sei) } {
        Ok(()) => {
            // Immediately release the single-instance mutex and mark this process for clean
            // non-tray-intercepted exit so the elevated child takes over seamlessly.
            crate::backend::background::request_relaunch_exit();
            Ok(())
        }
        Err(err) => {
            if let Some(code) = win32_code_from_hresult(err.code().0) {
                Err(classify_shell_execute_win32_error(code))
            } else {
                Err(CleanerError::Io(format!(
                    "Administrator relaunch failed ({err})."
                )))
            }
        }
    }
}

#[cfg(not(windows))]
pub fn relaunch_as_admin_for_tab(_target_tab: Option<&str>) -> Result<(), CleanerError> {
    Err(CleanerError::Io(
        "Administrator relaunch is only available on Windows".into(),
    ))
}

/// Requests a Recycle Bin move for a local path using Windows Shell file operations.
#[cfg(windows)]
pub fn move_to_recycle_bin(path: &Path) -> Result<(), CleanerError> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName, FOFX_ADDUNDORECORD,
        FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FOF_NOERRORUI, FOF_NO_CONNECTED_ELEMENTS,
        FOF_SILENT,
    };

    let normalized = normalize_display_path(path);
    let mut parts = normalized.components();
    let drive = match (parts.next(), parts.next()) {
        (Some(Component::Prefix(prefix)), Some(Component::RootDir)) => match prefix.kind() {
            Prefix::Disk(drive) => drive,
            _ => {
                return Err(CleanerError::InvalidPath(
                    "Recycle requires a local drive path".into(),
                ))
            }
        },
        _ => {
            return Err(CleanerError::InvalidPath(
                "Recycle requires an absolute drive path".into(),
            ))
        }
    };
    if is_protected_root(&normalized) || parts.any(|part| !matches!(part, Component::Normal(_))) {
        return Err(CleanerError::InvalidPath(format!(
            "refusing to delete protected system path: {}",
            normalized.display()
        )));
    }

    const DRIVE_FIXED: u32 = 3;
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 drive root string (`X:\`).
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != DRIVE_FIXED {
        return Err(CleanerError::InvalidPath(
            "Recycle requires a fixed local drive".into(),
        ));
    }
    for ancestor in normalized.ancestors() {
        let metadata = std::fs::symlink_metadata(ancestor)
            .map_err(|err| CleanerError::InvalidPath(format!("{}: {err}", ancestor.display())))?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(CleanerError::InvalidPath(format!(
                "refusing to recycle through a reparse point: {}",
                ancestor.display()
            )));
        }
    }

    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: `self.0` is true only when `CoInitializeEx` succeeded on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    let fail = |err: windows::core::Error| {
        CleanerError::Io(format!("Could not recycle {}: {err}", normalized.display()))
    };
    // SAFETY: Initializes COM STA on the current thread; balanced by `Apartment::drop`.
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if init != RPC_E_CHANGED_MODE {
        init.ok().map_err(fail)?;
    }
    let _apartment = Apartment(init.is_ok());
    let name: Vec<u16> = normalized.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: COM is initialized on this thread and `FileOperation` is a standard in-proc Shell class.
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }.map_err(fail)?;
    // SAFETY: `name` is a NUL-terminated UTF-16 absolute path and COM is initialized.
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }.map_err(fail)?;
    // SAFETY: `operation` and `item` are valid COM interface pointers on the initialized thread.
    let aborted = unsafe {
        operation
            .SetOperationFlags(
                FOFX_RECYCLEONDELETE
                    | FOFX_ADDUNDORECORD
                    | FOF_NO_CONNECTED_ELEMENTS
                    | FOF_NOERRORUI
                    | FOFX_EARLYFAILURE
                    | FOF_SILENT,
            )
            .map_err(fail)?;
        operation.DeleteItem(&item, None).map_err(fail)?;
        operation.PerformOperations().map_err(fail)?;
        operation.GetAnyOperationsAborted().map_err(fail)?.as_bool()
    };
    if aborted {
        Err(CleanerError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn move_to_recycle_bin(_path: &Path) -> Result<(), CleanerError> {
    Err(CleanerError::Io(
        "Recycle Bin is only available on Windows".into(),
    ))
}

/// Opens the Windows Recycle Bin directly in Windows Explorer.
#[cfg(windows)]
pub fn open_recycle_bin() -> Result<(), CleanerError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    Command::new("explorer.exe")
        .arg("shell:RecycleBinFolder")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| CleanerError::Io(format!("failed to open Recycle Bin: {e}")))
}

#[cfg(not(windows))]
pub fn open_recycle_bin() -> Result<(), CleanerError> {
    Err(CleanerError::Io(
        "Explorer is only available on Windows".into(),
    ))
}

/// Opens a directory, file (highlighted via `/select`), or virtual Recycle Bin target
/// in Windows Explorer without flashing a console window.
#[cfg(windows)]
pub fn open_in_explorer(path: &Path) -> Result<(), CleanerError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    fn detached_explorer() -> Command {
        let mut command = Command::new("explorer.exe");
        command
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CleanerError::InvalidPath("path is empty".into()));
    }

    if trimmed.eq_ignore_ascii_case("shell:RecycleBinFolder")
        || trimmed.eq_ignore_ascii_case("recycle-bin")
    {
        return open_recycle_bin();
    }

    let cleaned = strip_extended_prefix(Path::new(trimmed));
    let normalized = normalize_explorer_path(&cleaned);

    let meta = std::fs::symlink_metadata(&normalized).map_err(|_| {
        CleanerError::InvalidPath(format!("path does not exist: {}", normalized.display()))
    })?;

    if meta.is_dir() {
        detached_explorer().arg(&normalized).spawn().map(|_| ()).map_err(|e| {
            CleanerError::Io(format!(
                "failed to open folder {}: {e}",
                normalized.display()
            ))
        })
    } else {
        let display_str = normalized.to_string_lossy().replace('"', "");
        detached_explorer()
            .raw_arg(format!("/select,\"{display_str}\""))
            .spawn()
            .map(|_| ())
            .map_err(|e| {
                CleanerError::Io(format!(
                    "failed to select file {}: {e}",
                    normalized.display()
                ))
            })
    }
}

#[cfg(not(windows))]
pub fn open_in_explorer(_path: &Path) -> Result<(), CleanerError> {
    Err(CleanerError::Io(
        "Explorer is only available on Windows".into(),
    ))
}

#[cfg(windows)]
fn normalize_explorer_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy().replace('/', "\\");
    let bytes = s.as_bytes();
    // Convert bare drive letter like "C:" into "C:\\"
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        PathBuf::from(format!("{s}\\"))
    } else {
        PathBuf::from(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_relaunch_params_sets_or_replaces_tab_cleanly() {
        assert_eq!(build_relaunch_params(&[], None), "--elevated-relaunch");
        assert_eq!(
            build_relaunch_params(&[], Some("clean")),
            "--elevated-relaunch --tab clean"
        );
        assert_eq!(
            build_relaunch_params(&[], Some("project-purge")),
            "--elevated-relaunch --tab project-purge"
        );
        assert_eq!(
            build_relaunch_params(&["--tab".into(), "controls".into()], Some("analyze")),
            "--elevated-relaunch --tab analyze"
        );
        assert_eq!(
            build_relaunch_params(&["--tab=controls".into()], Some("system-cleanup")),
            "--elevated-relaunch --tab system-cleanup"
        );
        assert_eq!(
            build_relaunch_params(&["--custom".into(), "with space".into()], Some("clean")),
            "--custom \"with space\" --elevated-relaunch --tab clean"
        );
    }

    #[test]
    fn build_relaunch_params_strips_background_flags_and_deduplicates_tabs() {
        assert_eq!(
            build_relaunch_params(
                &[
                    "--background".into(),
                    "--minimized".into(),
                    "--startup".into(),
                    "--elevated-relaunch".into(),
                    "--tab".into(),
                    "controls".into(),
                    "--tab=status".into(),
                ],
                Some("network:applications"),
            ),
            "--elevated-relaunch --tab network:applications"
        );
        // When target_tab is None, keep only the last valid --tab while stripping background flags.
        assert_eq!(
            build_relaunch_params(
                &[
                    "--background".into(),
                    "--tab".into(),
                    "controls".into(),
                    "--tab=optimize".into(),
                ],
                None,
            ),
            "--elevated-relaunch --tab optimize"
        );
        // Trailing bare --tab with no value must not panic.
        assert_eq!(
            build_relaunch_params(&["--tab".into()], Some("startup")),
            "--elevated-relaunch --tab startup"
        );
        // Non-ASCII arguments crossing byte index 6 must not panic.
        assert_eq!(
            build_relaunch_params(&["--äbcdef".into()], Some("clean")),
            "--äbcdef --elevated-relaunch --tab clean"
        );
    }

    #[test]
    fn quote_windows_arg_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg("clean"), "clean");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("hello world"), "\"hello world\"");
        assert_eq!(quote_windows_arg(r#"say "hi""#), r#""say \"hi\"""#);
        // Trailing backslash in a quoted path MUST be doubled so it doesn't escape the closing quote.
        assert_eq!(
            quote_windows_arg(r"analyze:D:\My Projects\"),
            r#""analyze:D:\My Projects\\""#
        );
        // Backslashes immediately before an embedded quote are doubled plus one escape backslash.
        assert_eq!(quote_windows_arg(r#"a\"b"#), r#""a\\\"b""#);
        // Backslashes not before a quote remain untouched.
        assert_eq!(quote_windows_arg(r"C:\Program Files\App"), r#""C:\Program Files\App""#);
        // Unquoted path with no whitespace/quotes needs no quoting.
        assert_eq!(quote_windows_arg(r"analyze:C:\"), r"analyze:C:\");
    }

    #[test]
    fn shell_execute_error_classification_distinguishes_uac_cancel_from_failures() {
        assert_eq!(win32_code_from_hresult(0x8007_04C7_u32 as i32), Some(1223));
        assert_eq!(win32_code_from_hresult(0x8007_0005_u32 as i32), Some(5));
        assert_eq!(win32_code_from_hresult(0x8000_4005_u32 as i32), None);

        assert_eq!(
            classify_shell_execute_win32_error(1223),
            CleanerError::Cancelled
        );
        assert!(matches!(
            classify_shell_execute_win32_error(5),
            CleanerError::Io(msg) if msg.contains("denied")
        ));
        assert!(matches!(
            classify_shell_execute_win32_error(2),
            CleanerError::Io(msg) if msg.contains("lumina-pro.exe")
        ));
        assert!(matches!(
            classify_shell_execute_win32_error(87),
            CleanerError::Io(msg) if msg.contains("87")
        ));
    }

    #[test]
    fn strip_extended_prefix_handles_standard_and_unc_paths() {
        assert_eq!(
            strip_extended_prefix(Path::new(r"\\?\C:\Windows\Temp")),
            PathBuf::from(r"C:\Windows\Temp")
        );
        assert_eq!(
            strip_extended_prefix(Path::new(r"\\?\UNC\server\share\dir")),
            PathBuf::from(r"\\server\share\dir")
        );
        assert_eq!(
            strip_extended_prefix(Path::new(r"C:\Users")),
            PathBuf::from(r"C:\Users")
        );
    }

    #[cfg(windows)]
    #[test]
    fn list_drives_contains_c_drive_with_valid_capacity() {
        let drives = list_drives();
        assert!(!drives.is_empty(), "expected at least one logical drive");
        let c_drive = drives
            .iter()
            .find(|d| d.root.eq_ignore_ascii_case("C:\\"))
            .expect("expected C:\\ drive to be present");
        assert!(c_drive.total_bytes > 0);
        assert!(c_drive.free_bytes <= c_drive.total_bytes);
        assert_eq!(c_drive.used_bytes, c_drive.total_bytes - c_drive.free_bytes);
        assert!(
            drives[0].root.eq_ignore_ascii_case("C:\\"),
            "C:\\ should be sorted first"
        );
    }

    #[test]
    fn open_in_explorer_rejects_empty_and_missing_paths() {
        assert!(matches!(
            open_in_explorer(Path::new("")),
            Err(CleanerError::InvalidPath(_))
        ));
        assert!(matches!(
            open_in_explorer(Path::new(
                r"C:\__definitely_missing_lumina_path_987654321__"
            )),
            Err(CleanerError::InvalidPath(_))
        ));
    }

    #[test]
    fn move_to_recycle_bin_blocks_protected_roots_and_missing_paths() {
        for blocked in [
            "",
            r"C:\",
            r"C:",
            r"C:\Windows",
            r"C:\Program Files",
            r"C:\Program Files (x86)",
            r"C:\Users",
            r"C:\__missing_lumina_recycle_target__",
        ] {
            assert!(
                matches!(
                    move_to_recycle_bin(Path::new(blocked)),
                    Err(CleanerError::InvalidPath(_))
                ),
                "expected InvalidPath for {blocked}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn move_to_recycle_bin_rejects_reparse_point_junction() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "lumina_recycle_junc_{}_{nanos}",
            std::process::id()
        ));
        let target = base.join("target");
        let junction = base.join("junction");
        std::fs::create_dir_all(&target).unwrap();

        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success());

        assert!(matches!(
            move_to_recycle_bin(&junction),
            Err(CleanerError::InvalidPath(_))
        ));

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&base);
    }
}
