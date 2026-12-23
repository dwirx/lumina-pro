//! egui Space explorer: Map / Rings / Bands, colour modes, legend, search, clean-up ideas and a
//! tree that follows the map. Self-contained so Lumina Pro (and the demo) just call
//! [`SpaceExplorer::set_tree`] and [`SpaceExplorer::show`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, ColorImage, Context, CursorIcon, FontId, Id, Layout, Pos2,
    Rect as ERect, RichText, Rounding, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions,
    Ui, UiBuilder, Vec2,
};

use crate::color::{self, Change, Rgb};
use crate::cushion::{self, CushionStyle, Paint};
use crate::filter::{self, Selection};
use crate::format;
use crate::geom::Rect;
use crate::ideas::{self, IdeaKind};
use crate::map::{self, MapLayout, MapOptions, TileKind};
use crate::rings::{self, Segment};
use crate::snapshot::{self, Diff};
use crate::tree::{NodeId, SizeMode, SpaceTree, NO_PARENT, ROOT};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewKind {
    Map,
    Rings,
    Bands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorMode {
    Folder,
    Age,
    Change,
}

impl ColorMode {
    pub fn label(self) -> &'static str {
        match self {
            ColorMode::Folder => "By folder",
            ColorMode::Age => "By age",
            ColorMode::Change => "Change over time",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerAction {
    /// Open a file or folder with the system handler.
    Open(PathBuf),
    /// Show a file or folder in the file manager.
    Reveal(PathBuf),
    /// The items marked for a batch action changed (the host mirrors them in its own selection).
    Checked(Vec<PathBuf>),
    /// Send these to the Recycle Bin. The host asks for confirmation first, then calls
    /// [`SpaceExplorer::remove_paths`] with what was really moved.
    Recycle(Vec<PathBuf>),
    /// Confirm the likely duplicates by a full hash with the host's own finder.
    VerifyDuplicates { min_bytes: u64 },
    /// View, colour, displayed size or the tree panel changed: persist [`SpaceExplorer::settings`].
    SettingsChanged,
}

/// Colours of the explorer's own chrome (the map colours themselves are fixed). Hosts pass their
/// theme so the panels match the rest of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub panel_bg: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub active_bg: Color32,
    pub hover_bg: Color32,
    /// Outline and tick of items marked for a batch action.
    pub check: Color32,
    pub danger: Color32,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            panel_bg: Color32::from_rgb(30, 32, 38),
            muted: Color32::from_rgb(150, 154, 162),
            accent: Color32::from_rgb(110, 160, 255),
            active_bg: Color32::from_rgb(52, 64, 92),
            hover_bg: Color32::from_rgb(42, 45, 53),
            check: Color32::from_rgb(255, 184, 77),
            danger: Color32::from_rgb(240, 120, 110),
        }
    }
}

/// Most items "Select all" puts in the selection at once (as diskray).
pub const SELECT_ALL_MAX: usize = 200;

type Checkable = Arc<dyn Fn(&std::path::Path) -> bool + Send + Sync>;

struct IdeaEntry {
    kind: IdeaKind,
    items: usize,
    reclaim: (u64, u64),
    selection: Arc<Selection>,
    to_select: Arc<Vec<NodeId>>,
}

enum Work {
    Ideas {
        gen: u64,
        entries: Vec<IdeaEntry>,
    },
    Snapshots {
        list: Vec<(u64, PathBuf)>,
        baseline: Option<usize>,
        status: String,
    },
    Diff {
        gen: u64,
        res: Result<Arc<Diff>, String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeRowsKey {
    tree_gen: u64,
    root: NodeId,
    mode: SizeMode,
    expanded_gen: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MapKey {
    tree_gen: u64,
    root: NodeId,
    mode: SizeMode,
    w: usize,
    h: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SegKey {
    tree_gen: u64,
    root: NodeId,
    mode: SizeMode,
    levels: u8,
    width_bucket: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TexKey {
    layout_gen: u64,
    color: ColorMode,
    sel_gen: u64,
    diff_gen: u64,
}

pub struct SpaceExplorer {
    tree: Option<Arc<SpaceTree>>,
    pub view: ViewKind,
    pub color: ColorMode,
    pub size_mode: SizeMode,
    pub tree_panel_open: bool,
    /// Persist a snapshot after each scan (needed for Change over time across runs).
    pub persist_snapshots: bool,
    /// Overrides [`snapshot::base_dir`].
    pub snapshot_base: Option<PathBuf>,
    /// Snapshot retention in days (the host's history setting). `None`: the last six days kept.
    pub snapshot_keep_days: Option<u32>,
    /// Duplicates: list same-size files without reading them and let the host confirm them by
    /// hash ([`ExplorerAction::VerifyDuplicates`]) instead of sampling files here.
    pub verify_duplicates_externally: bool,
    pub palette: Palette,

    view_root: NodeId,
    back: Vec<NodeId>,
    forward: Vec<NodeId>,

    query_text: String,
    query_error: Option<String>,
    query_dirty_at: Option<Instant>,
    selection: Option<Arc<Selection>>,
    selection_label: String,
    sel_gen: u64,
    active_idea: Option<IdeaKind>,
    focus_search: bool,

    ideas: Vec<IdeaEntry>,
    ideas_pending: bool,
    ideas_gen: u64,
    snapshots: Vec<(u64, PathBuf)>,
    baseline: Option<usize>,
    snapshot_status: String,
    diff: Option<Arc<Diff>>,
    diff_pending: bool,
    diff_req_gen: u64,
    diff_gen: u64,
    tx: Option<Sender<Work>>,
    rx: Option<Receiver<Work>>,

    tree_gen: u64,
    map_key: Option<MapKey>,
    map_layout: MapLayout,
    node_rects: HashMap<NodeId, Rect>,
    layout_gen: u64,
    tex_key: Option<TexKey>,
    rgba_buf: Vec<u8>,
    texture: Option<TextureHandle>,
    seg_key: Option<SegKey>,
    segments: Vec<Segment>,
    header_hits: Vec<(ERect, NodeId)>,

    hovered: Option<NodeId>,
    tree_hover: Option<NodeId>,
    selected: Option<NodeId>,
    scroll_to_selected: bool,
    expanded: HashSet<NodeId>,
    expanded_gen: u64,
    tree_rows_key: Option<TreeRowsKey>,
    tree_rows: Vec<(NodeId, u16)>,
    top_hue_map: HashMap<NodeId, u16>,
    context_node: Option<NodeId>,
    last_map: Option<(ERect, f32)>,

    /// Items marked for a batch action (M, Ctrl+click), in marking order.
    checked: Vec<NodeId>,
    checkable: Option<Checkable>,
    actions: Vec<ExplorerAction>,
}

impl Default for SpaceExplorer {
    fn default() -> Self {
        Self::new()
    }
}

const SIDEBAR_W: f32 = 232.0;
const TREE_W: f32 = 300.0;

fn c32(c: Rgb) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

impl SpaceExplorer {
    pub fn new() -> Self {
        Self {
            tree: None,
            view: ViewKind::Map,
            color: ColorMode::Folder,
            size_mode: SizeMode::Logical,
            tree_panel_open: true,
            persist_snapshots: true,
            snapshot_base: None,
            snapshot_keep_days: None,
            verify_duplicates_externally: false,
            palette: Palette::default(),
            view_root: ROOT,
            back: Vec::new(),
            forward: Vec::new(),
            query_text: String::new(),
            query_error: None,
            query_dirty_at: None,
            selection: None,
            selection_label: String::new(),
            sel_gen: 0,
            active_idea: None,
            focus_search: false,
            ideas: Vec::new(),
            ideas_pending: false,
            ideas_gen: 0,
            snapshots: Vec::new(),
            baseline: None,
            snapshot_status: String::new(),
            diff: None,
            diff_pending: false,
            diff_req_gen: 0,
            diff_gen: 0,
            tx: None,
            rx: None,
            tree_gen: 0,
            map_key: None,
            map_layout: MapLayout::default(),
            node_rects: HashMap::new(),
            layout_gen: 0,
            tex_key: None,
            rgba_buf: Vec::new(),
            texture: None,
            seg_key: None,
            segments: Vec::new(),
            header_hits: Vec::new(),
            hovered: None,
            tree_hover: None,
            selected: None,
            scroll_to_selected: false,
            expanded: HashSet::new(),
            expanded_gen: 0,
            tree_rows_key: None,
            tree_rows: Vec::new(),
            top_hue_map: HashMap::new(),
            context_node: None,
            last_map: None,
            checked: Vec::new(),
            checkable: None,
            actions: Vec::new(),
        }
    }

    pub fn tree(&self) -> Option<&Arc<SpaceTree>> {
        self.tree.as_ref()
    }

    pub fn view_root(&self) -> NodeId {
        self.view_root
    }

    pub fn has_tree(&self) -> bool {
        self.tree.is_some()
    }

    /// Ages are measured from the scan time so a map does not drift while it is open.
    fn now(&self) -> u64 {
        self.tree.as_ref().map_or(0, |t| t.scanned_at())
    }

    /// Drops any installed tree (freeing large trees off the UI thread) and resets view state.
    pub fn clear_tree(&mut self) {
        drop_tree_off_thread(self.tree.take());
        self.view_root = ROOT;
        self.back.clear();
        self.forward.clear();
        self.selected = None;
        self.hovered = None;
        self.tree_hover = None;
        self.context_node = None;
        self.scroll_to_selected = false;
        self.expanded.clear();
        self.expanded_gen = self.expanded_gen.wrapping_add(1);
        self.tree_rows_key = None;
        self.tree_rows.clear();
        self.top_hue_map.clear();
        self.clear_selection();
        self.query_text.clear();
        self.query_error = None;
        self.query_dirty_at = None;
        self.ideas.clear();
        self.ideas_pending = false;
        self.ideas_gen = self.ideas_gen.wrapping_add(1);
        self.snapshots.clear();
        self.baseline = None;
        self.snapshot_status.clear();
        self.diff = None;
        self.diff_pending = false;
        self.diff_req_gen = self.diff_req_gen.wrapping_add(1);
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.tx = None;
        self.rx = None;
        self.checked.clear();
        self.tree_gen = self.tree_gen.wrapping_add(1);
        self.map_key = None;
        self.map_layout = MapLayout::default();
        self.node_rects.clear();
        self.seg_key = None;
        self.segments.clear();
        self.tex_key = None;
        self.header_hits.clear();
        self.last_map = None;
    }

    /// Installs a freshly scanned tree: saves its snapshot, loads the comparison baseline and
    /// computes clean-up ideas in the background.
    pub fn set_tree(&mut self, tree: Arc<SpaceTree>, ctx: &Context) {
        let same_root = self
            .tree
            .as_ref()
            .is_some_and(|t| t.root_path() == tree.root_path());
        let keep_path = if same_root {
            self.tree.as_ref().map(|t| t.rel_path(self.view_root))
        } else {
            None
        };
        drop_tree_off_thread(self.tree.take());
        self.view_root = keep_path.and_then(|p| tree.find_rel(&p)).unwrap_or(ROOT);
        self.back.clear();
        self.forward.clear();
        self.selected = None;
        self.hovered = None;
        self.tree_hover = None;
        self.context_node = None;
        self.scroll_to_selected = false;
        self.expanded.clear();
        self.expanded_gen = self.expanded_gen.wrapping_add(1);
        self.tree_rows_key = None;
        self.tree_rows.clear();
        self.top_hue_map.clear();
        self.clear_selection();
        self.query_text.clear();
        self.query_error = None;
        self.query_dirty_at = None;
        self.ideas.clear();
        self.snapshots.clear();
        self.baseline = None;
        self.diff = None;
        self.diff_req_gen = self.diff_req_gen.wrapping_add(1);
        let diff_req_gen = self.diff_req_gen;
        self.diff_gen = self.diff_gen.wrapping_add(1);
        self.tree_gen = self.tree_gen.wrapping_add(1);
        self.map_key = None;
        self.node_rects.clear();
        self.seg_key = None;
        self.tex_key = None;
        self.header_hits.clear();
        self.last_map = None;
        self.tree = Some(Arc::clone(&tree));

        let (tx, rx) = mpsc::channel();
        self.tx = Some(tx.clone());
        self.rx = Some(rx);

        self.checked.clear();
        self.spawn_ideas(Arc::clone(&tree), ctx);

        let base = self.snapshot_base.clone().or_else(snapshot::base_dir);
        let persist = self.persist_snapshots;
        let keep_days = self.snapshot_keep_days;
        self.diff_pending = base.is_some();
        if let Some(base) = base {
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("spacemap-snapshots".into())
                .spawn(move || {
                    let before = snapshot::list(&base, tree.root_path());
                    let baseline = snapshot::pick_baseline(&before, tree.scanned_at());
                    match baseline {
                        Some(i) => {
                            let res = snapshot::load(&before[i].1)
                                .map(|s| Arc::new(Diff::compute(&tree, &s)))
                                .map_err(|e| format!("Could not read the earlier scan: {e}"));
                            let _ = tx.send(Work::Diff {
                                gen: diff_req_gen,
                                res,
                            });
                        }
                        None => {
                            let _ = tx.send(Work::Diff {
                                gen: diff_req_gen,
                                res: Err(String::new()),
                            });
                        }
                    }
                    let status = if persist {
                        match snapshot::save_with(&tree, &base, keep_days) {
                            Ok(_) => "This scan was saved for future comparisons.".to_owned(),
                            Err(e) => format!("Could not save this scan: {e}"),
                        }
                    } else {
                        String::new()
                    };
                    let list: Vec<(u64, PathBuf)> = snapshot::list(&base, tree.root_path())
                        .into_iter()
                        .filter(|(ts, _)| *ts < tree.scanned_at())
                        .collect();
                    let baseline =
                        baseline.and_then(|i| list.iter().position(|(ts, _)| *ts == before[i].0));
                    let _ = tx.send(Work::Snapshots {
                        list,
                        baseline,
                        status,
                    });
                    ctx.request_repaint();
                });
        }
    }

    fn spawn_ideas(&mut self, tree: Arc<SpaceTree>, ctx: &Context) {
        let Some(tx) = self.tx.clone() else { return };
        self.ideas_gen = self.ideas_gen.wrapping_add(1);
        let gen = self.ideas_gen;
        self.ideas_pending = true;
        let external = self.verify_duplicates_externally;
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("spacemap-ideas".into())
            .spawn(move || {
                let hash: &dyn Fn(&std::path::Path, u64) -> Option<[u8; 32]> = if external {
                    &ideas::same_size
                } else {
                    &ideas::sample_hash
                };
                let list = ideas::compute(&tree, SizeMode::Logical, tree.scanned_at(), hash);
                let entries = list
                    .into_iter()
                    .map(|i| IdeaEntry {
                        kind: i.kind,
                        items: i.items(),
                        reclaim: (i.reclaim_logical, i.reclaim_on_disk),
                        to_select: Arc::new(i.to_select),
                        selection: Arc::new(i.selection),
                    })
                    .collect();
                let _ = tx.send(Work::Ideas { gen, entries });
                ctx.request_repaint();
            });
    }

    // ------------------------------------------------------------ host integration

    /// Only paths this accepts can be marked or sent to the Recycle Bin (the host's safety rules).
    pub fn set_checkable(&mut self, f: impl Fn(&std::path::Path) -> bool + Send + Sync + 'static) {
        self.checked.clear();
        self.checkable = Some(Arc::new(f));
    }

    fn can_check(&self, tree: &SpaceTree, id: NodeId) -> bool {
        id != ROOT && self.checkable.as_ref().is_none_or(|f| f(&tree.path(id)))
    }

    /// Folder shown in the views.
    pub fn view_root_path(&self) -> Option<PathBuf> {
        self.tree.as_ref().map(|t| t.path(self.view_root))
    }

    /// Item last clicked (focused), if any.
    pub fn focused_path(&self) -> Option<PathBuf> {
        let (t, id) = (self.tree.as_ref()?, self.selected?);
        Some(t.path(id))
    }

    pub fn checked_count(&self) -> usize {
        self.checked.len()
    }

    pub fn checked_paths(&self) -> Vec<PathBuf> {
        self.tree
            .as_ref()
            .map(|t| self.checked.iter().map(|id| t.path(*id)).collect())
            .unwrap_or_default()
    }

    /// Mirrors the host's selection (no [`ExplorerAction::Checked`] is sent back).
    pub fn set_checked_paths(&mut self, paths: &[PathBuf]) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        self.checked = paths.iter().filter_map(|p| tree.find_path(p)).collect();
        self.checked.dedup();
    }

    fn checked_changed(&mut self) {
        let paths = self.checked_paths();
        self.actions.push(ExplorerAction::Checked(paths));
    }

    /// Marks or unmarks one item (M, Ctrl+click, Shift+click).
    pub fn toggle_checked(&mut self, id: NodeId) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if let Some(i) = self.checked.iter().position(|c| *c == id) {
            self.checked.remove(i);
        } else if self.can_check(&tree, id) {
            self.checked.push(id);
        } else {
            return;
        }
        self.checked_changed();
    }

    pub fn clear_checked(&mut self) {
        if !self.checked.is_empty() {
            self.checked.clear();
            self.checked_changed();
        }
    }

    /// "Select all": marks what the filter or the clean-up idea lights up, at most
    /// [`SELECT_ALL_MAX`] items; for duplicates only the extra copies. Returns how many were added.
    pub fn check_all_matches(&mut self) -> usize {
        let Some(tree) = self.tree.clone() else {
            return 0;
        };
        let from_idea = self
            .active_idea
            .and_then(|k| self.ideas.iter().find(|i| i.kind == k))
            .map(|i| Arc::clone(&i.to_select));
        let candidates: Vec<NodeId> = match (from_idea, &self.selection) {
            (Some(list), _) => list.to_vec(),
            (None, Some(sel)) => sel.items.clone(),
            (None, None) => return 0,
        };
        let mut added = 0;
        for id in candidates {
            if self.checked.len() >= SELECT_ALL_MAX {
                break;
            }
            if !self.checked.contains(&id) && self.can_check(&tree, id) {
                self.checked.push(id);
                added += 1;
            }
        }
        if added > 0 {
            self.checked_changed();
        }
        added
    }

    /// Bytes of the marked items (an item inside a marked folder is not counted twice).
    pub fn checked_bytes(&self) -> u64 {
        let Some(tree) = &self.tree else { return 0 };
        self.checked
            .iter()
            .filter(|id| {
                !tree
                    .ancestors(**id)
                    .skip(1)
                    .any(|a| self.checked.contains(&a))
            })
            .map(|id| tree.node(*id).bytes(self.size_mode))
            .sum()
    }

    fn request_recycle(&mut self, ids: Vec<NodeId>) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let paths: Vec<PathBuf> = ids
            .into_iter()
            .filter(|id| self.can_check(&tree, *id))
            .map(|id| tree.path(id))
            .collect();
        if !paths.is_empty() {
            self.actions.push(ExplorerAction::Recycle(paths));
        }
    }

    /// Takes deleted or moved items out of the map without a rescan. Returns how many were found.
    pub fn remove_paths(&mut self, paths: &[PathBuf], ctx: &Context) -> usize {
        let Some(arc) = self.tree.as_mut() else {
            return 0;
        };
        let t = Arc::make_mut(arc);
        let n = paths.iter().filter(|p| t.remove_path(p)).count();
        if n == 0 {
            return 0;
        }
        let tree = Arc::clone(arc);
        while !tree.contains(self.view_root) {
            self.view_root = tree.node(self.view_root).parent;
        }
        self.back.retain(|id| tree.contains(*id));
        self.forward.retain(|id| tree.contains(*id));
        self.checked.retain(|id| tree.contains(*id));
        self.expanded.retain(|id| tree.contains(*id));
        self.expanded_gen = self.expanded_gen.wrapping_add(1);
        self.tree_rows_key = None;
        if self.selected.is_some_and(|id| !tree.contains(id)) {
            self.selected = None;
        }
        self.hovered = None;
        self.tree_hover = None;
        self.context_node = None;
        self.query_dirty_at = None;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        self.map_key = None;
        self.seg_key = None;
        self.tex_key = None;
        if self.active_idea.is_some() {
            self.clear_selection();
            self.query_text.clear();
            self.query_error = None;
        } else if !self.query_text.trim().is_empty() {
            self.apply_query();
        }
        self.spawn_ideas(tree, ctx);
        n
    }

    /// View settings as a short text the host stores with its own preferences.
    pub fn settings(&self) -> String {
        let view = match self.view {
            ViewKind::Map => "map",
            ViewKind::Rings => "rings",
            ViewKind::Bands => "bands",
        };
        let color = match self.color {
            ColorMode::Folder => "folder",
            ColorMode::Age => "age",
            ColorMode::Change => "change",
        };
        let size = match self.size_mode {
            SizeMode::Logical => "file",
            SizeMode::OnDisk => "disk",
        };
        format!(
            "view={view};color={color};size={size};tree={}",
            u8::from(self.tree_panel_open)
        )
    }

    /// Restores [`Self::settings`]; unknown or damaged parts are ignored.
    pub fn apply_settings(&mut self, text: &str) {
        for part in text.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            match (k.trim(), v.trim()) {
                ("view", "map") => self.view = ViewKind::Map,
                ("view", "rings") => self.view = ViewKind::Rings,
                ("view", "bands") => self.view = ViewKind::Bands,
                ("color", "folder") => self.color = ColorMode::Folder,
                ("color", "age") => self.color = ColorMode::Age,
                ("color", "change") => self.color = ColorMode::Change,
                ("size", "file") => self.size_mode = SizeMode::Logical,
                ("size", "disk") => self.size_mode = SizeMode::OnDisk,
                ("tree", "0") => self.tree_panel_open = false,
                ("tree", "1") => self.tree_panel_open = true,
                _ => {}
            }
        }
        self.on_size_mode_changed();
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        while let Ok(w) = rx.try_recv() {
            match w {
                Work::Ideas { gen, entries } => {
                    if gen == self.ideas_gen {
                        self.ideas = entries;
                        self.ideas_pending = false;
                    }
                }
                Work::Snapshots {
                    list,
                    baseline,
                    status,
                } => {
                    self.snapshots = list;
                    self.baseline = baseline;
                    self.snapshot_status = status;
                }
                Work::Diff { gen, res } => {
                    if gen == self.diff_req_gen {
                        self.diff_pending = false;
                        match res {
                            Ok(d) => self.diff = Some(d),
                            Err(e) => {
                                self.diff = None;
                                if !e.is_empty() {
                                    self.snapshot_status = e;
                                }
                            }
                        }
                        self.diff_gen = self.diff_gen.wrapping_add(1);
                    }
                }
            }
        }
    }

    fn load_baseline(&mut self, index: usize, ctx: &Context) {
        let (Some(tree), Some(tx), Some((_, path))) = (
            self.tree.clone(),
            self.tx.clone(),
            self.snapshots.get(index).cloned(),
        ) else {
            return;
        };
        self.baseline = Some(index);
        self.diff_req_gen = self.diff_req_gen.wrapping_add(1);
        let gen = self.diff_req_gen;
        self.diff_pending = true;
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("spacemap-diff".into())
            .spawn(move || {
                let res = snapshot::load(&path)
                    .map(|s| Arc::new(Diff::compute(&tree, &s)))
                    .map_err(|e| format!("Could not read the earlier scan: {e}"));
                let _ = tx.send(Work::Diff { gen, res });
                ctx.request_repaint();
            });
    }

    // ------------------------------------------------------------ navigation & selection

    /// Zooms the explorer to `path` (or its parent folder when `path` is a file).
    /// Returns `true` when `path` exists in the current tree.
    pub fn navigate_path(&mut self, path: &std::path::Path) -> bool {
        let Some(tree) = self.tree.clone() else {
            return false;
        };
        let Some(id) = tree.find_path(path) else {
            return false;
        };
        if !tree.contains(id) {
            return false;
        }
        let target = if tree.node(id).is_dir {
            id
        } else {
            let p = tree.node(id).parent;
            if p == NO_PARENT { ROOT } else { p }
        };
        self.navigate(target);
        true
    }

    /// Selects `path`, expands its ancestors, zooms out if it lies outside the current view root,
    /// and scrolls the tree panel to it. Returns `true` when `path` exists in the current tree.
    pub fn focus_path(&mut self, path: &std::path::Path) -> bool {
        let Some(tree) = self.tree.clone() else {
            return false;
        };
        let Some(id) = tree.find_path(path) else {
            return false;
        };
        if !tree.contains(id) {
            return false;
        }
        if !tree.is_ancestor_or_self(self.view_root, id) {
            let common = tree
                .ancestors(id)
                .find(|a| tree.is_ancestor_or_self(*a, self.view_root))
                .unwrap_or(ROOT);
            self.navigate(common);
        }
        self.select_node(id);
        true
    }

    pub fn navigate(&mut self, id: NodeId) {
        let Some(tree) = &self.tree else { return };
        let target = if tree.node(id).is_dir {
            id
        } else {
            tree.node(id).parent
        };
        if target == NO_PARENT || target == self.view_root {
            return;
        }
        self.back.push(self.view_root);
        self.forward.clear();
        self.view_root = target;
    }

    pub fn go_up(&mut self) {
        if let Some(tree) = &self.tree {
            let p = tree.node(self.view_root).parent;
            if p != NO_PARENT {
                self.navigate(p);
            }
        }
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.back.pop() {
            self.forward.push(self.view_root);
            self.view_root = prev;
        }
    }

    fn go_forward(&mut self) {
        if let Some(next) = self.forward.pop() {
            self.back.push(self.view_root);
            self.view_root = next;
        }
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_label.clear();
        self.active_idea = None;
        self.sel_gen += 1;
    }

    /// Sets the search text (as if typed) and applies it now.
    pub fn set_query(&mut self, text: &str) {
        self.query_text = text.to_owned();
        self.active_idea = None;
        self.apply_query();
    }

    fn apply_query(&mut self) {
        self.query_dirty_at = None;
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if self.query_text.trim().is_empty() {
            self.query_error = None;
            if self.active_idea.is_none() {
                self.clear_selection();
            }
            return;
        }
        match filter::parse(&self.query_text) {
            Ok(q) => {
                self.query_error = None;
                let sel = filter::select(&tree, &q, self.size_mode, tree.scanned_at());
                self.selection = Some(Arc::new(sel));
                self.selection_label = self.query_text.clone();
                self.sel_gen += 1;
            }
            Err(e) => self.query_error = Some(e.0),
        }
    }

    /// Lights up a clean-up idea (click again to turn it off).
    pub fn toggle_idea(&mut self, kind: IdeaKind) {
        if self.active_idea == Some(kind) {
            self.clear_selection();
            self.query_text.clear();
            return;
        }
        let Some(entry) = self.ideas.iter().find(|i| i.kind == kind) else {
            return;
        };
        let sel = Arc::clone(&entry.selection);
        self.query_text = kind.query().unwrap_or_default().to_owned();
        self.query_error = None;
        self.selection = Some(sel);
        self.selection_label = kind.title().to_owned();
        self.active_idea = Some(kind);
        self.sel_gen += 1;
    }

    pub fn ideas_ready(&self) -> bool {
        !self.ideas_pending
    }

    pub fn diff_ready(&self) -> bool {
        !self.diff_pending
    }

    /// Simulates the pointer hovering a node (used by the demo's screenshot script).
    pub fn set_hovered(&mut self, id: Option<NodeId>) {
        self.tree_hover = id;
    }

    fn select_node(&mut self, id: NodeId) {
        self.selected = Some(id);
        if let Some(tree) = &self.tree {
            let mut changed = false;
            for a in tree.ancestors(id).skip(1) {
                if self.expanded.insert(a) {
                    changed = true;
                }
            }
            if changed {
                self.expanded_gen = self.expanded_gen.wrapping_add(1);
            }
        }
        self.scroll_to_selected = true;
    }

    // ------------------------------------------------------------ colours

    fn node_rgb(&self, tree: &SpaceTree, id: NodeId, hue: u16) -> Rgb {
        match self.color {
            ColorMode::Folder => color::folder_hue(hue),
            ColorMode::Age => {
                let m = tree.node(id).modified;
                if m == 0 {
                    color::AGE_GREY
                } else {
                    color::age_color(self.now().saturating_sub(m))
                }
            }
            ColorMode::Change => match &self.diff {
                Some(d) => {
                    let (k, r, _) = d.change(tree, id, self.size_mode);
                    color::change_color(k, r)
                }
                None => color::CHANGE_SAME,
            },
        }
    }

    fn faded(&self, id: NodeId) -> bool {
        self.selection.as_ref().is_some_and(|s| !s.is_lit(id))
    }

    // ------------------------------------------------------------ main entry

    /// Draws the explorer. Returns what the host should do (open, recycle, persist settings…).
    pub fn show(&mut self, ui: &mut Ui) -> Vec<ExplorerAction> {
        self.poll();
        let chrome = ChromeColors::from(ui, &self.palette);
        let Some(tree) = self.tree.clone() else {
            let avail = ui.available_rect_before_wrap();
            ui.painter()
                .rect_filled(avail, Rounding::same(6.0), self.palette.panel_bg);
            ui.painter()
                .rect_stroke(avail, Rounding::same(6.0), Stroke::new(1.0_f32, chrome.panel_border));
            ui.painter().text(
                avail.center() - Vec2::new(0.0, 9.0),
                Align2::CENTER_CENTER,
                "No scan loaded",
                FontId::proportional(14.0),
                chrome.text_primary,
            );
            ui.painter().text(
                avail.center() + Vec2::new(0.0, 11.0),
                Align2::CENTER_CENTER,
                "Scan a drive or folder to explore its space.",
                FontId::proportional(12.0),
                self.palette.muted,
            );
            ui.allocate_rect(avail, Sense::hover());
            return std::mem::take(&mut self.actions);
        };
        let settings_before = self.settings();
        if let Some(t) = self.query_dirty_at {
            let debounce = Duration::from_millis(220);
            if t.elapsed() >= debounce {
                self.apply_query();
            } else {
                ui.ctx()
                    .request_repaint_after(debounce.saturating_sub(t.elapsed()));
            }
        }
        if self.ideas_pending || self.diff_pending {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        self.keyboard(ui);

        let mut action = None;
        self.top_bar(ui, &tree, &chrome);
        ui.add_space(4.0);
        self.search_row(ui, &tree, &chrome);
        ui.add_space(5.0);

        let avail = ui.available_rect_before_wrap();
        let layout = compute_body_layout(avail, self.tree_panel_open);

        if layout.show_left && layout.left.width() > 20.0 && layout.left.height() > 20.0 {
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-sidebar")
                    .max_rect(layout.left)
                    .layout(Layout::top_down(Align::Min)),
            );
            self.sidebar(&mut child, &tree, &chrome);
        }

        if layout.center.width() > 24.0 && layout.center.height() > 24.0 {
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-center")
                    .max_rect(layout.center)
                    .layout(Layout::top_down(Align::Min)),
            );
            let a = match self.view {
                ViewKind::Map => self.draw_map(&mut child, &tree, layout.center),
                ViewKind::Rings => self.draw_rings(&mut child, &tree, layout.center, &chrome),
                ViewKind::Bands => self.draw_bands(&mut child, &tree, layout.center),
            };
            if a.is_some() {
                action = a;
            }
            self.legend(&mut child, &tree, layout.center);
            ui.painter().rect_stroke(
                layout.center,
                Rounding::ZERO,
                Stroke::new(1.0_f32, chrome.panel_border),
            );
        }

        if layout.show_right && layout.right.width() >= 20.0 && layout.right.height() > 20.0 {
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-tree")
                    .max_rect(layout.right)
                    .layout(Layout::top_down(Align::Min)),
            );
            if let Some(a) = self.tree_panel(&mut child, &tree, layout.right, &chrome) {
                action = Some(a);
            }
        } else {
            self.tree_hover = None;
            self.scroll_to_selected = false;
        }

