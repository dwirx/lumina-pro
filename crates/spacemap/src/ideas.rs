//! Clean-up ideas: groups of space worth a look. Each idea is a selection that lights up the map.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::filter::{finish_selection, Selection};
use crate::format::YEAR;
use crate::tree::{NodeId, SizeMode, SpaceTree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdeaKind {
    BigFiles,
    Sleeping,
    Archives,
    PreviousWindows,
    Downloads,
    Duplicates,
}

impl IdeaKind {
    pub const ALL: [IdeaKind; 6] = [
        IdeaKind::BigFiles,
        IdeaKind::Sleeping,
        IdeaKind::Archives,
        IdeaKind::PreviousWindows,
        IdeaKind::Downloads,
        IdeaKind::Duplicates,
    ];

    pub fn title(self) -> &'static str {
        match self {
            IdeaKind::BigFiles => "Files of 1 GB and more",
            IdeaKind::Sleeping => "Nothing changed for 2 years",
            IdeaKind::Archives => "Archives and disk images",
            IdeaKind::PreviousWindows => "Previous Windows",
            IdeaKind::Downloads => "Downloads",
            IdeaKind::Duplicates => "Duplicate big files",
        }
    }

    /// The filter text that reproduces the idea, when it has one.
    pub fn query(self) -> Option<&'static str> {
        match self {
            IdeaKind::BigFiles => Some(">1GB"),
            IdeaKind::Sleeping => Some(">2y"),
            IdeaKind::Archives => Some(ARCHIVES),
            _ => None,
        }
    }
}

pub const ARCHIVES: &str = "*.zip|*.7z|*.rar|*.tar|*.gz|*.tgz|*.bz2|*.xz|*.zst|*.cab|*.iso|*.img|*.vhd|*.vhdx|*.vmdk|*.qcow2|*.dmg|*.wim|*.esd";
const PREVIOUS_WINDOWS: [&str; 4] = ["windows.old", "$windows.~bt", "$windows.~ws", "$getcurrent"];
/// Files at least this big are checked for duplicates.
pub const DUPLICATE_MIN: u64 = 32 << 20;
/// Upper bound on files hashed for duplicates (bounds the disk reads).
pub const DUPLICATE_MAX_FILES: usize = 4000;

#[derive(Debug, Clone)]
pub struct Idea {
    pub kind: IdeaKind,
    pub selection: Selection,
    /// Bytes that could be reclaimed (for duplicates: all copies but one).
    pub reclaim_logical: u64,
    pub reclaim_on_disk: u64,
    /// What "Select all" picks: the matches, or for duplicates the extra copies only (the
    /// oldest copy of each group counts as the original).
    pub to_select: Vec<NodeId>,
}

impl Idea {
    pub fn reclaim(&self, mode: SizeMode) -> u64 {
        match mode {
            SizeMode::Logical => self.reclaim_logical,
            SizeMode::OnDisk => self.reclaim_on_disk,
        }
    }
    pub fn items(&self) -> usize {
        self.selection.items.len()
    }
}

fn from_selection(kind: IdeaKind, selection: Selection) -> Idea {
    Idea {
        kind,
        to_select: selection.items.clone(),
        reclaim_logical: selection.bytes_logical,
        reclaim_on_disk: selection.bytes_on_disk,
        selection,
    }
}

const ARCHIVE_EXTS: [&str; 19] = [
    "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab", "iso", "img", "vhd", "vhdx",
    "vmdk", "qcow2", "dmg", "wim", "esd",
];

#[inline]
fn is_archive_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if ext.is_empty() || ext.len() > 5 {
        return false;
    }
    ARCHIVE_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

