use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rayon::prelude::*;

use crate::cleaner::drives::strip_extended_prefix;
use crate::cleaner::mft::{MftError, MftScanOutput, NTFS_ROOT_RECORD_ID};
use crate::types::{
    classify_extension, CleanFileSample, CleanerError, DiskEntry, ExtensionStat, FileCategory,
    FileSearchItem, ScanEngineKind, ScanProgress,
};

const FILE_CATEGORY_COUNT: usize = 10;

/// Compact flat-arena directory tree built by [`scan_disk_tree`].
///
/// Stores only relative names per directory and file (no full `PathBuf` duplication across
/// hundreds of thousands of entries), while keeping:
/// - [`DiskTree::children_of`] and [`DiskTree::treemap_entries`] instantaneous (`< 1 ms`),
/// - [`DiskTree::extension_stats`] pre-sorted descending by byte size, and
/// - [`DiskTree::top_files`] fast across 200k+ files with substring and `*.ext` wildcard filters.
#[derive(Debug, Clone)]
pub struct DiskTree {
    root: PathBuf,
    engine: ScanEngineKind,
    duration_ms: u64,
    /// Arena of directories; index `0` is always `root`.
    dirs: Vec<DirArenaNode>,
    /// Flat file table sorted ONCE descending by `size_bytes`.
    files: Vec<FlatFile>,
    /// Aggregated extension breakdown sorted descending by `size_bytes`.
    extension_stats: Vec<ExtensionStat>,
}

#[derive(Debug, Clone)]
struct DirArenaNode {
    /// Shared with the Space explorer's tree (no second copy of every name).
    name: Arc<str>,
    parent: u32,
    size_bytes: u64,
    allocated_bytes: u64,
    file_count: u64,
    dir_count: u64,
    modified_unix: u64,
    dominant_category: FileCategory,
    /// Direct subdirectories sorted descending by `size_bytes`.
    subdirs: Vec<u32>,
    /// Direct file indices into `DiskTree::files` (inherently sorted descending by `size_bytes`).
    direct_files: Vec<u32>,
}

#[derive(Debug, Clone)]
struct FlatFile {
    parent_dir: u32,
    name: Arc<str>,
    size_bytes: u64,
    allocated_bytes: u64,
    modified_unix: u64,
    category: FileCategory,
}

impl DiskTree {
    /// Converts the scan into the compact tree used by the Space explorer (map, rings, bands,
    /// age and change colouring). Folders are added before their contents, and each folder's
    /// children are merge-emitted in descending logical-size order so `SpaceTreeBuilder::finish`
    /// encounters already-sorted child runs.
    pub fn to_space_tree(&self) -> spacemap::SpaceTree {
        let root_name = self.root.to_string_lossy().into_owned();
        let mut b = spacemap::SpaceTreeBuilder::new(self.root.clone(), &root_name)
            .scan_ms(self.duration_ms);
        b.reserve(self.dirs.len() + self.files.len());
        let mut ids: Vec<u32> = vec![0; self.dirs.len()];
        let mut stack = Vec::with_capacity(64);
        let mut pending_subdirs = Vec::new();
        stack.push(0u32);
        while let Some(d) = stack.pop() {
            let node = &self.dirs[d as usize];
            let id = ids[d as usize];
            let mut si = 0usize;
            let mut fi = 0usize;
            pending_subdirs.clear();
            while si < node.subdirs.len() && fi < node.direct_files.len() {
                let sub = node.subdirs[si];
                let file_idx = node.direct_files[fi];
                let sub_node = &self.dirs[sub as usize];
                let file = &self.files[file_idx as usize];
                if sub_node.size_bytes >= file.size_bytes {
                    ids[sub as usize] = b.add_dir(id, Arc::clone(&sub_node.name), 0);
                    pending_subdirs.push(sub);
                    si += 1;
                } else {
                    b.add_file(
                        id,
                        Arc::clone(&file.name),
                        file.size_bytes,
                        file.allocated_bytes,
                        file.modified_unix,
                    );
                    fi += 1;
                }
            }
            for &sub in &node.subdirs[si..] {
                ids[sub as usize] = b.add_dir(id, Arc::clone(&self.dirs[sub as usize].name), 0);
                pending_subdirs.push(sub);
            }
            for &file_idx in &node.direct_files[fi..] {
                let file = &self.files[file_idx as usize];
                b.add_file(
                    id,
                    Arc::clone(&file.name),
                    file.size_bytes,
                    file.allocated_bytes,
                    file.modified_unix,
                );
            }
            // Push subdirs in reverse so largest subdirs are traversed first (good cache locality).
            stack.extend(pending_subdirs.iter().rev().copied());
        }
        b.finish()
    }

    /// Returns the normalized root path that was scanned.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the scanning engine used (`NtfsMft` or `Win32Parallel`).
    pub fn engine(&self) -> ScanEngineKind {
        self.engine
    }

    /// Total logical bytes across all non-reparse files under [`Self::root`].
    pub fn total_bytes(&self) -> u64 {
        self.dirs.first().map_or(0, |d| d.size_bytes)
    }

    /// Total allocated disk bytes across all non-reparse files under [`Self::root`].
    pub fn total_allocated_bytes(&self) -> u64 {
        self.dirs.first().map_or(0, |d| d.allocated_bytes)
    }

    /// Total number of files scanned under [`Self::root`].
    pub fn total_files(&self) -> u64 {
        self.dirs.first().map_or(0, |d| d.file_count)
    }

    /// Total number of subdirectories scanned under [`Self::root`].
    pub fn total_dirs(&self) -> u64 {
        self.dirs.first().map_or(0, |d| d.dir_count)
    }

    pub(super) fn indexed_sizes(&self) -> impl Iterator<Item = u64> + '_ {
        self.files.iter().map(|file| file.size_bytes)
    }

    pub(super) fn indexed_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.files.iter().map(|file| &*file.name)
    }

    pub(super) fn indexed_file(&self, index: usize) -> FileSearchItem {
        let file = &self.files[index];
        FileSearchItem {
            name: file.name.to_string(),
            path: self.reconstruct_file_path(file),
            size_bytes: file.size_bytes,
            allocated_bytes: file.allocated_bytes,
            ext: extract_extension(&file.name),
            category: file.category,
            modified_unix: file.modified_unix,
        }
    }

    pub(super) fn indexed_empty_directories(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.dirs.iter().enumerate().skip(1)
            .filter(|(_, dir)| dir.subdirs.is_empty() && dir.direct_files.is_empty())
            .map(|(index, _)| self.reconstruct_dir_path(index as u32))
    }

    /// Wall-clock scan duration in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Pre-computed per-extension space breakdown, sorted descending by `size_bytes`.
    pub fn extension_stats(&self) -> &[ExtensionStat] {
        &self.extension_stats
    }

    /// Returns the direct subdirectories and files of `dir`, sorted descending by `size_bytes`.
    ///
    /// Executes purely in-memory against the cached arena (zero filesystem I/O).
    pub fn children_of(&self, dir: &Path) -> Vec<DiskEntry> {
        let normalized_dir = normalize_display_path(dir);
        let Some(dir_idx) = self.find_dir_index(&normalized_dir) else {
            return Vec::new();
        };
        let node = &self.dirs[dir_idx];

        let mut entries = Vec::with_capacity(node.subdirs.len() + node.direct_files.len());
        for &sub_idx in &node.subdirs {
            let sub = &self.dirs[sub_idx as usize];
            entries.push(DiskEntry {
                name: sub.name.to_string(),
                path: normalized_dir.join(&*sub.name),
                size_bytes: sub.size_bytes,
                allocated_bytes: sub.allocated_bytes,
                file_count: sub.file_count,
                dir_count: sub.dir_count,
                is_dir: true,
                modified_unix: sub.modified_unix,
                category: sub.dominant_category,
            });
        }
        for &file_idx in &node.direct_files {
            let file = &self.files[file_idx as usize];
            entries.push(DiskEntry {
                name: file.name.to_string(),
                path: normalized_dir.join(&*file.name),
                size_bytes: file.size_bytes,
                allocated_bytes: file.allocated_bytes,
                file_count: 1,
                dir_count: 0,
                is_dir: false,
                modified_unix: file.modified_unix,
                category: file.category,
            });
        }

        entries.sort_by(compare_disk_entries);
        entries
    }

    pub(crate) fn has_directory(&self, dir: &Path) -> bool {
        self.find_dir_index(&normalize_display_path(dir)).is_some()
    }

    /// Returns up to `limit` non-zero direct entries of `dir` sorted descending by `size_bytes`,
    /// ready for squarified treemap rendering.
    pub fn treemap_entries(&self, dir: &Path, limit: usize) -> Vec<DiskEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut entries = self.children_of(dir);
        entries.retain(|e| e.size_bytes > 0);
        entries.truncate(limit);
        entries
    }

    /// Instant WizTree-style file search across all scanned files, sorted descending by `size_bytes`.
    ///
    /// - `query`: case-insensitive substring match, or glob wildcard match when containing `*` or `?`
    ///   (e.g. `"*.mp4"`, `"backup*2026*.zip"`, `"windows\\system32"`).
    /// - `ext_filter`: optional exact extension filter (with or without leading `.`, or `"(no ext)"`).
    /// - `limit`: maximum number of matches to return.
    pub fn top_files(
        &self,
        query: &str,
        ext_filter: Option<&str>,
        limit: usize,
    ) -> Vec<FileSearchItem> {
        self.filter_top_files(query, ext_filter, limit, 0, |_, _| true)
    }

    pub(crate) fn filter_top_files(
        &self,
        query: &str,
        ext_filter: Option<&str>,
        limit: usize,
        minimum_bytes: u64,
        include: impl Fn(&str, u64) -> bool,
    ) -> Vec<FileSearchItem> {
        if limit == 0 || self.files.is_empty() {
            return Vec::new();
        }

        let clean_ext = ext_filter
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty());

        let clean_query = query.trim().replace('/', "\\").to_ascii_lowercase();
        let has_query = !clean_query.is_empty();
        let is_wildcard = clean_query.contains('*') || clean_query.contains('?');
        let match_full_path = clean_query.contains('\\');

        let mut results = Vec::with_capacity(limit.min(self.files.len()));

        for file in &self.files {
            if file.size_bytes < minimum_bytes {
                break;
            }
            if !include(&file.name, file.modified_unix) {
                continue;
            }
            if let Some(ref want_ext) = clean_ext {
                if !extension_matches_filter(&file.name, want_ext) {
                    continue;
                }
            }

            let mut cached_path: Option<PathBuf> = None;

            if has_query {
                let matched = if match_full_path {
                    let full = self.reconstruct_file_path(file);
                    let full_str = full.to_string_lossy();
                    let ok = if is_wildcard {
                        wildcard_match_ignore_case(clean_query.as_bytes(), full_str.as_bytes())
                    } else {
                        contains_ascii_ignore_case(&full_str, &clean_query)
                    };
                    if ok {
                        cached_path = Some(full);
                    }
                    ok
                } else if is_wildcard {
                    wildcard_match_ignore_case(clean_query.as_bytes(), file.name.as_bytes())
                } else {
                    contains_ascii_ignore_case(&file.name, &clean_query)
                };

                if !matched {
                    continue;
                }
            }

            let path = cached_path.unwrap_or_else(|| self.reconstruct_file_path(file));
            let ext = extract_extension(&file.name);
            results.push(FileSearchItem {
                name: file.name.to_string(),
                path,
                size_bytes: file.size_bytes,
                allocated_bytes: file.allocated_bytes,
                ext,
                category: file.category,
                modified_unix: file.modified_unix,
            });

            if results.len() >= limit {
                break;
            }
        }

        results
    }

    fn find_dir_index(&self, normalized_dir: &Path) -> Option<usize> {
        if self.dirs.is_empty() {
            return None;
        }
        let root_s = self.root.to_string_lossy();
        let target_s = normalized_dir.to_string_lossy();
        let tail = relative_path_tail(&root_s, &target_s)?;
        let mut idx = 0usize;
        for seg in tail.split('\\').filter(|seg| !seg.is_empty()) {
            let found = self.dirs[idx]
                .subdirs
                .iter()
                .copied()
                .find(|&sub_idx| names_equal(&self.dirs[sub_idx as usize].name, seg))?;
            idx = found as usize;
        }
        Some(idx)
    }

    fn reconstruct_dir_path(&self, dir_idx: u32) -> PathBuf {
        if dir_idx == 0 {
            return self.root.clone();
        }
        let mut chain = Vec::new();
        let mut cur = dir_idx;
        let mut hops = 0usize;
        while cur != 0 && cur != u32::MAX && hops < 512 {
            let Some(node) = self.dirs.get(cur as usize) else {
                break;
            };
            chain.push(&*node.name);
            cur = node.parent;
            hops += 1;
        }
        let mut path = self.root.clone();
        for seg in chain.into_iter().rev() {
            path.push(seg);
        }
        path
    }

    fn reconstruct_file_path(&self, file: &FlatFile) -> PathBuf {
        let mut path = self.reconstruct_dir_path(file.parent_dir);
        path.push(&*file.name);
        path
    }
}