        if layout.status.height() > 8.0 && layout.status.width() > 20.0 {
            let mut child = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-status")
                    .max_rect(layout.status)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            self.status_bar(&mut child, &tree);
        }

        ui.allocate_rect(avail, Sense::hover());
        if let Some(a) = action {
            self.actions.push(a);
        }
        if self.settings() != settings_before {
            self.actions.push(ExplorerAction::SettingsChanged);
        }
        std::mem::take(&mut self.actions)
    }

    fn keyboard(&mut self, ui: &mut Ui) {
        let search_id = Id::new("spacemap-search");
        let typing = ui.memory(|m| m.has_focus(search_id)) || ui.ctx().wants_keyboard_input();
        let (find, copy_path, back_key, alt_up, alt_left, alt_right, alt_home, esc) =
            ui.input(|i| {
                (
                    i.modifiers.command && i.key_pressed(egui::Key::F),
                    i.modifiers.command && i.key_pressed(egui::Key::C),
                    !i.modifiers.any() && i.key_pressed(egui::Key::Backspace),
                    i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp),
                    i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft),
                    i.modifiers.alt && i.key_pressed(egui::Key::ArrowRight),
                    i.modifiers.alt && i.key_pressed(egui::Key::Home),
                    i.key_pressed(egui::Key::Escape),
                )
            });
        let (mark, delete, enter, up, down, left, right) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::M) && !i.modifiers.any(),
                i.key_pressed(egui::Key::Delete) && !i.modifiers.ctrl && !i.modifiers.alt,
                i.key_pressed(egui::Key::Enter) && !i.modifiers.any(),
                i.key_pressed(egui::Key::ArrowUp) && !i.modifiers.any(),
                i.key_pressed(egui::Key::ArrowDown) && !i.modifiers.any(),
                i.key_pressed(egui::Key::ArrowLeft) && !i.modifiers.any(),
                i.key_pressed(egui::Key::ArrowRight) && !i.modifiers.any(),
            )
        });
        if find {
            self.focus_search = true;
        }
        if typing {
            return;
        }
        if copy_path {
            if let Some(tree) = &self.tree {
                let id = self.selected.unwrap_or(self.view_root);
                if tree.contains(id) {
                    ui.ctx()
                        .copy_text(tree.path(id).to_string_lossy().into_owned());
                }
            }
        }
        if alt_home {
            self.navigate(ROOT);
        }
        if back_key || alt_up {
            self.go_up();
        }
        if alt_left {
            self.go_back();
        }
        if alt_right {
            self.go_forward();
        }
        if esc
            && (self.selection.is_some()
                || self.query_error.is_some()
                || !self.query_text.is_empty())
        {
            self.clear_selection();
            self.query_text.clear();
            self.query_error = None;
            self.query_dirty_at = None;
        }
        if mark {
            if let Some(id) = self.selected {
                self.toggle_checked(id);
            }
        }
        if delete {
            // Del acts on the whole selection when the focused item is part of it (or none is).
            let ids = match self.selected {
                Some(id) if !self.checked.contains(&id) => vec![id],
                _ => self.checked.clone(),
            };
            self.request_recycle(ids);
        }
        if enter {
            if let Some(id) = self.selected {
                if self.tree.as_ref().is_some_and(|t| t.node(id).is_dir) {
                    self.navigate(id);
                }
            }
        }
        if up || down {
            if let Some(tree) = self.tree.clone() {
                self.ensure_tree_rows(&tree);
                if !self.tree_rows.is_empty() {
                    let cur = self
                        .selected
                        .and_then(|s| self.tree_rows.iter().position(|(id, _)| *id == s));
                    let next = match (cur, down) {
                        (Some(i), true) => (i + 1).min(self.tree_rows.len() - 1),
                        (Some(i), false) => i.saturating_sub(1),
                        (None, true) => 0,
                        (None, false) => self.tree_rows.len() - 1,
                    };
                    self.selected = Some(self.tree_rows[next].0);
                    self.scroll_to_selected = true;
                }
            }
        }
        if right {
            if let (Some(tree), Some(id)) = (self.tree.clone(), self.selected) {
                if tree.contains(id) && tree.node(id).is_dir {
                    if self.expanded.insert(id) {
                        self.expanded_gen = self.expanded_gen.wrapping_add(1);
                    } else {
                        self.navigate(id);
                    }
                }
            }
        }
        if left {
            if let (Some(tree), Some(id)) = (self.tree.clone(), self.selected) {
                if tree.contains(id) {
                    if tree.node(id).is_dir && self.expanded.remove(&id) {
                        self.expanded_gen = self.expanded_gen.wrapping_add(1);
                    } else {
                        let parent = tree.node(id).parent;
                        if parent != NO_PARENT && parent != self.view_root {
                            self.selected = Some(parent);
                            self.scroll_to_selected = true;
                        } else {
                            self.go_up();
                        }
                    }
                }
            } else {
                self.go_up();
            }
        }
    }

    // ------------------------------------------------------------ bars

    fn top_bar(&mut self, ui: &mut Ui, tree: &SpaceTree, chrome: &ChromeColors) {
        let avail_w = ui.available_width();
        let compact = avail_w < 680.0;
        if !compact {
            let row_h = 26.0;
            let (row_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            let nav_w = 80.0;
            let right_w = 328.0_f32.min((avail_w - nav_w - 60.0).max(200.0));
            let nav_rect = ERect::from_min_size(row_rect.min, Vec2::new(nav_w, row_h));
            let right_rect = ERect::from_min_max(
                Pos2::new(row_rect.max.x - right_w, row_rect.min.y),
                row_rect.max,
            );
            let crumb_rect = ERect::from_min_max(
                Pos2::new(nav_rect.max.x + 6.0, row_rect.min.y),
                Pos2::new((right_rect.min.x - 8.0).max(nav_rect.max.x + 6.0), row_rect.max.y),
            );

            let mut nav_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-nav")
                    .max_rect(nav_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            self.draw_nav_buttons(&mut nav_ui, tree, chrome);

            if crumb_rect.width() > 24.0 {
                let mut crumb_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("spacemap-crumbs")
                        .max_rect(crumb_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                crumb_ui.set_clip_rect(crumb_rect);
                self.draw_breadcrumbs(&mut crumb_ui, tree, crumb_rect.width(), chrome);
            }

            let mut right_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-view-controls")
                    .max_rect(right_rect)
                    .layout(Layout::right_to_left(Align::Center)),
            );
            self.draw_right_controls(&mut right_ui, chrome);
        } else {
            let row_h = 26.0;
            let (row1, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            let nav_w = 80.0;
            let nav_rect = ERect::from_min_size(row1.min, Vec2::new(nav_w, row_h));
            let crumb_rect = ERect::from_min_max(
                Pos2::new(nav_rect.max.x + 6.0, row1.min.y),
                row1.max,
            );
            let mut nav_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-nav")
                    .max_rect(nav_rect)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            self.draw_nav_buttons(&mut nav_ui, tree, chrome);

            if crumb_rect.width() > 24.0 {
                let mut crumb_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("spacemap-crumbs")
                        .max_rect(crumb_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                crumb_ui.set_clip_rect(crumb_rect);
                self.draw_breadcrumbs(&mut crumb_ui, tree, crumb_rect.width(), chrome);
            }

            ui.add_space(3.0);
            let (row2, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
            let mut row2_ui = ui.new_child(
                UiBuilder::new()
                    .id_salt("spacemap-view-controls-compact")
                    .max_rect(row2)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            self.draw_view_switcher(&mut row2_ui, chrome);
            row2_ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.draw_settings_button(ui, chrome);
                ui.add_space(4.0);
                self.draw_color_combo(ui);
            });
        }
    }

    fn draw_nav_buttons(&mut self, ui: &mut Ui, tree: &SpaceTree, chrome: &ChromeColors) {
        ui.spacing_mut().item_spacing.x = 3.0;
        let btn_size = Vec2::new(24.0, 24.0);
        if icon_button(
            ui,
            btn_size,
            !self.back.is_empty(),
            "Back (Alt+Left)",
            &self.palette,
            chrome,
            paint_chevron_left,
        )
        .clicked()
        {
            self.go_back();
        }
        if icon_button(
            ui,
            btn_size,
            !self.forward.is_empty(),
            "Forward (Alt+Right)",
            &self.palette,
            chrome,
            paint_chevron_right,
        )
        .clicked()
        {
            self.go_forward();
        }
        let has_parent = tree.node(self.view_root).parent != NO_PARENT;
        if icon_button(
            ui,
            btn_size,
            has_parent,
            "Up one folder (Backspace)",
            &self.palette,
            chrome,
            paint_arrow_up,
        )
        .clicked()
        {
            self.go_up();
        }
    }

    fn draw_breadcrumbs(
        &mut self,
        ui: &mut Ui,
        tree: &SpaceTree,
        max_w: f32,
        chrome: &ChromeColors,
    ) {
        ui.spacing_mut().item_spacing.x = 3.0;
        let mut chain: Vec<NodeId> = tree.ancestors(self.view_root).collect();
        chain.reverse();
        let font = FontId::proportional(12.5);
        let size_font = FontId::proportional(11.5);
        let size_txt = format::bytes(tree.node(self.view_root).bytes(self.size_mode));
        let size_w = text_width(ui, &size_txt, &size_font) + 12.0;
        let sep_w = text_width(ui, "›", &font) + 6.0;
        let full_path = tree.path(self.view_root).to_string_lossy().into_owned();

        let seg_name = |id: NodeId| -> String {
            if id == ROOT {
                tree.root_path().to_string_lossy().into_owned()
            } else {
                tree.node(id).name.to_string()
            }
        };

        let names: Vec<String> = chain.iter().map(|id| seg_name(*id)).collect();
        let widths: Vec<f32> = names
            .iter()
            .map(|n| text_width(ui, n, &font) + 8.0)
            .collect();
        let all_w: f32 =
            widths.iter().sum::<f32>() + sep_w * chain.len().saturating_sub(1) as f32;

        let show_size = max_w >= size_w + 64.0;
        let budget = if show_size {
            (max_w - size_w - 6.0).max(40.0)
        } else {
            max_w
        };

        // Decide which indices to show: always keep first (root) and last (current); collapse
        // intermediate segments into a clickable "…" menu if the full chain exceeds `budget`.
        let mut hidden: Vec<usize> = Vec::new();
        let mut visible: Vec<usize> = (0..chain.len()).collect();
        if all_w > budget && chain.len() > 2 {
            let ellipsis_w = text_width(ui, "…", &font) + 10.0;
            let mut tail_start = chain.len() - 1;
            let mut used = widths[0] + sep_w + ellipsis_w + sep_w + widths[tail_start];
            while tail_start > 1 {
                let cand = widths[tail_start - 1] + sep_w;
                if used + cand <= budget {
                    used += cand;
                    tail_start -= 1;
                } else {
                    break;
                }
            }
            if tail_start > 1 {
                hidden = (1..tail_start).collect();
                visible = std::iter::once(0)
                    .chain(tail_start..chain.len())
                    .collect();
            }
        }

        let mut nav = None;
        let mut used_x = 0.0_f32;
        for (pos, &idx) in visible.iter().enumerate() {
            if pos > 0 {
                ui.label(RichText::new("›").color(self.palette.muted).font(font.clone()));
                used_x += sep_w;
            }
            if pos == 1 && !hidden.is_empty() {
                let ellipsis_resp = ui.menu_button(
                    RichText::new("…").color(self.palette.muted).font(font.clone()),
                    |ui| {
                        for &h_idx in &hidden {
                            let hid = chain[h_idx];
                            if ui.button(&names[h_idx]).clicked() {
                                nav = Some(hid);
                                ui.close_menu();
                            }
                        }
                    },
                );
                used_x += ellipsis_resp.response.rect.width() + 3.0;
                ui.label(RichText::new("›").color(self.palette.muted).font(font.clone()));
                used_x += sep_w;
            }
            let id = chain[idx];
            let last = idx + 1 == chain.len();
            let remaining = (budget - used_x).max(24.0);
            let seg_budget = if last {
                remaining
            } else {
                // Leave room for trailing segments.
                let tail_min = if visible.len() - pos > 1 { 56.0 } else { 0.0 };
                (remaining - tail_min).max(32.0).min(widths[idx])
            };
            let display = fit_text(ui, &names[idx], &font, (seg_budget - 6.0).max(16.0))
                .unwrap_or_else(|| names[idx].chars().take(4).collect::<String>() + "…");

            if last {
                let lbl = ui.label(
                    RichText::new(&display)
                        .strong()
                        .color(chrome.text_primary)
                        .font(font.clone()),
                );
                used_x += lbl.rect.width() + 3.0;
                lbl.on_hover_text(&full_path);
            } else {
                let text_w = text_width(ui, &display, &font);
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(text_w + 8.0, 22.0), Sense::click());
                if resp.hovered() {
                    ui.painter()
                        .rect_filled(rect, Rounding::same(4.0), self.palette.hover_bg);
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                let col = if resp.hovered() {
                    chrome.text_primary
                } else {
                    self.palette.muted
                };
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    &display,
                    font.clone(),
                    col,
                );
                used_x += rect.width() + 3.0;
                if resp
                    .on_hover_text(tree.path(id).to_string_lossy().into_owned())
                    .clicked()
                {
                    nav = Some(id);
                }
            }
        }
        if show_size {
            ui.add_space(4.0);
            let pill_w = text_width(ui, &size_txt, &size_font) + 12.0;
            let (pill_rect, _) = ui.allocate_exact_size(Vec2::new(pill_w, 20.0), Sense::hover());
            ui.painter()
                .rect_filled(pill_rect, Rounding::same(5.0), chrome.segment_bg);
            ui.painter().rect_stroke(
                pill_rect,
                Rounding::same(5.0),
                Stroke::new(1.0_f32, chrome.panel_border),
            );
            ui.painter().text(
                pill_rect.center(),
                Align2::CENTER_CENTER,
                &size_txt,
                size_font,
                self.palette.muted,
            );
        }
        if let Some(id) = nav {
            self.navigate(id);
        }
    }

    fn draw_right_controls(&mut self, ui: &mut Ui, chrome: &ChromeColors) {
        ui.spacing_mut().item_spacing.x = 6.0;
        self.draw_settings_button(ui, chrome);
        self.draw_color_combo(ui);
        self.draw_view_switcher(ui, chrome);
    }

    fn draw_view_switcher(&mut self, ui: &mut Ui, chrome: &ChromeColors) {
        let items = [
            (ViewKind::Map, "Map", 44.0_f32),
            (ViewKind::Rings, "Rings", 50.0_f32),
            (ViewKind::Bands, "Bands", 52.0_f32),
        ];
        let pad = 2.0;
        let total_w: f32 = items.iter().map(|(_, _, w)| *w).sum::<f32>() + pad * 2.0;
        let (outer, _) = ui.allocate_exact_size(Vec2::new(total_w, 24.0), Sense::hover());
        ui.painter()
            .rect_filled(outer, Rounding::same(6.0), chrome.segment_bg);
        ui.painter().rect_stroke(
            outer,
            Rounding::same(6.0),
            Stroke::new(1.0_f32, chrome.panel_border),
        );
        let font = FontId::proportional(12.0);
        let mut x = outer.min.x + pad;
        for (kind, label, w) in items {
            let seg = ERect::from_min_size(
                Pos2::new(x, outer.min.y + pad),
                Vec2::new(w, outer.height() - pad * 2.0),
            );
            let resp = ui.interact(
                seg,
                ui.id().with(("spacemap-view", kind)),
                Sense::click(),
            );
            let active = self.view == kind;
            if active {
                ui.painter()
                    .rect_filled(seg, Rounding::same(4.0), self.palette.active_bg);
                ui.painter().rect_stroke(
                    seg,
                    Rounding::same(4.0),
                    Stroke::new(1.0_f32, self.palette.accent.gamma_multiply(0.55)),
                );
            } else if resp.hovered() {
                ui.painter()
                    .rect_filled(seg, Rounding::same(4.0), self.palette.hover_bg);
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let fg = if active || resp.hovered() {
                chrome.text_primary
            } else {
                self.palette.muted
            };
            ui.painter()
                .text(seg.center(), Align2::CENTER_CENTER, label, font.clone(), fg);
            if resp.clicked() {
                self.view = kind;
            }
            x += w;
        }
    }

    fn draw_color_combo(&mut self, ui: &mut Ui) {
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 24.0;
            ui.spacing_mut().button_padding.y = 3.0;
            egui::ComboBox::from_id_salt("spacemap-color")
                .width(134.0)
                .selected_text(self.color.label())
                .show_ui(ui, |ui| {
                    for c in [ColorMode::Folder, ColorMode::Age, ColorMode::Change] {
                        ui.selectable_value(&mut self.color, c, c.label());
                    }
                })
                .response
                .on_hover_text("Coloring mode");
        });
    }

    fn draw_settings_button(&mut self, ui: &mut Ui, chrome: &ChromeColors) {
        let popup_id = ui.make_persistent_id("spacemap-settings-popup");
        let resp = icon_button(
            ui,
            Vec2::new(24.0, 24.0),
            true,
            "View options",
            &self.palette,
            chrome,
            paint_sliders,
        );
        if resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
        }
        egui::popup_below_widget(
            ui,
            popup_id,
            &resp,
            egui::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                ui.set_min_width(176.0);
                ui.label(RichText::new("Displayed size").strong());
                let mut changed = ui
                    .radio_value(&mut self.size_mode, SizeMode::Logical, "File size")
                    .changed();
                changed |= ui
                    .radio_value(&mut self.size_mode, SizeMode::OnDisk, "Size on disk")
                    .on_hover_text(
                        "Allocated space: NTFS compression, sparse files and OneDrive online-only files count for what they really take.",
                    )
                    .changed();
                if changed {
                    self.on_size_mode_changed();
                }
                ui.separator();
                ui.checkbox(&mut self.tree_panel_open, "Show tree panel");
            },
        );
    }

    fn on_size_mode_changed(&mut self) {
        self.map_key = None;
        self.seg_key = None;
        if self.active_idea.is_none() && !self.query_text.trim().is_empty() {
            self.apply_query();
        }
        self.sel_gen += 1;
    }

    fn search_row(&mut self, ui: &mut Ui, tree: &SpaceTree, chrome: &ChromeColors) {
        let avail_w = ui.available_width();
        let has_sel = self.selection.is_some();
        let has_text = !self.query_text.is_empty();
        let sel_summary = self.selection.as_ref().map(|sel| {
            let total = tree.root().bytes(self.size_mode).max(1);
            let bytes = sel.bytes(self.size_mode);
            format!(
                "{} items · {} ({:.1}%)",
                format::count(sel.items.len() as u64),
                format::bytes(bytes),
                bytes as f64 * 100.0 / total as f64
            )
        });
        let inline_summary = has_sel && avail_w >= 660.0;
        let summary_w = if inline_summary {
            let txt_w = sel_summary
                .as_deref()
                .map_or(0.0, |s| text_width(ui, s, &FontId::proportional(12.0)));
            // Badge + "Select all" + clear icon + spacing.
            txt_w + 132.0
        } else if has_text || has_sel {
            30.0
        } else {
            0.0
        };

        let mut clear_clicked = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let id = Id::new("spacemap-search");
            let input_w = (avail_w - summary_w - if summary_w > 0.0 { 6.0 } else { 0.0 }).max(140.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.query_text)
                    .id(id)
                    .hint_text("Filter or search: steam, *.mp4|*.mkv, >1GB, >2y… (Ctrl+F)")
                    .desired_width(input_w),
            );
            if self.focus_search {
                resp.request_focus();
                self.focus_search = false;
            }
            if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                clear_clicked = true;
                resp.surrender_focus();
            }
            if resp.changed() {
                self.active_idea = None;
                self.query_dirty_at = Some(Instant::now());
                // Schedule the debounce wake-up immediately so reactive eframe does not sleep.
                ui.ctx().request_repaint_after(Duration::from_millis(230));
            }
            if (resp.has_focus() || resp.lost_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
            {
                self.apply_query();
            }

            if inline_summary {
                if let Some(summary) = &sel_summary {
                    ui.label(RichText::new(summary).strong().color(chrome.text_primary));
                }
                if ui
                    .button("Select all")
                    .on_hover_text(
                        "Add the matches to the selection (200 at most; for duplicates, the extra copies only)",
                    )
                    .clicked()
                {
                    self.check_all_matches();
                }
                if icon_button(
                    ui,
                    Vec2::new(22.0, 22.0),
                    true,
                    "Clear filter (Esc)",
                    &self.palette,
                    chrome,
                    paint_close,
                )
                .clicked()
                {
                    clear_clicked = true;
                }
            } else if (has_text || has_sel)
                && icon_button(
                    ui,
                    Vec2::new(22.0, 22.0),
                    true,
                    "Clear filter (Esc)",
                    &self.palette,
                    chrome,
                    paint_close,
                )
                .clicked()
            {
                clear_clicked = true;
            }
        });

        if !inline_summary {
            if let Some(summary) = &sel_summary {
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new(summary).strong().color(chrome.text_primary));
                    if ui
                        .button("Select all")
                        .on_hover_text(
                            "Add the matches to the selection (200 at most; for duplicates, the extra copies only)",
                        )
                        .clicked()
                    {
                        self.check_all_matches();
                    }
                    if ui.button("Clear").on_hover_text("Clear filter (Esc)").clicked() {
                        clear_clicked = true;
                    }
                });
            }
        }

        if clear_clicked {
            self.clear_selection();
            self.query_text.clear();
            self.query_error = None;
            self.query_dirty_at = None;
        }

        if let Some(err) = &self.query_error {
            ui.add_space(2.0);
            ui.label(RichText::new(err).color(self.palette.danger).small());
        }
    }

    fn status_bar(&mut self, ui: &mut Ui, tree: &SpaceTree) {
        let root = tree.root();
        let other = match self.size_mode {
            SizeMode::Logical => format!("on disk {}", format::bytes(root.on_disk)),
            SizeMode::OnDisk => format!("file size {}", format::bytes(root.size)),
        };
        let dirs = tree.live_dir_count();
        let full = format!(
            "{} files · {} ({other}) · {} folders scanned in {:.1} s · showing {}",
            format::count(root.files),
            format::bytes(root.bytes(self.size_mode)),
            format::count(dirs),
            tree.scan_ms() as f64 / 1000.0,
            self.size_mode.label().to_lowercase()
        );
        let font = FontId::proportional(11.0);
        let hint = "Ctrl+F Search · M Mark · Del Recycle";
        let hint_w = text_width(ui, hint, &font) + 16.0;
        let full_w = text_width(ui, &full, &font);
        let avail_w = ui.available_width();
        let show_hint = avail_w > full_w + hint_w + 16.0;
        let left_w = if show_hint {
            avail_w - hint_w
        } else {
            avail_w
        };
        let shown = fit_text(ui, &full, &font, left_w).unwrap_or_default();
        let truncated = shown != full;
        let resp = ui.label(
            RichText::new(shown)
                .color(self.palette.muted)
                .font(font.clone()),
        );
        if truncated {
            resp.on_hover_text(full);
        }
        if show_hint {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(hint).color(self.palette.muted).font(font));
            });
        }
    }

    // ------------------------------------------------------------ sidebar

    fn sidebar(&mut self, ui: &mut Ui, tree: &SpaceTree, chrome: &ChromeColors) {
        let rect = ui.max_rect();
        ui.painter()
            .rect_filled(rect, Rounding::same(6.0), self.palette.panel_bg);
        ui.painter()
            .rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, chrome.panel_border));
        let inner = safe_shrink(rect, 8.0);
        if inner.width() < 20.0 || inner.height() < 20.0 {
            return;
        }
        let mut ui = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut ui;
        ui.set_clip_rect(inner);
        ScrollArea::vertical()
            .id_salt("spacemap-sidebar-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                // Leave small right gutter so floating scrollbars never cover right-aligned sizes.
                let row_w = (ui.available_width() - 4.0).max(60.0);

                if !self.checked.is_empty() {
                    egui::Frame::none()
                        .fill(self.palette.check.gamma_multiply(0.10))
                        .stroke(Stroke::new(1.0_f32, self.palette.check.gamma_multiply(0.40)))
                        .rounding(Rounding::same(5.0))
                        .inner_margin(egui::Margin::same(7.0))
                        .show(ui, |ui| {
                            ui.set_width((row_w - 14.0).max(40.0));
                            ui.label(
                                RichText::new("Selection")
                                    .strong()
                                    .color(chrome.text_primary),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{} items · {}",
                                    format::count(self.checked.len() as u64),
                                    format::bytes(self.checked_bytes())
                                ))
                                .color(self.palette.check)
                                .small(),
                            );
                            ui.add_space(2.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .button(
                                        RichText::new("Recycle Bin…")
                                            .color(self.palette.danger),
                                    )
                                    .on_hover_text("Del · asks for confirmation first")
                                    .clicked()
                                {
                                    self.request_recycle(self.checked.clone());
                                }
                                if ui.button("Clear").clicked() {
                                    self.clear_checked();
                                }
                            });
                        });
                    ui.add_space(6.0);
                }

                ui.label(
                    RichText::new("Clean-up ideas")
                        .strong()
                        .color(chrome.text_primary),
                );
                if self.ideas_pending {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(
                            RichText::new("Looking for ideas…")
                                .color(self.palette.muted)
                                .small(),
                        );
                    });
                }
                let mut toggle = None;
                for idea in &self.ideas {
                    if idea.items == 0 {
                        continue;
                    }
                    let bytes = match self.size_mode {
                        SizeMode::Logical => idea.reclaim.0,
                        SizeMode::OnDisk => idea.reclaim.1,
                    };
                    let active = self.active_idea == Some(idea.kind);
                    let (r, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, 38.0), Sense::click());
                    let bg = if active {
                        self.palette.active_bg
                    } else if resp.hovered() {
                        self.palette.hover_bg
                    } else {
                        Color32::TRANSPARENT
                    };
                    let p = ui.painter_at(r);
                    p.rect_filled(r, Rounding::same(5.0), bg);
                    if active {
                        p.rect_stroke(
                            r,
                            Rounding::same(5.0),
                            Stroke::new(1.0_f32, self.palette.accent.gamma_multiply(0.5)),
                        );
                        let accent_bar = ERect::from_min_size(
                            Pos2::new(r.min.x + 1.0, r.min.y + 5.0),
                            Vec2::new(2.5, (r.height() - 10.0).max(2.0)),
                        );
                        p.rect_filled(accent_bar, Rounding::same(1.25), self.palette.accent);
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let size_txt = format::bytes(bytes);
                    let font = FontId::proportional(12.5);
                    let title_text = if idea.kind == IdeaKind::Duplicates
                        && self.verify_duplicates_externally
                    {
                        "Likely duplicates"
                    } else {
                        idea.kind.title()
                    };
                    let left_pad = if active { 9.0 } else { 7.0 };
                    let size_w = text_width(ui, &size_txt, &font);
                    let title_max = (r.width() - size_w - left_pad - 14.0).max(16.0);
                    let title = fit_text(ui, title_text, &font, title_max).unwrap_or_default();
                    let truncated = title != title_text;
                    p.text(
                        r.left_top() + Vec2::new(left_pad, 5.0),
                        Align2::LEFT_TOP,
                        title,
                        font.clone(),
                        chrome.text_primary,
                    );
                    p.text(
                        r.right_top() + Vec2::new(-7.0, 5.0),
                        Align2::RIGHT_TOP,
                        &size_txt,
                        font,
                        if active {
                            self.palette.accent
                        } else {
                            chrome.text_primary
                        },
                    );
                    p.text(
                        r.left_top() + Vec2::new(left_pad, 21.0),
                        Align2::LEFT_TOP,
                        format!("{} items", format::count(idea.items as u64)),
                        FontId::proportional(11.0),
                        self.palette.muted,
                    );
                    let tip = match idea.kind {
                        IdeaKind::Duplicates if self.verify_duplicates_externally => {
                            "Big files of exactly the same size: likely copies. Verify by hash confirms them."
                        }
                        IdeaKind::Duplicates => {
                            "Same size and same content (first and last MiB compared). The size is what removing all but one copy frees."
                        }
                        IdeaKind::Sleeping => "Files not modified for two years or more.",
                        IdeaKind::PreviousWindows => {
                            "Windows.old and upgrade leftovers. Remove them with Disk Cleanup."
                        }
                        _ => "Click to light these up on the map.",
                    };
                    let hover_tip = if truncated {
                        format!("{title_text}\n{tip}")
                    } else {
                        tip.to_owned()
                    };
                    if resp.on_hover_text(hover_tip).clicked() {
                        toggle = Some(idea.kind);
                    }
                }
                if !self.ideas_pending && self.ideas.iter().all(|i| i.items == 0) {
                    ui.label(
                        RichText::new("Nothing stands out here.")
                            .color(self.palette.muted)
                            .small(),
                    );
                }
                if let Some(k) = toggle {
                    self.toggle_idea(k);
                }
                if self.verify_duplicates_externally
                    && self
                        .ideas
                        .iter()
                        .any(|i| i.kind == IdeaKind::Duplicates && i.items > 0)
                    && ui
                        .add_sized(
                            Vec2::new(row_w, 26.0),
                            egui::Button::new("Verify duplicates by hash"),
                        )
                        .on_hover_text(
                            "Opens the File finder: same size, sampled hash, then a full hash",
                        )
                        .clicked()
                {
                    self.actions.push(ExplorerAction::VerifyDuplicates {
                        min_bytes: ideas::DUPLICATE_MIN,
                    });
                }

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(
                    RichText::new("Change over time")
                        .strong()
                        .color(chrome.text_primary),
                );
                if self.diff_pending {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(
                            RichText::new("Comparing with last scan…")
                                .color(self.palette.muted)
                                .small(),
                        );
                    });
                }
                if self.snapshots.is_empty() && !self.diff_pending {
                    ui.label(
                        RichText::new(
                            "No earlier scan of this folder yet. Scan it again later to see what is new or grew.",
                        )
                        .color(self.palette.muted)
                        .small(),
                    );
                } else if !self.snapshots.is_empty() {
                    let now = tree.scanned_at();
                    let label = |ts: u64| {
                        format!(
                            "{} ({} ago)",
                            format::date(ts),
                            format::age(now.saturating_sub(ts))
                        )
                    };
                    let current = self
                        .baseline
                        .and_then(|i| self.snapshots.get(i))
                        .map_or_else(|| "—".to_owned(), |(ts, _)| label(*ts));
                    let mut pick = None;
                    egui::ComboBox::from_id_salt("spacemap-baseline")
                        .width((row_w - 2.0).max(80.0))
                        .truncate()
                        .selected_text(format!("Since {current}"))
                        .show_ui(ui, |ui| {
                            for (i, (ts, _)) in self.snapshots.iter().enumerate().rev() {
                                if ui
                                    .selectable_label(self.baseline == Some(i), label(*ts))
                                    .clicked()
                                {
                                    pick = Some(i);
                                }
                            }
                        });
                    if let Some(i) = pick {
                        self.load_baseline(i, ui.ctx());
                        self.color = ColorMode::Change;
                    }
                    if let Some(d) = &self.diff {
                        let delta = d.total_delta(tree, self.size_mode);
                        let delta_col = if delta > 0 {
                            c32(color::change_grew())
                        } else if delta < 0 {
                            c32(color::change_shrank())
                        } else {
                            chrome.text_primary
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} since {}",
                                format::delta(delta),
                                format::date(d.since)
                            ))
                            .strong()
                            .color(delta_col),
                        );
                    }
                }
                if !self.snapshot_status.is_empty() {
                    ui.label(
                        RichText::new(&self.snapshot_status)
                            .color(self.palette.muted)
                            .small(),
                    );
                }

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                ui.label(
                    RichText::new("Displayed size")
                        .strong()
                        .color(chrome.text_primary),
                );
                let mut changed = ui
                    .radio_value(&mut self.size_mode, SizeMode::Logical, "File size")
                    .changed();
                changed |= ui
                    .radio_value(&mut self.size_mode, SizeMode::OnDisk, "Size on disk")
                    .on_hover_text(
                        "Allocated space: NTFS compression, sparse files and OneDrive online-only files.",
                    )
                    .changed();
                if changed {
                    self.on_size_mode_changed();
                }
            });
    }

    // ------------------------------------------------------------ map

    fn ensure_layout(&mut self, tree: &Arc<SpaceTree>, wpx: usize, hpx: usize, ppp: f32) {
        let key = MapKey {
            tree_gen: self.tree_gen,
            root: self.view_root,
            mode: self.size_mode,
            w: wpx,
            h: hpx,
        };
        if self.map_key == Some(key) {
            return;
        }
        let opts = MapOptions {
            mode: self.size_mode,
            header_h: (17.0 * ppp).round(),
            pad: (2.0 * ppp).round(),
            min_area: 30.0 * ppp * ppp,
            hatch_side: 7.0 * ppp,
            ..MapOptions::default()
        };
        self.map_layout = map::layout(
            tree,
            self.view_root,
            Rect::new(0.0, 0.0, wpx as f32, hpx as f32),
            &opts,
        );
        self.node_rects.clear();
        self.node_rects
            .reserve(self.map_layout.tiles.len() + self.map_layout.headers.len());
        // Headers first so direct non-Rest tiles take priority, matching prior lookup semantics.
        for h in &self.map_layout.headers {
            for &id in &h.chain {
                self.node_rects.entry(id).or_insert(h.frame);
            }
        }
        for t in &self.map_layout.tiles {
            if !matches!(t.kind, TileKind::Rest { .. }) {
                self.node_rects.insert(t.node, t.rect);
            }
        }
        self.map_key = Some(key);
        self.layout_gen += 1;
    }

    fn ensure_texture(&mut self, ctx: &Context, tree: &SpaceTree, wpx: usize, hpx: usize) {
        let key = TexKey {
            layout_gen: self.layout_gen,
            color: self.color,
            sel_gen: self.sel_gen,
            diff_gen: self.diff_gen,
        };
        if self.tex_key == Some(key) && self.texture.is_some() {
            return;
        }
        let mut rgba = std::mem::take(&mut self.rgba_buf);
        {
            let tile_color = |t: &map::Tile| self.node_rgb(tree, t.node, t.hue);
            let tile_faded = |t: &map::Tile| match t.kind {
                TileKind::Rest { .. } => self.selection.is_some(),
                _ => self.faded(t.node),
            };
            let header_color =
                |h: &map::Header| self.node_rgb(tree, *h.chain.last().unwrap_or(&h.chain[0]), h.hue);
            let header_faded = |h: &map::Header| self.faded(h.chain[0]);
            let paint = Paint {
                tile_color: &tile_color,
                tile_faded: &tile_faded,
                header_color: &header_color,
                header_faded: &header_faded,
            };
            cushion::render_into(
                &self.map_layout,
                wpx,
                hpx,
                (0.0, 0.0),
                &CushionStyle::default(),
                &paint,
                &mut rgba,
            );
        }
        let image = ColorImage::from_rgba_unmultiplied([wpx, hpx], &rgba);
        self.rgba_buf = rgba;
        match &mut self.texture {
            Some(t) => t.set(image, TextureOptions::NEAREST),
            None => {
                self.texture =
                    Some(ctx.load_texture("spacemap-map", image, TextureOptions::NEAREST))
            }
        }
        self.tex_key = Some(key);
    }

    fn draw_map(
        &mut self,
        ui: &mut Ui,
        tree: &Arc<SpaceTree>,
        rect: ERect,
    ) -> Option<ExplorerAction> {
        if rect.width() < 2.0 || rect.height() < 2.0 {
            return None;
        }
        let ppp = ui.ctx().pixels_per_point();
        let wpx = (rect.width() * ppp).round().max(1.0) as usize;
        let hpx = (rect.height() * ppp).round().max(1.0) as usize;
        self.last_map = Some((rect, ppp));
        self.ensure_layout(tree, wpx, hpx, ppp);
        self.ensure_texture(ui.ctx(), tree, wpx, hpx);
        let to_pt = |r: Rect| {
            ERect::from_min_max(
                rect.min + Vec2::new(r.x0, r.y0) / ppp,
                rect.min + Vec2::new(r.x1, r.y1) / ppp,
            )
        };

        let resp = ui.interact(rect, Id::new("spacemap-map"), Sense::click());
        let pointer = resp.hover_pos();
        let painter = ui.painter_at(rect);
        if let Some(tex) = &self.texture {
            painter.image(
                tex.id(),
                rect,
                ERect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        // Labels.
        self.header_hits.clear();
        let header_font = FontId::proportional(11.5);
        let tile_font = FontId::proportional(11.5);
        let mut hits: Vec<(ERect, NodeId)> = Vec::new();
        for h in &self.map_layout.headers {
            let strip = to_pt(h.strip);
            if strip.width() < 30.0 || strip.height() < 10.0 || self.faded(h.chain[0]) {
                continue;
            }
            let bg = color::scale(
                self.node_rgb(tree, *h.chain.last().unwrap_or(&h.chain[0]), h.hue),
                0.78,
            );
            let fg = c32(color::text_on(bg));
            let size = format::bytes(tree.node(h.chain[0]).bytes(self.size_mode));
            let mut x = strip.min.x + 5.0;
            let max_x = strip.max.x - 5.0;
            let size_w = text_width(ui, &size, &header_font);
            let strip_clip = strip.intersect(rect);
            let strip_painter = painter.with_clip_rect(strip_clip);
            let mut drew_name = false;
            for (k, id) in h.chain.iter().enumerate() {
                let mut seg = tree.node(*id).name.to_string();
                if k > 0 {
                    seg = format!("› {seg}");
                }
                let room = header_segment_room(max_x - x, size_w, k + 1 == h.chain.len());
                let Some(fit) = fit_text(ui, &seg, &header_font, room) else {
                    break;
                };
                drew_name = true;
                let text_rect = strip_painter.text(
                    Pos2::new(x, strip.center().y),
                    Align2::LEFT_CENTER,
                    &fit,
                    header_font.clone(),
                    fg,
                );
                let hit_rect = ERect::from_min_max(
                    Pos2::new((text_rect.min.x - 2.0).max(strip.min.x), strip.min.y),
                    Pos2::new((text_rect.max.x + 2.0).min(strip.max.x), strip.max.y),
                );
                if pointer.is_some_and(|p| hit_rect.contains(p)) {
                    strip_painter.line_segment(
                        [
                            Pos2::new(text_rect.min.x, text_rect.max.y),
                            Pos2::new(text_rect.max.x, text_rect.max.y),
                        ],
                        Stroke::new(1.0_f32, fg.gamma_multiply(0.8)),
                    );
                }
                hits.push((hit_rect, *id));
                x = text_rect.max.x + 4.0;
                if fit != seg {
                    break;
                }
            }
            if drew_name && x + 4.0 + size_w <= max_x {
                strip_painter.text(
                    Pos2::new(x + 4.0, strip.center().y),
                    Align2::LEFT_CENTER,
                    &size,
                    header_font.clone(),
                    fg.gamma_multiply(0.82),
                );
            }
        }
        self.header_hits = hits;

        for t in &self.map_layout.tiles {
            let r = to_pt(t.rect);
            if r.width() < 46.0
                || r.height() < 18.0
                || (self.selection.is_some() && tile_is_faded(self, t))
            {
                continue;
            }
            let bg = color::scale(self.node_rgb(tree, t.node, t.hue), 1.0);
            let fg = c32(color::text_on(bg));
            let node = tree.node(t.node);
            let name = match t.kind {
                TileKind::Rest { count } => format!("{count} small items"),
                _ => node.name.to_string(),
            };
            let bytes = match t.kind {
                TileKind::Rest { .. } => None,
                _ => Some(node.bytes(self.size_mode)),
            };
            let tile_clip = safe_shrink(r, 2.0).intersect(rect);
            let tile_painter = painter.with_clip_rect(tile_clip);
            let max_text_w = (r.width() - 8.0).max(0.0);

            if r.height() < 30.0 {
                if let Some(fit) = fit_text(ui, &name, &tile_font, max_text_w) {
                    tile_painter.text(
                        Pos2::new(r.min.x + 4.0, r.center().y),
                        Align2::LEFT_CENTER,
                        fit,
                        tile_font.clone(),
                        fg,
                    );
                }
                continue;
            }

            let mut y = r.min.y + 3.0;
            if let Some(fit) = fit_text(ui, &name, &tile_font, max_text_w) {
                tile_painter.text(
                    Pos2::new(r.min.x + 4.0, y),
                    Align2::LEFT_TOP,
                    fit,
                    tile_font.clone(),
                    fg,
                );
                y += 14.0;
            }
            if let Some(b) = bytes {
                if y + 13.0 < r.max.y {
                    let size_s = format::bytes(b);
                    if let Some(fit) = fit_text(ui, &size_s, &tile_font, max_text_w) {
                        tile_painter.text(
                            Pos2::new(r.min.x + 4.0, y),
                            Align2::LEFT_TOP,
                            fit,
                            tile_font.clone(),
                            fg.gamma_multiply(0.88),
                        );
                        y += 14.0;
                    }
                }
            }
            // The age is also written, so the information is not carried by colour alone.
            if !matches!(t.kind, TileKind::Rest { .. })
                && self.color == ColorMode::Age
                && r.width() >= 66.0
                && y + 16.0 < r.max.y
                && node.modified > 0
            {
                let age_font = FontId::proportional(14.0);
                let age = format::age(self.now().saturating_sub(node.modified));
                if let Some(fit) = fit_text(ui, &age, &age_font, max_text_w) {
                    tile_painter.text(
                        Pos2::new(r.min.x + 4.0, y + 2.0),
                        Align2::LEFT_TOP,
                        fit,
                        age_font,
                        fg,
                    );
                }
            }
            if !matches!(t.kind, TileKind::Rest { .. })
                && self.color == ColorMode::Change
                && r.width() >= 66.0
                && y + 16.0 < r.max.y
            {
                if let Some(d) = &self.diff {
                    let (k, _, delta) = d.change(tree, t.node, self.size_mode);
                    let txt = match k {
                        Change::New => Some("new".to_owned()),
                        Change::Grew | Change::Shrank => Some(format::delta(delta)),
                        Change::Same => None,
                    };
                    if let Some(txt) = txt {
                        let ch_font = FontId::proportional(13.5);
                        if let Some(fit) = fit_text(ui, &txt, &ch_font, max_text_w) {
                            tile_painter.text(
                                Pos2::new(r.min.x + 4.0, y + 2.0),
                                Align2::LEFT_TOP,
                                fit,
                                ch_font,
                                fg,
                            );
                        }
                    }
                }
            }
        }

        // Hover: the branch under the cursor stays sharp, the rest fades.
        let mut action = None;
        self.hovered = None;
        let probe = pointer.map(|p| ((p.x - rect.min.x) * ppp, (p.y - rect.min.y) * ppp));
        let header_click = pointer.and_then(|p| {
            self.header_hits
                .iter()
                .rev()
                .find(|(r, _)| r.contains(p))
                .map(|(_, id)| *id)
        });
        let tree_hover_rect = self.tree_hover.and_then(|n| self.node_rect_px(n));

        let mut hit_rest: Option<(NodeId, u32, Rect)> = None;
        let (hit_node, branch_rect) = if let Some((x, y)) = probe {
            let branch = self.map_layout.branch_at(x, y).map(|h| h.frame);
            if let Some(seg_id) = header_click {
                (Some(seg_id), branch)
            } else if let Some(t) = self.map_layout.hit_tile(x, y) {
                if let TileKind::Rest { count } = t.kind {
                    hit_rest = Some((t.node, count, t.rect));
                    (None, branch)
                } else {
                    (Some(t.node), branch)
                }
            } else {
                (
                    self.map_layout.hit_header(x, y).map(|h| h.chain[0]),
                    branch,
                )
            }
        } else if let Some(r) = tree_hover_rect {
            (self.tree_hover, Some(r))
        } else {
            (None, None)
        };

        if let Some(b) = branch_rect {
            let b = to_pt(b);
            let shade = Color32::from_black_alpha(120);
            for r in outside(rect, b) {
                painter.rect_filled(r, Rounding::ZERO, shade);
            }
            painter.rect_stroke(
                b,
                Rounding::ZERO,
                Stroke::new(1.0_f32, Color32::from_white_alpha(90)),
            );
        }
        if let Some((_, _, rest_rect)) = hit_rest {
            painter.rect_stroke(
                to_pt(rest_rect),
                Rounding::ZERO,
                Stroke::new(1.5_f32, Color32::WHITE),
            );
        } else if let Some(n) = hit_node {
            self.hovered = Some(n);
            if let Some(r) = self.node_rect_px(n) {
                painter.rect_stroke(
                    to_pt(r),
                    Rounding::ZERO,
                    Stroke::new(1.5_f32, Color32::WHITE),
                );
            }
        }
        if header_click.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if let Some(sel) = self.selected.and_then(|n| self.node_rect_px(n)) {
            painter.rect_stroke(
                to_pt(sel),
                Rounding::ZERO,
                Stroke::new(2.0_f32, self.palette.accent),
            );
        }
        for c in &self.checked {
            if let Some(r) = self.node_rect_px(*c) {
                let r = to_pt(r);
                painter.rect_filled(r, Rounding::ZERO, self.palette.check.gamma_multiply(0.18));
                painter.rect_stroke(
                    safe_shrink(r, 1.0),
                    Rounding::ZERO,
                    Stroke::new(2.0_f32, self.palette.check),
                );
            }
        }

        if let (Some((parent, count, _)), Some(_)) = (hit_rest, pointer) {
            let resp = resp
                .clone()
                .on_hover_ui_at_pointer(|ui| self.rest_tooltip(ui, tree, parent, count));
            // Rest tiles represent many tiny items; never mark or recycle the whole parent folder
            // from them. Double-clicking zooms into the parent folder so the user can inspect them.
            if resp.double_clicked() && tree.node(parent).is_dir {
                self.navigate(parent);
            }
            if resp.secondary_clicked() {
                self.context_node = None;
            }
        } else if let (Some(n), Some(_)) = (hit_node, pointer) {
            let target = header_click.unwrap_or(n);
            let resp = resp
                .clone()
                .on_hover_ui_at_pointer(|ui| self.tooltip(ui, tree, target));
            if resp.double_clicked() {
                if tree.node(target).is_dir {
                    self.navigate(target);
                } else {
                    action = Some(ExplorerAction::Open(tree.path(target)));
                }
            } else if resp.clicked() && marks_on_click(&resp) {
                self.toggle_checked(target);
            } else if resp.clicked() {
                if let Some(id) = header_click {
                    self.navigate(id);
                } else {
                    self.select_node(target);
                }
            }
            if resp.secondary_clicked() {
                self.context_node = Some(target);
            }
        } else {
            if resp.double_clicked() {
                self.go_up();
            }
            if resp.secondary_clicked() {
                self.context_node = None;
            }
        }
        if let Some(a) = self.context_menu(&resp, tree) {
            action = Some(a);
        }
        action
    }

    /// Where a node was drawn on the last Map frame, in screen points.
    pub fn screen_rect_of(&self, n: NodeId) -> Option<ERect> {
        let (rect, ppp) = self.last_map?;
        let r = self.node_rect_px(n)?;
        Some(ERect::from_min_max(
            rect.min + Vec2::new(r.x0, r.y0) / ppp,
            rect.min + Vec2::new(r.x1, r.y1) / ppp,
        ))
    }

    /// Rectangle (layout pixels) of a node drawn on the map: its tile or header frame (O(1)).
    fn node_rect_px(&self, n: NodeId) -> Option<Rect> {
        self.node_rects.get(&n).copied()
    }

    fn context_menu(&mut self, resp: &egui::Response, tree: &SpaceTree) -> Option<ExplorerAction> {
        let mut action = None;
        let node = self.context_node;
        resp.context_menu(|ui| {
            let Some(n) = node.filter(|id| tree.contains(*id)) else {
                ui.close_menu();
                return;
            };
            ui.set_max_width(300.0);
            ui.label(RichText::new(tree.node(n).name.to_string()).strong());
            if ui.button("Open").clicked() {
                action = Some(ExplorerAction::Open(tree.path(n)));
                ui.close_menu();
            }
            if ui.button("Show in folder").clicked() {
                action = Some(ExplorerAction::Reveal(tree.path(n)));
                ui.close_menu();
            }
            if tree.node(n).is_dir && ui.button("Zoom into this folder").clicked() {
                self.navigate(n);
                ui.close_menu();
            }
            if let Some(ext) = std::path::Path::new(&*tree.node(n).name)
                .extension()
                .and_then(|e| e.to_str())
            {
                if !tree.node(n).is_dir && ui.button(format!("Light up all *.{ext}")).clicked() {
                    self.set_query(&format!("*.{}", ext.to_lowercase()));
                    ui.close_menu();
                }
            }
            if ui.button("Copy path").clicked() {
                ui.ctx()
                    .copy_text(tree.path(n).to_string_lossy().into_owned());
                ui.close_menu();
            }
            ui.separator();
            let can = self.can_check(tree, n);
            let marked = self.checked.contains(&n);
            let label = if marked {
                "Remove from selection (M)"
            } else {
                "Add to selection (M)"
            };
            if ui
                .add_enabled(can || marked, egui::Button::new(label))
                .clicked()
            {
                self.toggle_checked(n);
                ui.close_menu();
            }
            let recycle_label = if marked && self.checked.len() > 1 {
                format!(
                    "Move {} selected items to Recycle Bin… (Del)",
                    self.checked.len()
                )
            } else {
                "Move to Recycle Bin… (Del)".to_owned()
            };
            if ui
                .add_enabled(
                    can,
                    egui::Button::new(RichText::new(recycle_label).color(self.palette.danger)),
                )
                .on_disabled_hover_text("Protected system location")
                .clicked()
            {
                let ids = if marked {
                    self.checked.clone()
                } else {
                    vec![n]
                };
                self.request_recycle(ids);
                ui.close_menu();
            }
        });
        action
    }

    fn rest_tooltip(&self, ui: &mut Ui, tree: &SpaceTree, parent: NodeId, count: u32) {
        ui.set_max_width(420.0);
        ui.label(
            RichText::new(format!(
                "{} small items in {}",
                format::count(u64::from(count)),
                tree.path(parent).to_string_lossy()
            ))
            .strong(),
        );
        ui.label("Too small to draw individually at this zoom level.");
        ui.label(
            RichText::new("Double-click to zoom into this folder and inspect them")
                .color(self.palette.muted)
                .small(),
        );
    }

    fn tooltip(&self, ui: &mut Ui, tree: &SpaceTree, n: NodeId) {
        if !tree.contains(n) {
            return;
        }
        ui.set_max_width(420.0);
        let node = tree.node(n);
        let total = tree.root().bytes(self.size_mode).max(1);
        ui.label(RichText::new(tree.path(n).to_string_lossy()).strong());
        let kind = if node.is_dir { "Folder" } else { "File" };
        let mut line = if self.size_mode == SizeMode::OnDisk {
            format!(
                "{kind} · {} on disk (file size: {}) · {:.2}% of scan",
                format::bytes(node.on_disk),
                format::bytes(node.size),
                node.on_disk as f64 * 100.0 / total as f64
            )
        } else {
            format!(
                "{kind} · {} (on disk: {}) · {:.2}% of scan",
                format::bytes(node.size),
                format::bytes(node.on_disk),
                node.size as f64 * 100.0 / total as f64
            )
        };
        if node.is_dir {
            line.push_str(&format!(" · {} files", format::count(node.files)));
        }
        ui.label(line);
        if let Some(d) = &self.diff {
            let (k, _, delta) = d.change(tree, n, self.size_mode);
            let since = format::date(d.since);
            ui.label(match k {
                Change::New => format!("New since {since}"),
                Change::Grew => format!("Grew {} since {since}", format::delta(delta)),
                Change::Shrank => format!("Shrank {} since {since}", format::delta(delta)),
                Change::Same => format!("Unchanged since {since}"),
            });
        }
        if node.modified > 0 {
            ui.label(format!(
                "Modified {} ago",
                format::age(self.now().saturating_sub(node.modified))
            ));
        }
        if self.checked.contains(&n) {
            ui.label(
                RichText::new("Marked for batch action")
                    .color(self.palette.check)
                    .small(),
            );
        }
        let dbl = if node.is_dir { "zoom in" } else { "open" };
        ui.label(
            RichText::new(format!(
                "Double-click: {dbl} · Click: select · Ctrl+click: mark · Right-click: more"
            ))
            .color(self.palette.muted)
            .small(),
        );
    }

    // ------------------------------------------------------------ rings & bands

    fn ensure_segments(&mut self, tree: &Arc<SpaceTree>, levels: u8, min_frac: f64) {
        // Quantize inverse min_frac so resizing Bands refreshes segments without per-pixel churn.
        let width_bucket = if min_frac > 0.0 && min_frac.is_finite() {
            ((1.0 / min_frac) / 64.0).round().clamp(1.0, 10_000.0) as u32
        } else {
            0
        };
        let key = SegKey {
            tree_gen: self.tree_gen,
            root: self.view_root,
            mode: self.size_mode,
            levels,
            width_bucket,
        };
        if self.seg_key != Some(key) {
            self.segments =
                rings::partition(tree, self.view_root, self.size_mode, levels, min_frac);
            self.seg_key = Some(key);
        }
    }

    fn segment_is_dimmed(&self, tree: &SpaceTree, s: &Segment, branch: Option<NodeId>) -> bool {
        self.faded(s.node)
            || branch.is_some_and(|b| {
                !tree.is_ancestor_or_self(b, s.node) && !tree.is_ancestor_or_self(s.node, b)
            })
    }

    fn segment_rgb(&self, tree: &SpaceTree, s: &Segment, branch: Option<NodeId>) -> Rgb {
        let mut c = self.node_rgb(tree, s.node, s.hue);
        // Slightly lighter outwards gives the rings some depth.
        c = color::scale(c, 0.88 + 0.05 * f32::from(s.level.min(4)));
        if self.segment_is_dimmed(tree, s, branch) {
            c = color::mix(c, color::BACKGROUND, 0.78);
        }
        c
    }

    fn draw_rings(
        &mut self,
        ui: &mut Ui,
        tree: &Arc<SpaceTree>,
        rect: ERect,
        chrome: &ChromeColors,
    ) -> Option<ExplorerAction> {
        let levels = rings::RING_LEVELS;
        self.ensure_segments(tree, levels, 0.0015);
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, Rounding::ZERO, c32(color::BACKGROUND));
        let resp = ui.interact(rect, Id::new("spacemap-rings"), Sense::click());

        // Reserve bottom space so the floating legend pill does not collide with the outer ring.
        let legend_reserve = if rect.height() > 140.0 { 30.0 } else { 0.0 };
        let plot = ERect::from_min_max(
            rect.min,
            Pos2::new(rect.max.x, (rect.max.y - legend_reserve).max(rect.min.y + 40.0)),
        );
        let c = plot.center();
        let radius = (plot.width().min(plot.height()) / 2.0 - 10.0).max(0.0);
        let r0 = radius * 0.24;
        let rw = (radius - r0) / f32::from(levels);

        if radius < 20.0 || rw < 4.0 {
            self.hovered = None;
            return None;
        }

        let hover_pos = resp.hover_pos();
        let hit = hover_pos.and_then(|p| {
            let d = p - c;
            rings::polar_to_level_frac(d.x, d.y, r0, rw)
                .filter(|(l, _)| *l <= levels)
                .and_then(|(l, f)| rings::hit(&self.segments, l, f).copied())
        });
        let center_hovered = hover_pos.is_some_and(|p| (p - c).length() < (r0 - 2.0).max(0.0));
        let can_go_up = tree.node(self.view_root).parent != NO_PARENT;
        let branch = hit.map(|s| s.node).or(self.tree_hover);

        let point =
            |a: f64, r: f32| Pos2::new(c.x + (a.sin() as f32) * r, c.y - (a.cos() as f32) * r);
        let mut mesh = egui::Mesh::default();
        let mut overlays: Vec<(Segment, f32, f32, f64, f64)> = Vec::new();
        for s in &self.segments {
            let inner = r0 + f32::from(s.level - 1) * rw + 1.0;
            let outer = inner + rw - 2.0;
            if outer <= inner + 0.5 {
                continue;
            }
            let gap = 0.6 / f64::from(outer);
            let (a0, a1) = (
                s.start * std::f64::consts::TAU + gap,
                s.end * std::f64::consts::TAU - gap,
            );
            if a1 <= a0 {
                continue;
            }
            let col = c32(self.segment_rgb(tree, s, branch));
            let steps = (((a1 - a0) * f64::from(outer) / 4.0).ceil() as usize).clamp(1, 512);
            let base = mesh.vertices.len() as u32;
            for k in 0..=steps {
                let a = a0 + (a1 - a0) * k as f64 / steps as f64;
                mesh.colored_vertex(point(a, inner), col);
                mesh.colored_vertex(point(a, outer), col);
            }
            for k in 0..steps as u32 {
                let i = base + 2 * k;
                mesh.add_triangle(i, i + 1, i + 2);
                mesh.add_triangle(i + 1, i + 3, i + 2);
            }
            let is_hov = hit.is_some_and(|h| h.node == s.node && h.level == s.level);
            let is_sel = self.selected == Some(s.node);
            let is_chk = self.checked.contains(&s.node);
            if is_hov || is_sel || is_chk {
                overlays.push((*s, inner, outer, a0, a1));
            }
        }
        painter.add(egui::Shape::mesh(mesh));

        // Checked, selected, and hovered arc highlights (matching Map & Bands).
        for &(s, inner, outer, a0, a1) in &overlays {
            if self.checked.contains(&s.node) {
                paint_ring_arc_fill(
                    &painter,
                    c,
                    inner,
                    outer,
                    a0,
                    a1,
                    self.palette.check.gamma_multiply(0.22),
                );
                paint_ring_arc_stroke(
                    &painter,
                    c,
                    inner,
                    outer,
                    a0,
                    a1,
                    Stroke::new(2.0_f32, self.palette.check),
                );
            }
            if self.selected == Some(s.node) {
                paint_ring_arc_stroke(
                    &painter,
                    c,
                    inner,
                    outer,
                    a0,
                    a1,
                    Stroke::new(2.0_f32, self.palette.accent),
                );
            }
            if hit.is_some_and(|h| h.node == s.node && h.level == s.level) {
                paint_ring_arc_stroke(
                    &painter,
                    c,
                    inner,
                    outer,
                    a0,
                    a1,
                    Stroke::new(1.5_f32, Color32::WHITE),
                );
            }
        }

        // Labels where both the arc and radial thickness fit the horizontal text box.
        let font = FontId::proportional(11.0);
        for s in &self.segments {
            if self.segment_is_dimmed(tree, s, branch) {
                continue;
            }
            let mid_r = r0 + (f32::from(s.level) - 0.5) * rw;
            let arc = (s.span() * std::f64::consts::TAU) as f32 * mid_r;
            let a = (s.start + s.end) / 2.0 * std::f64::consts::TAU;
            let Some(max_w) = ring_label_max_width(arc, rw, a, 12.0) else {
                continue;
            };
            let bg = self.segment_rgb(tree, s, branch);
            if let Some(fit) = fit_text(ui, &tree.node(s.node).name, &font, max_w) {
                painter.text(
                    point(a, mid_r),
                    Align2::CENTER_CENTER,
                    fit,
                    font.clone(),
                    c32(color::text_on(bg)),
                );
            }
        }

        // Centre: the shown folder and its size; click to go up.
        let hub_r = (r0 - 2.0).max(4.0);
        let hub_bg = if center_hovered && can_go_up {
            chrome.rings_center_hover_bg
        } else {
            chrome.rings_center_bg
        };
        painter.circle_filled(c, hub_r, hub_bg);
        let hub_stroke = if center_hovered && can_go_up {
            Stroke::new(1.5_f32, self.palette.accent)
        } else {
            Stroke::new(1.0_f32, chrome.panel_border)
        };
        painter.circle_stroke(c, hub_r, hub_stroke);
        if center_hovered && can_go_up {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        let name_raw = if self.view_root == ROOT {
            tree.root_path().to_string_lossy().into_owned()
        } else {
            tree.node(self.view_root).name.to_string()
        };
        let hub_font = FontId::proportional(12.5);
        let sub_font = FontId::proportional(11.5);
        let max_hub_w = (hub_r * 1.65).max(16.0);
        if let Some(name) = fit_text(ui, &name_raw, &hub_font, max_hub_w) {
            painter.text(
                c - Vec2::new(0.0, 8.0),
                Align2::CENTER_CENTER,
                name,
                hub_font,
                chrome.rings_center_fg,
            );
        }
        let size_raw = format::bytes(tree.node(self.view_root).bytes(self.size_mode));
        if let Some(size_fit) = fit_text(ui, &size_raw, &sub_font, max_hub_w) {
            painter.text(
                c + Vec2::new(0.0, 9.0),
                Align2::CENTER_CENTER,
                size_fit,
                sub_font,
                chrome.rings_center_muted,
            );
        }
        let resp = if center_hovered && can_go_up {
            resp.on_hover_text("Click to go up one folder (Backspace)")
        } else {
            resp
        };
        self.segment_interaction(resp, tree, hit, c, r0, false)
    }

    fn draw_bands(
        &mut self,
        ui: &mut Ui,
        tree: &Arc<SpaceTree>,
        rect: ERect,
    ) -> Option<ExplorerAction> {
        let levels = crate::bands::BAND_LEVELS;
        self.ensure_segments(tree, levels, 1.0 / f64::from(rect.width().max(1.0)));
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, Rounding::ZERO, c32(color::BACKGROUND));
        let legend_reserve = if rect.height() > 140.0 { 32.0 } else { 0.0 };
        let avail_h = (rect.height() - legend_reserve).max(24.0);
        let row_h = (avail_h / f32::from(levels)).clamp(8.0, 44.0);
        let resp = ui.interact(rect, Id::new("spacemap-bands"), Sense::click());
        let hit = resp.hover_pos().and_then(|p| {
            crate::bands::point_to_level_frac(
                p.x - rect.min.x,
                p.y - rect.min.y,
                rect.width(),
                row_h,
            )
            .filter(|(l, _)| *l <= levels)
            .and_then(|(l, f)| rings::hit(&self.segments, l, f).copied())
        });
        let branch = hit.map(|s| s.node).or(self.tree_hover);
        let font = FontId::proportional(11.5);
        for s in &self.segments {
            let x0 = rect.min.x + (s.start as f32) * rect.width();
            let x1 = rect.min.x + (s.end as f32) * rect.width();
            let y0 = rect.min.y + f32::from(s.level - 1) * row_h;
            let r = ERect::from_min_max(
                Pos2::new(x0, y0),
                Pos2::new((x1 - 1.0).max(x0 + 0.5), (y0 + row_h - 1.0).max(y0 + 0.5)),
            );
            let rgb = self.segment_rgb(tree, s, branch);
            painter.rect_filled(r, Rounding::ZERO, c32(rgb));
            if r.width() > 46.0 && r.height() >= 14.0 && !self.segment_is_dimmed(tree, s, branch) {
                let fg = c32(color::text_on(rgb));
                let label = format!(
                    "{}  {}",
                    tree.node(s.node).name,
                    format::bytes(tree.node(s.node).bytes(self.size_mode))
                );
                if let Some(fit) = fit_text(ui, &label, &font, r.width() - 8.0) {
                    let clip_painter = painter.with_clip_rect(safe_shrink(r, 2.0).intersect(rect));
                    clip_painter.text(
                        Pos2::new(r.min.x + 4.0, r.center().y),
                        Align2::LEFT_CENTER,
                        fit,
                        font.clone(),
                        fg,
                    );
                }
            }
            if self.checked.contains(&s.node) {
                painter.rect_filled(r, Rounding::ZERO, self.palette.check.gamma_multiply(0.18));
                painter.rect_stroke(
                    safe_shrink(r, 1.0),
                    Rounding::ZERO,
                    Stroke::new(2.0_f32, self.palette.check),
                );
            }
            if Some(s.node) == self.selected {
                painter.rect_stroke(r, Rounding::ZERO, Stroke::new(2.0_f32, self.palette.accent));
            }
            if hit.is_some_and(|h| h.node == s.node && h.level == s.level) {
                painter.rect_stroke(r, Rounding::ZERO, Stroke::new(1.5_f32, Color32::WHITE));
            }
        }
        self.segment_interaction(resp, tree, hit, Pos2::new(f32::NAN, f32::NAN), 0.0, true)
    }

    fn segment_interaction(
        &mut self,
        resp: egui::Response,
        tree: &SpaceTree,
        hit: Option<Segment>,
        centre: Pos2,
        r0: f32,
        double_click_empty_goes_up: bool,
    ) -> Option<ExplorerAction> {
        let mut action = None;
        self.hovered = hit.map(|s| s.node);
        if let Some(s) = hit {
            let resp = resp
                .clone()
                .on_hover_ui_at_pointer(|ui| self.tooltip(ui, tree, s.node));
            if resp.double_clicked() {
                if tree.node(s.node).is_dir {
                    self.navigate(s.node);
                } else {
                    action = Some(ExplorerAction::Open(tree.path(s.node)));
                }
            } else if resp.clicked() && marks_on_click(&resp) {
                self.toggle_checked(s.node);
            } else if resp.clicked() {
                self.select_node(s.node);
            }
            if resp.secondary_clicked() {
                self.context_node = Some(s.node);
            }
        } else {
            if resp.clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    if centre.x.is_finite() && (p - centre).length() < r0 {
                        self.go_up();
                    }
                }
            } else if double_click_empty_goes_up && resp.double_clicked() {
                self.go_up();
            }
            if resp.secondary_clicked() {
                self.context_node = None;
            }
        }
        if let Some(a) = self.context_menu(&resp, tree) {
            action = Some(a);
        }
        action
    }

    // ------------------------------------------------------------ legend

    fn legend(&self, ui: &mut Ui, tree: &SpaceTree, rect: ERect) {
        if rect.width() < 120.0 || rect.height() < 60.0 {
            return;
        }
        let painter = ui.painter_at(rect);
        let font = FontId::proportional(11.5);
        let pad = 8.0;
        let mut items: Vec<(Option<Color32>, String)> = Vec::new();
        let mut gradient: Option<(Vec<Color32>, String, String, String)> = None;
        match self.color {
            ColorMode::Folder => {
                let kids = tree.sorted_children(self.view_root, self.size_mode);
                for (i, k) in kids
                    .iter()
                    .filter(|k| tree.node(**k).bytes(self.size_mode) > 0)
                    .take(8)
                    .enumerate()
                {
                    items.push((
                        Some(c32(color::folder_hue(i as u16))),
                        tree.node(*k).name.to_string(),
                    ));
                }
            }
            ColorMode::Age => {
                let stops: Vec<Color32> = (0..=24)
                    .map(|i| {
                        c32(color::age_color(
                            (color::AGE_RECENT as f64
                                * (color::AGE_OLD as f64 / color::AGE_RECENT as f64)
                                    .powf(f64::from(i) / 24.0)) as u64,
                        ))
                    })
                    .collect();
                gradient = Some((
                    stops,
                    "Last modified:".into(),
                    "recent".into(),
                    "5+ years".into(),
                ));
            }
            ColorMode::Change => match &self.diff {
                Some(d) => {
                    let delta = format::delta(d.total_delta(tree, self.size_mode));
                    items.push((None, format!("Since {} {delta}", format::date(d.since))));
                    items.push((Some(c32(color::change_shrank())), "shrank".into()));
                    items.push((Some(c32(color::CHANGE_SAME)), "same".into()));
                    items.push((Some(c32(color::change_grew())), "grew".into()));
                    items.push((Some(c32(color::change_new())), "new".into()));
                }
                None if self.diff_pending => {
                    items.push((None, "Comparing with the last scan…".into()))
                }
                None => items.push((None, "No earlier scan to compare with yet".into())),
            },
        }
        if items.is_empty() && gradient.is_none() {
            return;
        }
        let swatch = 10.0;
        let max_w = (rect.width() - 20.0).max(40.0);
        let mut w = pad;
        let mut galleys: Vec<(Option<Color32>, std::sync::Arc<egui::Galley>)> = Vec::new();
        for (c, t) in items {
            let g = ui.fonts(|f| f.layout_no_wrap(t, font.clone(), Color32::from_gray(225)));
            let item_w = g.size().x + if c.is_some() { swatch + 4.0 } else { 0.0 } + 10.0;
            if !galleys.is_empty() && w + item_w > max_w {
                break;
            }
            w += item_w;
            galleys.push((c, g));
        }

        // Fit the Age gradient bar cleanly within max_w on narrow viewports.
        let mut grad_w = 110.0_f32;
        let mut show_grad_prefix = true;
        let grad_galleys = gradient.as_ref().map(|(_, a, b, cc)| {
            let mk = |t: &String| {
                ui.fonts(|f| f.layout_no_wrap(t.clone(), font.clone(), Color32::from_gray(225)))
            };
            (mk(a), mk(b), mk(cc))
        });
        if let Some((a, b, cc)) = &grad_galleys {
            let mut need = a.size().x + b.size().x + cc.size().x + grad_w + 26.0;
            if w + need > max_w {
                show_grad_prefix = false;
                need = b.size().x + cc.size().x + grad_w + 20.0;
            }
            if w + need > max_w {
                grad_w = (max_w - w - b.size().x - cc.size().x - 20.0).clamp(32.0, 110.0);
                need = b.size().x + cc.size().x + grad_w + 20.0;
            }
            w += need;
        }

        let h = 22.0;
        let box_rect = ERect::from_min_size(
            Pos2::new(rect.min.x + 10.0, rect.max.y - h - 8.0),
            Vec2::new(w.min(max_w), h),
        );
        painter.rect_filled(
            box_rect,
            Rounding::same(5.0),
            Color32::from_rgba_unmultiplied(18, 19, 23, 232),
        );
        painter.rect_stroke(
            box_rect,
            Rounding::same(5.0),
            Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
        );
        let pill_painter = painter.with_clip_rect(box_rect);
        let mut x = box_rect.min.x + pad;
        let cy = box_rect.center().y;
        for (c, g) in galleys {
            if let Some(c) = c {
                pill_painter.rect_filled(
                    ERect::from_center_size(Pos2::new(x + swatch / 2.0, cy), Vec2::splat(swatch)),
                    Rounding::same(2.0),
                    c,
                );
                x += swatch + 4.0;
            }
            let gw = g.size().x;
            pill_painter.galley(Pos2::new(x, cy - g.size().y / 2.0), g, Color32::WHITE);
            x += gw + 10.0;
        }
        if let (Some((stops, ..)), Some((a, b, cc))) = (gradient, grad_galleys) {
            if show_grad_prefix {
                let gw = a.size().x;
                pill_painter.galley(Pos2::new(x, cy - a.size().y / 2.0), a, Color32::WHITE);
                x += gw + 6.0;
            }
            let bw = b.size().x;
            pill_painter.galley(Pos2::new(x, cy - b.size().y / 2.0), b, Color32::WHITE);
            x += bw + 6.0;
            let n = stops.len() as f32;
            for (i, c) in stops.iter().enumerate() {
                let r = ERect::from_min_max(
                    Pos2::new(x + grad_w * i as f32 / n, cy - 4.5),
                    Pos2::new(x + grad_w * (i as f32 + 1.0) / n + 0.5, cy + 4.5),
                );
                pill_painter.rect_filled(r, Rounding::ZERO, *c);
            }
            x += grad_w + 6.0;
            pill_painter.galley(Pos2::new(x, cy - cc.size().y / 2.0), cc, Color32::WHITE);
        }
    }

    // ------------------------------------------------------------ tree panel

    fn ensure_tree_rows(&mut self, tree: &SpaceTree) {
        let key = TreeRowsKey {
            tree_gen: self.tree_gen,
            root: self.view_root,
            mode: self.size_mode,
            expanded_gen: self.expanded_gen,
        };
        if self.tree_rows_key == Some(key) {
            return;
        }
        self.top_hue_map.clear();
        let top_kids = tree.sorted_children(self.view_root, self.size_mode);
        self.top_hue_map.reserve(top_kids.len());
        for (i, &id) in top_kids.iter().enumerate() {
            self.top_hue_map.insert(id, i as u16);
        }

        const MAX_TREE_ROWS: usize = 100_000;
        const MAX_EXPANDED_CHILDREN: usize = 500;
        self.tree_rows.clear();
        let mut stack: Vec<(NodeId, u16)> = Vec::with_capacity(top_kids.len());
        for &k in top_kids.iter().rev() {
            stack.push((k, 0));
        }
        while let Some((id, depth)) = stack.pop() {
            if self.tree_rows.len() >= MAX_TREE_ROWS {
                break;
            }
            self.tree_rows.push((id, depth));
            if tree.node(id).is_dir && self.expanded.contains(&id) {
                let kids = tree.sorted_children(id, self.size_mode);
                let shown = kids.len().min(MAX_EXPANDED_CHILDREN);
                for &k in kids[..shown].iter().rev() {
                    stack.push((k, depth.saturating_add(1)));
                }
            }
        }
        self.tree_rows_key = Some(key);
    }

    fn tree_panel(
        &mut self,
        ui: &mut Ui,
        tree: &SpaceTree,
        rect: ERect,
        chrome: &ChromeColors,
    ) -> Option<ExplorerAction> {
        self.tree_hover = None;
        ui.painter()
            .rect_filled(rect, Rounding::same(6.0), self.palette.panel_bg);
        ui.painter()
            .rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, chrome.panel_border));
        if !self.tree_panel_open {
            let btn_rect = ERect::from_center_size(
                Pos2::new(rect.center().x, rect.min.y + 18.0),
                Vec2::new(22.0, 22.0),
            );
            let mut btn_ui = ui.new_child(
                UiBuilder::new()
                    .max_rect(btn_rect)
                    .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
            );
            if icon_button(
                &mut btn_ui,
                Vec2::new(22.0, 22.0),
                true,
                "Show tree panel",
                &self.palette,
                chrome,
                paint_chevron_left,
            )
            .clicked()
            {
                self.tree_panel_open = true;
            }
            self.scroll_to_selected = false;
            return None;
        }
        let inner = safe_shrink(rect, 6.0);
        if inner.width() < 24.0 || inner.height() < 24.0 {
            self.scroll_to_selected = false;
            return None;
        }
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut child;
        ui.set_clip_rect(inner);
        ui.spacing_mut().item_spacing.y = 2.0;

        let mut nav = None;
        let mut action = None;
        let has_checks = !self.checked.is_empty();
        self.ensure_tree_rows(tree);

        ui.horizontal(|ui| {
            ui.label(RichText::new("Tree").strong().color(chrome.text_primary));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icon_button(
                    ui,
                    Vec2::new(22.0, 22.0),
                    true,
                    "Hide tree panel",
                    &self.palette,
                    chrome,
                    paint_chevron_right,
                )
                .clicked()
                {
                    self.tree_panel_open = false;
                }
            });
        });

        // Parents of what is shown stay pinned at the top; collapse deep ancestor chains so they
        // never consume the panel height.
        let mut chain: Vec<NodeId> = tree.ancestors(self.view_root).collect();
        chain.reverse();
        let pinned_w = (inner.width() - 6.0).max(80.0);
        if chain.len() <= 4 {
            for (depth, id) in chain.iter().enumerate() {
                let is_current = *id == self.view_root;
                let r = self.tree_row(
                    ui,
                    tree,
                    *id,
                    depth,
                    pinned_w,
                    true,
                    is_current,
                    has_checks,
                    chrome,
                );
                if r.clicked() && !is_current {
                    nav = Some(*id);
                }
            }
        } else {
            // Show root, a compact "…" ancestor menu, immediate parent, and current view_root.
            let root_r = self.tree_row(
                ui,
                tree,
                chain[0],
                0,
                pinned_w,
                true,
                false,
                has_checks,
                chrome,
            );
            if root_r.clicked() {
                nav = Some(chain[0]);
            }
            let hidden = &chain[1..chain.len() - 2];
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.menu_button(
                    RichText::new(format!("… {} parent folders", hidden.len()))
                        .color(self.palette.muted)
                        .small(),
                    |ui| {
                        for &hid in hidden {
                            if ui.button(&*tree.node(hid).name).clicked() {
                                nav = Some(hid);
                                ui.close_menu();
                            }
                        }
                    },
                );
            });
            let parent_id = chain[chain.len() - 2];
            let parent_r = self.tree_row(
                ui,
                tree,
                parent_id,
                1,
                pinned_w,
                true,
                false,
                has_checks,
                chrome,
            );
            if parent_r.clicked() {
                nav = Some(parent_id);
            }
            let cur_id = *chain.last().expect("non-empty chain");
            let _ = self.tree_row(
                ui,
                tree,
                cur_id,
                2,
                pinned_w,
                true,
                true,
                has_checks,
                chrome,
            );
        }

        ui.add_space(2.0);
        ui.separator();
        ui.add_space(2.0);

        const ROW_H: f32 = 20.0;
        const ROW_STEP: f32 = 22.0;
        let total_rows = self.tree_rows.len();
        let mut scroll_area = ScrollArea::vertical()
            .id_salt("spacemap-tree-scroll")
            .auto_shrink([false, false]);
        if self.scroll_to_selected {
            if let Some(target_idx) = self
                .selected
                .and_then(|sel| self.tree_rows.iter().position(|(id, _)| *id == sel))
            {
                let view_h = ui.available_height().max(ROW_STEP);
                let target_y = (target_idx as f32 * ROW_STEP - view_h * 0.4).max(0.0);
                scroll_area = scroll_area.vertical_scroll_offset(target_y);
            }
            self.scroll_to_selected = false;
        }
        scroll_area.show_rows(ui, ROW_H, total_rows, |ui, row_range| {
            ui.spacing_mut().item_spacing.y = 2.0;
            // Reserve small right gutter so floating scrollbars never cover right-aligned sizes.
            let row_w = (ui.available_width() - 6.0).max(80.0);
            for idx in row_range {
                let (id, depth) = self.tree_rows[idx];
                let resp = self.tree_row(
                    ui,
                    tree,
                    id,
                    usize::from(depth),
                    row_w,
                    false,
                    false,
                    has_checks,
                    chrome,
                );
                if resp.hovered() {
                    self.tree_hover = Some(id);
                }
                if resp.double_clicked() {
                    if tree.node(id).is_dir {
                        nav = Some(id);
                    } else {
                        action = Some(ExplorerAction::Open(tree.path(id)));
                    }
                } else if resp.clicked() && marks_on_click(&resp) {
                    self.toggle_checked(id);
                } else if resp.clicked() {
                    self.selected = Some(id);
                    if tree.node(id).is_dir {
                        if !self.expanded.remove(&id) {
                            self.expanded.insert(id);
                        }
                        self.expanded_gen = self.expanded_gen.wrapping_add(1);
                    }
                }
                if resp.secondary_clicked() {
                    self.context_node = Some(id);
                }
                if let Some(a) = self.context_menu(&resp, tree) {
                    action = Some(a);
                }
            }
        });

        if let Some(id) = nav {
            self.navigate(id);
        }
        action
    }

    #[allow(clippy::too_many_arguments)]
    fn tree_row(
        &self,
        ui: &mut Ui,
        tree: &SpaceTree,
        id: NodeId,
        depth: usize,
        width: f32,
        pinned: bool,
        current: bool,
        has_checks: bool,
        chrome: &ChromeColors,
    ) -> egui::Response {
        let node = tree.node(id);
        let (r, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click());
        let p = ui.painter_at(r);
        let lit = !self.faded(id);
        let hl = self.hovered.is_some_and(|h| h == id) || resp.hovered();
        let is_checked = self.checked.contains(&id);
        if self.selected == Some(id) || current {
            p.rect_filled(r, Rounding::same(4.0), self.palette.active_bg);
        } else if hl {
            p.rect_filled(r, Rounding::same(4.0), self.palette.hover_bg);
        }
        if is_checked {
            p.rect_filled(
                r,
                Rounding::same(4.0),
                self.palette.check.gamma_multiply(0.16),
            );
            let strip = ERect::from_min_size(
                Pos2::new(r.min.x, r.min.y + 2.0),
                Vec2::new(2.5, (r.height() - 4.0).max(2.0)),
            );
            p.rect_filled(strip, Rounding::same(1.0), self.palette.check);
        }
        if resp.hovered() && (!pinned || !current) {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        let check_gutter = if has_checks { 14.0 } else { 0.0 };
        if is_checked {
            paint_check(
                &p,
                Pos2::new(r.min.x + 8.5, r.center().y),
                4.5,
                self.palette.check,
            );
        }

        let text_col = if lit {
            chrome.text_primary
        } else {
            chrome.text_faded
        };

        let bytes = node.bytes(self.size_mode);
        let parent_bytes = if node.parent == NO_PARENT {
            bytes
        } else {
            tree.node(node.parent).bytes(self.size_mode)
        };
        let share = if parent_bytes == 0 {
            0.0
        } else {
            bytes as f32 / parent_bytes as f32
        };
        let size_txt = format::bytes(bytes);
        let font = FontId::proportional(12.0);
        // Narrow panels drop the share bar first so the filename column stays legible.
        let show_bar = width >= 200.0;
        let bar_w = if !show_bar {
            0.0
        } else if width < 260.0 {
            24.0
        } else {
            42.0
        };
        let size_w = 58.0;
        let right_col_x = if show_bar {
            let bar = ERect::from_min_size(
                Pos2::new(r.max.x - size_w - bar_w - 8.0, r.center().y - 3.0),
                Vec2::new(bar_w, 6.0),
            );
            p.rect_filled(bar, Rounding::same(2.0), chrome.bar_track);
            let hue = top_hue_fast(tree, self.view_root, id, &self.top_hue_map);
            let fill = if self.color == ColorMode::Folder {
                c32(color::folder_hue(hue))
            } else {
                c32(self.node_rgb(tree, id, hue))
            };
            let fill_w = (bar_w * share.clamp(0.0, 1.0)).max(if share > 0.0 { 1.5 } else { 0.0 });
            p.rect_filled(
                ERect::from_min_size(bar.min, Vec2::new(fill_w.min(bar_w), 6.0)),
                Rounding::same(2.0),
                fill,
            );
            bar.min.x
        } else {
            r.max.x - size_w - 6.0
        };
        p.text(
            Pos2::new(r.max.x - 4.0, r.center().y),
            Align2::RIGHT_CENTER,
            &size_txt,
            font.clone(),
            if lit {
                self.palette.muted
            } else {
                chrome.text_faded
            },
        );

        let indent_step = if pinned { 8.0 } else { 11.0 };
        let max_indent = (right_col_x - r.min.x - check_gutter - 68.0).max(0.0);
        let x = r.min.x + 5.0 + check_gutter + (depth.min(12) as f32 * indent_step).min(max_indent);
        if node.is_dir && !pinned {
            let open = self.expanded.contains(&id);
            let cy = r.center().y;
            let tri = if open {
                vec![
                    Pos2::new(x, cy - 2.5),
                    Pos2::new(x + 7.0, cy - 2.5),
                    Pos2::new(x + 3.5, cy + 2.5),
                ]
            } else {
                vec![
                    Pos2::new(x + 1.0, cy - 3.5),
                    Pos2::new(x + 6.0, cy),
                    Pos2::new(x + 1.0, cy + 3.5),
                ]
            };
            p.add(egui::Shape::convex_polygon(
                tri,
                self.palette.muted,
                Stroke::NONE,
            ));
        }

        let name_x = x + if pinned { 0.0 } else { 11.0 };
        let name = if id == ROOT {
            tree.root_path().to_string_lossy().into_owned()
        } else {
            node.name.to_string()
        };
        let avail_name = (right_col_x - name_x - 6.0).max(0.0);
        let fit = fit_text(ui, &name, &font, avail_name);
        let truncated = fit.as_deref() != Some(name.as_str());
        if let Some(fit) = fit {
            let col = if pinned && !current {
                self.palette.accent
            } else {
                text_col
            };
            p.text(
                Pos2::new(name_x, r.center().y),
                Align2::LEFT_CENTER,
                fit,
                font,
                col,
            );
        }
        if truncated {
            resp.on_hover_text(format!(
                "{}\n{} (on disk: {})",
                tree.path(id).to_string_lossy(),
                format::bytes(node.size),
                format::bytes(node.on_disk),
            ))
        } else {
            resp
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ChromeColors {
    text_primary: Color32,
    text_faded: Color32,
    panel_border: Color32,
    bar_track: Color32,
    segment_bg: Color32,
    rings_center_bg: Color32,
    rings_center_hover_bg: Color32,
    rings_center_fg: Color32,
    rings_center_muted: Color32,
}

impl ChromeColors {
    fn from(ui: &Ui, palette: &Palette) -> Self {
        let panel_rgb = [
            palette.panel_bg.r(),
            palette.panel_bg.g(),
            palette.panel_bg.b(),
        ];
        let is_dark = color::luminance(panel_rgb) < 0.35;
        let visuals = ui.visuals();
        let visuals_match = visuals.dark_mode == is_dark;

        let text_primary = if visuals_match {
            visuals.text_color()
        } else if is_dark {
            Color32::from_gray(236)
        } else {
            Color32::from_gray(28)
        };
        let text_rgb = [text_primary.r(), text_primary.g(), text_primary.b()];
        let text_faded = c32(color::mix(text_rgb, panel_rgb, 0.56));
        let panel_border = if visuals_match {
            visuals.widgets.noninteractive.bg_stroke.color
        } else if is_dark {
            c32(color::mix(panel_rgb, [255, 255, 255], 0.12))
        } else {
            c32(color::mix(panel_rgb, [0, 0, 0], 0.14))
        };
        let bar_track = if is_dark {
            c32(color::mix(panel_rgb, [255, 255, 255], 0.11))
        } else {
            c32(color::mix(panel_rgb, [0, 0, 0], 0.09))
        };
        let segment_bg = if is_dark {
            c32(color::mix(panel_rgb, [0, 0, 0], 0.24))
        } else {
            c32(color::mix(panel_rgb, [0, 0, 0], 0.06))
        };

        let rings_center_rgb = if is_dark {
            color::mix(panel_rgb, [255, 255, 255], 0.08)
        } else {
            [38, 41, 48]
        };
        let rings_center_hover_rgb = if is_dark {
            color::mix(panel_rgb, [255, 255, 255], 0.15)
        } else {
            [52, 56, 66]
        };
        let rings_fg_rgb = color::text_on(rings_center_rgb);
        let rings_muted_rgb = color::mix(rings_fg_rgb, rings_center_rgb, 0.28);

        Self {
            text_primary,
            text_faded,
            panel_border,
            bar_track,
            segment_bg,
            rings_center_bg: c32(rings_center_rgb),
            rings_center_hover_bg: c32(rings_center_hover_rgb),
            rings_center_fg: c32(rings_fg_rgb),
            rings_center_muted: c32(rings_muted_rgb),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BodyLayout {
    left: ERect,
    center: ERect,
    right: ERect,
    status: ERect,
    show_left: bool,
    show_right: bool,
}

/// Computes non-overlapping, non-inverted rectangles for the 3-column explorer body and status bar.
fn compute_body_layout(avail: ERect, tree_panel_open: bool) -> BodyLayout {
    const STATUS_H: f32 = 22.0;
    const STATUS_GAP: f32 = 4.0;
    const COL_GAP: f32 = 6.0;
    const COLLAPSED_TREE_W: f32 = 28.0;

    let min_x = avail.min.x;
    let min_y = avail.min.y;
    let max_x = avail.max.x.max(min_x);
    let max_y = avail.max.y.max(min_y);
    let total_h = max_y - min_y;
    let total_w = max_x - min_x;

    let (body_max_y, status_min_y) = if total_h <= STATUS_H + STATUS_GAP {
        (min_y, min_y)
    } else {
        let b = max_y - STATUS_H - STATUS_GAP;
        (b, b + STATUS_GAP)
    };
    let status = ERect::from_min_max(Pos2::new(min_x, status_min_y), Pos2::new(max_x, max_y));

    let (show_left, show_right, left_w, right_w) = if total_w < 300.0 {
        // Ultra-narrow viewport: give all horizontal room to the visualization canvas.
        (false, false, 0.0, 0.0)
    } else if total_w < 540.0 {
        let rw = if tree_panel_open {
            (total_w * 0.28).clamp(110.0, 150.0)
        } else {
            COLLAPSED_TREE_W
        };
        let lw = (total_w * 0.28).clamp(110.0, 150.0);
        if lw + rw + 2.0 * COL_GAP + 140.0 <= total_w {
            (true, true, lw, rw)
        } else {
            (false, true, 0.0, rw.min((total_w - 140.0 - COL_GAP).max(COLLAPSED_TREE_W)))
        }
    } else {
        let mut lw = (total_w * 0.18).clamp(156.0, SIDEBAR_W);
        let mut rw = if tree_panel_open {
            (total_w * 0.22).clamp(176.0, TREE_W)
        } else {
            COLLAPSED_TREE_W
        };
        let min_center = (total_w * 0.42).min(240.0);
        let max_sides = (total_w - min_center - 2.0 * COL_GAP).max(0.0);
        if lw + rw > max_sides {
            if tree_panel_open {
                let scale = max_sides / (lw + rw).max(1.0);
                lw = (lw * scale).max(120.0);
                rw = (rw * scale).max(130.0);
                if lw + rw > max_sides {
                    let excess = lw + rw - max_sides;
                    lw = (lw - excess * 0.5).max(0.0);
                    rw = (rw - excess * 0.5).max(0.0);
                }
            } else {
                lw = (max_sides - rw).max(0.0);
            }
        }
        (true, true, lw, rw)
    };

    let left = ERect::from_min_max(
        Pos2::new(min_x, min_y),
        Pos2::new((min_x + left_w).min(max_x), body_max_y),
    );
    let right = ERect::from_min_max(
        Pos2::new((max_x - right_w).max(left.max.x), min_y),
        Pos2::new(max_x, body_max_y),
    );
    let center_min_x = if show_left {
        (left.max.x + COL_GAP).min(right.min.x)
    } else {
        min_x
    };
    let center_max_x = if show_right {
        (right.min.x - COL_GAP).max(center_min_x)
    } else {
        max_x
    };
    let center = ERect::from_min_max(
        Pos2::new(center_min_x, min_y),
        Pos2::new(center_max_x, body_max_y),
    );

    BodyLayout {
        left,
        center,
        right,
        status,
        show_left,
        show_right,
    }
}

/// Shrinks `r` by `amt` on all sides without ever producing an inverted rectangle.
fn safe_shrink(r: ERect, amt: f32) -> ERect {
    let dx = amt.min(r.width() * 0.5).max(0.0);
    let dy = amt.min(r.height() * 0.5).max(0.0);
    ERect::from_min_max(
        Pos2::new(r.min.x + dx, r.min.y + dy),
        Pos2::new((r.max.x - dx).max(r.min.x + dx), (r.max.y - dy).max(r.min.y + dy)),
    )
}

/// Horizontal space offered to a folder header segment: only reserves space for the trailing
/// size label on the last segment when at least 34 px still remain for the folder name itself.
fn header_segment_room(avail_w: f32, size_w: f32, is_last: bool) -> f32 {
    if is_last && avail_w - (size_w + 10.0) >= 34.0 {
        avail_w - (size_w + 10.0)
    } else {
        avail_w
    }
}

/// Maximum horizontal width for a centered label inside a ring segment at angle `angle` (0 = 12 o'clock),
/// accounting for both angular arc span and radial ring thickness so side labels never bleed across rings.
fn ring_label_max_width(arc: f32, rw: f32, angle: f64, label_h: f32) -> Option<f32> {
    if arc < 36.0 || rw < label_h + 4.0 {
        return None;
    }
    let s_abs = angle.sin().abs() as f32;
    let c_abs = angle.cos().abs() as f32;
    let radial_avail = rw - 6.0;
    let tang_avail = arc - 8.0;
    if label_h * c_abs > radial_avail || label_h * s_abs > tang_avail {
        return None;
    }
    let radial_bound = if s_abs > 0.05 {
        (radial_avail - label_h * c_abs) / s_abs
    } else {
        f32::INFINITY
    };
    let tang_bound = if c_abs > 0.05 {
        (tang_avail - label_h * s_abs) / c_abs
    } else {
        f32::INFINITY
    };
    let max_w = radial_bound.min(tang_bound).min(130.0);
    (max_w >= 26.0).then_some(max_w)
}

fn paint_ring_arc_fill(
    painter: &egui::Painter,
    center: Pos2,
    inner: f32,
    outer: f32,
    a0: f64,
    a1: f64,
    fill: Color32,
) {
    if a1 <= a0 || outer <= inner {
        return;
    }
    let point =
        |a: f64, r: f32| Pos2::new(center.x + (a.sin() as f32) * r, center.y - (a.cos() as f32) * r);
    let steps = (((a1 - a0) * f64::from(outer) / 4.0).ceil() as usize).clamp(1, 256);
    let mut mesh = egui::Mesh::default();
    for k in 0..=steps {
        let a = a0 + (a1 - a0) * k as f64 / steps as f64;
        mesh.colored_vertex(point(a, inner), fill);
        mesh.colored_vertex(point(a, outer), fill);
    }
    for k in 0..steps as u32 {
        let i = 2 * k;
        mesh.add_triangle(i, i + 1, i + 2);
        mesh.add_triangle(i + 1, i + 3, i + 2);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_ring_arc_stroke(
    painter: &egui::Painter,
    center: Pos2,
    inner: f32,
    outer: f32,
    a0: f64,
    a1: f64,
    stroke: Stroke,
) {
    if a1 <= a0 || outer <= inner {
        return;
    }
    let point =
        |a: f64, r: f32| Pos2::new(center.x + (a.sin() as f32) * r, center.y - (a.cos() as f32) * r);
    let steps = (((a1 - a0) * f64::from(outer) / 4.0).ceil() as usize).clamp(1, 256);
    let mut pts = Vec::with_capacity((steps + 1) * 2 + 1);
    for k in 0..=steps {
        let a = a0 + (a1 - a0) * k as f64 / steps as f64;
        pts.push(point(a, outer));
    }
    for k in (0..=steps).rev() {
        let a = a0 + (a1 - a0) * k as f64 / steps as f64;
        pts.push(point(a, inner));
    }
    painter.add(egui::Shape::closed_line(pts, stroke));
}

fn icon_button(
    ui: &mut Ui,
    size: Vec2,
    enabled: bool,
    tooltip: &str,
    palette: &Palette,
    chrome: &ChromeColors,
    paint_icon: fn(&egui::Painter, Pos2, f32, Color32),
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let bg = if !enabled {
            Color32::TRANSPARENT
        } else if resp.is_pointer_button_down_on() {
            palette.active_bg
        } else if resp.hovered() {
            palette.hover_bg
        } else {
            chrome.segment_bg
        };
        let border = if enabled && resp.hovered() {
            palette.accent.gamma_multiply(0.55)
        } else if enabled {
            chrome.panel_border
        } else {
            chrome.panel_border.gamma_multiply(0.45)
        };
        ui.painter().rect_filled(rect, Rounding::same(5.0), bg);
        ui.painter()
            .rect_stroke(rect, Rounding::same(5.0), Stroke::new(1.0_f32, border));
        let fg = if !enabled {
            chrome.text_faded
        } else if resp.hovered() {
            chrome.text_primary
        } else {
            palette.muted
        };
        paint_icon(ui.painter(), rect.center(), size.x.min(size.y) * 0.24, fg);
    }
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text(tooltip)
}

fn paint_chevron_left(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.6_f32, col);
    p.line_segment([Pos2::new(c.x + s * 0.45, c.y - s), Pos2::new(c.x - s * 0.55, c.y)], stroke);
    p.line_segment([Pos2::new(c.x - s * 0.55, c.y), Pos2::new(c.x + s * 0.45, c.y + s)], stroke);
}

fn paint_chevron_right(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.6_f32, col);
    p.line_segment([Pos2::new(c.x - s * 0.45, c.y - s), Pos2::new(c.x + s * 0.55, c.y)], stroke);
    p.line_segment([Pos2::new(c.x + s * 0.55, c.y), Pos2::new(c.x - s * 0.45, c.y + s)], stroke);
}

fn paint_arrow_up(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.6_f32, col);
    p.line_segment([Pos2::new(c.x, c.y + s), Pos2::new(c.x, c.y - s * 0.85)], stroke);
    p.line_segment([Pos2::new(c.x - s * 0.8, c.y - s * 0.1), Pos2::new(c.x, c.y - s * 0.9)], stroke);
    p.line_segment([Pos2::new(c.x + s * 0.8, c.y - s * 0.1), Pos2::new(c.x, c.y - s * 0.9)], stroke);
}

fn paint_sliders(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.4_f32, col);
    let w = s * 1.1;
    let y0 = c.y - s * 0.65;
    let y1 = c.y;
    let y2 = c.y + s * 0.65;
    p.line_segment([Pos2::new(c.x - w, y0), Pos2::new(c.x + w, y0)], stroke);
    p.line_segment([Pos2::new(c.x - w, y1), Pos2::new(c.x + w, y1)], stroke);
    p.line_segment([Pos2::new(c.x - w, y2), Pos2::new(c.x + w, y2)], stroke);
    p.circle_filled(Pos2::new(c.x - w * 0.35, y0), 1.8, col);
    p.circle_filled(Pos2::new(c.x + w * 0.4, y1), 1.8, col);
    p.circle_filled(Pos2::new(c.x - w * 0.1, y2), 1.8, col);
}

fn paint_close(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.5_f32, col);
    let d = s * 0.8;
    p.line_segment([Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)], stroke);
    p.line_segment([Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)], stroke);
}

