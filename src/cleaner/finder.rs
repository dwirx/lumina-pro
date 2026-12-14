mod media;
mod shortcut;

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use rayon::prelude::*;

use crate::types::{CleanerError, FileSearchItem};

use super::DiskTree;

const BLOCK: usize = 64 * 1024;
const MAX_ROWS: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Exact,
    Images,
    Video,
    Music,
    Empty,
    Large,
    Old,
    Shortcuts,
}

impl Mode {
    pub const ALL: [Self; 8] = [
        Self::Exact,
        Self::Images,
        Self::Video,
        Self::Music,
        Self::Empty,
        Self::Large,
        Self::Old,
        Self::Shortcuts,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact duplicates",
            Self::Images => "Similar images",
            Self::Video => "Similar videos",
            Self::Music => "Similar music",
            Self::Empty => "Empty folders",
            Self::Large => "Large files",
            Self::Old => "Old files",
            Self::Shortcuts => "Broken shortcuts",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Exact => {
                "Same size · Sample BLAKE3 · Full BLAKE3. Hard links share one file identity."
            }
            Self::Images => "Perceptual image hashes can match resized or recompressed images.",
            Self::Video => "Compares sampled video frames from the first 48 seconds using FFmpeg.",
            Self::Music => "Compares an audio fingerprint from the first 48 seconds using FFmpeg.",
            Self::Empty => "Confirms indexed folders are still empty on disk.",
            Self::Large => "Lists the largest matching files in the existing disk index.",
            Self::Old => "Filters the existing index by last modification date and size.",
            Self::Shortcuts => {
                "Checks Windows shortcuts with an explicit local target that is missing."
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub minimum_bytes: u64,
    pub age_days: u64,
}

#[derive(Default, Clone)]
pub struct Progress {
    pub phase: &'static str,
    pub checked: usize,
    pub total: usize,
}

#[derive(Default)]
pub struct ResultSet {
    pub groups: Vec<Group>,
    pub items: Vec<Item>,
    pub matches: usize,
    pub skipped: usize,
    pub aliases: usize,
    pub possible_bytes: u64,
    pub limited: bool,
}

pub struct Group {
    pub members: Vec<Item>,
    pub possible_bytes: u64,
    pub similarity: Option<u8>,
}

pub struct Item {
    pub path: PathBuf,
    pub detail: String,
    pub bytes: u64,
    pub links: u32,
}

impl From<FileSearchItem> for Item {
    fn from(file: FileSearchItem) -> Self {
        Self {
            path: file.path,
            detail: String::new(),
            bytes: file.size_bytes,
            links: 1,
        }
    }
}

pub fn run(
    tree: &DiskTree,
    options: Options,
    stop: &AtomicBool,
    progress: impl Fn(Progress),
) -> Result<ResultSet, CleanerError> {
    let result = match options.mode {
        Mode::Exact => exact(tree, options.minimum_bytes, stop, &progress),
        Mode::Images | Mode::Video | Mode::Music => {
            media::scan(tree, options.mode, stop, &progress)?
        }
        Mode::Empty => empty(tree, stop, &progress),
        Mode::Large | Mode::Old => indexed(tree, options),
        Mode::Shortcuts => shortcut::scan(tree, stop, &progress)?,
    };
    if stopped(stop) {
        Err(CleanerError::Cancelled)
    } else {
        Ok(result)
    }
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Identity {
    volume: u64,
    number: [u8; 16],
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    identity: Identity,
    size: u64,
    modified: SystemTime,
    links: u32,
}

struct Candidate {
    index: usize,
    stamp: Stamp,
}

fn exact(
    tree: &DiskTree,
    minimum: u64,
    stop: &AtomicBool,
    progress: &impl Fn(Progress),
) -> ResultSet {
    let mut result = ResultSet::default();
    let mut sorted = tree.indexed_sizes().enumerate().peekable();
    let mut buffer = vec![0; BLOCK];
    let total = tree.total_files() as usize;
    let mut groups = Vec::new();
    while let Some((start, size)) = sorted.next() {
        if size == 0 || size < minimum || stopped(stop) {
            break;
        }
        if sorted.peek().is_none_or(|(_, next)| *next != size) {
            continue;
        }
        let mut partial: HashMap<blake3::Hash, Vec<Candidate>> = HashMap::new();
        let mut identities = HashSet::new();
        let ids: Vec<usize> = std::iter::once(start)
            .chain(std::iter::from_fn(|| {
                sorted
                    .next_if(|(_, next)| *next == size)
                    .map(|(index, _)| index)
            }))
            .collect();
        let full_in_sample = size <= (BLOCK * 3) as u64;
        if ids.len() >= 4 {
            progress(Progress {
                phase: "Matching file samples",
                checked: start,
                total,
            });
            let opened: Vec<(usize, Option<(Stamp, blake3::Hash)>)> = ids
                .into_par_iter()
                .map_init(
                    || vec![0u8; BLOCK],
                    |local_buf, index| {
                        if stopped(stop) {
                            return (index, None);
                        }
                        let entry = tree.indexed_file(index);
                        let Ok((mut file, file_stamp)) = open_regular(&entry.path, size) else {
                            return (index, None);
                        };
                        match hash_sample(&mut file, size, local_buf, stop) {
                            Ok(hash)
                                if !full_in_sample
                                    || stamp(&file).is_ok_and(|value| value == file_stamp) =>
                            {
                                (index, Some((file_stamp, hash)))
                            }
                            _ => (index, None),
                        }
                    },
                )
                .collect();
            if stopped(stop) {
                return result;
            }
            for (index, outcome) in opened {
                match outcome {
                    Some((file_stamp, hash)) => {
                        if !identities.insert(file_stamp.identity) {
                            result.aliases += 1;
                            continue;
                        }
                        partial.entry(hash).or_default().push(Candidate {
                            index,
                            stamp: file_stamp,
                        });
                    }
                    None => result.skipped += 1,
                }
            }
        } else {
            for index in ids {
                if stopped(stop) {
                    return result;
                }
                progress(Progress {
                    phase: "Matching file samples",
                    checked: index,
                    total,
                });
                let entry = tree.indexed_file(index);
                let Some((mut file, file_stamp)) = open_regular(&entry.path, size).ok() else {
                    result.skipped += 1;
                    continue;
                };
                if !identities.insert(file_stamp.identity) {
                    result.aliases += 1;
                    continue;
                }
                match hash_sample(&mut file, size, &mut buffer, stop) {
                    Ok(hash)
                        if !full_in_sample
                            || stamp(&file).is_ok_and(|value| value == file_stamp) =>
                    {
                        partial.entry(hash).or_default().push(Candidate {
                            index,
                            stamp: file_stamp,
                        });
                    }
                    _ => result.skipped += 1,
                }
            }
        }

        for (sample_hash, candidates) in partial
            .into_iter()
            .filter(|(_, candidates)| candidates.len() > 1)
        {
            if stopped(stop) {
                return result;
            }
            let mut complete: HashMap<blake3::Hash, Vec<(Item, u64)>> = HashMap::new();
            if full_in_sample {
                // Files `<= BLOCK * 3` were already hashed in full with post-hash TOCTOU stamp
                // verification during the sample pass — skip redundant second open/read.
                let files: Vec<(Item, u64)> = candidates
                    .into_iter()
                    .map(|candidate| {
                        let entry = tree.indexed_file(candidate.index);
                        let allocation = entry.allocated_bytes;
                        let mut item = Item::from(entry);
                        item.links = candidate.stamp.links;
                        (item, allocation)
                    })
                    .collect();
                complete.insert(sample_hash, files);
            } else {
                progress(Progress {
                    phase: "Verifying complete file contents",
                    checked: start,
                    total,
                });
                let verified: Vec<Option<(blake3::Hash, Item, u64)>> = candidates
                    .into_par_iter()
                    .map_init(
                        || vec![0u8; BLOCK],
                        |local_buf, candidate| {
                            if stopped(stop) {
                                return None;
                            }
                            let entry = tree.indexed_file(candidate.index);
                            let allocation = entry.allocated_bytes;
                            let (mut file, current) = open_regular(&entry.path, size).ok()?;
                            if current != candidate.stamp {
                                return None;
                            }
                            let hash = hash_all(&mut file, local_buf, stop).ok()?;
                            if !stamp(&file).is_ok_and(|value| value == current) {
                                return None;
                            }
                            let mut item = Item::from(entry);
                            item.links = current.links;
                            Some((hash, item, allocation))
                        },
                    )
                    .collect();
                if stopped(stop) {
                    return result;
                }
                for outcome in verified {
                    match outcome {
                        Some((hash, item, allocation)) => {
                            complete.entry(hash).or_default().push((item, allocation));
                        }
                        None => result.skipped += 1,
                    }
                }
            }
            for files in complete.into_values().filter(|files| files.len() > 1) {
                let minimum_to_keep = files
                    .iter()
                    .map(|(item, allocated)| if item.links == 1 { *allocated } else { 0 })
                    .min()
                    .unwrap_or(0);
                let possible_bytes = files
                    .iter()
                    .filter(|(item, _)| item.links == 1)
                    .fold(0u64, |sum, (_, size)| sum.saturating_add(*size))
                    .saturating_sub(minimum_to_keep);
                result.matches += 1;
                result.possible_bytes = result.possible_bytes.saturating_add(possible_bytes);
                let mut members: Vec<_> = files.into_iter().map(|(item, _)| item).collect();
                members.sort_by(|a, b| a.path.cmp(&b.path));
                if members.len() > MAX_ROWS {
                    members.truncate(MAX_ROWS);
                    result.limited = true;
                }
                groups.push(Group {
                    members,
                    possible_bytes,
                    similarity: None,
                });
            }
            if groups.len() >= MAX_ROWS * 2 {
                groups.sort_by(group_order);
                groups.truncate(MAX_ROWS);
                result.limited = true;
            }
        }
    }
    groups.sort_by(group_order);
    if groups.len() > MAX_ROWS {
        groups.truncate(MAX_ROWS);
        result.limited = true;
    }
    result.groups = groups;
    result
}

fn group_order(left: &Group, right: &Group) -> std::cmp::Ordering {
    right
        .possible_bytes
        .cmp(&left.possible_bytes)
        .then_with(|| {
            right
                .members
                .first()
                .map(|m| m.bytes)
                .cmp(&left.members.first().map(|m| m.bytes))
        })
        .then_with(|| {
            left.members
                .first()
                .map(|m| &m.path)
                .cmp(&right.members.first().map(|m| &m.path))
        })
}

fn hash_sample(
    file: &mut File,
    size: u64,
    buffer: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<blake3::Hash> {
    if size <= (BLOCK * 3) as u64 {
        return hash_all(file, buffer, stop);
    }
    let mut hash = blake3::Hasher::new();
    for offset in [0, (size - BLOCK as u64) / 2, size - BLOCK as u64] {
        if stopped(stop) {
            return Err(io::Error::other("Cancelled"));
        }
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buffer)?;
        hash.update(buffer);
    }
    Ok(hash.finalize())
}

fn hash_all(file: &mut File, buffer: &mut [u8], stop: &AtomicBool) -> io::Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    while !stopped(stop) {
        let count = file.read(buffer)?;
        if count == 0 {
            return Ok(hash.finalize());
        }
        hash.update(&buffer[..count]);
    }
    Err(io::Error::other("Cancelled"))
}

fn open_regular(path: &Path, size: u64) -> io::Result<(File, Stamp)> {
    if !super::is_plain_path(path) {
        return Err(io::Error::other("File redirects to another location"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(FILE_SHARE_READ.0);
    }
    let file = options.open(path)?;
    let info = stamp(&file)?;
    if info.size != size {
        return Err(io::Error::other("File size changed"));
    }
    Ok((file, info))
}

#[cfg(windows)]
fn stamp(file: &File) -> io::Result<Stamp> {
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO,
        },
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || super::is_reparse(&meta)
        || meta.file_attributes() & (0x1000 | 0x400000) != 0
    {
        return Err(io::Error::other(
            "File is not a locally available regular file",
        ));
    }
    let handle = HANDLE(file.as_raw_handle());
    let mut basic = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is borrowed from the open `file` and `basic` is a valid out-struct.
    unsafe { GetFileInformationByHandle(handle, &mut basic) }.map_err(io::Error::other)?;
    let mut id = FILE_ID_INFO::default();
    // SAFETY: `handle` is open and `id` is a properly sized `FILE_ID_INFO` out-buffer.
    let identity = if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .is_ok()
    {
        Identity {
            volume: id.VolumeSerialNumber,
            number: id.FileId.Identifier,
        }
    } else {
        let index = (u64::from(basic.nFileIndexHigh) << 32) | u64::from(basic.nFileIndexLow);
        Identity {
            volume: u64::from(basic.dwVolumeSerialNumber),
            number: u128::from(index).to_le_bytes(),
        }
    };
    if identity.number == [0; 16] || basic.nNumberOfLinks == 0 {
        return Err(io::Error::other(
            "Windows did not provide a stable file identity",
        ));
    }
    Ok(Stamp {
        identity,
        size: meta.len(),
        modified: meta.modified()?,
        links: basic.nNumberOfLinks,
    })
}

#[cfg(unix)]
fn stamp(file: &File) -> io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(Stamp {
        identity: Identity {
            volume: meta.dev(),
            number: u128::from(meta.ino()).to_le_bytes(),
        },
        size: meta.len(),
        modified: meta.modified()?,
        links: meta.nlink() as u32,
    })
}

fn empty(tree: &DiskTree, stop: &AtomicBool, progress: &impl Fn(Progress)) -> ResultSet {
    let mut result = ResultSet::default();
    for (index, path) in tree
        .indexed_empty_directories()
        .take_while(|_| !stopped(stop))
        .enumerate()
    {
        if index == 0 || index.is_multiple_of(64) {
            progress(Progress {
                phase: "Checking empty folders",
                checked: index,
                total: tree.total_dirs() as usize,
            });
        }
        if !super::is_plain_path(&path) {
            result.skipped += 1;
            continue;
        }
        match std::fs::read_dir(&path) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    push(
                        &mut result,
                        Item {
                            path,
                            detail: "Empty on disk".into(),
                            bytes: 0,
                            links: 1,
                        },
                    );
                }
            }
            Err(_) => result.skipped += 1,
        }
    }
    result
}