fn category_index(cat: FileCategory) -> usize {
    match cat {
        FileCategory::Video => 0,
        FileCategory::Audio => 1,
        FileCategory::Image => 2,
        FileCategory::Archive => 3,
        FileCategory::Executable => 4,
        FileCategory::Document => 5,
        FileCategory::Code => 6,
        FileCategory::DiskImage => 7,
        FileCategory::System => 8,
        FileCategory::Other => 9,
    }
}

fn index_to_category(idx: usize) -> FileCategory {
    match idx {
        0 => FileCategory::Video,
        1 => FileCategory::Audio,
        2 => FileCategory::Image,
        3 => FileCategory::Archive,
        4 => FileCategory::Executable,
        5 => FileCategory::Document,
        6 => FileCategory::Code,
        7 => FileCategory::DiskImage,
        8 => FileCategory::System,
        _ => FileCategory::Other,
    }
}

fn dominant_category_from_totals(totals: &[u64; FILE_CATEGORY_COUNT]) -> FileCategory {
    let mut best_idx = 9usize; // FileCategory::Other
    let mut best_bytes = 0u64;
    for (idx, &bytes) in totals.iter().enumerate() {
        if bytes > best_bytes {
            best_bytes = bytes;
            best_idx = idx;
        }
    }
    index_to_category(best_idx)
}

/// Zero-allocation slice of a filename's extension (without leading `.`), or `None` if extensionless.
#[inline]
pub(crate) fn extension_slice(name: &str) -> Option<&str> {
    let pos = name.rfind('.')?;
    if pos > 0 && pos + 1 < name.len() {
        Some(&name[pos + 1..])
    } else {
        None
    }
}

/// Extracts the lowercase file extension without a leading dot, or `"(no ext)"` if none.
pub(crate) fn extract_extension(name: &str) -> String {
    match extension_slice(name) {
        Some(ext) => ext.to_ascii_lowercase(),
        None => "(no ext)".to_string(),
    }
}

/// Zero-allocation case-insensitive ASCII string comparison for fast sorting.
#[inline]
pub(crate) fn cmp_ascii_ignore_case(a: &str, b: &str) -> CmpOrdering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != CmpOrdering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Zero-allocation check comparing a filename's extension against a pre-lowercased filter
/// (including `"(no ext)"` for extensionless files).
#[inline]
fn extension_matches_filter(name: &str, want_ext_lower: &str) -> bool {
    match extension_slice(name) {
        Some(ext) => ext.eq_ignore_ascii_case(want_ext_lower),
        None => want_ext_lower == "(no ext)",
    }
}

