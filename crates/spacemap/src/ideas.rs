//! Clean-up ideas: groups of space worth a look. Each idea is a selection that lights up the map.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::filter::{parse, select, Selection};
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

/// Folders whose name equals one of `names` (lowercase), topmost only.
fn named_folders(tree: &SpaceTree, names: &[&str]) -> Vec<NodeId> {
    tree.nodes()
        .iter()
        .enumerate()
        .filter(|(_, n)| n.is_dir && names.iter().any(|w| n.name.eq_ignore_ascii_case(w)))
        .map(|(i, _)| i as NodeId)
        .collect()
}

/// Computes every idea. `sample_hash` reads a fingerprint of a file (see [`sample_hash`]).
pub fn compute(
    tree: &SpaceTree,
    mode: SizeMode,
    now: u64,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Vec<Idea> {
    let mut out = Vec::new();
    for kind in IdeaKind::ALL {
        let idea = match kind {
            IdeaKind::BigFiles | IdeaKind::Sleeping | IdeaKind::Archives => {
                let q = parse(kind.query().expect("query idea")).expect("built-in query parses");
                from_selection(kind, select(tree, &q, mode, now))
            }
            IdeaKind::PreviousWindows => from_selection(
                kind,
                Selection::from_nodes(tree, &named_folders(tree, &PREVIOUS_WINDOWS)),
            ),
            IdeaKind::Downloads => from_selection(
                kind,
                Selection::from_nodes(tree, &named_folders(tree, &["downloads"])),
            ),
            IdeaKind::Duplicates => duplicates(tree, sample_hash),
        };
        out.push(idea);
    }
    out
}

/// Groups of identical big files: same size, then same fingerprint.
pub fn duplicate_groups(
    tree: &SpaceTree,
    sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>,
) -> Vec<Vec<NodeId>> {
    let mut by_size: HashMap<u64, Vec<NodeId>> = HashMap::new();
    for (i, n) in tree.nodes().iter().enumerate() {
        if !n.is_dir && n.size >= DUPLICATE_MIN {
            by_size.entry(n.size).or_default().push(i as NodeId);
        }
    }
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

fn duplicates(tree: &SpaceTree, sample_hash: &dyn Fn(&Path, u64) -> Option<[u8; 32]>) -> Idea {
    let groups = duplicate_groups(tree, sample_hash);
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
}
