//! Compact space tree: one node per folder or file with its size, size on disk and age.

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type NodeId = u32;
pub const NO_PARENT: NodeId = u32::MAX;
pub const ROOT: NodeId = 0;

/// Which size the views use. Switching is instant: both are stored per node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SizeMode {
    /// Logical file size (what Properties calls "Size").
    #[default]
    Logical,
    /// Allocated bytes (NTFS compression, sparse files, cloud placeholders, Unix blocks).
    OnDisk,
}

impl SizeMode {
    pub fn label(self) -> &'static str {
        match self {
            SizeMode::Logical => "File size",
            SizeMode::OnDisk => "Size on disk",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Node {
    /// Shared with the host's own index when it hands names over as `Arc<str>`.
    pub name: Arc<str>,
    pub parent: NodeId,
    /// Children live in one flat array (see [`SpaceTree::children`]): no per-folder allocation.
    first_child: u32,
    child_count: u32,
    pub is_dir: bool,
    pub size: u64,
    pub on_disk: u64,
    /// Unix seconds of the last modification. For folders: the newest file inside.
    pub modified: u64,
    /// Number of files in the subtree (1 for a file).
    pub files: u64,
}

impl Node {
    #[inline]
    pub fn bytes(&self, mode: SizeMode) -> u64 {
        match mode {
            SizeMode::Logical => self.size,
            SizeMode::OnDisk => self.on_disk,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpaceTree {
    nodes: Vec<Node>,
    /// Children of every node, each node's run sorted by logical size, largest first.
    child_ids: Vec<NodeId>,
    root_path: PathBuf,
    scanned_at: u64,
    scan_ms: u64,
}

impl SpaceTree {
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }
    pub fn scanned_at(&self) -> u64 {
        self.scanned_at
    }
    pub fn scan_ms(&self) -> u64 {
        self.scan_ms
    }
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    pub fn root(&self) -> &Node {
        &self.nodes[0]
    }

    /// Children sorted by logical size, largest first.
    #[inline]
    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let n = &self.nodes[id as usize];
        let start = n.first_child as usize;
        &self.child_ids[start..start + n.child_count as usize]
    }

    /// Children sorted by the given size mode, largest first.
    pub fn sorted_children(&self, id: NodeId, mode: SizeMode) -> Vec<NodeId> {
        let mut v = self.children(id).to_vec();
        if mode == SizeMode::OnDisk {
            v.sort_by_key(|a| std::cmp::Reverse(self.node(*a).on_disk));
        }
        v
    }

    /// Ancestors from `id` up to the root, starting with `id` itself.
    pub fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let mut cur = id;
        std::iter::from_fn(move || {
            if cur == NO_PARENT {
                return None;
            }
            let out = cur;
            cur = self.nodes[cur as usize].parent;
            Some(out)
        })
    }

    pub fn depth(&self, id: NodeId) -> usize {
        self.ancestors(id).count() - 1
    }

    pub fn is_ancestor_or_self(&self, ancestor: NodeId, id: NodeId) -> bool {
        self.ancestors(id).any(|a| a == ancestor)
    }

    /// Path relative to the root, `/`-separated (platform neutral; used as snapshot key).
    pub fn rel_path(&self, id: NodeId) -> String {
        let mut parts: Vec<&str> = self
            .ancestors(id)
            .filter(|a| *a != ROOT)
            .map(|a| &*self.nodes[a as usize].name)
            .collect();
        parts.reverse();
        parts.join("/")
    }

    /// Absolute path on this machine.
    pub fn path(&self, id: NodeId) -> PathBuf {
        let mut p = self.root_path.clone();
        let rel = self.rel_path(id);
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    /// Finds a node by its `/`-separated relative path (case-sensitive).
    pub fn find_rel(&self, rel: &str) -> Option<NodeId> {
        let mut cur = ROOT;
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            cur = *self
                .children(cur)
                .iter()
                .find(|c| &*self.node(**c).name == part)?;
        }
        Some(cur)
    }

    /// Finds the node for an absolute path inside the root.
    pub fn find_path(&self, path: &Path) -> Option<NodeId> {
        let rel = path.strip_prefix(&self.root_path).ok()?;
        let rel: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        self.find_rel(&rel.join("/"))
    }

    /// Ids of every file under `id` (including `id` if it is a file).
    pub fn files_under(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![id];
        while let Some(n) = stack.pop() {
            let node = self.node(n);
            if node.is_dir {
                stack.extend(self.children(n).iter().copied());
            } else {
                out.push(n);
            }
        }
        out
    }

    /// Whether `id` is still part of the tree (not removed, nor inside something removed).
    pub fn contains(&self, id: NodeId) -> bool {
        if id as usize >= self.nodes.len() {
            return false;
        }
        let mut cur = id;
        loop {
            let p = self.nodes[cur as usize].parent;
            if p == NO_PARENT {
                return cur == ROOT;
            }
            if !self.children(p).contains(&cur) {
                return false;
            }
            cur = p;
        }
    }

    /// Takes a file or folder out of the tree (after it was deleted or moved to the Recycle Bin):
    /// its size and file count leave every ancestor, which keeps the order of their siblings.
    /// Returns false when `id` is the root or was already removed.
    pub fn remove(&mut self, id: NodeId) -> bool {
        if id == ROOT || !self.contains(id) {
            return false;
        }
        let (size, on_disk, files, parent) = {
            let n = &self.nodes[id as usize];
            (n.size, n.on_disk, n.files, n.parent)
        };
        {
            let p = &self.nodes[parent as usize];
            let start = p.first_child as usize;
            let run = &mut self.child_ids[start..start + p.child_count as usize];
            let pos = run
                .iter()
                .position(|c| *c == id)
                .expect("checked by contains");
            run[pos..].rotate_left(1);
        }
        self.nodes[parent as usize].child_count -= 1;
        let mut cur = parent;
        while cur != NO_PARENT {
            let n = &mut self.nodes[cur as usize];
            n.size = n.size.saturating_sub(size);
            n.on_disk = n.on_disk.saturating_sub(on_disk);
            n.files = n.files.saturating_sub(files);
            let up = n.parent;
            if up != NO_PARENT {
                let nodes = &self.nodes;
                let u = &nodes[up as usize];
                let start = u.first_child as usize;
                self.child_ids[start..start + u.child_count as usize]
                    .sort_by(|a, b| nodes[*b as usize].size.cmp(&nodes[*a as usize].size));
            }
            cur = up;
        }
        true
    }

    /// [`Self::remove`] by absolute path.
    pub fn remove_path(&mut self, path: &Path) -> bool {
        self.find_path(path).is_some_and(|id| self.remove(id))
    }
}

/// Builds a [`SpaceTree`]. Parents must be added before their children.
#[derive(Debug)]
pub struct SpaceTreeBuilder {
    nodes: Vec<Node>,
    root_path: PathBuf,
    scanned_at: u64,
    scan_ms: u64,
}

impl SpaceTreeBuilder {
    pub fn new(root_path: impl Into<PathBuf>, root_name: &str) -> Self {
        Self {
            nodes: vec![Node {
                name: root_name.into(),
                parent: NO_PARENT,
                first_child: 0,
                child_count: 0,
                size: 0,
                on_disk: 0,
                modified: 0,
                is_dir: true,
                files: 0,
            }],
            root_path: root_path.into(),
            scanned_at: now_unix(),
            scan_ms: 0,
        }
    }

    pub fn scanned_at(mut self, unix: u64) -> Self {
        self.scanned_at = unix;
        self
    }

    pub fn scan_ms(mut self, ms: u64) -> Self {
        self.scan_ms = ms;
        self
    }

    pub fn reserve(&mut self, additional: usize) {
        self.nodes.reserve(additional);
    }

    /// `name` may be an `Arc<str>` shared with the caller's own index (no copy).
    pub fn add_dir(&mut self, parent: NodeId, name: impl Into<Arc<str>>, modified: u64) -> NodeId {
        self.push(parent, name.into(), 0, 0, modified, true)
    }

    pub fn add_file(
        &mut self,
        parent: NodeId,
        name: impl Into<Arc<str>>,
        size: u64,
        on_disk: u64,
        modified: u64,
    ) -> NodeId {
        self.push(parent, name.into(), size, on_disk, modified, false)
    }

    fn push(
        &mut self,
        parent: NodeId,
        name: Arc<str>,
        size: u64,
        on_disk: u64,
        modified: u64,
        is_dir: bool,
    ) -> NodeId {
        debug_assert!(
            (parent as usize) < self.nodes.len(),
            "parents come before children"
        );
        let id = self.nodes.len() as NodeId;
        self.nodes.push(Node {
            name,
            parent,
            first_child: 0,
            child_count: 0,
            size,
            on_disk,
            modified,
            is_dir,
            files: u64::from(!is_dir),
        });
        self.nodes[parent as usize].child_count += 1;
        id
    }

    /// Aggregates sizes, file counts and newest modification bottom-up, then sorts children.
    pub fn finish(mut self) -> SpaceTree {
        for i in (1..self.nodes.len()).rev() {
            let (size, on_disk, modified, files) = {
                let n = &self.nodes[i];
                (n.size, n.on_disk, n.modified, n.files)
            };
            let p = self.nodes[i].parent as usize;
            let parent = &mut self.nodes[p];
            parent.size = parent.size.saturating_add(size);
            parent.on_disk = parent.on_disk.saturating_add(on_disk);
            parent.files += files;
            if modified > parent.modified {
                parent.modified = modified;
            }
        }
        // Lay the children out in one array: each node's run starts after the previous one's.
        let mut offset = 0u32;
        for n in &mut self.nodes {
            n.first_child = offset;
            offset += n.child_count;
        }
        let mut child_ids = vec![0 as NodeId; offset as usize];
        let mut fill: Vec<u32> = self.nodes.iter().map(|n| n.first_child).collect();
        for (i, n) in self.nodes.iter().enumerate().skip(1) {
            let p = n.parent as usize;
            child_ids[fill[p] as usize] = i as NodeId;
            fill[p] += 1;
        }
        drop(fill);
        let nodes = &self.nodes;
        for n in nodes {
            let start = n.first_child as usize;
            child_ids[start..start + n.child_count as usize]
                .sort_by(|a, b| nodes[*b as usize].size.cmp(&nodes[*a as usize].size));
        }
        SpaceTree {
            child_ids,
            nodes: self.nodes,
            root_path: self.root_path,
            scanned_at: self.scanned_at,
            scan_ms: self.scan_ms,
        }
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Root
    /// ├── Games (dir) ── Steam (dir) ── big.pak 900, small.pak 50 ; Games/readme 10
    /// ├── Photos (dir) ── a.jpg 300 (old)
    /// └── notes.txt 40
    pub fn sample() -> SpaceTree {
        let mut b = SpaceTreeBuilder::new("/r", "R").scanned_at(1_000_000_000);
        let games = b.add_dir(ROOT, "Games", 0);
        let steam = b.add_dir(games, "Steam", 0);
        b.add_file(steam, "big.pak", 900, 4096, 999_000_000);
        b.add_file(steam, "small.pak", 50, 4096, 999_000_000);
        b.add_file(games, "readme", 10, 4096, 999_000_000);
        let photos = b.add_dir(ROOT, "Photos", 0);
        b.add_file(photos, "a.jpg", 300, 300, 100_000_000);
        b.add_file(ROOT, "notes.txt", 40, 4096, 999_900_000);
        b.finish()
    }

    #[test]
    fn aggregates_and_sorts() {
        let t = sample();
        assert_eq!(t.root().size, 1300);
        assert_eq!(t.root().files, 5);
        assert_eq!(t.root().on_disk, 4 * 4096 + 300);
        let names: Vec<&str> = t.children(ROOT).iter().map(|c| &*t.node(*c).name).collect();
        assert_eq!(names, ["Games", "Photos", "notes.txt"]);
        let photos = t.find_rel("Photos").unwrap();
        assert_eq!(t.node(photos).modified, 100_000_000);
        let on_disk = t.sorted_children(ROOT, SizeMode::OnDisk);
        assert_eq!(&*t.node(on_disk[0]).name, "Games");
        assert_eq!(&*t.node(on_disk[1]).name, "notes.txt");
    }

    #[test]
    fn paths_round_trip() {
        let t = sample();
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        assert_eq!(t.rel_path(big), "Games/Steam/big.pak");
        assert_eq!(t.depth(big), 3);
        assert_eq!(t.find_path(&t.path(big)), Some(big));
        assert!(t.is_ancestor_or_self(t.find_rel("Games").unwrap(), big));
        assert_eq!(t.files_under(t.find_rel("Games").unwrap()).len(), 3);
    }

    #[test]
    fn removing_updates_totals_order_and_lookups() {
        let mut t = sample();
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        let games = t.find_rel("Games").unwrap();
        assert!(t.remove(big));
        assert!(!t.remove(big), "already gone");
        assert!(!t.contains(big));
        assert_eq!(t.find_rel("Games/Steam/big.pak"), None);
        assert_eq!(t.root().size, 400);
        assert_eq!(t.root().files, 4);
        assert_eq!(t.node(games).size, 60);
        assert_eq!(t.root().on_disk, 3 * 4096 + 300);
        // Games (60) now weighs less than Photos (300) and notes.txt: siblings re-sorted.
        let names: Vec<&str> = t.children(ROOT).iter().map(|c| &*t.node(*c).name).collect();
        assert_eq!(names, ["Photos", "Games", "notes.txt"]);
        // Removing a folder drops everything inside it.
        let photos_path = t.path(t.find_rel("Photos").unwrap());
        assert!(t.remove_path(&photos_path));
        assert_eq!(t.root().size, 100);
        assert!(!t.remove(ROOT));
    }

    #[test]
    fn nodes_stay_compact() {
        // 64 bytes per file or folder plus one u32 per child; names are shared, not copied.
        assert!(
            std::mem::size_of::<Node>() <= 64,
            "{}",
            std::mem::size_of::<Node>()
        );
    }

    #[test]
    fn names_can_be_shared_with_the_host() {
        let shared: Arc<str> = Arc::from("movie.mkv");
        let mut b = SpaceTreeBuilder::new("/r", "R");
        b.add_file(ROOT, Arc::clone(&shared), 10, 10, 0);
        let t = b.finish();
        let id = t.children(ROOT)[0];
        assert!(Arc::ptr_eq(&t.node(id).name, &shared));
    }
}