fn paint_check(p: &egui::Painter, c: Pos2, s: f32, col: Color32) {
    let stroke = Stroke::new(1.6_f32, col);
    p.line_segment(
        [Pos2::new(c.x - s * 0.85, c.y + s * 0.05), Pos2::new(c.x - s * 0.15, c.y + s * 0.7)],
        stroke,
    );
    p.line_segment(
        [Pos2::new(c.x - s * 0.15, c.y + s * 0.7), Pos2::new(c.x + s * 0.85, c.y - s * 0.65)],
        stroke,
    );
}

/// Drops a large `SpaceTree` on a background thread so rescans never stall the UI thread on dealloc.
fn drop_tree_off_thread(old: Option<Arc<SpaceTree>>) {
    let Some(prev) = old else { return };
    if prev.len() >= 10_000 && Arc::strong_count(&prev) == 1 {
        let _ = std::thread::Builder::new()
            .name("spacemap-drop-tree".into())
            .spawn(move || drop(prev));
    }
}

/// Ctrl+click (Cmd on macOS) or Shift+click marks an item instead of focusing it.
fn marks_on_click(resp: &egui::Response) -> bool {
    resp.ctx.input(|i| i.modifiers.command || i.modifiers.shift)
}

fn tile_is_faded(ex: &SpaceExplorer, t: &map::Tile) -> bool {
    match t.kind {
        TileKind::Rest { .. } => ex.selection.is_some(),
        _ => ex.faded(t.node),
    }
}

