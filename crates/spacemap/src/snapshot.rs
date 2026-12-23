//! Persisted scan snapshots and change over time.
//!
//! A snapshot lists every folder and every file of at least [`MIN_FILE_BYTES`] with its size and
//! size on disk. It is a small tab-separated text file stored per scanned root:
//!
//! - Windows: `%LOCALAPPDATA%\LuminaPro\snapshots\<root-key>\<unix>.snap`
//! - macOS: `~/Library/Application Support/LuminaPro/snapshots/...`
//! - Linux: `$XDG_DATA_HOME/lumina-pro/snapshots/...` (or `~/.local/share/...`)
//! - `LUMINA_SNAPSHOT_DIR` overrides the base folder.

use std::collections::HashMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::color::Change;
use crate::tree::{NodeId, SizeMode, SpaceTree, NO_PARENT, ROOT};

pub const MIN_FILE_BYTES: u64 = 1 << 20;
/// Saved scans kept per drive or folder: one per day, the last six (as diskray does).
pub const KEEP: usize = 6;
const MAGIC: &str = "lumina-spacemap-snapshot\tv1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub is_dir: bool,
    pub size: u64,
    pub on_disk: u64,
}

impl Entry {
    pub fn bytes(&self, mode: SizeMode) -> u64 {
        match mode {
            SizeMode::Logical => self.size,
            SizeMode::OnDisk => self.on_disk,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub scanned_at: u64,
    pub root: String,
    pub min_file: u64,
    pub entries: HashMap<String, Entry>,
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Writes the snapshot of `tree`.
pub fn write(tree: &SpaceTree, w: impl Write) -> io::Result<()> {
    let mut w = BufWriter::new(w);
    writeln!(
        w,
        "{MAGIC}\t{}\t{}\t{}",
        tree.scanned_at(),
        MIN_FILE_BYTES,
        escape(&tree.root_path().to_string_lossy())
    )?;
    // Build relative paths top-down without re-walking ancestors for every node.
    let live = tree.live_mask();
    let mut rel: Vec<String> = vec![String::new(); tree.len()];
    for (i, node) in tree.nodes().iter().enumerate() {
        if !live[i] {
            continue;
        }
        if i != ROOT as usize {
            let p = &rel[node.parent as usize];
            rel[i] = if p.is_empty() {
                node.name.to_string()
            } else {
                format!("{p}/{}", node.name)
            };
        }
        if node.is_dir || node.size >= MIN_FILE_BYTES {
            writeln!(
                w,
                "{}\t{}\t{}\t{}",
                if node.is_dir { 'D' } else { 'F' },
                node.size,
                node.on_disk,
                escape(&rel[i])
            )?;
        }
        if !node.is_dir {
            rel[i] = String::new(); // files have no children; free early
        }
    }
    w.flush()
}

pub fn read(r: impl BufRead) -> io::Result<Snapshot> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
    let mut lines = r.lines();
    let head = lines.next().ok_or_else(|| bad("empty snapshot"))??;
    let mut parts = head.splitn(5, '\t');
    if parts.next() != Some("lumina-spacemap-snapshot") || parts.next() != Some("v1") {
        return Err(bad("not a snapshot"));
    }
    let scanned_at = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad time"))?;
    let min_file = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("bad threshold"))?;
    let root = unescape(parts.next().unwrap_or(""));
    let mut entries = HashMap::new();
    for line in lines {
        let line = line?;
        let mut p = line.splitn(4, '\t');
        let (Some(kind), Some(size), Some(on_disk), Some(path)) =
            (p.next(), p.next(), p.next(), p.next())
        else {
            continue;
        };
        let (Ok(size), Ok(on_disk)) = (size.parse(), on_disk.parse()) else {
            continue;
        };
        entries.insert(
            unescape(path),
            Entry {
                is_dir: kind == "D",
                size,
                on_disk,
            },
        );
    }
    Ok(Snapshot {
        scanned_at,
        root,
        min_file,
        entries,
    })
}

pub fn base_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("LUMINA_SNAPSHOT_DIR") {
        return Some(PathBuf::from(d));
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|d| PathBuf::from(d).join("LuminaPro").join("snapshots"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support/LuminaPro/snapshots"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("lumina-pro").join("snapshots"))
    }
}

/// Stable folder name for a scanned root (case-insensitive on Windows and macOS).
pub fn root_key(root: &Path) -> String {
    let mut s = root.to_string_lossy().into_owned();
    while s.len() > 1 && (s.ends_with('/') || s.ends_with('\\')) {
        s.pop();
    }
    if cfg!(any(windows, target_os = "macos")) {
        s = s.to_lowercase();
    }
    blake3::hash(s.as_bytes()).to_hex()[..16].to_owned()
}

/// Saves `tree` under `base/<root-key>/<scanned_at>.snap` atomically. Keeps one snapshot per
/// day (the newest) and the last [`KEEP`] days; `keep_days` also drops older ones (the host's
/// history retention).
pub fn save(tree: &SpaceTree, base: &Path) -> io::Result<PathBuf> {
    save_with(tree, base, None)
}

pub fn save_with(tree: &SpaceTree, base: &Path, keep_days: Option<u32>) -> io::Result<PathBuf> {
    let dir = base.join(root_key(tree.root_path()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.snap", tree.scanned_at()));
    let tmp = dir.join(format!(
        "{}.snap.tmp{}",
        tree.scanned_at(),
        std::process::id()
    ));
    {
        let f = std::fs::File::create(&tmp)?;
        write(tree, &f)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    let day = tree.scanned_at() / crate::format::DAY;
    let all = list(base, tree.root_path());
    let mut kept: Vec<&(u64, PathBuf)> = Vec::new();
    for snap in all.iter().rev() {
        let same_day_as_newer = kept
            .last()
            .is_some_and(|newer| newer.0 / crate::format::DAY == snap.0 / crate::format::DAY);
        let replaced = snap.0 < tree.scanned_at() && snap.0 / crate::format::DAY == day;
        let too_old = keep_days
            .is_some_and(|d| snap.0 + u64::from(d) * crate::format::DAY < tree.scanned_at());
        if same_day_as_newer || replaced || too_old || kept.len() >= KEEP {
            let _ = std::fs::remove_file(&snap.1);
        } else {
            kept.push(snap);
        }
    }
    Ok(path)
}

/// Deletes every snapshot older than `keep_days` (all drives). Returns how many were removed.
pub fn prune_older_than(base: &Path, keep_days: u32, now: u64) -> usize {
    let cutoff = now.saturating_sub(u64::from(keep_days) * crate::format::DAY);
    snapshot_files(base)
        .into_iter()
        .filter(|(ts, _)| *ts < cutoff)
        .filter(|(_, p)| std::fs::remove_file(p).is_ok())
        .count()
}

/// Deletes every saved snapshot (the host's "clear scan history"). Returns how many.
pub fn clear_all(base: &Path) -> usize {
    let n = snapshot_files(base)
        .into_iter()
        .filter(|(_, p)| std::fs::remove_file(p).is_ok())
        .count();
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let _ = std::fs::remove_dir(e.path()); // only succeeds when empty
    }
    n
}

fn snapshot_files(base: &Path) -> Vec<(u64, PathBuf)> {
    std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .flat_map(|e| std::fs::read_dir(e.path()).into_iter().flatten().flatten())
        .filter_map(|e| {
            let p = e.path();
            let ts = p
                .file_name()?
                .to_str()?
                .strip_suffix(".snap")?
                .parse()
                .ok()?;
            Some((ts, p))
        })
        .collect()
}

/// Snapshots of `root`, oldest first, as (scanned_at, path).
pub fn list(base: &Path, root: &Path) -> Vec<(u64, PathBuf)> {
    let dir = base.join(root_key(root));
    let mut v: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let ts = p
                .file_name()?
                .to_str()?
                .strip_suffix(".snap")?
                .parse()
                .ok()?;
            Some((ts, p))
        })
        .collect();
    v.sort();
    v
}

pub fn load(path: &Path) -> io::Result<Snapshot> {
    read(io::BufReader::new(std::fs::File::open(path)?))
}

/// Default baseline for a scan taken at `current`: the newest snapshot at least a day older,
/// else the newest older one.
pub fn pick_baseline(snaps: &[(u64, PathBuf)], current: u64) -> Option<usize> {
    let older: Vec<usize> = (0..snaps.len()).filter(|i| snaps[*i].0 < current).collect();
    older
        .iter()
        .rev()
        .find(|i| snaps[**i].0 + crate::format::DAY <= current)
        .or_else(|| older.last())
        .copied()
}

/// Per-node comparison of a tree with an older snapshot.
#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub since: u64,
    /// Snapshot entry for each node, when it existed.
    pub before: Vec<Option<Entry>>,
    /// Folder existed but the file was below the snapshot's size threshold.
    pub untracked: Vec<bool>,
    pub total_before: Entry,
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            is_dir: true,
            size: 0,
            on_disk: 0,
        }
    }
}

