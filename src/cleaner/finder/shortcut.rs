use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::{push, stopped, CleanerError, DiskTree, Item, Progress, ResultSet};

pub(super) fn scan(
    tree: &DiskTree,
    stop: &AtomicBool,
    progress: &impl Fn(Progress),
) -> Result<ResultSet, CleanerError> {
    #[cfg(windows)]
    let _apartment = win::Apartment::enter()?;
    let mut result = ResultSet::default();
    let mut checked = 0;
    for (index, name) in tree.indexed_names().enumerate() {
        if stopped(stop) {
            return Err(CleanerError::Cancelled);
        }
        if !name
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("lnk"))
        {
            continue;
        }
        checked += 1;
        progress(Progress {
            phase: "Checking shortcut targets",
            checked,
            total: 0,
        });
        let file = tree.indexed_file(index);
        #[cfg(windows)]
        let target = win::target(&file.path, file.size_bytes);
        #[cfg(not(windows))]
        let target: Option<std::path::PathBuf> = None;
        match target {
            Some(path) if is_missing_local_target(&path) => {
                let mut item = Item::from(file);
                item.detail = format!("Missing target  {}", path.display());
                push(&mut result, item);
            }
            None => result.skipped += 1,
            _ => {}
        }
    }
    Ok(result)
}

fn is_missing_local_target(path: &Path) -> bool {
    use std::io::ErrorKind::NotFound;
    if !crate::cleaner::storage_review::on_fixed_drive(path) || path.to_string_lossy().contains('%')
    {
        return false;
    }
    if !std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == NotFound) {
        return false;
    }
    for parent in path.ancestors().skip(1) {
        match std::fs::symlink_metadata(parent) {
            Ok(meta) => return meta.is_dir() && crate::cleaner::is_plain_path(parent),
            Err(error) if error.kind() == NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(windows)]
mod win {
    use std::io::Read;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use windows::{
        core::{Interface, PCWSTR},
        Win32::{
            System::Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile,
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ,
            },
            UI::Shell::{IShellLinkW, ShellLink, SLGP_RAWPATH},
        },
    };

    pub struct Apartment(bool);
    impl Apartment {
        pub fn enter() -> Result<Self, crate::types::CleanerError> {
            use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
            // SAFETY: Initializes COM STA on the current thread; paired with `CoUninitialize` in `Drop` when `S_OK`/`S_FALSE`.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if hr == RPC_E_CHANGED_MODE {
                return Ok(Self(false));
            }
            hr.ok().map(|_| Self(true)).map_err(|error| {
                crate::types::CleanerError::Io(format!(
                    "Windows shortcut reader failed. {error}"
                ))
            })
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: `self.0` is true only when `CoInitializeEx` succeeded on this thread.
                unsafe { CoUninitialize() }
            }
        }
    }

    pub fn target(path: &Path, size: u64) -> Option<PathBuf> {
        if !(76..=1_048_576).contains(&size) {
            return None;
        }
        let (mut file, _) = super::super::open_regular(path, size).ok()?;
        let mut header = [0u8; 24];
        file.read_exact(&mut header).ok()?;
        let flags = u32::from_le_bytes(header[20..24].try_into().ok()?);
        // Advertised MSI and environment-dependent shortcuts need Windows resolution.
        if flags & (0x200 | 0x100) != 0 {
            return None;
        }
        let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: Caller holds an initialized COM apartment; `path` is NUL-terminated UTF-16 and `raw` is a valid out-buffer.
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let persist: IPersistFile = link.cast().ok()?;
            persist.Load(PCWSTR(path.as_ptr()), STGM_READ).ok()?;
            let mut raw = [0u16; 32_768];
            link.GetPath(&mut raw, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .ok()?;
            let n = raw.iter().position(|&unit| unit == 0)?;
            (n > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&raw[..n])))
        }
    }
}
