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

/// Formats CLI arguments to forward when relaunching with UAC Administrator elevation,
/// optionally replacing/adding `--tab <target_tab>` so the elevated window reopens on the
/// exact tab the user was working in.
fn build_relaunch_params(existing_args: &[String], target_tab: Option<&str>) -> String {
    let mut forwarded: Vec<String> = Vec::with_capacity(existing_args.len() + 2);
    let mut skip_next = false;

    for arg in existing_args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if target_tab.is_some() {
            if arg == "--tab" {
                skip_next = true;
                continue;
            }
            if arg.starts_with("--tab=") {
                continue;
            }
        }
        forwarded.push(arg.clone());
    }

    if let Some(tab) = target_tab {
        let trimmed = tab.trim();
        if !trimmed.is_empty() {
            forwarded.push("--tab".to_owned());
            forwarded.push(trimmed.to_owned());
        }
    }

    forwarded
        .into_iter()
        .map(|arg| {
            if arg.contains(' ') || arg.contains('\t') {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Relaunches the current executable with UAC Administrator elevation (`ShellExecuteW` `"runas"`),
/// optionally opening directly to a specific GUI tab (`"controls"`, `"cleaner"`, `"wiztree"`).
#[cfg(windows)]
pub fn relaunch_as_admin_for_tab(target_tab: Option<&str>) -> Result<(), CleanerError> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe()
        .map_err(|e| CleanerError::Io(format!("failed to locate current executable: {e}")))?;
    let exe_clean = strip_extended_prefix(&exe);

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

    // SAFETY: `verb_w`, `file_w`, and `params_pcw` (when non-null) are NUL-terminated UTF-16 strings alive for the call.
    let res = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            params_pcw,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };

    let code = res.0 as isize;
    if code > 32 {
        Ok(())
    } else if code == 5 || code == 1223 {
        Err(CleanerError::Cancelled)
    } else {
        Err(CleanerError::Io(format!(
            "elevation prompt declined or failed (ShellExecuteW code {code})"
        )))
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
        assert_eq!(build_relaunch_params(&[], None), "");
        assert_eq!(build_relaunch_params(&[], Some("cleaner")), "--tab cleaner");
        assert_eq!(
            build_relaunch_params(&["--tab".into(), "controls".into()], Some("wiztree")),
            "--tab wiztree"
        );
        assert_eq!(
            build_relaunch_params(&["--tab=controls".into()], Some("cleaner")),
            "--tab cleaner"
        );
        assert_eq!(
            build_relaunch_params(&["--custom".into(), "with space".into()], Some("cleaner")),
            "--custom \"with space\" --tab cleaner"
        );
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