/// Zero-allocation ASCII case-insensitive substring check where `needle_lower` is pre-lowercased.
#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    let limit = hb.len() - nb.len();
    for start in 0..=limit {
        if hb[start].to_ascii_lowercase() == first
            && hb[start + 1..start + nb.len()]
                .iter()
                .zip(&nb[1..])
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

/// Allocation-free ASCII case-insensitive wildcard glob matcher supporting `*` (0+ chars) and `?`
/// (single char), where `pattern_lower` is pre-lowercased.
fn wildcard_match_ignore_case(pattern_lower: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < text.len() {
        if pi < pattern_lower.len()
            && (pattern_lower[pi] == b'?' || pattern_lower[pi] == text[ti].to_ascii_lowercase())
        {
            pi += 1;
            ti += 1;
        } else if pi < pattern_lower.len() && pattern_lower[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < pattern_lower.len() && pattern_lower[pi] == b'*' {
        pi += 1;
    }

    pi == pattern_lower.len()
}

fn compare_disk_entries(a: &DiskEntry, b: &DiskEntry) -> CmpOrdering {
    b.size_bytes
        .cmp(&a.size_bytes)
        .then_with(|| b.is_dir.cmp(&a.is_dir))
        .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
}

fn compare_flat_files(a: &FlatFile, b: &FlatFile) -> CmpOrdering {
    b.size_bytes
        .cmp(&a.size_bytes)
        .then_with(|| b.allocated_bytes.cmp(&a.allocated_bytes))
        .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
}

fn names_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Converts a Windows `FILETIME` (100-ns intervals since 1601-01-01) to Unix seconds.
#[cfg(windows)]
#[inline]
fn filetime_to_unix(low: u32, high: u32) -> u64 {
    const WINDOWS_EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    let ticks = ((high as u64) << 32) | (low as u64);
    let secs = ticks / 10_000_000;
    secs.saturating_sub(WINDOWS_EPOCH_DIFF_SECS)
}

/// Allocated bytes for a file seen by the Win32 `FindFirstFileExW` scanners: the size rounded up
/// to 4 KB clusters, or, for NTFS-compressed, sparse and cloud placeholder (OneDrive
/// online-only) files, what the file system reports with `GetCompressedFileSizeW`. The name is
/// only built for those rare files.
#[cfg(windows)]
#[inline]
fn windows_allocated_bytes(dir: &Path, name: impl FnOnce() -> String, size: u64, attrs: u32) -> u64 {
    spacemap::sizes::windows_allocated(size, attrs, || {
        spacemap::sizes::compressed_file_size(&dir.join(name()))
    })
}

/// Returns the drive letter (e.g. `'C'`) when `path` is a Windows volume root such as `C:\`.
pub(crate) fn extract_drive_root_letter(path: &Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

/// Normalizes a path for consistent lookup and UI display (no `\\?\`, backslashes on Windows,
/// bare `C:` converted to `C:\`, trailing backslash trimmed for non-root folders).
pub(crate) fn normalize_display_path(path: &Path) -> PathBuf {
    let stripped = strip_extended_prefix(path);
    let mut s = stripped.to_string_lossy().replace('/', "\\");

    if s.starts_with(r"\\") {
        let rest = &s[2..];
        let mut collapsed = String::with_capacity(s.len());
        collapsed.push_str(r"\\");
        let mut prev_slash = false;
        for ch in rest.chars() {
            if ch == '\\' {
                if !prev_slash {
                    collapsed.push(ch);
                }
                prev_slash = true;
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        s = collapsed;
    } else {
        let mut collapsed = String::with_capacity(s.len());
        let mut prev_slash = false;
        for ch in s.chars() {
            if ch == '\\' {
                if !prev_slash {
                    collapsed.push(ch);
                }
                prev_slash = true;
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        s = collapsed;
    }

    let bytes = s.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        s.push('\\');
    } else if bytes.len() > 3 && s.ends_with('\\') {
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
    }

    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // SAFETY: byte 0 is ASCII alphabetic, so uppercasing keeps valid UTF-8.
        unsafe {
            s.as_bytes_mut()[0].make_ascii_uppercase();
        }
    }

    PathBuf::from(s)
}

/// Zero-allocation extraction of the relative path tail of `target` under `root`.
/// Returns `Some("")` when `target` equals `root`, or `None` when outside `root`.
fn relative_path_tail<'a>(root: &str, target: &'a str) -> Option<&'a str> {
    let root_trimmed = root.trim_end_matches('\\');
    let target_trimmed = target.trim_end_matches('\\');

    if names_equal(root_trimmed, target_trimmed) {
        return Some("");
    }

    let root_len = root_trimmed.len();
    if target_trimmed.len() <= root_len || !target_trimmed.is_char_boundary(root_len) {
        return None;
    }
    if target_trimmed.as_bytes()[root_len] != b'\\' {
        return None;
    }
    if !names_equal(&target_trimmed[..root_len], root_trimmed) {
        return None;
    }

    Some(&target_trimmed[root_len + 1..])
}

/// A small in-memory scan for UI tests: `files` are `("Folder/name.ext", bytes)` under `root`.
#[cfg(test)]
pub(crate) fn disk_tree_for_tests(root: &Path, files: &[(&str, u64)]) -> DiskTree {
    use crate::cleaner::mft::MftRecordSummary;
    let mut records = Vec::new();
    let mut dirs: HashMap<String, u64> = HashMap::new();
    let mut next = NTFS_ROOT_RECORD_ID + 1000;
    #[allow(clippy::explicit_counter_loop)] // next is also bumped for every new folder
    for (rel, bytes) in files {
        let mut parent = NTFS_ROOT_RECORD_ID;
        let parts: Vec<&str> = rel.split('/').collect();
        for depth in 0..parts.len() - 1 {
            let key = parts[..=depth].join("/");
            parent = *dirs.entry(key).or_insert_with(|| {
                next += 1;
                records.push(MftRecordSummary {
                    record_id: next,
                    parent_id: parent,
                    name: parts[depth].into(),
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 1_700_000_000,
                    is_dir: true,
                });
                next
            });
        }
        next += 1;
        records.push(MftRecordSummary {
            record_id: next,
            parent_id: parent,
            name: parts[parts.len() - 1].into(),
            size_bytes: *bytes,
            allocated_bytes: bytes.div_ceil(4096) * 4096,
            modified_unix: 1_700_000_000,
            is_dir: false,
        });
    }
    build_disk_tree_from_mft(
        root.to_path_buf(),
        MftScanOutput {
            records,
            duration_ms: 1,
        },
        1,
    )
}

/// Fast non-cryptographic hasher for internal aggregation maps (extensions, MFT overflow IDs).
#[derive(Default)]
struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type FastBuildHasher = std::hash::BuildHasherDefault<FastHasher>;
type FastExtMap = HashMap<String, (u64, u64), FastBuildHasher>;

/// Hybrid O(1) lookup table for NTFS MFT record IDs: flat `Vec<u32>` for dense IDs `< flat.len()`
/// (turning 1M+ SipHash lookups into single L2/L3 array loads) with a fast hash fallback for
/// sparse/high IDs.
struct DirectIdMap {
    flat: Vec<u32>,
    overflow: HashMap<u64, u32, FastBuildHasher>,
}

impl DirectIdMap {
    const MAX_FLAT_LEN: usize = 4_000_000;

    fn with_max_id(max_dir_id: u64) -> Self {
        let flat_len = usize::try_from(max_dir_id.saturating_add(1))
            .unwrap_or(Self::MAX_FLAT_LEN)
            .min(Self::MAX_FLAT_LEN);
        Self {
            flat: vec![u32::MAX; flat_len],
            overflow: HashMap::with_hasher(FastBuildHasher::default()),
        }
    }

    #[inline]
    fn insert_if_vacant(&mut self, id: u64, val: u32) -> bool {
        if let Ok(idx) = usize::try_from(id) {
            if idx < self.flat.len() {
                if self.flat[idx] == u32::MAX {
                    self.flat[idx] = val;
                    return true;
                }
                return false;
            }
        }
        match self.overflow.entry(id) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(val);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    #[inline]
    fn get(&self, id: u64) -> Option<u32> {
        if let Ok(idx) = usize::try_from(id) {
            if idx < self.flat.len() {
                let v = self.flat[idx];
                return (v != u32::MAX).then_some(v);
            }
        }
        self.overflow.get(&id).copied()
    }
}

/// Builds a complete [`DiskTree`] from raw [`MftScanOutput`] in a fast, cycle-safe,
/// iterative O(N) bottom-up pass.
pub(crate) fn build_disk_tree_from_mft(
    root: PathBuf,
    output: MftScanOutput,
    duration_ms: u64,
) -> DiskTree {
    // Quick linear scan to size the flat MFT ID table and directory arena upfront.
    let mut dir_count_est = 0usize;
    let mut max_dir_id = NTFS_ROOT_RECORD_ID;
    for rec in &output.records {
        if rec.is_dir && rec.record_id != NTFS_ROOT_RECORD_ID {
            dir_count_est += 1;
            if rec.record_id > max_dir_id {
                max_dir_id = rec.record_id;
            }
        }
    }

    let root_name = root.to_string_lossy().into_owned();
    let mut dirs = Vec::with_capacity(dir_count_est + 1);
    dirs.push(DirArenaNode {
        name: root_name.into(),
        parent: u32::MAX,
        size_bytes: 0,
        allocated_bytes: 0,
        file_count: 0,
        dir_count: 0,
        modified_unix: 0,
        dominant_category: FileCategory::Other,
        subdirs: Vec::new(),
        direct_files: Vec::new(),
    });

    // Pass 1: assign arena indices to all directory records
    let mut id_to_dir = DirectIdMap::with_max_id(max_dir_id);
    id_to_dir.insert_if_vacant(NTFS_ROOT_RECORD_ID, 0);

    let mut dir_parent_ids: Vec<u64> = Vec::with_capacity(dir_count_est + 1);
    dir_parent_ids.push(NTFS_ROOT_RECORD_ID);

    for rec in &output.records {
        if rec.is_dir && rec.record_id != NTFS_ROOT_RECORD_ID {
            let idx = dirs.len() as u32;
            if id_to_dir.insert_if_vacant(rec.record_id, idx) {
                dirs.push(DirArenaNode {
                    name: Arc::clone(&rec.name),
                    parent: u32::MAX,
                    size_bytes: 0,
                    allocated_bytes: 0,
                    file_count: 0,
                    dir_count: 0,
                    modified_unix: rec.modified_unix,
                    dominant_category: FileCategory::Other,
                    subdirs: Vec::new(),
                    direct_files: Vec::new(),
                });
                dir_parent_ids.push(rec.parent_id);
            }
        }
    }

    // Pass 2: link directory children to parents
    for idx in 1..dirs.len() {
        let parent_id = dir_parent_ids[idx];
        if let Some(parent_idx) = id_to_dir.get(parent_id) {
            if parent_idx as usize != idx {
                dirs[idx].parent = parent_idx;
                dirs[parent_idx as usize].subdirs.push(idx as u32);
            }
        }
    }
    drop(dir_parent_ids);

    // Pass 3: BFS from root `0` to compute cycle-free topological order and reachability
    let mut reachable = vec![false; dirs.len()];
    let mut bfs_order = Vec::with_capacity(dirs.len());
    let mut queue = VecDeque::with_capacity(dirs.len().min(4096));
    reachable[0] = true;
    queue.push_back(0u32);

    while let Some(u) = queue.pop_front() {
        bfs_order.push(u);
        let mut children = std::mem::take(&mut dirs[u as usize].subdirs);
        children.retain(|&child| {
            if !reachable[child as usize] {
                reachable[child as usize] = true;
                queue.push_back(child);
                true
            } else {
                false
            }
        });
        dirs[u as usize].subdirs = children;
    }

    // Pass 4: collect all files under reachable directories (moving `Arc<str>` with zero copies)
    let mut files = Vec::with_capacity(output.records.len().saturating_sub(dir_count_est));
    for rec in output.records {
        if !rec.is_dir {
            if let Some(parent_idx) = id_to_dir.get(rec.parent_id) {
                if reachable[parent_idx as usize] {
                    let category = extension_slice(&rec.name)
                        .map(classify_extension)
                        .unwrap_or(FileCategory::Other);
                    files.push(FlatFile {
                        parent_dir: parent_idx,
                        name: rec.name,
                        size_bytes: rec.size_bytes,
                        allocated_bytes: rec.allocated_bytes,
                        modified_unix: rec.modified_unix,
                        category,
                    });
                }
            }
        }
    }

    finalize_disk_tree(
        root,
        ScanEngineKind::NtfsMft,
        duration_ms,
        dirs,
        files,
        bfs_order,
    )
}

#[inline]
fn accumulate_ext_entry(ext_map: &mut FastExtMap, name: &str, size_bytes: u64) {
    let mut stack_ext = [0u8; 32];
    let ext_lookup: Option<&str> = match extension_slice(name) {
        None => Some("(no ext)"),
        Some(raw) if raw.len() <= stack_ext.len() && raw.is_ascii() => {
            for (dst, &src) in stack_ext.iter_mut().zip(raw.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            std::str::from_utf8(&stack_ext[..raw.len()]).ok()
        }
        Some(_) => None,
    };
    if let Some(key) = ext_lookup {
        if let Some(entry) = ext_map.get_mut(key) {
            entry.0 = entry.0.saturating_add(size_bytes);
            entry.1 = entry.1.saturating_add(1);
        } else {
            ext_map.insert(key.to_owned(), (size_bytes, 1));
        }
    } else {
        let ext = extract_extension(name);
        let entry = ext_map.entry(ext).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(size_bytes);
        entry.1 = entry.1.saturating_add(1);
    }
}

fn compute_extension_stats(files: &[FlatFile]) -> Vec<ExtensionStat> {
    let ext_map: FastExtMap = if files.len() >= 16_384 {
        let partials: Vec<FastExtMap> = files
            .par_chunks(4096)
            .map(|chunk| {
                let mut local: FastExtMap =
                    HashMap::with_capacity_and_hasher(128, FastBuildHasher::default());
                for file in chunk {
                    accumulate_ext_entry(&mut local, &file.name, file.size_bytes);
                }
                local
            })
            .collect();
        let mut merged: FastExtMap =
            HashMap::with_capacity_and_hasher(256, FastBuildHasher::default());
        for part in partials {
            for (ext, (bytes, count)) in part {
                let entry = merged.entry(ext).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(bytes);
                entry.1 = entry.1.saturating_add(count);
            }
        }
        merged
    } else {
        let mut local: FastExtMap =
            HashMap::with_capacity_and_hasher(256, FastBuildHasher::default());
        for file in files {
            accumulate_ext_entry(&mut local, &file.name, file.size_bytes);
        }
        local
    };

    let mut extension_stats: Vec<ExtensionStat> = ext_map
        .into_iter()
        .map(|(ext, (size_bytes, file_count))| {
            let category = classify_extension(&ext);
            ExtensionStat {
                ext,
                size_bytes,
                file_count,
                category,
            }
        })
        .collect();
    extension_stats.sort_unstable_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.ext.cmp(&b.ext))
    });
    extension_stats
}

/// Shared finalizer for both MFT and Win32Parallel arenas:
/// sorts files descending once, computes extension stats in parallel with directory aggregation,
/// and rolls up sizes bottom-up.
fn finalize_disk_tree(
    root: PathBuf,
    engine: ScanEngineKind,
    duration_ms: u64,
    mut dirs: Vec<DirArenaNode>,
    mut files: Vec<FlatFile>,
    bfs_order: Vec<u32>,
) -> DiskTree {
    // Sort flat file list once in parallel descending by size
    files.par_sort_unstable_by(compare_flat_files);

    // Populate directory stats + direct_files in parallel with extension aggregation
    let ((), extension_stats) = rayon::join(
        || {
            // Pre-count direct files per directory for MFT arenas (Win32Parallel already
            // pre-sized `direct_files` during `flatten_recursive_tree`).
            if engine == ScanEngineKind::NtfsMft {
                let mut counts = vec![0u32; dirs.len()];
                for file in &files {
                    counts[file.parent_dir as usize] += 1;
                }
                for (dir, &count) in dirs.iter_mut().zip(&counts) {
                    if count > 0 && dir.direct_files.capacity() < count as usize {
                        dir.direct_files.reserve_exact(count as usize);
                    }
                }
            }

            let mut cat_totals = vec![[0u64; FILE_CATEGORY_COUNT]; dirs.len()];

            for (idx, file) in files.iter().enumerate() {
                let p = file.parent_dir as usize;
                let dir = &mut dirs[p];
                dir.direct_files.push(idx as u32);
                dir.size_bytes = dir.size_bytes.saturating_add(file.size_bytes);
                dir.allocated_bytes = dir.allocated_bytes.saturating_add(file.allocated_bytes);
                dir.file_count = dir.file_count.saturating_add(1);
                if file.modified_unix > dir.modified_unix {
                    dir.modified_unix = file.modified_unix;
                }
                let cidx = category_index(file.category);
                cat_totals[p][cidx] = cat_totals[p][cidx].saturating_add(file.size_bytes);
            }

            // Bottom-up roll-up in reverse topological order
            for &dir_idx in bfs_order.iter().rev() {
                let idx = dir_idx as usize;
                dirs[idx].dominant_category = dominant_category_from_totals(&cat_totals[idx]);

                // Sort direct subdirs descending by rolled-up size (zero auxiliary alloc)
                if dirs[idx].subdirs.len() > 1 {
                    let mut subdirs = std::mem::take(&mut dirs[idx].subdirs);
                    subdirs.sort_unstable_by(|&a, &b| {
                        let da = &dirs[a as usize];
                        let db = &dirs[b as usize];
                        db.size_bytes
                            .cmp(&da.size_bytes)
                            .then_with(|| cmp_ascii_ignore_case(&da.name, &db.name))
                    });
                    dirs[idx].subdirs = subdirs;
                }

                let parent = dirs[idx].parent;
                if parent != u32::MAX && (parent as usize) < dirs.len() {
                    let p = parent as usize;
                    let sz = dirs[idx].size_bytes;
                    let alloc = dirs[idx].allocated_bytes;
                    let fc = dirs[idx].file_count;
                    let dc = dirs[idx].dir_count;
                    let mtime = dirs[idx].modified_unix;

                    dirs[p].size_bytes = dirs[p].size_bytes.saturating_add(sz);
                    dirs[p].allocated_bytes = dirs[p].allocated_bytes.saturating_add(alloc);
                    dirs[p].file_count = dirs[p].file_count.saturating_add(fc);
                    dirs[p].dir_count = dirs[p].dir_count.saturating_add(dc).saturating_add(1);
                    if mtime > dirs[p].modified_unix {
                        dirs[p].modified_unix = mtime;
                    }
                    let child_cats = cat_totals[idx];
                    for (dst, src) in cat_totals[p].iter_mut().zip(child_cats) {
                        *dst = dst.saturating_add(src);
                    }
                }
            }
        },
        || compute_extension_stats(&files),
    );

    DiskTree {
        root,
        engine,
        duration_ms,
        dirs,
        files,
        extension_stats,
    }
}

// ---------------------------------------------------------------------------
// Hybrid scan_disk_tree: NTFS MFT Turbo -> Win32 Parallel FindFirstFileExW
// ---------------------------------------------------------------------------

struct AtomicScanState {
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    pulse: AtomicU64,
    started: Instant,
    progress: Arc<Mutex<ScanProgress>>,
    cancel: Arc<AtomicBool>,
}

impl AtomicScanState {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn flush_batch(
        &self,
        files_added: u64,
        dirs_added: u64,
        bytes_added: u64,
        format_path: Option<&dyn Fn() -> String>,
    ) {
        if files_added == 0 && dirs_added == 0 && bytes_added == 0 && format_path.is_none() {
            return;
        }
        let total_files = self.files.fetch_add(files_added, Ordering::Relaxed) + files_added;
        let total_dirs = self.dirs.fetch_add(dirs_added, Ordering::Relaxed) + dirs_added;
        let total_bytes = self.bytes.fetch_add(bytes_added, Ordering::Relaxed) + bytes_added;
        if let Some(fmt) = format_path {
            let tick = self.pulse.fetch_add(1, Ordering::Relaxed);
            if tick.is_multiple_of(2) {
                if let Ok(mut guard) = self.progress.try_lock() {
                    guard.files_scanned = total_files;
                    guard.dirs_scanned = total_dirs;
                    guard.bytes_scanned = total_bytes;
                    guard.elapsed_ms = self.started.elapsed().as_millis() as u64;
                    guard.current_path = fmt();
                    guard.engine = ScanEngineKind::Win32Parallel;
                }
            }
        }
    }
}

/// Thread-local progress batcher that avoids 4 atomic `fetch_add`s per directory across Rayon
/// workers, flushing every 32 directories or 256 files (and on drop).
struct LocalProgress<'a> {
    state: &'a AtomicScanState,
    files: u64,
    dirs: u64,
    bytes: u64,
    dir_ops: u32,
}

impl<'a> LocalProgress<'a> {
    #[inline]
    fn new(state: &'a AtomicScanState) -> Self {
        Self {
            state,
            files: 0,
            dirs: 0,
            bytes: 0,
            dir_ops: 0,
        }
    }

    #[inline]
    fn record(
        &mut self,
        files_added: u64,
        dirs_added: u64,
        bytes_added: u64,
        format_path: &dyn Fn() -> String,
    ) {
        self.files += files_added;
        self.dirs += dirs_added;
        self.bytes += bytes_added;
        self.dir_ops += 1;
        if self.dir_ops >= 32 || self.files >= 256 {
            let f = std::mem::take(&mut self.files);
            let d = std::mem::take(&mut self.dirs);
            let b = std::mem::take(&mut self.bytes);
            self.dir_ops = 0;
            self.state.flush_batch(f, d, b, Some(format_path));
        }
    }
}

impl Drop for LocalProgress<'_> {
    fn drop(&mut self) {
        if self.files > 0 || self.dirs > 0 || self.bytes > 0 {
            self.state
                .flush_batch(self.files, self.dirs, self.bytes, None);
        }
    }
}

struct RecursiveDir {
    name: Arc<str>,
    modified_unix: u64,
    files: Vec<RawFile>,
    subdirs: Vec<RecursiveDir>,
}

struct RawFile {
    name: Arc<str>,
    size_bytes: u64,
    allocated_bytes: u64,
    modified_unix: u64,
}

/// Scans `root` using our turbo hybrid engine:
/// 1. On Windows drive roots (e.g. `C:\`), tries direct NTFS `$MFT` reading (`ScanEngineKind::NtfsMft`).
/// 2. If MFT is unavailable (`AccessDenied` / `NotNtfs`) or scanning a subfolder, seamlessly falls back
///    to multi-threaded `rayon` + Win32 `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`).
///
/// Automatically skips all reparse points (symlinks, directory junctions, mount points,
/// OneDrive placeholders) to prevent infinite loops and double counting.
pub fn scan_disk_tree(
    root: &Path,
    progress: Arc<Mutex<ScanProgress>>,
    cancel: Arc<AtomicBool>,
) -> Result<DiskTree, CleanerError> {
    let raw = root.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(CleanerError::InvalidPath("root path is empty".into()));
    }

    let normalized_root = normalize_display_path(root);
    let meta = std::fs::metadata(&normalized_root).map_err(|e| {
        CleanerError::InvalidPath(format!(
            "cannot access {}: {e}",
            normalized_root.display()
        ))
    })?;
    if !meta.is_dir() {
        return Err(CleanerError::InvalidPath(format!(
            "not a directory: {}",
            normalized_root.display()
        )));
    }

    let started = Instant::now();

    // 1. Try direct NTFS MFT Turbo on Windows drive roots
    #[cfg(windows)]
    if let Some(drive_letter) = extract_drive_root_letter(&normalized_root) {
        if let Ok(mut guard) = progress.lock() {
            *guard = ScanProgress {
                files_scanned: 0,
                dirs_scanned: 0,
                bytes_scanned: 0,
                elapsed_ms: 0,
                current_path: format!("Reading NTFS $MFT on {drive_letter}:\\..."),
                engine: ScanEngineKind::NtfsMft,
                finished: false,
                cancelled: false,
            };
        }

        match crate::cleaner::mft::scan_ntfs_volume(drive_letter, &progress, &cancel) {
            Ok(mft_out) => {
                if cancel.load(Ordering::Relaxed) {
                    mark_progress_cancelled(&progress, started, ScanEngineKind::NtfsMft);
                    return Err(CleanerError::Cancelled);
                }
                let mut tree = build_disk_tree_from_mft(normalized_root, mft_out, 0);
                tree.duration_ms = started.elapsed().as_millis() as u64;
                if let Ok(mut guard) = progress.lock() {
                    guard.files_scanned = tree.total_files();
                    guard.dirs_scanned = tree.total_dirs();
                    guard.bytes_scanned = tree.total_bytes();
                    guard.elapsed_ms = tree.duration_ms();
                    guard.current_path.clear();
                    guard.engine = ScanEngineKind::NtfsMft;
                    guard.finished = true;
                    guard.cancelled = false;
                }
                return Ok(tree);
            }
            Err(MftError::Cancelled) => {
                mark_progress_cancelled(&progress, started, ScanEngineKind::NtfsMft);
                return Err(CleanerError::Cancelled);
            }
            Err(MftError::AccessDenied | MftError::NotNtfs | MftError::Io(_)) => {
                // Seamless fallback to Win32 Parallel scanner below
            }
        }
    }

    // 2. Win32 Parallel FindFirstFileExW + rayon engine
    if let Ok(mut guard) = progress.lock() {
        *guard = ScanProgress {
            files_scanned: 0,
            dirs_scanned: 0,
            bytes_scanned: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            current_path: normalized_root.to_string_lossy().into_owned(),
            engine: ScanEngineKind::Win32Parallel,
            finished: false,
            cancelled: false,
        };
    }

    let state = AtomicScanState {
        files: AtomicU64::new(0),
        dirs: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        pulse: AtomicU64::new(0),
        started,
        progress: Arc::clone(&progress),
        cancel: Arc::clone(&cancel),
    };

    let root_name: Arc<str> = normalized_root
        .file_name()
        .map(|s| Arc::from(s.to_string_lossy().as_ref()))
        .unwrap_or_else(|| Arc::from(normalized_root.to_string_lossy().as_ref()));

    let root_node = {
        let mut local = LocalProgress::new(&state);
        #[cfg(windows)]
        {
            let mut root_wide = to_extended_wide_dir_base(&normalized_root);
            scan_dir_recursive_wide(&mut root_wide, root_name, 0, 0, &state, &mut local)
        }
        #[cfg(not(windows))]
        {
            scan_dir_recursive(&normalized_root, root_name, 0, &state, &mut local)
        }
    };

    if state.is_cancelled() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if let Ok(mut guard) = progress.lock() {
            guard.files_scanned = state.files.load(Ordering::Relaxed);
            guard.dirs_scanned = state.dirs.load(Ordering::Relaxed);
            guard.bytes_scanned = state.bytes.load(Ordering::Relaxed);
            guard.elapsed_ms = elapsed_ms;
            guard.engine = ScanEngineKind::Win32Parallel;
            guard.finished = true;
            guard.cancelled = true;
        }
        return Err(CleanerError::Cancelled);
    }

    let root_node = root_node.ok_or(CleanerError::Cancelled)?;

    // Flatten recursive tree into pre-sized compact arena + sorted flat file table
    let dir_hint = usize::try_from(state.dirs.load(Ordering::Relaxed)).unwrap_or(0);
    let file_hint = usize::try_from(state.files.load(Ordering::Relaxed)).unwrap_or(0);
    let (dirs, files, bfs_order) = flatten_recursive_tree(root_node, dir_hint, file_hint);
    let mut tree = finalize_disk_tree(
        normalized_root,
        ScanEngineKind::Win32Parallel,
        0,
        dirs,
        files,
        bfs_order,
    );
    let elapsed_ms = started.elapsed().as_millis() as u64;
    tree.duration_ms = elapsed_ms;

    if let Ok(mut guard) = progress.lock() {
        guard.files_scanned = tree.total_files();
        guard.dirs_scanned = tree.total_dirs();
        guard.bytes_scanned = tree.total_bytes();
        guard.elapsed_ms = elapsed_ms;
        guard.current_path.clear();
        guard.engine = ScanEngineKind::Win32Parallel;
        guard.finished = true;
        guard.cancelled = false;
    }

    Ok(tree)
}