impl Diff {
    pub fn compute(tree: &SpaceTree, snap: &Snapshot) -> Diff {
        let n = tree.len();
        let mut before = vec![None; n];
        let mut untracked = vec![false; n];
        let mut rel: Vec<String> = vec![String::new(); n];
        for (i, node) in tree.nodes().iter().enumerate() {
            if i != ROOT as usize {
                let p = &rel[node.parent as usize];
                rel[i] = if p.is_empty() {
                    node.name.to_string()
                } else {
                    format!("{p}/{}", node.name)
                };
            }
            before[i] = snap.entries.get(&rel[i]).copied();
            if before[i].is_none() && !node.is_dir && node.parent != NO_PARENT {
                let parent_existed = before[node.parent as usize].is_some();
                untracked[i] = parent_existed && node.size < snap.min_file;
            }
        }
        let total_before = snap.entries.get("").copied().unwrap_or_default();
        Diff {
            since: snap.scanned_at,
            before,
            untracked,
            total_before,
        }
    }

    /// Change of a node and its relative size (|delta| / max(before, after)).
    pub fn change(&self, tree: &SpaceTree, id: NodeId, mode: SizeMode) -> (Change, f32, i128) {
        let now = tree.node(id).bytes(mode);
        match self.before.get(id as usize).copied().flatten() {
            None if self.untracked.get(id as usize).copied().unwrap_or(false) => {
                (Change::Same, 0.0, 0)
            }
            None => (Change::New, 1.0, i128::from(now)),
            Some(e) => {
                let then = e.bytes(mode);
                let d = i128::from(now) - i128::from(then);
                let ratio = if now.max(then) == 0 {
                    0.0
                } else {
                    (d.unsigned_abs() as f64 / now.max(then) as f64) as f32
                };
                // Ignore noise below 0.5 % or 4 KB.
                let kind = if d.unsigned_abs() <= 4096 || ratio < 0.005 {
                    Change::Same
                } else if d > 0 {
                    Change::Grew
                } else {
                    Change::Shrank
                };
                (kind, ratio, d)
            }
        }
    }

