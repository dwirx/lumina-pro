use std::path::{Component, Path, PathBuf, Prefix};

use crate::types::CleanerError;

pub fn file_context(path: &Path) -> Option<(&'static str, &'static str)> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    match name.as_str() {
        "hiberfil.sys" => Some(("Windows hibernation", "Windows stores the contents of memory here for hibernation and Fast Startup. Manage hibernation through Windows power settings.")),
        "pagefile.sys" | "swapfile.sys" => Some(("Windows virtual memory", "Windows uses this file to support virtual memory. Manage its size through Windows settings.")),
        "ext4.vhdx" => Some(("WSL disk image", "This virtual disk can contain the entire Linux distribution, including its files and installed packages. Back up the distribution before making changes.")),
        _ if is_virtual_disk(path) => Some(("Virtual disk", "Manage this disk and any snapshots from the virtualization application.")),
        _ if is_model_weight(path) => Some(("AI model weights", "Review this model in its model manager before removing files.")),
        _ => {
            let normalized = path.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
            let backup = normalized.contains("\\mobilesync\\backup\\")
                || normalized.ends_with("\\mobilesync\\backup");
            backup.then_some(("iPhone or iPad backup", "Apple Devices and iTunes store local device backups in MobileSync. An old backup can still contain data you need for a restore."))
        }
    }
}

fn is_virtual_disk(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
        matches!(ext.to_ascii_lowercase().as_str(), "vhd" | "vhdx" | "avhd" | "avhdx" | "vmdk" | "vdi" | "qcow2")
    })
}

fn is_model_weight(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("gguf") || ext.eq_ignore_ascii_case("safetensors")
    })
}

/// Analyze only offers recycling for local, absolute paths outside Windows-managed trees.
pub fn is_analyze_recyclable(path: &Path) -> bool {
    if is_virtual_disk(path) || is_model_weight(path) {
        return false;
    }
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
        || parts.next() != Some(Component::RootDir)
        || parts
            .clone()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return false;
    }
    let Some(top) = parts.next() else {
        return false;
    };
    let top = top.as_os_str().to_string_lossy().to_ascii_lowercase();
    if matches!(
        top.as_str(),
        "windows"
            | "windows.old"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "system volume information"
            | "$recycle.bin"
            | "$windows.~bt"
            | "$windows.~ws"
            | "recovery"
            | "boot"
            | "efi"
            | "config.msi"
            | "documents and settings"
            | "hiberfil.sys"
            | "pagefile.sys"
            | "swapfile.sys"
            | "bootmgr"
            | "bootnxt"
            | "ntldr"
    ) || (top == "users" && parts.count() < 2)
    {
        return false;
    }
    let candidate = path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    !super::storage_review::protects_from_analyze(path) && ![
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .any(|folder| {
        let folder = folder
            .to_string_lossy()
            .to_ascii_lowercase()
            .replace('/', "\\");
        let folder = folder.trim_end_matches('\\');
        !folder.is_empty()
            && (candidate == folder
                || candidate
                    .strip_prefix(folder)
                    .is_some_and(|tail| tail.starts_with('\\')))
    })
}

pub fn recycle_analyze_items(mut paths: Vec<PathBuf>) -> Vec<(PathBuf, Result<(), CleanerError>)> {
    paths.sort_unstable_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    paths.dedup();
    let mut moved: Vec<PathBuf> = Vec::new();
    paths
        .into_iter()
        .map(|path| {
            let result = if !is_analyze_recyclable(&path) {
                Err(CleanerError::InvalidPath(
                    "This Windows-managed path is view-only".into(),
                ))
            } else if moved.iter().any(|parent| path.starts_with(parent)) {
                Ok(())
            } else {
            validate_analysis_target(&path).and_then(|()| super::move_to_recycle_bin(&path))
            };
            if result.is_ok() {
                moved.push(path.clone());
            }
            (path, result)
        })
        .collect()
}

fn validate_analysis_target(path: &Path) -> Result<(), CleanerError> {
    let resolved = std::fs::canonicalize(path)
        .map_err(|error| CleanerError::InvalidPath(format!("{}: {error}", path.display())))?;
    let display_path = super::scanner::normalize_display_path(&resolved);
    if !is_analyze_recyclable(&display_path) {
        return Err(CleanerError::InvalidPath("This path resolves to a view-only Windows folder".into()));
    }
    Ok(())
}

