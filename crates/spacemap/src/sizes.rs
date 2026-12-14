//! Size on disk.
//!
//! - Windows: ordinary files use their size rounded up to the cluster; files that are NTFS
//!   compressed, sparse, or cloud placeholders (OneDrive "online-only") ask the file system with
//!   `GetCompressedFileSizeW`, which returns what is really allocated (0 for online-only files).
//! - Unix (Linux, macOS): allocated 512-byte blocks from `stat` (sparse files, APFS/Btrfs
//!   compression and clones as reported by the kernel).

use std::fs::Metadata;
use std::path::Path;

pub const CLUSTER: u64 = 4096;

pub fn round_to_cluster(size: u64, cluster: u64) -> u64 {
    if size == 0 || cluster == 0 {
        size
    } else {
        size.div_ceil(cluster).saturating_mul(cluster)
    }
}

/// Windows file attribute bits that matter for allocation.
pub mod attrs {
    pub const SPARSE_FILE: u32 = 0x0000_0200;
    pub const COMPRESSED: u32 = 0x0000_0800;
    pub const OFFLINE: u32 = 0x0000_1000;
    pub const RECALL_ON_OPEN: u32 = 0x0004_0000;
    pub const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
}

/// Reparse tags of cloud files (`IO_REPARSE_TAG_CLOUD` and `IO_REPARSE_TAG_CLOUD_1..F`), used by
/// OneDrive and other Cloud Files providers. Such *files* are safe to count (nothing to descend
/// into); symlinks, junctions and mount points are not cloud tags.
pub fn is_cloud_reparse_tag(tag: u32) -> bool {
    tag & 0xFFFF_0FFF == 0x9000_001A
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocStrategy {
    /// Size rounded up to the cluster size.
    Cluster,
    /// Ask the file system (compressed, sparse or cloud placeholder).
    AskFileSystem,
}

pub fn windows_strategy(file_attrs: u32) -> AllocStrategy {
    use attrs::*;
    if file_attrs & (SPARSE_FILE | COMPRESSED | OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS)
        != 0
    {
        AllocStrategy::AskFileSystem
    } else {
        AllocStrategy::Cluster
    }
}

/// OneDrive / cloud files whose content is not on this disk.
pub fn is_cloud_placeholder(file_attrs: u32) -> bool {
    file_attrs & (attrs::RECALL_ON_DATA_ACCESS | attrs::OFFLINE) != 0
}

/// Allocated bytes for a Windows file given its attributes. `ask` queries the file system
/// (`GetCompressedFileSizeW`); it is only called for compressed, sparse or cloud files.
pub fn windows_allocated(size: u64, file_attrs: u32, ask: impl FnOnce() -> Option<u64>) -> u64 {
    match windows_strategy(file_attrs) {
        AllocStrategy::Cluster => round_to_cluster(size, CLUSTER),
        AllocStrategy::AskFileSystem => match ask() {
            Some(real) => round_to_cluster(real, CLUSTER),
            None if is_cloud_placeholder(file_attrs) => 0,
            None => round_to_cluster(size, CLUSTER),
        },
    }
}

/// `GetCompressedFileSizeW` for one path.
#[cfg(windows)]
pub fn compressed_file_size(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};

    let s = path.as_os_str();
    let mut wide: Vec<u16> = Vec::with_capacity(s.len() + 8);
    let raw: Vec<u16> = s.encode_wide().collect();
    let has_prefix = raw.starts_with(&[92, 92, 63, 92]); // \\?\
    if !has_prefix && raw.len() >= 240 && path.is_absolute() {
        if raw.starts_with(&[92, 92]) {
            wide.extend("\\\\?\\UNC".encode_utf16());
            wide.extend_from_slice(&raw[1..]);
        } else {
            wide.extend("\\\\?\\".encode_utf16());
            wide.extend_from_slice(&raw);
        }
    } else {
        wide.extend_from_slice(&raw);
    }
    wide.push(0);
    let mut high: u32 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `high` is a valid out pointer.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    // SAFETY: plain thread-local error query.
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return None;
    }
    Some((u64::from(high) << 32) | u64::from(low))
}

#[cfg(not(windows))]
pub fn compressed_file_size(_path: &Path) -> Option<u64> {
    None
}

/// Allocated bytes for a file whose metadata was read without following links.
pub fn allocated(meta: &Metadata, path: &Path) -> u64 {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        windows_allocated(meta.len(), meta.file_attributes(), || {
            compressed_file_size(path)
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        round_to_cluster(meta.len(), CLUSTER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategies() {
        assert_eq!(windows_strategy(0x20), AllocStrategy::Cluster);
        assert_eq!(
            windows_strategy(attrs::COMPRESSED),
            AllocStrategy::AskFileSystem
        );
        assert_eq!(
            windows_strategy(attrs::SPARSE_FILE),
            AllocStrategy::AskFileSystem
        );
        assert_eq!(
            windows_strategy(attrs::RECALL_ON_DATA_ACCESS | 0x20),
            AllocStrategy::AskFileSystem
        );
        assert!(is_cloud_placeholder(attrs::RECALL_ON_DATA_ACCESS));
        assert!(!is_cloud_placeholder(attrs::COMPRESSED));
        assert!(is_cloud_reparse_tag(0x9000_001A));
        assert!(is_cloud_reparse_tag(0x9000_101A));
        assert!(is_cloud_reparse_tag(0x9000_F01A));
        assert!(!is_cloud_reparse_tag(0xA000_000C)); // symlink
        assert!(!is_cloud_reparse_tag(0xA000_0003)); // mount point / junction
        assert!(!is_cloud_reparse_tag(0x8000_0013)); // dedup
    }

    #[test]
    fn windows_allocation_rules() {
        assert_eq!(windows_allocated(1, 0x20, || panic!("not asked")), 4096);
        assert_eq!(windows_allocated(0, 0x20, || None), 0);
        // Compressed 10 MB file that really takes 3 MB.
        assert_eq!(
            windows_allocated(10 << 20, attrs::COMPRESSED, || Some(3 << 20)),
            3 << 20
        );
        // Online-only OneDrive file: nothing on disk.
        assert_eq!(
            windows_allocated(5 << 30, attrs::RECALL_ON_DATA_ACCESS, || Some(0)),
            0
        );
        assert_eq!(
            windows_allocated(5 << 30, attrs::RECALL_ON_DATA_ACCESS, || None),
            0
        );
        // Sparse file with a few allocated ranges, rounded to clusters.
        assert_eq!(
            windows_allocated(1 << 30, attrs::SPARSE_FILE, || Some(5000)),
            8192
        );
    }

    #[test]
    fn real_files_on_this_os() {
        let dir = std::env::temp_dir().join(format!("spacemap-sizes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dense = dir.join("dense.bin");
        std::fs::write(&dense, vec![7u8; 100_000]).unwrap();
        let m = std::fs::symlink_metadata(&dense).unwrap();
        let a = allocated(&m, &dense);
        assert!(a >= 100_000, "dense allocated {a}");
        // A file extended without writing is sparse on most Unix file systems; on Windows the
        // extension is allocated unless marked sparse, so only check it is not below zero data.
        let sparse = dir.join("sparse.bin");
        let f = std::fs::File::create(&sparse).unwrap();
        f.set_len(256 << 20).unwrap();
        drop(f);
        let m = std::fs::symlink_metadata(&sparse).unwrap();
        let a = allocated(&m, &sparse);
        #[cfg(target_os = "linux")]
        assert!(a < 1 << 20, "sparse allocated {a}");
        assert!(a <= round_to_cluster(256 << 20, CLUSTER));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