    pub fn total_delta(&self, tree: &SpaceTree, mode: SizeMode) -> i128 {
        i128::from(tree.root().bytes(mode)) - i128::from(self.total_before.bytes(mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{SpaceTreeBuilder, ROOT};

    const MB: u64 = 1 << 20;

    fn tree_v1() -> SpaceTree {
        let mut b = SpaceTreeBuilder::new("/data", "data").scanned_at(1_000);
        let games = b.add_dir(ROOT, "Games", 0);
        b.add_file(games, "a.pak", 10 * MB, 10 * MB, 1);
        b.add_file(games, "b.pak", 5 * MB, 5 * MB, 1);
        let docs = b.add_dir(ROOT, "Docs\ttab", 0);
        b.add_file(docs, "tiny.txt", 100, 4096, 1);
        b.finish()
    }

    fn tree_v2() -> SpaceTree {
        let mut b = SpaceTreeBuilder::new("/data", "data").scanned_at(1_000 + 7 * 86_400);
        let games = b.add_dir(ROOT, "Games", 0);
        b.add_file(games, "a.pak", 30 * MB, 30 * MB, 2); // grew
        b.add_file(games, "b.pak", MB, MB, 2); // shrank
        b.add_file(games, "c.pak", 2 * MB, 2 * MB, 2); // new
        let docs = b.add_dir(ROOT, "Docs\ttab", 0);
        b.add_file(docs, "tiny.txt", 100, 4096, 1); // untracked, same
        b.add_file(docs, "new-small.txt", 10, 4096, 1); // below threshold in a known folder
        let rec = b.add_dir(ROOT, "Recordings", 0);
        b.add_file(rec, "r.mp4", 50 * MB, 50 * MB, 2);
        b.finish()
    }

    #[test]
    fn round_trips_through_text() {
        let t = tree_v1();
        let mut buf = Vec::new();
        write(&t, &mut buf).unwrap();
        let s = read(&buf[..]).unwrap();
        assert_eq!(s.scanned_at, 1_000);
        assert_eq!(s.min_file, MIN_FILE_BYTES);
        assert_eq!(s.root, "/data");
        assert_eq!(s.entries[""].size, 15 * MB + 100);
        assert!(s.entries.contains_key("Docs\ttab"));
        assert!(s.entries.contains_key("Games/a.pak"));
        assert!(!s.entries.contains_key("Docs\ttab/tiny.txt"));
        assert!(read(&b"garbage"[..]).is_err());
    }

    #[test]
    fn diff_classifies_changes() {
        let mut buf = Vec::new();
        write(&tree_v1(), &mut buf).unwrap();
        let snap = read(&buf[..]).unwrap();
        let t = tree_v2();
        let d = Diff::compute(&t, &snap);
        let kind = |p: &str| d.change(&t, t.find_rel(p).unwrap(), SizeMode::Logical).0;
        assert_eq!(kind("Games/a.pak"), Change::Grew);
        assert_eq!(kind("Games/b.pak"), Change::Shrank);
        assert_eq!(kind("Games/c.pak"), Change::New);
        assert_eq!(kind("Recordings"), Change::New);
        assert_eq!(kind("Recordings/r.mp4"), Change::New);
        assert_eq!(kind("Docs\ttab/tiny.txt"), Change::Same);
        assert_eq!(kind("Docs\ttab/new-small.txt"), Change::Same);
        assert_eq!(kind("Games"), Change::Grew);
        let delta = d.total_delta(&t, SizeMode::Logical);
        assert_eq!(delta, i128::from(t.root().size) - i128::from(15 * MB + 100));
        assert_eq!(d.since, 1_000);
    }

    #[test]
    fn saves_lists_prunes_and_picks_baseline() {
        let base = std::env::temp_dir().join(format!("spacemap-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for i in 0..(KEEP as u64 + 3) {
            let mut b = SpaceTreeBuilder::new("/data", "data").scanned_at(10_000 + i * 86_400);
            b.add_file(ROOT, "f", i, i, 1);
            save(&b.finish(), &base).unwrap();
        }
        let snaps = list(&base, Path::new("/data/"));
        assert_eq!(snaps.len(), KEEP);
        assert_eq!(snaps.last().unwrap().0, 10_000 + (KEEP as u64 + 2) * 86_400);
        let latest = snaps.last().unwrap().0;
        // A rescan an hour after the latest compares with the latest one a day older.
        let idx = pick_baseline(&snaps, latest + 3600).unwrap();
        assert_eq!(snaps[idx].0, (latest - 86_400));
        assert_eq!(pick_baseline(&snaps, 0), None);
        let s = load(&snaps[0].1).unwrap();
        assert_eq!(s.scanned_at, snaps[0].0);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn one_snapshot_per_day_retention_and_clearing() {
        let base = std::env::temp_dir().join(format!("spacemap-day-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let at = |ts: u64, root: &str| {
            let mut b = SpaceTreeBuilder::new(root, "x").scanned_at(ts);
            b.add_file(ROOT, "f", ts, ts, 1);
            b.finish()
        };
        let day = crate::format::DAY;
        let d0 = 20_000 * day;
        // Three scans on the same day: only the newest stays.
        for h in [1, 5, 9] {
            save(&at(d0 + h * 3600, "/a"), &base).unwrap();
        }
        let snaps = list(&base, Path::new("/a"));
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].0, d0 + 9 * 3600);
        // The host keeps 30 days of history: a scan 40 days later drops the old day.
        save_with(&at(d0 + 40 * day, "/a"), &base, Some(30)).unwrap();
        assert_eq!(list(&base, Path::new("/a")).len(), 1);
        save(&at(d0, "/b"), &base).unwrap();
        save(&at(d0 + 2 * day, "/b"), &base).unwrap();
        assert_eq!(prune_older_than(&base, 30, d0 + 40 * day), 2);
        save(&at(d0 + 41 * day, "/b"), &base).unwrap();
        assert_eq!(clear_all(&base), 2);
        assert!(list(&base, Path::new("/a")).is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn root_key_ignores_trailing_separator() {
        assert_eq!(root_key(Path::new("/data/")), root_key(Path::new("/data")));
        assert_ne!(root_key(Path::new("/data")), root_key(Path::new("/other")));
    }
}