#[cfg(windows)]
pub fn find_file_users(path: &Path) -> Result<Vec<String>, CleanerError> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
        RM_PROCESS_INFO,
    };

    if !path.is_absolute() || !path.is_file() {
        return Err(CleanerError::InvalidPath(
            "Choose an accessible file to check which programs use it".into(),
        ));
    }

    struct Session(u32);
    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid Restart Manager session handle created by `RmStartSession`.
            let _ = unsafe { RmEndSession(self.0) };
        }
    }

    let fail =
        |error: u32| CleanerError::Io(format!("Restart Manager reported Windows error {error}"));
    let mut handle = 0;
    let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
    // SAFETY: `handle` and `key` are valid stack-allocated out-buffers sized to `CCH_RM_SESSION_KEY + 1`.
    let code = unsafe { RmStartSession(&mut handle, 0, PWSTR(key.as_mut_ptr())) };
    if code != ERROR_SUCCESS {
        return Err(fail(code.0));
    }
    let session = Session(handle);
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let resources = [PCWSTR(wide.as_ptr())];
    // SAFETY: `session.0` is a live Restart Manager handle and `resources` points to a NUL-terminated UTF-16 path.
    let code = unsafe { RmRegisterResources(session.0, Some(&resources), None, None) };
    if code != ERROR_SUCCESS {
        return Err(fail(code.0));
    }

    let mut buffer = Vec::<RM_PROCESS_INFO>::new();
    for _ in 0..4 {
        let mut needed = 0;
        let mut count = buffer.len() as u32;
        let mut reasons = 0;
        let data = (!buffer.is_empty()).then_some(buffer.as_mut_ptr());
        // SAFETY: `session.0` is valid and `data` (when `Some`) has capacity for `count` `RM_PROCESS_INFO` elements.
        let code = unsafe { RmGetList(session.0, &mut needed, &mut count, data, &mut reasons) };
        if code == ERROR_MORE_DATA && needed <= 4096 {
            buffer.resize(needed as usize, RM_PROCESS_INFO::default());
            continue;
        }
        if code != ERROR_SUCCESS {
            return Err(fail(code.0));
        }
        let mut owners: Vec<_> = buffer
            .iter()
            .take(count as usize)
            .map(|entry| {
                let length = entry
                    .strAppName
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(entry.strAppName.len());
                let label = String::from_utf16_lossy(&entry.strAppName[..length]);
                let pid = entry.Process.dwProcessId;
                if label.is_empty() {
                    format!("PID {pid}")
                } else {
                    format!("{label} (PID {pid})")
                }
            })
            .collect();
        owners.sort_unstable();
        owners.dedup();
        return Ok(owners);
    }
    Err(CleanerError::Io(
        "The list of programs using the file changed during the check".into(),
    ))
}

#[cfg(not(windows))]
pub fn find_file_users(_: &Path) -> Result<Vec<String>, CleanerError> {
    Err(CleanerError::Io(
        "File usage is only available on Windows".into(),
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn keeps_system_subtrees_read_only_but_allows_user_files() {
        for path in [
            r"C:\",
            r"D:\Windows\System32\drivers\a.sys",
            r"C:\ProgramData\app\cache",
            r"C:\Users\Jane",
            r"C:\hiberfil.sys",
            r"\\server\share\file",
            r"C:\Users\Jane\..\..\Windows\a.dll",
        ] {
            assert!(!is_analyze_recyclable(Path::new(path)), "{path}");
        }
        assert!(is_analyze_recyclable(Path::new(
            r"C:\Users\Jane\Downloads\image.iso"
        )));
    }

    #[test]
    fn explains_windows_and_device_storage() {
        assert_eq!(
            file_context(Path::new(r"C:\HIBERFIL.SYS")).unwrap().0,
            "Windows hibernation"
        );
        assert_eq!(
            file_context(Path::new(r"D:\WSL\ext4.vhdx")).unwrap().0,
            "WSL disk image"
        );
        assert_eq!(
            file_context(Path::new(r"C:\Apple\MobileSync\Backup\device"))
                .unwrap()
                .0,
            "iPhone or iPad backup"
        );
        assert!(file_context(Path::new(r"C:\test\file.iso")).is_none());
    }
}