#[cfg(windows)]
fn mark_progress_cancelled(
    progress: &Arc<Mutex<ScanProgress>>,
    started: Instant,
    engine: ScanEngineKind,
) {
    if let Ok(mut guard) = progress.lock() {
        guard.elapsed_ms = started.elapsed().as_millis() as u64;
        guard.engine = engine;
        guard.finished = true;
        guard.cancelled = true;
    }
}

fn flatten_recursive_tree(
    root: RecursiveDir,
    dir_hint: usize,
    file_hint: usize,
) -> (Vec<DirArenaNode>, Vec<FlatFile>, Vec<u32>) {
    let mut dirs = Vec::with_capacity(dir_hint.saturating_add(1));
    let mut files = Vec::with_capacity(file_hint);
    let mut bfs_order = Vec::with_capacity(dir_hint.saturating_add(1));

    dirs.push(DirArenaNode {
        name: root.name,
        parent: u32::MAX,
        size_bytes: 0,
        allocated_bytes: 0,
        file_count: 0,
        dir_count: 0,
        modified_unix: root.modified_unix,
        dominant_category: FileCategory::Other,
        subdirs: Vec::with_capacity(root.subdirs.len()),
        direct_files: Vec::with_capacity(root.files.len()),
    });

    let mut queue: VecDeque<(u32, Vec<RawFile>, Vec<RecursiveDir>)> =
        VecDeque::with_capacity(dir_hint.clamp(16, 4096));
    queue.push_back((0, root.files, root.subdirs));

    while let Some((dir_idx, raw_files, raw_subdirs)) = queue.pop_front() {
        bfs_order.push(dir_idx);
        for rf in raw_files {
            let category = extension_slice(&rf.name)
                .map(classify_extension)
                .unwrap_or(FileCategory::Other);
            files.push(FlatFile {
                parent_dir: dir_idx,
                name: rf.name,
                size_bytes: rf.size_bytes,
                allocated_bytes: rf.allocated_bytes,
                modified_unix: rf.modified_unix,
                category,
            });
        }
        for sub in raw_subdirs {
            let child_idx = dirs.len() as u32;
            dirs[dir_idx as usize].subdirs.push(child_idx);
            dirs.push(DirArenaNode {
                name: sub.name,
                parent: dir_idx,
                size_bytes: 0,
                allocated_bytes: 0,
                file_count: 0,
                dir_count: 0,
                modified_unix: sub.modified_unix,
                dominant_category: FileCategory::Other,
                subdirs: Vec::with_capacity(sub.subdirs.len()),
                direct_files: Vec::with_capacity(sub.files.len()),
            });
            queue.push_back((child_idx, sub.files, sub.subdirs));
        }
    }

    (dirs, files, bfs_order)
}

#[cfg(windows)]
struct SubdirPending {
    name: Arc<str>,
    /// Populated only when the raw UTF-16 directory name contains unpaired surrogates that cannot
    /// round-trip losslessly through `name.encode_utf16()`.
    raw_wide: Option<Box<[u16]>>,
    modified_unix: u64,
}

#[cfg(windows)]
#[inline]
fn append_wide_subdir(wide_dir: &mut Vec<u16>, sub: &SubdirPending) {
    const BACKSLASH: u16 = b'\\' as u16;
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    if let Some(raw) = &sub.raw_wide {
        wide_dir.extend_from_slice(raw);
    } else if sub.name.is_ascii() {
        wide_dir.extend(sub.name.bytes().map(u16::from));
    } else {
        wide_dir.extend(sub.name.encode_utf16());
    }
}