/// Computes every idea in a single linear pass over the tree (avoiding repeated full-tree scans
/// and per-file string allocations). `sample_hash` reads a fingerprint of a file.
pub fn compute(
    tree: &SpaceTree,
    mode: SizeMode,
    now: u64,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Vec<Idea> {
    const BIG_MIN: u64 = 1 << 30;
    let sleep_min = 2 * YEAR;
    let n = tree.len();
    let live = tree.has_removed().then(|| tree.live_mask());
    let is_live = |i: usize| live.as_ref().is_none_or(|m| m[i]);
    let nodes = tree.nodes();

    let mut big_match = vec![false; n];
    let mut big_cnt = vec![0u64; n];
    let mut sleep_match = vec![false; n];
    let mut sleep_cnt = vec![0u64; n];
    let mut arch_match = vec![false; n];
    let mut arch_cnt = vec![0u64; n];
    let mut prev_win = vec![false; n];
    let mut downloads = vec![false; n];
    let mut by_size: HashMap<u64, Vec<NodeId>> = HashMap::new();

    for (i, node) in nodes.iter().enumerate() {
        if !is_live(i) {
            continue;
        }
        if node.is_dir {
            if PREVIOUS_WINDOWS
                .iter()
                .any(|w| node.name.eq_ignore_ascii_case(w))
            {
                prev_win[i] = true;
            }
            if node.name.eq_ignore_ascii_case("downloads") {
                downloads[i] = true;
            }
        } else {
            let b = node.bytes(mode);
            if b >= BIG_MIN {
                big_match[i] = true;
                big_cnt[i] = 1;
            }
            if node.modified > 0 && now.saturating_sub(node.modified) >= sleep_min {
                sleep_match[i] = true;
                sleep_cnt[i] = 1;
            }
            if is_archive_name(&node.name) {
                arch_match[i] = true;
                arch_cnt[i] = 1;
            }
            if node.size >= DUPLICATE_MIN {
                by_size.entry(node.size).or_default().push(i as NodeId);
            }
        }
    }

    // Propagate matched file counts bottom-up and collapse folders whose every file matches.
    for i in (1..n).rev() {
        if !is_live(i) {
            continue;
        }
        let p = nodes[i].parent as usize;
        big_cnt[p] += big_cnt[i];
        sleep_cnt[p] += sleep_cnt[i];
        arch_cnt[p] += arch_cnt[i];
    }
    for i in 1..n {
        if !is_live(i) {
            continue;
        }
        let node = &nodes[i];
        if node.is_dir && node.files > 0 {
            if big_cnt[i] == node.files {
                big_match[i] = true;
            }
            if sleep_cnt[i] == node.files {
                sleep_match[i] = true;
            }
            if arch_cnt[i] == node.files {
                arch_match[i] = true;
            }
        }
    }

    vec![
        from_selection(IdeaKind::BigFiles, finish_selection(tree, big_match)),
        from_selection(IdeaKind::Sleeping, finish_selection(tree, sleep_match)),
        from_selection(IdeaKind::Archives, finish_selection(tree, arch_match)),
        from_selection(IdeaKind::PreviousWindows, finish_selection(tree, prev_win)),
        from_selection(IdeaKind::Downloads, finish_selection(tree, downloads)),
        duplicates_from_buckets(tree, by_size, sample_hash),
    ]
}

/// Groups of identical big files: same size, then same fingerprint.
pub fn duplicate_groups(
    tree: &SpaceTree,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Vec<Vec<NodeId>> {
    let live = tree.has_removed().then(|| tree.live_mask());
    let mut by_size: HashMap<u64, Vec<NodeId>> = HashMap::new();
    for (i, n) in tree.nodes().iter().enumerate() {
        if live.as_ref().is_none_or(|m| m[i]) && !n.is_dir && n.size >= DUPLICATE_MIN {
            by_size.entry(n.size).or_default().push(i as NodeId);
        }
    }
    duplicate_groups_from_buckets(tree, by_size, sample_hash)
}

fn duplicate_groups_from_buckets(
    tree: &SpaceTree,
    by_size: HashMap<u64, Vec<NodeId>>,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Vec<Vec<NodeId>> {
    let mut candidates: Vec<Vec<NodeId>> = by_size.into_values().filter(|v| v.len() > 1).collect();
    // Biggest first so the budget goes where it matters.
    candidates.sort_by(|a, b| tree.node(b[0]).size.cmp(&tree.node(a[0]).size));
    let mut budget = DUPLICATE_MAX_FILES;
    let mut groups = Vec::new();
    for cand in candidates {
        if budget < cand.len() {
            break;
        }
        budget -= cand.len();
        let mut by_hash: HashMap<[u8; 32], Vec<NodeId>> = HashMap::new();
        for id in cand {
            if let Some(h) = sample_hash(&tree.path(id), tree.node(id).size) {
                by_hash.entry(h).or_default().push(id);
            }
        }
        groups.extend(by_hash.into_values().filter(|v| v.len() > 1));
    }
    groups
}

fn duplicates_from_buckets(
    tree: &SpaceTree,
    by_size: HashMap<u64, Vec<NodeId>>,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Idea {
    let groups = duplicate_groups_from_buckets(tree, by_size, sample_hash);
    let all: Vec<NodeId> = groups.iter().flatten().copied().collect();
    let mut idea = from_selection(IdeaKind::Duplicates, Selection::from_nodes(tree, &all));
    idea.to_select = groups
        .iter()
        .flat_map(|g| {
            let mut g = g.clone();
            g.sort_by_key(|id| (tree.node(*id).modified, *id));
            g.into_iter().skip(1)
        })
        .collect();
    idea.reclaim_logical = groups
        .iter()
        .map(|g| tree.node(g[0]).size * (g.len() as u64 - 1))
        .sum();
    idea.reclaim_on_disk = groups
        .iter()
        .map(|g| {
            g.iter().map(|i| tree.node(*i).on_disk).sum::<u64>()
                - g.iter().map(|i| tree.node(*i).on_disk).max().unwrap_or(0)
        })
        .sum();
    idea
}

/// "Fingerprint" that reads nothing: groups big files by size alone. For hosts that confirm
/// duplicates with their own full-hash finder (likely copies first, verified on request).
pub fn same_size(_path: &Path, size: u64) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    out[..8].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

/// Fingerprint of a file: BLAKE3 of its size, first MiB and last MiB.
pub fn sample_hash(path: &Path, size: u64) -> Option<[u8; 32]> {
    const CHUNK: u64 = 1 << 20;
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = blake3::Hasher::new();
    h.update(&size.to_le_bytes());
    let mut buf = vec![0u8; CHUNK as usize];
    let n = read_up_to(&mut f, &mut buf)?;
    h.update(&buf[..n]);
    if size > 2 * CHUNK {
        f.seek(SeekFrom::Start(size - CHUNK)).ok()?;
        let n = read_up_to(&mut f, &mut buf)?;
        h.update(&buf[..n]);
    }
    Some(*h.finalize().as_bytes())
}

fn read_up_to(f: &mut std::fs::File, buf: &mut [u8]) -> Option<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::YEAR;
    use crate::tree::{SpaceTreeBuilder, ROOT};

    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;

    fn drive() -> SpaceTree {
        let now = 2_000_000_000;
        let mut b = SpaceTreeBuilder::new("/x", "X:").scanned_at(now);
        let games = b.add_dir(ROOT, "Games", 0);
        b.add_file(games, "pak1.pak", 13 * GB, 13 * GB, now - 86_400);
        let old = b.add_dir(ROOT, "Windows.old", 0);
        b.add_file(old, "sys.dat", 2 * GB, 2 * GB, now - 3 * YEAR);
        let dl = b.add_dir(ROOT, "Downloads", 0);
        b.add_file(dl, "setup.iso", 600 * MB, 600 * MB, now - 100 * 86_400);
        b.add_file(dl, "movie.mkv", 700 * MB, 700 * MB, now - 100 * 86_400);
        let bk = b.add_dir(ROOT, "Backups", 0);
        b.add_file(bk, "movie.mkv", 700 * MB, 700 * MB, now - 3 * YEAR);
        b.add_file(bk, "photos.zip", 3 * GB, 3 * GB, now - 6 * YEAR);
        b.add_file(
            bk,
            "same-size-other.bin",
            700 * MB,
            700 * MB,
            now - 3 * YEAR,
        );
        b.finish()
    }

    fn fake_hash(path: &Path, _size: u64) -> Option<[u8; 32]> {
        // Files named alike have the same content in this fake world.
        let name = path.file_name()?.to_string_lossy().into_owned();
        Some(*blake3::hash(name.as_bytes()).as_bytes())
    }

    #[test]
    fn computes_ideas() {
        let t = drive();
        let ideas = compute(&t, SizeMode::Logical, 2_000_000_000, &fake_hash);
        let get = |k| ideas.iter().find(|i| i.kind == k).unwrap();
        // >1GB: pak1 (13), sys.dat (2) -> Windows.old collapses, photos.zip (3).
        let big = get(IdeaKind::BigFiles);
        assert_eq!(big.reclaim_logical, 18 * GB);
        assert_eq!(big.items(), 3);
        // >2y: Windows.old (folder), Backups (all three files old -> one folder item).
        let sleeping = get(IdeaKind::Sleeping);
        assert_eq!(sleeping.items(), 2);
        assert_eq!(sleeping.reclaim_logical, 2 * GB + 3 * GB + 1400 * MB);
        assert_eq!(get(IdeaKind::Archives).items(), 2); // setup.iso + photos.zip
        assert_eq!(get(IdeaKind::PreviousWindows).reclaim_logical, 2 * GB);
        assert_eq!(get(IdeaKind::Downloads).reclaim_logical, 1300 * MB);
        // Duplicates: the two movie.mkv files; the same-size different file is not one.
        let dup = get(IdeaKind::Duplicates);
        assert_eq!(dup.items(), 2);
        assert_eq!(dup.reclaim_logical, 700 * MB);
        assert!(!dup
            .selection
            .is_lit(t.find_rel("Backups/same-size-other.bin").unwrap()));
        // Select all takes the extra copy only: the Backups one is older, so it is the original.
        assert_eq!(
            dup.to_select,
            vec![t.find_rel("Downloads/movie.mkv").unwrap()]
        );
        assert_eq!(big.to_select.len(), 3);
    }

    #[test]
    fn size_only_grouping_lists_likely_copies_without_reading() {
        let t = drive();
        let ideas = compute(&t, SizeMode::Logical, 2_000_000_000, &same_size);
        let dup = ideas
            .iter()
            .find(|i| i.kind == IdeaKind::Duplicates)
            .unwrap();
        // Three 700 MB files: two copies to verify by hash. No file was opened (paths are fake).
        assert_eq!(dup.items(), 3);
        assert_eq!(dup.to_select.len(), 2);
    }

    #[test]
    fn real_sample_hash() {
        let dir = std::env::temp_dir().join(format!("spacemap-dup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("a"), &data).unwrap();
        std::fs::write(dir.join("b"), &data).unwrap();
        let mut other = data.clone();
        *other.last_mut().unwrap() ^= 1;
        std::fs::write(dir.join("c"), &other).unwrap();
        let n = data.len() as u64;
        let ha = sample_hash(&dir.join("a"), n).unwrap();
        assert_eq!(Some(ha), sample_hash(&dir.join("b"), n));
        assert_ne!(Some(ha), sample_hash(&dir.join("c"), n));
        assert_eq!(sample_hash(&dir.join("missing"), 1), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ideas_ignore_removed_files_and_folders() {
        let mut t = drive();
        let dl = t.find_rel("Downloads").unwrap();
        assert!(t.remove(dl));
        let ideas = compute(&t, SizeMode::Logical, 2_000_000_000, &fake_hash);
        let get = |k| ideas.iter().find(|i| i.kind == k).unwrap();
        assert_eq!(get(IdeaKind::Downloads).items(), 0);
        // One of the two movie.mkv copies lived in Downloads -> no duplicate pair remains.
        assert_eq!(get(IdeaKind::Duplicates).items(), 0);
    }

    #[test]
    fn single_pass_ideas_match_filter_queries_exactly() {
        let t = drive();
        let now = 2_000_000_000;
        let list = compute(&t, SizeMode::Logical, now, &same_size);
        for kind in [IdeaKind::BigFiles, IdeaKind::Sleeping, IdeaKind::Archives] {
            let idea = list.iter().find(|i| i.kind == kind).unwrap();
            let q = crate::filter::parse(kind.query().unwrap()).unwrap();
            let expected = crate::filter::select(&t, &q, SizeMode::Logical, now);
            assert_eq!(idea.selection.items, expected.items, "{kind:?} items");
            assert_eq!(
                idea.selection.bytes_logical, expected.bytes_logical,
                "{kind:?} bytes"
            );
            assert_eq!(idea.selection.lit, expected.lit, "{kind:?} lit");
        }
    }
}