/// O(depth) lookup for the top-level item hue under `root` using the per-frame map.
fn top_hue_fast(tree: &SpaceTree, root: NodeId, id: NodeId, top_map: &HashMap<NodeId, u16>) -> u16 {
    let mut top = None;
    for a in tree.ancestors(id) {
        if a == root {
            break;
        }
        top = Some(a);
    }
    top.and_then(|t| top_map.get(&t).copied()).unwrap_or(0)
}

/// The four rectangles of `outer` not covered by `inner`.
fn outside(outer: ERect, inner: ERect) -> [ERect; 4] {
    let i = inner.intersect(outer);
    [
        ERect::from_min_max(outer.min, Pos2::new(outer.max.x, i.min.y)),
        ERect::from_min_max(Pos2::new(outer.min.x, i.max.y), outer.max),
        ERect::from_min_max(Pos2::new(outer.min.x, i.min.y), Pos2::new(i.min.x, i.max.y)),
        ERect::from_min_max(Pos2::new(i.max.x, i.min.y), Pos2::new(outer.max.x, i.max.y)),
    ]
}

fn text_width(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.fonts(|f| {
        f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x
    })
}

/// `text`, shortened with an ellipsis to fit `max_w` points; None when not even "x…" fits.
fn fit_text(ui: &Ui, text: &str, font: &FontId, max_w: f32) -> Option<String> {
    if max_w < 14.0 {
        return None;
    }
    if text_width(ui, text, font) <= max_w {
        return Some(text.to_owned());
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "…";
        if text_width(ui, &cand, font) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    (lo >= 2).then(|| chars[..lo].iter().collect::<String>() + "…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;

    fn frame(ctx: &Context, ex: &mut SpaceExplorer, tree: Option<Arc<SpaceTree>>) {
        let input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let mut tree = tree;
        let _ = ctx.run(input, |ctx| {
            if let Some(t) = tree.take() {
                ex.set_tree(t, ctx);
            }
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ex.show(ui);
            });
        });
    }

    #[test]
    fn renders_every_view_and_colour_headlessly() {
        let ctx = Context::default();
        let mut ex = SpaceExplorer::new();
        ex.persist_snapshots = false;
        ex.snapshot_base =
            Some(std::env::temp_dir().join(format!("spacemap-ui-{}", std::process::id())));
        let tree = Arc::new(sample());
        frame(&ctx, &mut ex, Some(Arc::clone(&tree)));
        for _ in 0..200 {
            frame(&ctx, &mut ex, None);
            if ex.ideas_ready() && ex.diff_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ex.ideas_ready() && ex.diff_ready());
        for view in [ViewKind::Map, ViewKind::Rings, ViewKind::Bands] {
            for color in [ColorMode::Folder, ColorMode::Age, ColorMode::Change] {
                ex.view = view;
                ex.color = color;
                frame(&ctx, &mut ex, None);
                frame(&ctx, &mut ex, None);
            }
        }
        ex.view = ViewKind::Map;
        frame(&ctx, &mut ex, None);
        assert!(!ex.map_layout.tiles.is_empty());
        let games = tree.find_rel("Games").unwrap();
        assert!(ex.screen_rect_of(games).is_some());

        // Search lights matches; the texture is re-rendered for the new selection.
        let before = ex.tex_key;
        ex.set_query(">500B");
        assert_eq!(ex.selection.as_ref().unwrap().items.len(), 1);
        frame(&ctx, &mut ex, None);
        assert_ne!(ex.tex_key, before);
        ex.set_query(">nonsense");
        assert!(ex.query_error.is_some());

        // Navigation: zoom in, up, back, forward.
        ex.navigate(games);
        assert_eq!(ex.view_root(), games);
        ex.go_up();
        assert_eq!(ex.view_root(), ROOT);
        ex.go_back();
        assert_eq!(ex.view_root(), games);
        ex.go_forward();
        assert_eq!(ex.view_root(), ROOT);

        // Size mode switch relayouts instantly.
        let gen = ex.layout_gen;
        ex.size_mode = SizeMode::OnDisk;
        ex.on_size_mode_changed();
        frame(&ctx, &mut ex, None);
        assert!(ex.layout_gen > gen);

        // Hover keeps the hovered branch; tree hover is honoured without a pointer.
        ex.set_hovered(Some(games));
        frame(&ctx, &mut ex, None);
        assert_eq!(ex.hovered, Some(games));
    }

    fn ready(ctx: &Context, ex: &mut SpaceExplorer, tree: Arc<SpaceTree>) {
        frame(ctx, ex, Some(tree));
        for _ in 0..400 {
            frame(ctx, ex, None);
            if ex.ideas_ready() && ex.diff_ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("background work did not finish");
    }

    fn quiet_explorer(tag: &str) -> SpaceExplorer {
        let mut ex = SpaceExplorer::new();
        ex.persist_snapshots = false;
        ex.snapshot_base =
            Some(std::env::temp_dir().join(format!("spacemap-ui-{tag}-{}", std::process::id())));
        ex
    }

    #[test]
    fn marking_select_all_and_recycle_follow_the_host_rules() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("mark");
        // The host protects Photos (think C:\Windows): it can be seen but not marked.
        ex.set_checkable(|p| !p.to_string_lossy().contains("Photos"));
        let tree = Arc::new(sample());
        ready(&ctx, &mut ex, Arc::clone(&tree));
        let big = tree.find_rel("Games/Steam/big.pak").unwrap();
        let photo = tree.find_rel("Photos/a.jpg").unwrap();

        ex.toggle_checked(big);
        ex.toggle_checked(photo); // refused
        assert_eq!(ex.checked_count(), 1);
        assert_eq!(
            ex.actions.pop(),
            Some(ExplorerAction::Checked(vec![tree.path(big)]))
        );
        assert!(ex.actions.is_empty(), "a refused mark sends nothing");
        assert_eq!(ex.checked_bytes(), 900);

        // Select all takes the filter's matches the host allows.
        ex.clear_checked();
        ex.set_query(">20B");
        let added = ex.check_all_matches();
        let names: Vec<String> = ex
            .checked_paths()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(added, names.len());
        assert!(names.contains(&"Steam".to_owned()) || names.contains(&"big.pak".to_owned()));
        assert!(!names.iter().any(|n| n == "a.jpg" || n == "Photos"));

        // Del asks the host to recycle the selection; nothing is removed until the host says so.
        ex.actions.clear();
        ex.request_recycle(ex.checked.clone());
        let Some(ExplorerAction::Recycle(paths)) = ex.actions.pop() else {
            panic!("no recycle request")
        };
        assert_eq!(paths.len(), added);
        assert_eq!(ex.tree().unwrap().root().size, 1300);

        // The host moved them: they leave the map, totals and the selection without a rescan.
        let moved = ex.remove_paths(&paths, &ctx);
        assert_eq!(moved, paths.len());
        let t = ex.tree().unwrap();
        assert!(t.root().size < 1300);
        assert_eq!(ex.checked_count(), 0);
        assert!(
            !ex.ideas_ready(),
            "ideas are recomputed for the smaller tree"
        );
        frame(&ctx, &mut ex, None);
        assert_eq!(ex.remove_paths(&paths, &ctx), 0, "already gone");
    }

    #[test]
    fn host_selection_mirrors_without_echo_and_settings_round_trip() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("mirror");
        let tree = Arc::new(sample());
        ready(&ctx, &mut ex, Arc::clone(&tree));
        let notes = tree.path(tree.find_rel("notes.txt").unwrap());
        ex.set_checked_paths(&[notes.clone(), PathBuf::from("/elsewhere/x")]);
        assert_eq!(ex.checked_paths(), vec![notes]);
        assert!(ex.actions.is_empty());

        ex.view = ViewKind::Rings;
        ex.color = ColorMode::Age;
        ex.size_mode = SizeMode::OnDisk;
        ex.tree_panel_open = false;
        let saved = ex.settings();
        let mut other = SpaceExplorer::new();
        other.apply_settings(&saved);
        assert_eq!(other.settings(), saved);
        assert_eq!(other.view, ViewKind::Rings);
        other.apply_settings("view=nonsense;garbage;color=change");
        assert_eq!(other.view, ViewKind::Rings);
        assert_eq!(other.color, ColorMode::Change);

        // A frame where nothing changes asks the host for nothing.
        let input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            ..Default::default()
        };
        let mut got = vec![ExplorerAction::SettingsChanged];
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| got = ex.show(ui));
        });
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn external_duplicate_check_reads_no_files_and_offers_verification() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("dups");
        ex.verify_duplicates_externally = true;
        let mut b = crate::tree::SpaceTreeBuilder::new("/nowhere", "N").scanned_at(1_000);
        b.add_file(ROOT, "a.mkv", 64 << 20, 64 << 20, 10);
        b.add_file(ROOT, "b.mkv", 64 << 20, 64 << 20, 20);
        ready(&ctx, &mut ex, Arc::new(b.finish()));
        let dup = ex
            .ideas
            .iter()
            .find(|i| i.kind == IdeaKind::Duplicates)
            .unwrap();
        assert_eq!(dup.items, 2, "same size is enough for a likely copy");
        assert_eq!(dup.to_select.len(), 1, "the older file is the original");
    }

    #[test]
    fn fit_text_shortens_with_an_ellipsis() {
        let ctx = Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let font = FontId::proportional(12.0);
                assert_eq!(fit_text(ui, "abc", &font, 200.0).as_deref(), Some("abc"));
                let long = "a very long folder name that will not fit";
                let fit = fit_text(ui, long, &font, 80.0).unwrap();
                assert!(fit.ends_with('…') && fit.len() < long.len());
                assert!(text_width(ui, &fit, &font) <= 80.0);
                assert_eq!(fit_text(ui, long, &font, 5.0), None);
            });
        });
    }

    #[test]
    fn body_layout_never_inverts_or_overlaps() {
        let sizes = [
            (0.0, 0.0),
            (50.0, 20.0),
            (180.0, 120.0),
            (320.0, 240.0),
            (500.0, 340.0),
            (664.0, 340.0),
            (900.0, 600.0),
            (1600.0, 940.0),
        ];
        for (w, h) in sizes {
            let avail = ERect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(w, h));
            for tree_open in [false, true] {
                let l = compute_body_layout(avail, tree_open);
                for r in [l.left, l.center, l.right, l.status] {
                    assert!(
                        r.min.x <= r.max.x && r.min.y <= r.max.y,
                        "inverted rect {r:?} for {w}x{h} tree={tree_open}"
                    );
                    assert!(
                        r.min.x >= avail.min.x - 1e-3
                            && r.max.x <= avail.max.x + 1e-3
                            && r.min.y >= avail.min.y - 1e-3
                            && r.max.y <= avail.max.y + 1e-3,
                        "rect {r:?} escapes avail {avail:?}"
                    );
                }
                assert!(l.left.max.x <= l.center.min.x + 1e-3);
                assert!(l.center.max.x <= l.right.min.x + 1e-3);
                assert!(l.center.max.y <= l.status.min.y + 1e-3);
            }
        }
    }

    #[test]
    fn safe_shrink_never_inverts_tiny_rects() {
        for (w, h) in [(0.0, 0.0), (1.0, 1.0), (2.0, 0.5), (10.0, 10.0)] {
            let r = safe_shrink(ERect::from_min_size(Pos2::ZERO, Vec2::new(w, h)), 2.0);
            assert!(r.min.x <= r.max.x && r.min.y <= r.max.y);
        }
    }

    #[test]
    fn ring_label_max_width_respects_radial_thickness_on_sides() {
        // At 12 o'clock (angle = 0), horizontal label runs tangentially along the arc.
        let top = ring_label_max_width(120.0, 42.0, 0.0, 12.0).unwrap();
        assert!(top > 100.0, "expected wide tangential fit at top, got {top}");
        // At 3 o'clock (angle = pi/2), horizontal label runs radially across rw.
        let side = ring_label_max_width(120.0, 42.0, std::f64::consts::FRAC_PI_2, 12.0).unwrap();
        assert!(
            side <= 42.0 - 6.0 + 1e-3,
            "side label width {side} must stay inside ring thickness"
        );
        // Too thin ring never fits a label.
        assert_eq!(ring_label_max_width(120.0, 14.0, 0.0, 12.0), None);
    }

    #[test]
    fn renders_compact_light_and_dark_themes_without_panic() {
        let tree = Arc::new(sample());
        for (dark, w, h) in [
            (false, 664.0, 340.0),
            (true, 664.0, 340.0),
            (false, 180.0, 120.0),
            (true, 48.0, 48.0),
        ] {
            let ctx = Context::default();
            ctx.set_visuals(if dark {
                egui::Visuals::dark()
            } else {
                egui::Visuals::light()
            });
            let mut ex = quiet_explorer(if dark { "dark-compact" } else { "light-compact" });
            if !dark {
                ex.palette = Palette {
                    panel_bg: Color32::from_rgb(245, 246, 249),
                    muted: Color32::from_rgb(100, 106, 118),
                    accent: Color32::from_rgb(35, 110, 220),
                    active_bg: Color32::from_rgb(220, 232, 250),
                    hover_bg: Color32::from_rgb(232, 236, 244),
                    check: Color32::from_rgb(210, 130, 20),
                    danger: Color32::from_rgb(200, 45, 45),
                };
            }
            let input = egui::RawInput {
                screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                ..Default::default()
            };
            let _ = ctx.run(input.clone(), |ctx| {
                ex.set_tree(Arc::clone(&tree), ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = ex.show(ui);
                });
            });
            ex.set_query(">500B");
            for view in [ViewKind::Map, ViewKind::Rings, ViewKind::Bands] {
                for color in [ColorMode::Folder, ColorMode::Age, ColorMode::Change] {
                    ex.view = view;
                    ex.color = color;
                    let _ = ctx.run(input.clone(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let _ = ex.show(ui);
                        });
                    });
                }
            }
        }
    }

    #[test]
    fn set_tree_clears_stale_ids_and_rest_tile_is_safe_to_ctrl_click() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("rest-safe");

        // Build a tree with 1 huge file + 500 tiny files so a TileKind::Rest tile is created.
        let mut b = crate::tree::SpaceTreeBuilder::new("/x", "x").scanned_at(1_000);
        let folder = b.add_dir(ROOT, "Mix", 0);
        b.add_file(folder, "huge.bin", 1_000_000, 1_000_000, 100);
        for i in 0..500 {
            b.add_file(folder, format!("tiny{i}"), 1, 1, 100);
        }
        let big_tree = Arc::new(b.finish());
        ready(&ctx, &mut ex, Arc::clone(&big_tree));
        frame(&ctx, &mut ex, None);

        // Locate the Rest tile on screen and simulate Ctrl+click on its centre.
        let rest_tile = ex
            .map_layout
            .tiles
            .iter()
            .find(|t| matches!(t.kind, TileKind::Rest { .. }))
            .expect("rest tile");
        let (map_rect, ppp) = ex.last_map.expect("last_map");
        let center_pt = Pos2::new(
            map_rect.min.x + (rest_tile.rect.x0 + rest_tile.rect.x1) * 0.5 / ppp,
            map_rect.min.y + (rest_tile.rect.y0 + rest_tile.rect.y1) * 0.5 / ppp,
        );
        let click_input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            modifiers: egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            },
            events: vec![
                egui::Event::PointerMoved(center_pt),
                egui::Event::PointerButton {
                    pos: center_pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers {
                        ctrl: true,
                        command: true,
                        ..Default::default()
                    },
                },
                egui::Event::PointerButton {
                    pos: center_pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers {
                        ctrl: true,
                        command: true,
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(click_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ex.show(ui);
            });
        });
        assert_eq!(
            ex.checked_count(),
            0,
            "Ctrl+clicking a Rest tile must never mark its parent folder"
        );
        assert_eq!(ex.hovered, None);

        // Right-clicking a Rest tile must clear any stale context_node rather than acting on a previous node.
        let huge = big_tree.find_rel("Mix/huge.bin").unwrap();
        ex.context_node = Some(huge);
        let rclick_input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![
                egui::Event::PointerMoved(center_pt),
                egui::Event::PointerButton {
                    pos: center_pt,
                    button: egui::PointerButton::Secondary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos: center_pt,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(rclick_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ex.show(ui);
            });
        });
        assert_eq!(
            ex.context_node, None,
            "Right-clicking a Rest tile must clear stale context_node"
        );

        // Now set stale IDs from big_tree and switch to a much smaller tree: must not panic.
        ex.context_node = Some(400);
        ex.tree_hover = Some(400);
        let mut small_b = crate::tree::SpaceTreeBuilder::new("/small", "small").scanned_at(2_000);
        small_b.add_file(ROOT, "only.txt", 42, 4096, 500);
        ready(&ctx, &mut ex, Arc::new(small_b.finish()));
        assert_eq!(ex.context_node, None);
        assert_eq!(ex.tree_hover, None);
        frame(&ctx, &mut ex, None);
    }

    #[test]
    fn header_segment_room_prioritizes_folder_name_on_narrow_strips() {
        // Wide strip: reserves size_w + 10 for the trailing size.
        assert_eq!(header_segment_room(140.0, 48.0, true), 82.0);
        // Medium-narrow strip: reserving size would leave < 34px for the name, so give full width to the name.
        assert_eq!(header_segment_room(72.0, 48.0, true), 72.0);
        // Non-last segment never reserves trailing size.
        assert_eq!(header_segment_room(140.0, 48.0, false), 140.0);
    }

    #[test]
    fn search_typing_schedules_debounce_repaint_and_enter_applies_immediately() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("search-debounce");
        ready(&ctx, &mut ex, Arc::new(sample()));

        // Focus search box, type "*.pak", and check that egui schedules a timed repaint.
        ex.focus_search = true;
        frame(&ctx, &mut ex, None);
        let type_input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Text("*.pak".to_owned())],
            ..Default::default()
        };
        let out = ctx.run(type_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ex.show(ui);
            });
        });
        assert_eq!(ex.query_text, "*.pak");
        assert!(ex.query_dirty_at.is_some());
        let repaint_delay = out
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .unwrap_or(Duration::MAX);
        assert!(
            repaint_delay <= Duration::from_millis(250),
            "typing in search must schedule debounce repaint, got {repaint_delay:?}"
        );

        // Pressing Enter while focused applies the filter immediately without waiting for debounce.
        let enter_input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let _ = ctx.run(enter_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = ex.show(ui);
            });
        });
        assert!(ex.query_dirty_at.is_none());
        assert!(
            ex.selection.as_ref().is_some_and(|s| !s.items.is_empty()),
            "Enter must immediately apply search query"
        );
    }

    #[test]
    fn navigate_path_focus_path_and_clear_tree_sync_cleanly() {
        let ctx = Context::default();
        let mut ex = quiet_explorer("path-sync");
        let tree = Arc::new(sample());
        ready(&ctx, &mut ex, Arc::clone(&tree));

        let steam_id = tree.find_rel("Games/Steam").unwrap();
        let big_id = tree.find_rel("Games/Steam/big.pak").unwrap();
        let photo_id = tree.find_rel("Photos/a.jpg").unwrap();

        // navigate_path on a file navigates to its parent folder.
        assert!(ex.navigate_path(&tree.path(big_id)));
        assert_eq!(ex.view_root(), steam_id);

        // focus_path on an item outside current view_root zooms out to a common ancestor,
        // selects the target, expands its parents, and requests scroll.
        assert!(ex.focus_path(&tree.path(photo_id)));
        assert_eq!(ex.view_root(), ROOT);
        assert_eq!(ex.focused_path(), Some(tree.path(photo_id)));
        assert!(ex.expanded.contains(&tree.find_rel("Photos").unwrap()));
        assert!(ex.scroll_to_selected);

        // Unknown paths return false without disturbing state.
        assert!(!ex.navigate_path(std::path::Path::new("/does/not/exist")));
        assert!(!ex.focus_path(std::path::Path::new("/does/not/exist")));

        // clear_tree resets everything cleanly.
        ex.clear_tree();
        assert!(!ex.has_tree());
        assert_eq!(ex.focused_path(), None);
        assert_eq!(ex.view_root_path(), None);
        assert_eq!(ex.checked_count(), 0);
        frame(&ctx, &mut ex, None);
    }

    #[test]
    fn hundred_k_node_pipeline_and_virtualized_tree_frame_stay_fast() {
        let now = 2_000_000_000;
        let t0 = Instant::now();
        let mut b = crate::tree::SpaceTreeBuilder::new("/bench", "bench").scanned_at(now);
        b.reserve(100_500);
        for d in 0..200u32 {
            let dir = b.add_dir(ROOT, format!("folder_{d:03}"), now);
            for f in 0..500u32 {
                let ext = match f % 5 {
                    0 => "pak",
                    1 => "zip",
                    2 => "mp4",
                    3 => "rs",
                    _ => "bin",
                };
                let size = ((d as u64 + 1) * (f as u64 + 1)) * 1024;
                let mtime = if f % 7 == 0 {
                    now - 3 * crate::format::YEAR
                } else {
                    now - 10 * crate::format::DAY
                };
                b.add_file(dir, format!("file_{f:04}.{ext}"), size, size, mtime);
            }
        }
        let tree = Arc::new(b.finish());
        let build_ms = t0.elapsed().as_millis();
        assert_eq!(tree.len(), 100_201);

        // Layout + parallel cushion render at 1280x720.
        let t1 = Instant::now();
        let layout = map::layout(
            &tree,
            ROOT,
            Rect::new(0.0, 0.0, 1280.0, 720.0),
            &MapOptions::default(),
        );
        let layout_ms = t1.elapsed().as_millis();

        let t2 = Instant::now();
        let paint = Paint {
            tile_color: &|t| color::folder_hue(t.hue),
            tile_faded: &|_| false,
            header_color: &|h| color::folder_hue(h.hue),
            header_faded: &|_| false,
        };
        let mut rgba = Vec::new();
        cushion::render_into(
            &layout,
            1280,
            720,
            (0.0, 0.0),
            &CushionStyle::default(),
            &paint,
            &mut rgba,
        );
        let cushion_ms = t2.elapsed().as_millis();
        assert_eq!(rgba.len(), 1280 * 720 * 4);

        // Filter queries (numeric fast-path + glob extension + substring).
        let t3 = Instant::now();
        let q_num = filter::parse(">50MB").unwrap();
        let sel_num = filter::select(&tree, &q_num, SizeMode::Logical, now);
        let q_ext = filter::parse("*.zip|*.mp4").unwrap();
        let sel_ext = filter::select(&tree, &q_ext, SizeMode::Logical, now);
        let filter_ms = t3.elapsed().as_millis();
        assert!(!sel_num.items.is_empty() && !sel_ext.items.is_empty());

        // Single-pass ideas.
        let t4 = Instant::now();
        let ideas_list = ideas::compute(&tree, SizeMode::Logical, now, &ideas::same_size);
        let ideas_ms = t4.elapsed().as_millis();
        assert!(!ideas_list.is_empty());

        // Virtualized UI frame with expanded folders + hover must not re-rasterize cushion texture.
        let ctx = Context::default();
        let mut ex = quiet_explorer("bench-100k");
        frame(&ctx, &mut ex, Some(Arc::clone(&tree)));
        // Expand 20 folders (10,000 visible tree rows).
        for &kid in tree.children(ROOT).iter().take(20) {
            ex.expanded.insert(kid);
        }
        ex.expanded_gen = ex.expanded_gen.wrapping_add(1);
        frame(&ctx, &mut ex, None);
        assert!(ex.tree_rows.len() > 10_000);
        let tex_before = ex.tex_key;
        let layout_before = ex.layout_gen;
        let t5 = Instant::now();
        ex.set_hovered(Some(tree.children(ROOT)[0]));
        frame(&ctx, &mut ex, None);
        let hover_frame_ms = t5.elapsed().as_millis();
        assert_eq!(ex.tex_key, tex_before, "hover must not re-rasterize cushion");
        assert_eq!(ex.layout_gen, layout_before, "hover must not re-layout map");

        eprintln!(
            "100k-node timings: build={build_ms}ms layout={layout_ms}ms cushion={cushion_ms}ms filter(x2)={filter_ms}ms ideas={ideas_ms}ms hover_frame(10k rows)={hover_frame_ms}ms"
        );
    }
}