#[cfg(windows)]
fn scan_dir_recursive_wide(
    wide_dir: &mut Vec<u16>,
    name: Arc<str>,
    modified_unix: u64,
    depth: u32,
    state: &AtomicScanState,
    local: &mut LocalProgress<'_>,
) -> Option<RecursiveDir> {
    if state.is_cancelled() {
        return None;
    }

    let (files, subdir_entries, direct_bytes) =
        enumerate_dir_entries_wide(wide_dir, Some(&state.cancel));

    if state.is_cancelled() {
        return None;
    }

    local.record(
        files.len() as u64,
        subdir_entries.len() as u64,
        direct_bytes,
        &|| wide_dir_to_display_string(wide_dir),
    );

    let next_depth = depth.saturating_add(1);
    // Fan out across Rayon workers near the top of the tree (depth < 4) or on wide folders
    // (>= 8 subdirs). Deep small folders traverse sequentially in-place, reusing `wide_dir` and
    // `local` with zero per-subdir path allocations or atomic progress flushes.
    let parallelize = (depth < 4 && subdir_entries.len() > 1) || subdir_entries.len() >= 8;

    let subdirs: Vec<RecursiveDir> = if parallelize {
        let parent_wide: &[u16] = wide_dir.as_slice();
        subdir_entries
            .into_par_iter()
            .filter_map(|sub| {
                let extra = sub
                    .raw_wide
                    .as_ref()
                    .map_or(sub.name.len(), |r| r.len());
                let mut child_wide = Vec::with_capacity(parent_wide.len() + extra + 8);
                child_wide.extend_from_slice(parent_wide);
                append_wide_subdir(&mut child_wide, &sub);
                let mut branch_local = LocalProgress::new(state);
                scan_dir_recursive_wide(
                    &mut child_wide,
                    sub.name,
                    sub.modified_unix,
                    next_depth,
                    state,
                    &mut branch_local,
                )
            })
            .collect()
    } else if !subdir_entries.is_empty() {
        let mut out = Vec::with_capacity(subdir_entries.len());
        let base_len = wide_dir.len();
        for sub in subdir_entries {
            append_wide_subdir(wide_dir, &sub);
            let child = scan_dir_recursive_wide(
                wide_dir,
                sub.name,
                sub.modified_unix,
                next_depth,
                state,
                local,
            );
            wide_dir.truncate(base_len);
            if let Some(c) = child {
                out.push(c);
            } else if state.is_cancelled() {
                return None;
            }
        }
        out
    } else {
        Vec::new()
    };

    if state.is_cancelled() {
        return None;
    }

    Some(RecursiveDir {
        name,
        modified_unix,
        files,
        subdirs,
    })
}

#[cfg(not(windows))]
fn scan_dir_recursive(
    dir_path: &Path,
    name: Arc<str>,
    modified_unix: u64,
    state: &AtomicScanState,
    local: &mut LocalProgress<'_>,
) -> Option<RecursiveDir> {
    if state.is_cancelled() {
        return None;
    }

    let (files, subdir_entries, direct_bytes) =
        enumerate_dir_entries(dir_path, Some(&state.cancel));

    if state.is_cancelled() {
        return None;
    }

    local.record(
        files.len() as u64,
        subdir_entries.len() as u64,
        direct_bytes,
        &|| dir_path.to_string_lossy().into_owned(),
    );

    let subdirs: Vec<RecursiveDir> = if subdir_entries.len() > 1 {
        subdir_entries
            .into_par_iter()
            .filter_map(|(sub_name, sub_mtime)| {
                let child_path = dir_path.join(&*sub_name);
                let mut branch_local = LocalProgress::new(state);
                scan_dir_recursive(&child_path, sub_name, sub_mtime, state, &mut branch_local)
            })
            .collect()
    } else {
        subdir_entries
            .into_iter()
            .filter_map(|(sub_name, sub_mtime)| {
                let child_path = dir_path.join(&*sub_name);
                scan_dir_recursive(&child_path, sub_name, sub_mtime, state, local)
            })
            .collect()
    };

    if state.is_cancelled() {
        return None;
    }

    Some(RecursiveDir {
        name,
        modified_unix,
        files,
        subdirs,
    })
}