fn indexed(tree: &DiskTree, options: Options) -> ResultSet {
    let now = super::storage_review::unix_date(SystemTime::now());
    let cutoff = now.saturating_sub(options.age_days.saturating_mul(86_400));
    let files = tree.filter_top_files(
        "",
        None,
        MAX_ROWS + 1,
        options.minimum_bytes,
        |_, modified| options.mode == Mode::Large || (modified != 0 && modified <= cutoff),
    );
    let mut result = ResultSet::default();
    for file in files {
        let age = now.saturating_sub(file.modified_unix) / 86_400;
        let mut item = Item::from(file);
        if options.mode == Mode::Old {
            item.detail = format!("Last modified {age} days ago");
        }
        push(&mut result, item);
    }
    result
}

fn push(result: &mut ResultSet, item: Item) {
    result.matches += 1;
    if result.items.len() < MAX_ROWS {
        result.items.push(item);
    } else {
        result.limited = true;
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::{Arc, Mutex};

    #[test]
    fn verifies_unsampled_bytes_and_excludes_hard_link_aliases() {
        let root = std::env::temp_dir().join(format!("lumina-finder-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let bytes = vec![42u8; BLOCK * 8];
        fs::write(root.join("copy-a.bin"), &bytes).unwrap();
        fs::write(root.join("copy-b.bin"), &bytes).unwrap();
        fs::hard_link(root.join("copy-a.bin"), root.join("same-file.bin")).unwrap();
        let mut different = bytes;
        different[BLOCK * 2] = 9;
        fs::write(root.join("different.bin"), different).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::create_dir(root.join("now-nonempty")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let tree = crate::cleaner::scan_disk_tree(
            &root,
            Arc::new(Mutex::new(Default::default())),
            Arc::clone(&stop),
        )
        .unwrap();
        fs::write(
            root.join("now-nonempty").join("new.txt"),
            b"not empty anymore",
        )
        .unwrap();
        let options = Options {
            mode: Mode::Exact,
            minimum_bytes: 0,
            age_days: 90,
        };
        let exact = run(&tree, options, &stop, |_| {}).unwrap();
        let folders = run(
            &tree,
            Options {
                mode: Mode::Empty,
                ..options
            },
            &stop,
            |_| {},
        )
        .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(exact.matches, 1);
        assert_eq!(exact.aliases, 1);
        assert_eq!(exact.groups[0].members.len(), 2);
        assert!(exact.groups[0].members.iter().any(|file| file.links == 2));
        assert!(exact.groups[0]
            .members
            .iter()
            .all(|file| file.path.file_name().unwrap() != "different.bin"));
        assert_eq!(folders.items.len(), 1);
        assert_eq!(folders.items[0].path.file_name().unwrap(), "empty");
    }

    #[test]
    fn exact_matches_small_files_in_single_pass_and_large_files_in_parallel() {
        let root = std::env::temp_dir().join(format!(
            "lumina-finder-fastpath-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Small duplicate group (<= BLOCK * 3): verified in Phase 1 single-pass
        let small = vec![7u8; 4096];
        fs::write(root.join("small-1.dat"), &small).unwrap();
        fs::write(root.join("small-2.dat"), &small).unwrap();
        let mut small_diff = small;
        small_diff[2048] = 99;
        fs::write(root.join("small-diff.dat"), &small_diff).unwrap();

        // Large duplicate group (> BLOCK * 3) with 4 candidates: exercises rayon Phase 1 + Phase 2
        let large = vec![11u8; BLOCK * 5];
        fs::write(root.join("large-1.dat"), &large).unwrap();
        fs::write(root.join("large-2.dat"), &large).unwrap();
        fs::write(root.join("large-3.dat"), &large).unwrap();
        let mut large_diff = large;
        large_diff[BLOCK + 123] = 77;
        fs::write(root.join("large-diff.dat"), &large_diff).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let tree = crate::cleaner::scan_disk_tree(
            &root,
            Arc::new(Mutex::new(Default::default())),
            Arc::clone(&stop),
        )
        .unwrap();

        let res = run(
            &tree,
            Options {
                mode: Mode::Exact,
                minimum_bytes: 0,
                age_days: 90,
            },
            &stop,
            |_| {},
        )
        .unwrap();
        let _ = fs::remove_dir_all(&root);

        assert_eq!(res.matches, 2);
        assert_eq!(res.groups.len(), 2);
        // Sorted by possible_bytes descending: large group (3 members) first, small group (2 members) second
        assert_eq!(res.groups[0].members.len(), 3);
        assert_eq!(res.groups[1].members.len(), 2);
        assert!(res
            .groups
            .iter()
            .flat_map(|g| &g.members)
            .all(|m| !m.path.to_string_lossy().contains("diff")));
    }
}
