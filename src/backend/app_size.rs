use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

const MAX_ENTRIES: u32 = 200_000;
const MAX_DURATION: Duration = Duration::from_secs(8);

/// Logical bytes of regular files. Excludes linked subtrees and discards incomplete walks.
pub(crate) fn folder_bytes(root: &Path, cancelled: &AtomicBool) -> Option<u64> {
    if !root.is_absolute() || root.parent().is_none() {
        return None;
    }
    #[cfg(windows)]
    {
        windows_fast::folder_bytes(root, cancelled)
    }
    #[cfg(not(windows))]
    {
        fallback_folder_bytes(root, cancelled)
    }
}

#[cfg(windows)]
mod windows_fast {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::time::Instant;

    use rayon::prelude::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_NO_MORE_FILES, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FIND_FIRST_EX_LARGE_FETCH, INVALID_FILE_ATTRIBUTES, WIN32_FIND_DATAW,
    };

    use super::{MAX_DURATION, MAX_ENTRIES};

    struct FindHandle(HANDLE);

    impl Drop for FindHandle {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid search handle returned by `FindFirstFileExW`, closed once on drop.
            let _ = unsafe { FindClose(self.0) };
        }
    }

    fn encode_extended_wide(path: &Path) -> Vec<u16> {
        let os = path.as_os_str();
        let mut wide: Vec<u16> = Vec::with_capacity(os.len() + 8);
        let raw: Vec<u16> = os.encode_wide().collect();
        let already_prefixed =
            raw.len() >= 4 && raw[0] == b'\\' as u16 && raw[1] == b'\\' as u16 && raw[2] == b'?' as u16 && raw[3] == b'\\' as u16;
        if !already_prefixed {
            if raw.len() >= 2 && raw[0] == b'\\' as u16 && raw[1] == b'\\' as u16 {
                // UNC path `\\server\share` -> `\\?\UNC\server\share`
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

    fn wide_null_os(os: &OsStr) -> Vec<u16> {
        let mut v: Vec<u16> = os.encode_wide().collect();
        v.push(0);
        v
    }

    fn is_plain_dir_wide(wide_no_null: &[u16]) -> bool {
        let mut buf = Vec::with_capacity(wide_no_null.len() + 1);
        buf.extend_from_slice(wide_no_null);
        buf.push(0);
        // SAFETY: `buf` is a NUL-terminated UTF-16 path string.
        let attrs = unsafe { GetFileAttributesW(PCWSTR(buf.as_ptr())) };
        attrs != INVALID_FILE_ATTRIBUTES
            && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
            && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
    }

    #[inline]
    fn is_dot_or_dotdot(name: &[u16]) -> bool {
        (name[0] == b'.' as u16 && name[1] == 0)
            || (name[0] == b'.' as u16 && name[1] == b'.' as u16 && name[2] == 0)
    }

    struct WalkCtx<'a> {
        started: Instant,
        cancelled: &'a AtomicBool,
        aborted: AtomicBool,
        entries: AtomicU32,
        total_bytes: AtomicU64,
    }

    impl WalkCtx<'_> {
        #[inline]
        fn should_stop(&self) -> bool {
            self.aborted.load(Ordering::Relaxed)
                || self.cancelled.load(Ordering::Relaxed)
                || self.started.elapsed() > MAX_DURATION
        }

        #[inline]
        fn abort(&self) {
            self.aborted.store(true, Ordering::Relaxed);
        }

        #[inline]
        fn add_bytes(&self, len: u64) -> bool {
            let mut cur = self.total_bytes.load(Ordering::Relaxed);
            loop {
                let Some(next) = cur.checked_add(len) else {
                    self.abort();
                    return false;
                };
                match self.total_bytes.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return true,
                    Err(observed) => cur = observed,
                }
            }
        }
    }

    /// Scans one directory via `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)`
    /// without allocating filenames for regular files, returning direct child directory paths.
    fn scan_single_dir(
        dir_wide: &[u16],
        ctx: &WalkCtx<'_>,
        pattern_buf: &mut Vec<u16>,
    ) -> Option<Vec<Vec<u16>>> {
        if ctx.should_stop() {
            ctx.abort();
            return None;
        }
        pattern_buf.clear();
        pattern_buf.extend_from_slice(dir_wide);
        if pattern_buf.last() != Some(&(b'\\' as u16)) {
            pattern_buf.push(b'\\' as u16);
        }
        pattern_buf.push(b'*' as u16);
        pattern_buf.push(0);

        let mut data = WIN32_FIND_DATAW::default();
        // SAFETY: `pattern_buf` is NUL-terminated UTF-16 and `data` is a valid out-pointer;
        // the returned handle is wrapped in `FindHandle` for guaranteed `FindClose`.
        let handle = unsafe {
            FindFirstFileExW(
                PCWSTR(pattern_buf.as_ptr()),
                FindExInfoBasic,
                (&mut data as *mut WIN32_FIND_DATAW).cast(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        let handle = match handle {
            Ok(h) => FindHandle(h),
            Err(err) => {
                if err.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    return Some(Vec::new());
                }
                ctx.abort();
                return None;
            }
        };

        let mut subdirs = Vec::new();
        let mut local_bytes = 0u64;
        let mut local_count = 0u32;

        loop {
            let attrs = data.dwFileAttributes;
            if !is_dot_or_dotdot(&data.cFileName) {
                local_count += 1;
                if (local_count & 0xFF) == 0 {
                    let prev = ctx.entries.fetch_add(256, Ordering::Relaxed);
                    if prev.saturating_add(256) > MAX_ENTRIES || ctx.should_stop() {
                        ctx.abort();
                        return None;
                    }
                }
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                        let name_len = data
                            .cFileName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(data.cFileName.len());
                        let mut child = Vec::with_capacity(dir_wide.len() + 1 + name_len);
                        child.extend_from_slice(dir_wide);
                        if child.last() != Some(&(b'\\' as u16)) {
                            child.push(b'\\' as u16);
                        }
                        child.extend_from_slice(&data.cFileName[..name_len]);
                        subdirs.push(child);
                    } else {
                        let file_len =
                            (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
                        let Some(next) = local_bytes.checked_add(file_len) else {
                            ctx.abort();
                            return None;
                        };
                        local_bytes = next;
                    }
                }
            }

            // SAFETY: `handle.0` is an active search handle and `data` is a valid writable out-pointer.
            if let Err(err) = unsafe { FindNextFileW(handle.0, &mut data) } {
                if err.code() != ERROR_NO_MORE_FILES.to_hresult() {
                    ctx.abort();
                    return None;
                }
                break;
            }
        }

        let rem = local_count & 0xFF;
        if rem > 0 {
            let prev = ctx.entries.fetch_add(rem, Ordering::Relaxed);
            if prev.saturating_add(rem) > MAX_ENTRIES {
                ctx.abort();
                return None;
            }
        }
        if local_bytes > 0 && !ctx.add_bytes(local_bytes) {
            return None;
        }
        Some(subdirs)
    }

    fn walk_subtree_serial(start: Vec<u16>, ctx: &WalkCtx<'_>) {
        let mut stack = vec![start];
        let mut pattern_buf = Vec::with_capacity(260);
        while let Some(dir) = stack.pop() {
            if ctx.should_stop() {
                ctx.abort();
                return;
            }
            let Some(children) = scan_single_dir(&dir, ctx, &mut pattern_buf) else {
                return;
            };
            stack.extend(children);
        }
    }

    pub(super) fn folder_bytes(root: &Path, cancelled: &AtomicBool) -> Option<u64> {
        let started = Instant::now();
        for part in root.ancestors() {
            let wide = wide_null_os(part.as_os_str());
            // SAFETY: `wide` is a NUL-terminated UTF-16 path string.
            let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
            if attrs == INVALID_FILE_ATTRIBUTES
                || (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
                || (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            {
                return None;
            }
        }

        let root_wide = encode_extended_wide(root);
        if !is_plain_dir_wide(&root_wide) {
            return None;
        }

        let ctx = WalkCtx {
            started,
            cancelled,
            aborted: AtomicBool::new(false),
            entries: AtomicU32::new(0),
            total_bytes: AtomicU64::new(0),
        };

        let mut pattern_buf = Vec::with_capacity(root_wide.len() + 4);
        let top_subdirs = scan_single_dir(&root_wide, &ctx, &mut pattern_buf)?;

        if top_subdirs.len() >= 2 {
            top_subdirs.into_par_iter().for_each(|sub| {
                if !ctx.should_stop() {
                    walk_subtree_serial(sub, &ctx);
                }
            });
        } else if let Some(only) = top_subdirs.into_iter().next() {
            walk_subtree_serial(only, &ctx);
        }

        if ctx.aborted.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
            return None;
        }
        Some(ctx.total_bytes.load(Ordering::Relaxed))
    }
}

#[cfg(not(windows))]
fn fallback_folder_bytes(root: &Path, cancelled: &AtomicBool) -> Option<u64> {
    use std::fs;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let started = Instant::now();
    for part in root.ancestors() {
        let meta = fs::symlink_metadata(part).ok()?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return None;
        }
    }
    let mut stack = vec![root.to_owned()];
    let mut total = 0u64;
    let mut count = 0u32;
    while let Some(path) = stack.pop() {
        if cancelled.load(Ordering::Relaxed) || started.elapsed() > MAX_DURATION {
            return None;
        }
        if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
            return None;
        }
        for entry in fs::read_dir(path).ok()? {
            count += 1;
            if count > MAX_ENTRIES
                || (count & 0xFF == 0
                    && (cancelled.load(Ordering::Relaxed) || started.elapsed() > MAX_DURATION))
            {
                return None;
            }
            let entry = entry.ok()?;
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            if meta.file_type().is_symlink() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::Ordering;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn measures_nested_files_and_distinguishes_unknown_from_empty() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "lumina-size-test-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(folder_bytes(&root, &cancel), Some(0));
        fs::create_dir(root.join("sub")).unwrap();
        fs::create_dir(root.join("sub2")).unwrap();
        fs::write(root.join("a"), [1; 79]).unwrap();
        fs::write(root.join("sub/b"), [1; 2]).unwrap();
        fs::write(root.join("sub2/c"), [1; 19]).unwrap();
        assert_eq!(folder_bytes(&root, &cancel), Some(100));
        assert_eq!(folder_bytes(&root.join("missing"), &cancel), None);
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(folder_bytes(&root, &cancel), None);
        fs::remove_dir_all(root).unwrap();
    }
}