/// Fast parallel size, file-count, and top-N largest files scan for a single file or directory
/// (used by CCleaner+ category discovery). Skips all reparse points safely.
#[cfg(test)]
pub(crate) fn scan_path_stats_with_samples(
    path: &Path,
    sample_limit: usize,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, Vec<CleanFileSample>) {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return (0, 0, Vec::new());
    }

    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            GetFileAttributesExW, GetFileExInfoStandard, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FILE_ATTRIBUTE_DATA,
        };

        let wide = to_extended_wide(path, None);
        let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FILE_ATTRIBUTE_DATA` out-struct.
        let ok = unsafe {
            GetFileAttributesExW(
                PCWSTR(wide.as_ptr()),
                GetFileExInfoStandard,
                (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast::<c_void>(),
            )
        }
        .is_ok();
        if !ok {
            return (0, 0, Vec::new());
        }
        let attrs = data.dwFileAttributes;
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return (0, 0, Vec::new());
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
            let mut samples = Vec::new();
            if sample_limit > 0 && size > 0 {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                samples.push(CleanFileSample {
                    name,
                    path: normalize_display_path(path),
                    size_bytes: size,
                    is_dir: false,
                });
            }
            return (size, 1, samples);
        }
        scan_dir_stats_parallel(path, sample_limit, cancel)
    }

    #[cfg(not(windows))]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return (0, 0, Vec::new());
        };
        if meta.file_type().is_symlink() {
            return (0, 0, Vec::new());
        }
        if meta.is_file() {
            let size = meta.len();
            let mut samples = Vec::new();
            if sample_limit > 0 && size > 0 {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                samples.push(CleanFileSample {
                    name,
                    path: path.to_path_buf(),
                    size_bytes: size,
                    is_dir: false,
                });
            }
            return (size, 1, samples);
        }
        scan_dir_stats_parallel(path, sample_limit, cancel)
    }
}

pub(crate) fn merge_top_samples(
    mut a: Vec<CleanFileSample>,
    mut b: Vec<CleanFileSample>,
    limit: usize,
) -> Vec<CleanFileSample> {
    if limit == 0 {
        return Vec::new();
    }
    a.append(&mut b);
    a.sort_by(|x, y| {
        y.size_bytes
            .cmp(&x.size_bytes)
            .then_with(|| cmp_ascii_ignore_case(&x.name, &y.name))
    });
    a.truncate(limit);
    a
}

#[cfg(test)]
fn scan_dir_stats_parallel(
    dir: &Path,
    sample_limit: usize,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, Vec<CleanFileSample>) {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return (0, 0, Vec::new());
    }
    if sample_limit == 0 {
        let (bytes, files) = measure_dir_tree_fast(dir, cancel);
        return (bytes, files, Vec::new());
    }

    let (direct_bytes, direct_files, mut local_samples, subdirs) =
        enumerate_dir_top_samples(dir, sample_limit, cancel);

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return (direct_bytes, direct_files, local_samples);
    }

    let (sub_bytes, sub_files, sub_samples) = if subdirs.len() > 1 {
        subdirs
            .par_iter()
            .map(|sub| scan_dir_stats_parallel(sub, sample_limit, cancel))
            .reduce(
                || (0, 0, Vec::new()),
                |(b1, f1, s1), (b2, f2, s2)| {
                    (
                        b1.saturating_add(b2),
                        f1.saturating_add(f2),
                        merge_top_samples(s1, s2, sample_limit),
                    )
                },
            )
    } else if let Some(sub) = subdirs.first() {
        scan_dir_stats_parallel(sub, sample_limit, cancel)
    } else {
        (0, 0, Vec::new())
    };

    local_samples = merge_top_samples(local_samples, sub_samples, sample_limit);
    (
        direct_bytes.saturating_add(sub_bytes),
        direct_files.saturating_add(sub_files),
        local_samples,
    )
}

/// Lists direct files and subdirs while decoding filenames ONLY for files large enough to enter
/// the top-`sample_limit` list, eliminating 99%+ of `String` allocations in cache folders.
#[cfg(all(test, windows))]
fn enumerate_dir_top_samples(
    dir_path: &Path,
    sample_limit: usize,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, Vec<CleanFileSample>, Vec<PathBuf>) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    let pattern = to_extended_wide(dir_path, Some("*"));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => return (0, 0, Vec::new(), Vec::new()),
    };

    let mut direct_bytes = 0u64;
    let mut direct_files = 0u64;
    let mut subdirs = Vec::new();
    let mut top: Vec<(u64, String)> = Vec::with_capacity(sample_limit.saturating_add(1));
    let mut min_kept = 0u64;
    let mut iter_count = 0u32;

    loop {
        iter_count = iter_count.wrapping_add(1);
        if iter_count.is_multiple_of(256) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    subdirs.push(dir_path.join(decode_wide_name(&data.cFileName)));
                } else {
                    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    direct_bytes = direct_bytes.saturating_add(size);
                    direct_files += 1;
                    if size > 0 && (top.len() < sample_limit || size > min_kept) {
                        let name = decode_wide_name(&data.cFileName);
                        top.push((size, name));
                        if top.len() >= sample_limit.saturating_mul(2).max(sample_limit + 1) {
                            top.sort_unstable_by(|a, b| {
                                b.0.cmp(&a.0).then_with(|| cmp_ascii_ignore_case(&a.1, &b.1))
                            });
                            top.truncate(sample_limit);
                            min_kept = top.last().map_or(0, |t| t.0);
                        }
                    }
                }
            }
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    top.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| cmp_ascii_ignore_case(&a.1, &b.1)));
    top.truncate(sample_limit);
    let samples = top
        .into_iter()
        .map(|(size_bytes, name)| {
            let path = dir_path.join(&name);
            CleanFileSample {
                name,
                path,
                size_bytes,
                is_dir: false,
            }
        })
        .collect();
    (direct_bytes, direct_files, samples, subdirs)
}

#[cfg(all(test, not(windows)))]
fn enumerate_dir_top_samples(
    dir_path: &Path,
    sample_limit: usize,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, Vec<CleanFileSample>, Vec<PathBuf>) {
    let (mut files, subdirs, direct_bytes) = enumerate_dir_entries(dir_path, cancel);
    let direct_files = files.len() as u64;
    files.retain(|f| f.size_bytes > 0);
    files.sort_unstable_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });
    files.truncate(sample_limit);
    let samples = files
        .into_iter()
        .map(|f| {
            let path = dir_path.join(&*f.name);
            CleanFileSample {
                name: f.name.to_string(),
                path,
                size_bytes: f.size_bytes,
                is_dir: false,
            }
        })
        .collect();
    let sub_paths = subdirs
        .into_iter()
        .map(|(sub, _)| dir_path.join(&*sub))
        .collect();
    (direct_bytes, direct_files, samples, sub_paths)
}

/// Direct directory entry returned by [`enumerate_dir_fast`] from a single kernel batch call.
#[derive(Debug, Clone)]
pub(crate) struct FastDirEntry {
    pub name: String,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub modified_unix: u64,
    pub attrs: u32,
    pub is_dir: bool,
    pub is_reparse: bool,
}

/// Enumerates direct children of `dir` (excluding `.` and `..`) in a single Win32
/// `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` batch pass without per-entry
/// `stat()` / `symlink_metadata()` syscalls.
#[cfg(windows)]
pub(crate) fn enumerate_dir_fast(dir: &Path, cancel: Option<&AtomicBool>) -> Vec<FastDirEntry> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Vec::new();
    }

    let pattern = to_extended_wide(dir, Some("*"));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => return Vec::new(),
    };

    let mut entries = Vec::new();
    let mut iter_count = 0u32;
    loop {
        iter_count = iter_count.wrapping_add(1);
        if iter_count.is_multiple_of(256) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            let size_bytes = if is_dir {
                0
            } else {
                ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64)
            };
            let modified_unix = filetime_to_unix(
                data.ftLastWriteTime.dwLowDateTime,
                data.ftLastWriteTime.dwHighDateTime,
            );
            let name = decode_wide_name(&data.cFileName);
            let allocated_bytes = if is_dir {
                0
            } else {
                windows_allocated_bytes(dir, || name.clone(), size_bytes, attrs)
            };
            entries.push(FastDirEntry {
                name,
                size_bytes,
                allocated_bytes,
                modified_unix,
                attrs,
                is_dir,
                is_reparse,
            });
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    entries
}

#[cfg(not(windows))]
pub(crate) fn enumerate_dir_fast(dir: &Path, cancel: Option<&AtomicBool>) -> Vec<FastDirEntry> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let is_dir = meta.is_dir();
        let is_reparse = meta.file_type().is_symlink();
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        entries.push(FastDirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            size_bytes,
            allocated_bytes: if is_dir {
                0
            } else {
                spacemap::sizes::allocated(&meta, &entry.path())
            },
            modified_unix,
            attrs: 0,
            is_dir,
            is_reparse,
        });
    }
    entries
}

/// Zero-filename-allocation parallel Win32 `FindFirstFileExW` tree sizer returning
/// `(logical_bytes, allocated_bytes, file_count)`, never crossing reparse points.
pub(crate) fn measure_dir_tree_with_alloc_fast(
    dir: &Path,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, u64) {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return (0, 0, 0);
    }

    #[cfg(windows)]
    {
        let mut wide_dir = to_extended_wide_dir_base(dir);
        measure_dir_tree_with_alloc_wide(&mut wide_dir, cancel)
    }

    #[cfg(not(windows))]
    {
        let entries = enumerate_dir_fast(dir, cancel);
        let mut bytes = 0u64;
        let mut alloc = 0u64;
        let mut files = 0u64;
        let mut subdirs = Vec::new();
        for e in entries {
            if e.is_reparse {
                continue;
            }
            if e.is_dir {
                subdirs.push(dir.join(e.name));
            } else {
                bytes = bytes.saturating_add(e.size_bytes);
                alloc = alloc.saturating_add(e.allocated_bytes);
                files += 1;
            }
        }
        let (sb, sa, sf) = subdirs
            .par_iter()
            .map(|sub| measure_dir_tree_with_alloc_fast(sub, cancel))
            .reduce(
                || (0u64, 0u64, 0u64),
                |(b1, a1, f1), (b2, a2, f2)| {
                    (
                        b1.saturating_add(b2),
                        a1.saturating_add(a2),
                        f1.saturating_add(f2),
                    )
                },
            );
        (
            bytes.saturating_add(sb),
            alloc.saturating_add(sa),
            files.saturating_add(sf),
        )
    }
}

#[cfg(windows)]
fn measure_dir_tree_with_alloc_wide(
    wide_dir: &mut Vec<u16>,
    cancel: Option<&AtomicBool>,
) -> (u64, u64, u64) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    const BACKSLASH: u16 = b'\\' as u16;
    const STAR: u16 = b'*' as u16;

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return (0, 0, 0);
    }

    let base_len = wide_dir.len();
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    wide_dir.push(STAR);
    wide_dir.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(wide_dir.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (0, 0, 0);
        }
    };
    wide_dir.truncate(base_len);

    let mut direct_bytes = 0u64;
    let mut direct_alloc = 0u64;
    let mut direct_files = 0u64;
    let mut subdirs: Vec<Box<[u16]>> = Vec::new();
    let mut iter_count = 0u32;

    loop {
        iter_count = iter_count.wrapping_add(1);
        if iter_count.is_multiple_of(256) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return (direct_bytes, direct_alloc, direct_files);
        }
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                || spacemap::sizes::reparse_rule(data.dwReserved0, is_dir)
                    != spacemap::sizes::ReparseRule::Skip
            {
                if is_dir {
                    subdirs.push(wide_name_slice(&data.cFileName).into());
                } else {
                    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    direct_bytes = direct_bytes.saturating_add(size);
                    direct_alloc = direct_alloc.saturating_add(windows_allocated_bytes_wide(
                        wide_dir,
                        wide_name_slice(&data.cFileName),
                        size,
                        attrs,
                    ));
                    direct_files += 1;
                }
            }
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }
    drop(handle);

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || subdirs.is_empty() {
        return (direct_bytes, direct_alloc, direct_files);
    }

    let (sub_bytes, sub_alloc, sub_files) = if subdirs.len() > 1 {
        let parent_wide: &[u16] = wide_dir.as_slice();
        subdirs
            .into_par_iter()
            .map(|sub_wide| {
                let mut child_wide = Vec::with_capacity(parent_wide.len() + sub_wide.len() + 8);
                child_wide.extend_from_slice(parent_wide);
                if child_wide.last() != Some(&BACKSLASH) {
                    child_wide.push(BACKSLASH);
                }
                child_wide.extend_from_slice(&sub_wide);
                measure_dir_tree_with_alloc_wide(&mut child_wide, cancel)
            })
            .reduce(
                || (0u64, 0u64, 0u64),
                |(b1, a1, f1), (b2, a2, f2)| {
                    (
                        b1.saturating_add(b2),
                        a1.saturating_add(a2),
                        f1.saturating_add(f2),
                    )
                },
            )
    } else {
        let sub_wide = &subdirs[0];
        if wide_dir.last() != Some(&BACKSLASH) {
            wide_dir.push(BACKSLASH);
        }
        wide_dir.extend_from_slice(sub_wide);
        let res = measure_dir_tree_with_alloc_wide(wide_dir, cancel);
        wide_dir.truncate(base_len);
        res
    };

    (
        direct_bytes.saturating_add(sub_bytes),
        direct_alloc.saturating_add(sub_alloc),
        direct_files.saturating_add(sub_files),
    )
}

/// Zero-filename-allocation parallel Win32 tree sizer returning `(logical_bytes, file_count)`.
pub(crate) fn measure_dir_tree_fast(dir: &Path, cancel: Option<&AtomicBool>) -> (u64, u64) {
    let (bytes, _, files) = measure_dir_tree_with_alloc_fast(dir, cancel);
    (bytes, files)
}

/// Encodes `path` into a single extended-length UTF-16 buffer (`\\?\C:\...` or
/// `\\?\UNC\server\share\...`) without trailing NUL, ready for in-place child/suffix appending.
#[cfg(windows)]
fn to_extended_wide_dir_base(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    const SLASH: u16 = b'/' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    let mut it = path
        .as_os_str()
        .encode_wide()
        .map(|u| if u == SLASH { BACKSLASH } else { u });
    let mut head = [0u16; 4];
    let mut head_len = 0usize;
    for slot in &mut head {
        if let Some(u) = it.next() {
            *slot = u;
            head_len += 1;
        } else {
            break;
        }
    }

    let mut wide = Vec::with_capacity(path.as_os_str().len() + 16);
    if head_len == 4 && head == EXT_PREFIX {
        wide.extend_from_slice(&head);
    } else if head_len >= 2 && head[0] == BACKSLASH && head[1] == BACKSLASH {
        wide.extend_from_slice(&UNC_PREFIX);
        wide.extend_from_slice(&head[2..head_len]);
    } else {
        wide.extend_from_slice(&EXT_PREFIX);
        wide.extend_from_slice(&head[..head_len]);
    }
    wide.extend(it);
    wide
}

/// Converts a filesystem path into a Win32 extended-length UTF-16 null-terminated path
/// (`\\?\C:\...` or `\\?\UNC\server\share\...`), optionally appending a suffix like `\*`.
/// Allocates a single `Vec<u16>` directly from `OsStr` UTF-16 code units.
#[cfg(windows)]
pub(crate) fn to_extended_wide(path: &Path, suffix: Option<&str>) -> Vec<u16> {
    const BACKSLASH: u16 = b'\\' as u16;

    let mut wide = to_extended_wide_dir_base(path);
    if let Some(sfx) = suffix {
        wide.reserve(sfx.len() + 2);
        let ends_bs = wide.last() == Some(&BACKSLASH);
        let starts_bs = sfx.starts_with('\\');
        if ends_bs && starts_bs {
            wide.extend(sfx[1..].encode_utf16());
        } else if !ends_bs && !starts_bs {
            wide.push(BACKSLASH);
            wide.extend(sfx.encode_utf16());
        } else {
            wide.extend(sfx.encode_utf16());
        }
    }

    wide.push(0);
    wide
}

#[cfg(windows)]
fn wide_dir_to_display_string(wide: &[u16]) -> String {
    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if let Some(rest) = wide.strip_prefix(&UNC_PREFIX) {
        let mut s = String::with_capacity(rest.len() + 2);
        s.push_str(r"\\");
        s.push_str(&String::from_utf16_lossy(rest));
        s
    } else if let Some(rest) = wide.strip_prefix(&EXT_PREFIX) {
        String::from_utf16_lossy(rest)
    } else {
        String::from_utf16_lossy(wide)
    }
}

/// Zero-allocation `GetCompressedFileSizeW` query using the caller's reusable extended wide
/// directory buffer for compressed, sparse, WOF, and cloud placeholder files.
#[cfg(windows)]
#[inline]
fn windows_allocated_bytes_wide(
    wide_dir: &mut Vec<u16>,
    file_name_wide: &[u16],
    size: u64,
    attrs: u32,
) -> u64 {
    spacemap::sizes::windows_allocated(size, attrs, || {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{GetLastError, NO_ERROR};
        use windows::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};

        const BACKSLASH: u16 = b'\\' as u16;
        let base_len = wide_dir.len();
        if wide_dir.last() != Some(&BACKSLASH) {
            wide_dir.push(BACKSLASH);
        }
        wide_dir.extend_from_slice(file_name_wide);
        wide_dir.push(0);

        let mut high = 0u32;
        // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `high` is a valid stack out-param.
        let low = unsafe { GetCompressedFileSizeW(PCWSTR(wide_dir.as_ptr()), Some(&mut high)) };
        // SAFETY: plain thread-local error query.
        let ok = low != INVALID_FILE_SIZE || unsafe { GetLastError() } == NO_ERROR;
        wide_dir.truncate(base_len);
        ok.then_some((u64::from(high) << 32) | u64::from(low))
    })
}

/// Returns the non-NUL UTF-16 prefix of a `WIN32_FIND_DATAW::cFileName` buffer.
#[cfg(windows)]
#[inline]
fn wide_name_slice(buf: &[u16]) -> &[u16] {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..len]
}

/// Decodes a UTF-16 filename slice directly into a shared `Arc<str>` with a zero-intermediate
/// stack fast-path for pure ASCII names (>99% of entries).
#[cfg(windows)]
#[inline]
fn decode_wide_to_arc_str(units: &[u16]) -> Arc<str> {
    let mut ascii = [0u8; 260];
    if units.len() <= ascii.len() {
        let mut all_ascii = true;
        for (dst, &u) in ascii[..units.len()].iter_mut().zip(units) {
            if u >= 0x80 {
                all_ascii = false;
                break;
            }
            *dst = u as u8;
        }
        if all_ascii {
            if let Ok(s) = std::str::from_utf8(&ascii[..units.len()]) {
                return Arc::from(s);
            }
        }
    }
    Arc::from(String::from_utf16_lossy(units))
}

/// Decodes a directory UTF-16 name slice to `(Arc<str>, Option<Box<[u16]>>)`, preserving raw
/// UTF-16 units only if unpaired surrogates prevent lossless UTF-8 round-tripping.
#[cfg(windows)]
#[inline]
fn decode_wide_dir_name(units: &[u16]) -> (Arc<str>, Option<Box<[u16]>>) {
    let mut ascii = [0u8; 260];
    if units.len() <= ascii.len() {
        let mut all_ascii = true;
        for (dst, &u) in ascii[..units.len()].iter_mut().zip(units) {
            if u >= 0x80 {
                all_ascii = false;
                break;
            }
            *dst = u as u8;
        }
        if all_ascii {
            if let Ok(s) = std::str::from_utf8(&ascii[..units.len()]) {
                return (Arc::from(s), None);
            }
        }
    }
    match String::from_utf16(units) {
        Ok(s) => (Arc::from(s), None),
        Err(_) => (Arc::from(String::from_utf16_lossy(units)), Some(units.into())),
    }
}

/// RAII handle guard for Win32 `FindFirstFileExW` handles — guarantees `FindClose` is always called.
#[cfg(windows)]
pub(crate) struct FindHandleGuard(pub(crate) windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for FindHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned find handle opened by `FindFirstFileExW`.
            unsafe {
                let _ = windows::Win32::Storage::FileSystem::FindClose(self.0);
            }
        }
    }
}

/// Returns `true` when `c_file_name` is `"."` or `".."` without allocating.
#[cfg(windows)]
#[inline]
pub(crate) fn is_dot_or_dotdot(name: &[u16]) -> bool {
    if name.first() != Some(&(b'.' as u16)) {
        return false;
    }
    match name.get(1) {
        Some(&0) => true,
        Some(&c) if c == b'.' as u16 => name.get(2) == Some(&0),
        _ => false,
    }
}

/// Decodes a null-terminated UTF-16 `WIN32_FIND_DATAW::cFileName` buffer into a `String`.
#[cfg(windows)]
#[inline]
pub(crate) fn decode_wide_name(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// RAII handle guard for Win32 directory handles opened via `CreateFileW`.
#[cfg(windows)]
struct DirHandleGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for DirHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned handle opened by `CreateFileW`.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

// Reusable 8-byte-aligned 32 KiB per-thread buffer for `GetFileInformationByHandleEx(FileFullDirectoryInfo)`,
// eliminating `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)`'s per-directory 64 KiB heap alloc/free
// contention across 10k+ small folders.
#[cfg(windows)]
std::thread_local! {
    static TLS_DIR_ENUM_BUF: std::cell::RefCell<Vec<u64>> =
        std::cell::RefCell::new(vec![0u64; 4096]);
}

#[cfg(windows)]
#[inline]
fn filetime_ticks_to_unix(ticks: i64) -> u64 {
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    u64::try_from(ticks)
        .unwrap_or(0)
        .saturating_sub(WINDOWS_EPOCH_DIFF_100NS)
        / 10_000_000
}

#[cfg(windows)]
#[inline]
fn is_dot_slice(units: &[u16]) -> bool {
    matches!(units, [c] if *c == b'.' as u16)
        || matches!(units, [c1, c2] if *c1 == b'.' as u16 && *c2 == b'.' as u16)
}

/// Lists direct files and non-reparse subdirectories inside `wide_dir` using native Win32
/// `CreateFileW` + `GetFileInformationByHandleEx(FileFullDirectoryInfo)` into a reusable
/// thread-local 32 KiB buffer (1 kernel batch call per small folder, zero per-directory heap
/// alloc/free, zero per-entry `FindNextFileW` FFI calls). Falls back cleanly to
/// `FindFirstFileExW` on exotic filesystems that do not support `FileFullDirectoryInfo`.
#[cfg(windows)]
fn enumerate_dir_entries_wide(
    wide_dir: &mut Vec<u16>,
    cancel: Option<&AtomicBool>,
) -> (Vec<RawFile>, Vec<SubdirPending>, u64) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileFullDirectoryInfo, GetFileInformationByHandleEx,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let base_len = wide_dir.len();
    wide_dir.push(0);

    // SAFETY: `wide_dir` is NUL-terminated UTF-16 (`\\?\...`).
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_dir.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => DirHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (Vec::new(), Vec::new(), 0);
        }
    };
    wide_dir.truncate(base_len);

    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    let mut direct_bytes = 0u64;
    let mut fallback_needed = false;

    TLS_DIR_ENUM_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let buf_bytes = buf.len() * std::mem::size_of::<u64>();
        let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        let mut first_batch = true;
        let mut iter_count = 0u32;

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }

            // SAFETY: `handle.0` is an open directory handle and `buf` is 8-byte aligned with
            // capacity `buf_bytes`.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes as u32,
                )
            };
            if ok.is_err() {
                if first_batch {
                    // SAFETY: plain thread-local error query immediately after failed Win32 call.
                    let err = unsafe { GetLastError() };
                    if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                        fallback_needed = true;
                    }
                }
                break;
            }
            first_batch = false;

            let base_ptr = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
            while offset + struct_size <= buf_bytes {
                if (iter_count & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return;
                }
                iter_count = iter_count.wrapping_add(1);

                // SAFETY: `offset + size_of::<FILE_FULL_DIR_INFO>() <= buf_bytes`; read unaligned for safety.
                let info = unsafe {
                    std::ptr::read_unaligned(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>())
                };
                let name_byte_len = info.FileNameLength as usize;
                let name_start = offset + name_field_off;
                if name_start.saturating_add(name_byte_len) > buf_bytes {
                    break;
                }
                let u16_len = name_byte_len / 2;
                // SAFETY: `name_start + u16_len * 2 <= buf_bytes` and `buf` is 8-byte aligned
                // (all `FILE_FULL_DIR_INFO` entries are 8-byte aligned, `FileName` is 2-byte aligned).
                let name_wide = unsafe {
                    std::slice::from_raw_parts(base_ptr.add(name_start).cast::<u16>(), u16_len)
                };

                if !is_dot_slice(name_wide) {
                    let attrs = info.FileAttributes;
                    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
                    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                    if !is_reparse
                        || spacemap::sizes::reparse_rule(info.EaSize, is_dir)
                            != spacemap::sizes::ReparseRule::Skip
                    {
                        let modified_unix = filetime_ticks_to_unix(info.LastWriteTime);
                        if is_dir {
                            let (name, raw_wide) = decode_wide_dir_name(name_wide);
                            subdirs.push(SubdirPending {
                                name,
                                raw_wide,
                                modified_unix,
                            });
                        } else {
                            let name = decode_wide_to_arc_str(name_wide);
                            let size = u64::try_from(info.EndOfFile).unwrap_or(0);
                            direct_bytes = direct_bytes.saturating_add(size);
                            let allocated_bytes =
                                windows_allocated_bytes_wide(wide_dir, name_wide, size, attrs);
                            files.push(RawFile {
                                name,
                                size_bytes: size,
                                allocated_bytes,
                                modified_unix,
                            });
                        }
                    }
                }

                let step = info.NextEntryOffset as usize;
                if step == 0 {
                    break;
                }
                offset = match offset.checked_add(step) {
                    Some(next) if next < buf_bytes => next,
                    _ => break,
                };
            }
        }
    });

    drop(handle);

    if fallback_needed {
        return enumerate_dir_entries_find_wide(wide_dir, cancel);
    }

    (files, subdirs, direct_bytes)
}

/// Fallback Win32 `FindFirstFileExW` directory enumerator when `FileFullDirectoryInfo` is not
/// supported by a virtual or legacy filesystem.
#[cfg(windows)]
fn enumerate_dir_entries_find_wide(
    wide_dir: &mut Vec<u16>,
    cancel: Option<&AtomicBool>,
) -> (Vec<RawFile>, Vec<SubdirPending>, u64) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    const BACKSLASH: u16 = b'\\' as u16;
    const STAR: u16 = b'*' as u16;

    let base_len = wide_dir.len();
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    wide_dir.push(STAR);
    wide_dir.push(0);

    let mut data = WIN32_FIND_DATAW::default();

    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(wide_dir.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (Vec::new(), Vec::new(), 0);
        }
    };
    wide_dir.truncate(base_len);

    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    let mut direct_bytes = 0u64;
    let mut iter_count = 0u32;

    loop {
        if (iter_count & 63) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        iter_count = iter_count.wrapping_add(1);

        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            // CRITICAL SAFETY: never descend into symlinks, junctions or mount points. Files
            // stored as reparse points (OneDrive online-only, CompactOS/WOF, dedup) are counted,
            // and OneDrive folders are entered; the MFT reader applies the same rule.
            let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            if !is_reparse
                || spacemap::sizes::reparse_rule(data.dwReserved0, is_dir)
                    != spacemap::sizes::ReparseRule::Skip
            {
                let name_wide = wide_name_slice(&data.cFileName);
                let modified_unix = filetime_to_unix(
                    data.ftLastWriteTime.dwLowDateTime,
                    data.ftLastWriteTime.dwHighDateTime,
                );
                if is_dir {
                    let (name, raw_wide) = decode_wide_dir_name(name_wide);
                    subdirs.push(SubdirPending {
                        name,
                        raw_wide,
                        modified_unix,
                    });
                } else {
                    let name = decode_wide_to_arc_str(name_wide);
                    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    direct_bytes = direct_bytes.saturating_add(size);
                    let allocated_bytes =
                        windows_allocated_bytes_wide(wide_dir, name_wide, size, attrs);
                    files.push(RawFile {
                        name,
                        size_bytes: size,
                        allocated_bytes,
                        modified_unix,
                    });
                }
            }
        }

        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    (files, subdirs, direct_bytes)
}

#[cfg(not(windows))]
fn enumerate_dir_entries(
    dir_path: &Path,
    cancel: Option<&AtomicBool>,
) -> (Vec<RawFile>, Vec<(Arc<str>, u64)>, u64) {
    let Ok(read_dir) = std::fs::read_dir(dir_path) else {
        return (Vec::new(), Vec::new(), 0);
    };

    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    let mut direct_bytes = 0u64;

    for entry in read_dir.flatten() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name: Arc<str> = Arc::from(entry.file_name().to_string_lossy().as_ref());
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if ft.is_dir() {
            subdirs.push((name, modified_unix));
        } else {
            let size = meta.len();
            direct_bytes = direct_bytes.saturating_add(size);
            files.push(RawFile {
                name,
                size_bytes: size,
                allocated_bytes: spacemap::sizes::allocated(&meta, &entry.path()),
                modified_unix,
            });
        }
    }

    (files, subdirs, direct_bytes)
}

/// Lists matching entries in `dir` matching a Win32 wildcard pattern (e.g. `thumbcache_*.db`).
/// Skips reparse points and directories; returns `(path, size_bytes)` pairs.
#[cfg(windows)]
pub(crate) fn find_matching_files(dir: &Path, pattern: &str) -> Vec<(PathBuf, u64)> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    let wide = to_extended_wide(dir, Some(pattern));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `wide` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(wide.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => return Vec::new(),
    };

    let mut matches = Vec::new();
    loop {
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            {
                let name = decode_wide_name(&data.cFileName);
                let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                matches.push((dir.join(name), size));
            }
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    matches
}

#[cfg(not(windows))]
pub(crate) fn find_matching_files(_dir: &Path, _pattern: &str) -> Vec<(PathBuf, u64)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaner::mft::MftRecordSummary;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lumina_scanner_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn disk_tree_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DiskTree>();
    }

    #[test]
    fn scan_disk_tree_computes_exact_sizes_extensions_treemap_and_search() {
        let root = make_temp_dir("sizes");
        let sub_big = root.join("BigFolder");
        let sub_nested = sub_big.join("Nested");
        let sub_small = root.join("SmallFolder");
        fs::create_dir_all(&sub_nested).unwrap();
        fs::create_dir_all(&sub_small).unwrap();

        fs::write(root.join("root.bin"), vec![0u8; 500]).unwrap();
        fs::write(sub_big.join("clip.MP4"), vec![1u8; 4096]).unwrap();
        fs::write(sub_nested.join("movie.mp4"), vec![2u8; 8192]).unwrap();
        fs::write(sub_small.join("README"), vec![3u8; 100]).unwrap();

        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));

        let tree = scan_disk_tree(&root, Arc::clone(&progress), cancel).expect("scan succeeds");

        assert_eq!(tree.engine(), ScanEngineKind::Win32Parallel);
        assert_eq!(tree.total_bytes(), 500 + 4096 + 8192 + 100);
        assert!(tree.total_allocated_bytes() >= tree.total_bytes());

        // The Space explorer tree carries the same totals and paths.
        let space = tree.to_space_tree();
        assert_eq!(space.root().size, tree.total_bytes());
        assert_eq!(space.root().on_disk, tree.total_allocated_bytes());
        assert_eq!(space.root().files, tree.total_files());
        assert_eq!(space.len() as u64, tree.total_files() + tree.total_dirs() + 1);
        for (i, node) in space.nodes().iter().enumerate().skip(1) {
            assert!((node.parent as usize) < i, "parents come before children");
        }
        assert_eq!(tree.total_files(), 4);
        assert_eq!(tree.total_dirs(), 3);

        // Top-level children sorted descending by size
        let top = tree.children_of(&root);
        assert_eq!(top.len(), 3);
        assert_eq!(top[0].name, "BigFolder");
        assert!(top[0].is_dir);
        assert_eq!(top[0].size_bytes, 4096 + 8192);
        assert_eq!(top[0].category, FileCategory::Video);
        assert_eq!(top[1].name, "root.bin");
        assert_eq!(top[1].category, FileCategory::DiskImage);
        assert_eq!(top[2].name, "SmallFolder");

        // Treemap entries respect limit and non-zero filter
        let tm = tree.treemap_entries(&root, 2);
        assert_eq!(tm.len(), 2);
        assert_eq!(tm[0].name, "BigFolder");
        assert_eq!(tm[1].name, "root.bin");

        // Extension stats sorted descending: mp4 (12288, 2) > bin (500, 1) > (no ext) (100, 1)
        let exts = tree.extension_stats();
        assert_eq!(exts.len(), 3);
        assert_eq!(exts[0].ext, "mp4");
        assert_eq!(exts[0].size_bytes, 4096 + 8192);
        assert_eq!(exts[0].file_count, 2);
        assert_eq!(exts[0].category, FileCategory::Video);
        assert_eq!(exts[1].ext, "bin");
        assert_eq!(exts[2].ext, "(no ext)");

        // top_files: empty query returns largest first
        let all_top = tree.top_files("", None, 10);
        assert_eq!(all_top.len(), 4);
        assert_eq!(all_top[0].name, "movie.mp4");
        assert_eq!(all_top[1].name, "clip.MP4");

        // top_files: wildcard *.mp4 (case-insensitive)
        let mp4_wild = tree.top_files("*.mp4", None, 10);
        assert_eq!(mp4_wild.len(), 2);
        assert_eq!(mp4_wild[0].name, "movie.mp4");
        assert_eq!(mp4_wild[1].name, "clip.MP4");

        // top_files: substring + ext_filter
        let sub_match = tree.top_files("clip", Some(".MP4"), 10);
        assert_eq!(sub_match.len(), 1);
        assert_eq!(sub_match[0].name, "clip.MP4");
        assert_eq!(sub_match[0].path, sub_big.join("clip.MP4"));

        // top_files: (no ext) filter
        let no_ext = tree.top_files("", Some("(no ext)"), 10);
        assert_eq!(no_ext.len(), 1);
        assert_eq!(no_ext[0].name, "README");

        // top_files: full-path mixed-case substring and wildcard matching (zero-alloc path)
        let full_sub = tree.top_files("bigfolder\\nested\\movie", None, 10);
        assert_eq!(full_sub.len(), 1);
        assert_eq!(full_sub[0].name, "movie.mp4");
        let full_wild = tree.top_files("*\\bigfolder\\*.MP4", None, 10);
        assert_eq!(full_wild.len(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zero_alloc_search_helpers_match_case_insensitively() {
        assert!(extension_matches_filter("clip.MP4", "mp4"));
        assert!(!extension_matches_filter("clip.MP4", "mkv"));
        assert!(extension_matches_filter("README", "(no ext)"));
        assert!(!extension_matches_filter("README", "txt"));
        assert!(contains_ascii_ignore_case("BigFolder\\Clip.MP4", "clip.mp4"));
        assert!(contains_ascii_ignore_case("BigFolder\\Clip.MP4", "bigfolder"));
        assert!(!contains_ascii_ignore_case("Short", "longer_needle"));
        assert!(wildcard_match_ignore_case(b"*\\clip.??4", b"C:\\Dir\\CLIP.MP4"));
        assert!(!wildcard_match_ignore_case(b"*.mkv", b"CLIP.MP4"));
    }

    #[test]
    fn build_disk_tree_from_mft_handles_hierarchy_orphans_and_cycles() {
        let output = MftScanOutput {
            records: vec![
                // Valid directories under root (5)
                MftRecordSummary {
                    record_id: 100,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "Games".into(),
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 1_700_000_000,
                    is_dir: true,
                },
                MftRecordSummary {
                    record_id: 101,
                    parent_id: 100,
                    name: "Assets".into(),
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 1_700_000_100,
                    is_dir: true,
                },
                // Disconnected cycle (should be safely ignored without infinite loop!)
                MftRecordSummary {
                    record_id: 900,
                    parent_id: 901,
                    name: "CycleA".into(),
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 0,
                    is_dir: true,
                },
                MftRecordSummary {
                    record_id: 901,
                    parent_id: 900,
                    name: "CycleB".into(),
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 0,
                    is_dir: true,
                },
                // Files
                MftRecordSummary {
                    record_id: 200,
                    parent_id: 101,
                    name: "textures.pak".into(),
                    size_bytes: 50_000_000,
                    allocated_bytes: 50_003_968,
                    modified_unix: 1_700_000_500,
                    is_dir: false,
                },
                MftRecordSummary {
                    record_id: 201,
                    parent_id: NTFS_ROOT_RECORD_ID,
                    name: "pagefile.sys".into(),
                    size_bytes: 10_000_000,
                    allocated_bytes: 10_002_432,
                    modified_unix: 1_700_000_600,
                    is_dir: false,
                },
                // Orphan file pointing to missing parent 9999
                MftRecordSummary {
                    record_id: 202,
                    parent_id: 9999,
                    name: "orphan.tmp".into(),
                    size_bytes: 1_000_000,
                    allocated_bytes: 1_003_520,
                    modified_unix: 0,
                    is_dir: false,
                },
            ],
            duration_ms: 42,
        };

        let tree = build_disk_tree_from_mft(PathBuf::from(r"C:\"), output, 42);
        assert_eq!(tree.engine(), ScanEngineKind::NtfsMft);
        assert_eq!(tree.duration_ms(), 42);
        assert_eq!(tree.total_bytes(), 60_000_000);
        assert_eq!(tree.total_allocated_bytes(), 50_003_968 + 10_002_432);
        assert_eq!(tree.total_files(), 2);
        assert_eq!(tree.total_dirs(), 2);

        let root_children = tree.children_of(Path::new(r"C:\"));
        assert_eq!(root_children.len(), 2);
        assert_eq!(root_children[0].name, "Games");
        assert_eq!(root_children[0].size_bytes, 50_000_000);
        assert_eq!(root_children[0].category, FileCategory::Archive);
        assert_eq!(root_children[1].name, "pagefile.sys");
        assert_eq!(root_children[1].size_bytes, 10_000_000);

        let top = tree.top_files("*.pak", None, 5);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].path, PathBuf::from(r"C:\Games\Assets\textures.pak"));
        assert_eq!(top[0].allocated_bytes, 50_003_968);
    }

    #[test]
    fn scan_disk_tree_honors_cancellation() {
        let root = make_temp_dir("cancel");
        fs::write(root.join("file.bin"), vec![0u8; 1024]).unwrap();

        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(true));

        let err = scan_disk_tree(&root, Arc::clone(&progress), cancel)
            .expect_err("pre-cancelled scan should return Cancelled");
        assert_eq!(err, CleanerError::Cancelled);

        let snap = progress.lock().unwrap().clone();
        assert!(snap.finished);
        assert!(snap.cancelled);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn scan_disk_tree_skips_directory_junctions_without_looping_or_double_counting() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let root = make_temp_dir("junction");
        let real_dir = root.join("Real");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(real_dir.join("payload.bin"), vec![7u8; 2048]).unwrap();

        let loop_junction = real_dir.join("LoopToRoot");
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &loop_junction.to_string_lossy(),
                &root.to_string_lossy(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J should succeed without admin");

        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tree = scan_disk_tree(&root, progress, cancel).expect("scan completes without loop");

        assert_eq!(tree.total_bytes(), 2048);
        assert_eq!(tree.total_files(), 1);
        assert_eq!(tree.total_dirs(), 1);

        let _ = fs::remove_dir(&loop_junction);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_display_path_handles_drive_roots_and_slashes() {
        assert_eq!(
            normalize_display_path(Path::new("c:")),
            PathBuf::from(r"C:\")
        );
        assert_eq!(
            normalize_display_path(Path::new("c:/Users/test/")),
            PathBuf::from(r"C:\Users\test")
        );
        assert_eq!(
            normalize_display_path(Path::new(r"\\?\c:\Windows\Temp\")),
            PathBuf::from(r"C:\Windows\Temp")
        );
        assert_eq!(extract_drive_root_letter(Path::new(r"C:\")), Some('C'));
        assert_eq!(extract_drive_root_letter(Path::new(r"C:\Users")), None);
    }

    #[test]
    fn relative_path_tail_handles_roots_case_and_utf8_boundaries() {
        assert_eq!(relative_path_tail(r"C:\", r"C:\"), Some(""));
        assert_eq!(relative_path_tail(r"C:\", r"c:\Users\Test\"), Some(r"Users\Test"));
        assert_eq!(relative_path_tail(r"C:\App", r"C:\App2\file"), None);
        assert_eq!(relative_path_tail(r"C:\App", r"C:\App\Sub\Dir"), Some(r"Sub\Dir"));
        // Multi-byte UTF-8 character straddling root length must return None without panicking.
        assert_eq!(relative_path_tail(r"C:\ab", "C:\\\u{20AC}x\\y"), None);
    }

    #[test]
    fn direct_id_map_and_large_parallel_mft_build_preserve_exact_stats_and_sorted_space_tree() {
        let mut records = Vec::with_capacity(20_100);
        // Include both dense IDs and a high overflow ID (> DirectIdMap::MAX_FLAT_LEN).
        let high_dir_id = (DirectIdMap::MAX_FLAT_LEN as u64) + 55;
        records.push(MftRecordSummary {
            record_id: 100,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: Arc::from("DenseDir"),
            size_bytes: 0,
            allocated_bytes: 0,
            modified_unix: 1_700_000_000,
            is_dir: true,
        });
        records.push(MftRecordSummary {
            record_id: high_dir_id,
            parent_id: NTFS_ROOT_RECORD_ID,
            name: Arc::from("HighIdDir"),
            size_bytes: 0,
            allocated_bytes: 0,
            modified_unix: 1_700_000_000,
            is_dir: true,
        });

        // Create >16,384 files to exercise the parallel extension aggregation path too.
        let mut expected_bytes = 0u64;
        for i in 0..17_000u64 {
            let ext = match i % 4 {
                0 => "rs",
                1 => "bin",
                2 => "LOG",
                _ => "",
            };
            let name = if ext.is_empty() {
                format!("file_{i}")
            } else {
                format!("file_{i}.{ext}")
            };
            let parent_id = if i == 0 { high_dir_id } else { 100 };
            let size = (i + 1) * 10;
            expected_bytes += size;
            records.push(MftRecordSummary {
                record_id: 1_000 + i,
                parent_id,
                name: Arc::from(name),
                size_bytes: size,
                allocated_bytes: size.div_ceil(4096) * 4096,
                modified_unix: 1_700_000_000 + i,
                is_dir: false,
            });
        }

        let tree = build_disk_tree_from_mft(
            PathBuf::from(r"D:\"),
            MftScanOutput {
                records,
                duration_ms: 10,
            },
            10,
        );
        assert_eq!(tree.total_files(), 17_000);
        assert_eq!(tree.total_dirs(), 2);
        assert_eq!(tree.total_bytes(), expected_bytes);
        assert_eq!(tree.extension_stats().len(), 4);
        assert!(tree.has_directory(Path::new(r"D:\HighIdDir")));

        let space = tree.to_space_tree();
        assert_eq!(space.root().size, expected_bytes);
        assert_eq!(space.root().files, 17_000);
        assert_eq!(space.len(), 17_003);
        for (i, node) in space.nodes().iter().enumerate().skip(1) {
            assert!((node.parent as usize) < i, "parents come before children");
        }
        // Verify root children are sorted descending by size.
        let root_children = space.children(spacemap::tree::ROOT);
        assert_eq!(root_children.len(), 2);
        assert!(
            space.node(root_children[0]).size >= space.node(root_children[1]).size
        );
    }

    #[cfg(windows)]
    #[test]
    fn single_alloc_extended_wide_and_display_round_trip() {
        let drive = to_extended_wide(Path::new("C:/Users/Test"), Some("*"));
        assert_eq!(String::from_utf16_lossy(&drive[..drive.len() - 1]), r"\\?\C:\Users\Test\*");

        let unc = to_extended_wide(Path::new(r"\\server\share\dir"), Some("*"));
        assert_eq!(
            String::from_utf16_lossy(&unc[..unc.len() - 1]),
            r"\\?\UNC\server\share\dir\*"
        );

        let already = to_extended_wide(Path::new(r"\\?\D:\Data\"), Some("*"));
        assert_eq!(
            String::from_utf16_lossy(&already[..already.len() - 1]),
            r"\\?\D:\Data\*"
        );

        let base = to_extended_wide_dir_base(Path::new(r"D:\Projects\App"));
        assert_eq!(wide_dir_to_display_string(&base), r"D:\Projects\App");
        let unc_base = to_extended_wide_dir_base(Path::new(r"\\nas\media"));
        assert_eq!(wide_dir_to_display_string(&unc_base), r"\\nas\media");

        // Non-ASCII and ASCII wide decoding into Arc<str>
        let ascii: Vec<u16> = "Cargo.toml".encode_utf16().collect();
        assert_eq!(&*decode_wide_to_arc_str(&ascii), "Cargo.toml");
        let unicode: Vec<u16> = "日本語_🚀.txt".encode_utf16().collect();
        assert_eq!(&*decode_wide_to_arc_str(&unicode), "日本語_🚀.txt");
    }
}
