use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Logical bytes of regular files. Excludes linked subtrees and discards incomplete walks.
pub(crate) fn folder_bytes(root: &Path, cancelled: &AtomicBool) -> Option<u64> {
    let started = Instant::now();
    if !root.is_absolute() || root.parent().is_none() {
        return None;
    }
    for part in root.ancestors() {
        let meta = fs::symlink_metadata(part).ok()?;
        if !meta.is_dir() || is_link(&meta) {
            return None;
        }
    }
    let mut stack = vec![root.to_owned()];
    let mut total = 0u64;
    let mut count = 0u32;
    while let Some(path) = stack.pop() {
        if cancelled.load(Ordering::Relaxed) || started.elapsed() > Duration::from_secs(8) {
            return None;
        }
        if is_link(&fs::symlink_metadata(&path).ok()?) {
            return None;
        }
        for entry in fs::read_dir(path).ok()? {
            count += 1;
            if count > 200_000
                || (count & 0xFF == 0
                    && (cancelled.load(Ordering::Relaxed)
                        || started.elapsed() > Duration::from_secs(8)))
            {
                return None;
            }
            let entry = entry.ok()?;
            // On Windows, `DirEntry::metadata()` reads cached `WIN32_FIND_DATA` without
            // following symlinks/reparse points or issuing a second Win32 syscall.
            #[cfg(windows)]
            let meta = entry.metadata().ok()?;
            #[cfg(not(windows))]
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            if is_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.checked_add(meta.len())?;
            }
        }
    }
    Some(total)
}

#[cfg(windows)]
fn is_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0
        != 0
}

#[cfg(not(windows))]
fn is_link(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn measures_nested_files_and_distinguishes_unknown_from_empty() {
        let root = std::env::temp_dir().join(format!("lumina-size-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(folder_bytes(&root, &cancel), Some(0));
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a"), [1; 79]).unwrap();
        fs::write(root.join("sub/b"), [1; 2]).unwrap();
        assert_eq!(folder_bytes(&root, &cancel), Some(81));
        assert_eq!(folder_bytes(&root.join("missing"), &cancel), None);
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(folder_bytes(&root, &cancel), None);
        fs::remove_dir_all(root).unwrap();
    }
}
