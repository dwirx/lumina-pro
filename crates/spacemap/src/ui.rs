//! egui Space explorer: Map / Rings / Bands, colour modes, legend, search, clean-up ideas and a
//! tree that follows the map. Self-contained so Lumina Pro (and the demo) just call
//! [`SpaceExplorer::set_tree`] and [`SpaceExplorer::show`].

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, ColorImage, Context, FontId, Id, Layout, Pos2, Rect as ERect, RichText,
    Rounding, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Ui, UiBuilder, Vec2,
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
    Ideas(Vec<IdeaEntry>),
    Snapshots {
        list: Vec<(u64, PathBuf)>,
        baseline: Option<usize>,
        status: String,
    },
    Diff(Result<Arc<Diff>, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MapKey {
    tree: usize,
    root: NodeId,
    mode: SizeMode,
    w: usize,
    h: usize,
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
    snapshots: Vec<(u64, PathBuf)>,
    baseline: Option<usize>,
    snapshot_status: String,
    diff: Option<Arc<Diff>>,
    diff_pending: bool,
    diff_gen: u64,
    tx: Option<Sender<Work>>,
    rx: Option<Receiver<Work>>,

    map_key: Option<MapKey>,
    map_layout: MapLayout,
    layout_gen: u64,
    tex_key: Option<TexKey>,
    texture: Option<TextureHandle>,
    seg_key: Option<(usize, NodeId, SizeMode, u8)>,
    segments: Vec<Segment>,
    header_hits: Vec<(ERect, NodeId)>,

    hovered: Option<NodeId>,
    tree_hover: Option<NodeId>,
    selected: Option<NodeId>,
    scroll_to_selected: bool,
    expanded: HashSet<NodeId>,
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
            snapshots: Vec::new(),
            baseline: None,
            snapshot_status: String::new(),
            diff: None,
            diff_pending: false,
            diff_gen: 0,
            tx: None,
            rx: None,
            map_key: None,
            map_layout: MapLayout::default(),
            layout_gen: 0,
            tex_key: None,
            texture: None,
            seg_key: None,
            segments: Vec::new(),
            header_hits: Vec::new(),
            hovered: None,
            tree_hover: None,
            selected: None,
            scroll_to_selected: false,
            expanded: HashSet::new(),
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
        self.view_root = keep_path.and_then(|p| tree.find_rel(&p)).unwrap_or(ROOT);
        self.back.clear();
        self.forward.clear();
        self.selected = None;
        self.hovered = None;
        self.expanded.clear();
        self.clear_selection();
        self.query_text.clear();
        self.query_error = None;
        self.ideas.clear();
        self.snapshots.clear();
        self.baseline = None;
        self.diff = None;
        self.diff_gen += 1;
        self.map_key = None;
        self.seg_key = None;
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
                            let _ = tx.send(Work::Diff(res));
                        }
                        None => {
                            let _ = tx.send(Work::Diff(Err(String::new())));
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
                let _ = tx.send(Work::Ideas(entries));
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
        if self.selected.is_some_and(|id| !tree.contains(id)) {
            self.selected = None;
        }
        self.hovered = None;
        self.tree_hover = None;
        self.context_node = None;
        self.map_key = None;
        self.seg_key = None;
        self.tex_key = None;
        if self.active_idea.is_some() {
            self.clear_selection();
            self.query_text.clear();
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
                Work::Ideas(list) => {
                    self.ideas = list;
                    self.ideas_pending = false;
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
                Work::Diff(res) => {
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
                    self.diff_gen += 1;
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
        self.diff_pending = true;
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("spacemap-diff".into())
            .spawn(move || {
                let res = snapshot::load(&path)
                    .map(|s| Arc::new(Diff::compute(&tree, &s)))
                    .map_err(|e| format!("Could not read the earlier scan: {e}"));
                let _ = tx.send(Work::Diff(res));
                ctx.request_repaint();
            });
    }

    // ------------------------------------------------------------ navigation & selection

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
            for a in tree.ancestors(id).skip(1) {
                self.expanded.insert(a);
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
        let Some(tree) = self.tree.clone() else {
            ui.label("Scan a drive or folder to explore its space.");
            return std::mem::take(&mut self.actions);
        };
        let settings_before = self.settings();
        if let Some(t) = self.query_dirty_at {
            if t.elapsed() >= Duration::from_millis(220) {
                self.apply_query();
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
        }
        if self.ideas_pending || self.diff_pending {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        self.keyboard(ui);

        let mut action = None;
        self.top_bar(ui, &tree);
        ui.add_space(4.0);
        self.search_row(ui, &tree);
        ui.add_space(4.0);

        let avail = ui.available_rect_before_wrap();
        let status_h = 22.0;
        let body = ERect::from_min_max(
            avail.min,
            Pos2::new(
                avail.max.x,
                (avail.max.y - status_h).max(avail.min.y + 50.0),
            ),
        );
        // Side panels shrink on small windows so the map keeps most of the room.
        let sidebar_w = (body.width() * 0.17).clamp(170.0, SIDEBAR_W);
        let tree_w = (body.width() * 0.21).clamp(190.0, TREE_W);
        let left = ERect::from_min_max(body.min, Pos2::new(body.min.x + sidebar_w, body.max.y));
        let right_w = if self.tree_panel_open { tree_w } else { 26.0 };
        let right = ERect::from_min_max(Pos2::new(body.max.x - right_w, body.min.y), body.max);
        let center = ERect::from_min_max(
            Pos2::new(left.max.x + 6.0, body.min.y),
            Pos2::new(right.min.x - 6.0, body.max.y),
        );
        let status = ERect::from_min_max(Pos2::new(avail.min.x, body.max.y), avail.max);

        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("spacemap-sidebar")
                .max_rect(left)
                .layout(Layout::top_down(Align::Min)),
        );
        self.sidebar(&mut child, &tree);

        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("spacemap-center")
                .max_rect(center)
                .layout(Layout::top_down(Align::Min)),
        );
        if center.width() > 40.0 && center.height() > 40.0 {
            let a = match self.view {
                ViewKind::Map => self.draw_map(&mut child, &tree, center),
                ViewKind::Rings => self.draw_rings(&mut child, &tree, center),
                ViewKind::Bands => self.draw_bands(&mut child, &tree, center),
            };
            if a.is_some() {
                action = a;
            }
            self.legend(&mut child, &tree, center);
        }

        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("spacemap-tree")
                .max_rect(right)
                .layout(Layout::top_down(Align::Min)),
        );
        if let Some(a) = self.tree_panel(&mut child, &tree, right) {
            action = Some(a);
        }

        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt("spacemap-status")
                .max_rect(status)
                .layout(Layout::left_to_right(Align::Center)),
        );
        self.status_bar(&mut child, &tree);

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
        let (find, back_key, alt_left, alt_right, esc) = ui.input(|i| {
            (
                i.modifiers.command && i.key_pressed(egui::Key::F),
                i.key_pressed(egui::Key::Backspace),
                i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft),
                i.modifiers.alt && i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::Escape),
            )
        });
        let (mark, delete, enter) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::M) && !i.modifiers.any(),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::Enter),
            )
        });
        if find {
            self.focus_search = true;
        }
        if typing {
            return;
        }
        if back_key || (ui.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp))) {
            self.go_up();
        }
        if alt_left {
            self.go_back();
        }
        if alt_right {
            self.go_forward();
        }
        if esc && self.selection.is_some() {
            self.clear_selection();
            self.query_text.clear();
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
    }

    // ------------------------------------------------------------ bars

    fn top_bar(&mut self, ui: &mut Ui, tree: &SpaceTree) {
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.back.is_empty(), egui::Button::new("◀")).on_hover_text("Back (Alt+Left)").clicked() {
                self.go_back();
            }
            if ui.add_enabled(!self.forward.is_empty(), egui::Button::new("▶")).on_hover_text("Forward (Alt+Right)").clicked() {
                self.go_forward();
            }
            let has_parent = tree.node(self.view_root).parent != NO_PARENT;
            if ui.add_enabled(has_parent, egui::Button::new("⬆")).on_hover_text("Up (Backspace)").clicked() {
                self.go_up();
            }
            ui.add_space(6.0);
            // Breadcrumb path; every segment goes back up to it.
            let mut chain: Vec<NodeId> = tree.ancestors(self.view_root).collect();
            chain.reverse();
            let mut nav = None;
            for (i, id) in chain.iter().enumerate() {
                if i > 0 {
                    ui.label(RichText::new("›").color(self.palette.muted));
                }
                let name = if *id == ROOT { tree.root_path().to_string_lossy().into_owned() } else { tree.node(*id).name.to_string() };
                let last = i + 1 == chain.len();
                let text = if last { RichText::new(name).strong() } else { RichText::new(name) };
                if ui.add(egui::Button::new(text).frame(false)).clicked() && !last {
                    nav = Some(*id);
                }
            }
            if let Some(id) = nav {
                self.back.push(self.view_root);
                self.forward.clear();
                self.view_root = id;
            }
            ui.label(RichText::new(format::bytes(tree.node(self.view_root).bytes(self.size_mode))).color(self.palette.muted));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("⚙", |ui| {
                    ui.label(RichText::new("Displayed size").strong());
                    let mut changed = ui.radio_value(&mut self.size_mode, SizeMode::Logical, "File size").changed();
                    changed |= ui
                        .radio_value(&mut self.size_mode, SizeMode::OnDisk, "Size on disk")
                        .on_hover_text("Allocated space: NTFS compression, sparse files and OneDrive online-only files count for what they really take.")
                        .changed();
                    if changed {
                        self.on_size_mode_changed();
                    }
                    ui.separator();
                    ui.checkbox(&mut self.tree_panel_open, "Show tree");
                });
                egui::ComboBox::from_id_salt("spacemap-color")
                    .selected_text(format!("Color: {}", self.color.label()))
                    .show_ui(ui, |ui| {
                        for c in [ColorMode::Folder, ColorMode::Age, ColorMode::Change] {
                            ui.selectable_value(&mut self.color, c, c.label());
                        }
                    });
                ui.separator();
                for (v, label) in [(ViewKind::Bands, "Bands"), (ViewKind::Rings, "Rings"), (ViewKind::Map, "Map")] {
                    if ui.selectable_label(self.view == v, label).clicked() {
                        self.view = v;
                    }
                }
            });
        });
    }

    fn on_size_mode_changed(&mut self) {
        self.map_key = None;
        self.seg_key = None;
        if self.active_idea.is_none() && !self.query_text.trim().is_empty() {
            self.apply_query();
        }
        self.sel_gen += 1;
    }

    fn search_row(&mut self, ui: &mut Ui, tree: &SpaceTree) {
        ui.horizontal(|ui| {
            let id = Id::new("spacemap-search");
            let width = (ui.available_width() - 330.0).max(200.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.query_text)
                    .id(id)
                    .hint_text("Filter or search: steam, *.mp4|*.mkv, >1GB, >2y… (Ctrl+F)")
                    .desired_width(width),
            );
            if self.focus_search {
                resp.request_focus();
                self.focus_search = false;
            }
            if resp.changed() {
                self.active_idea = None;
                self.query_dirty_at = Some(Instant::now());
            }
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.apply_query();
            }
            if let Some(err) = &self.query_error {
                ui.label(RichText::new(err).color(Color32::from_rgb(240, 120, 110)));
            } else if let Some(sel) = &self.selection {
                let total = tree.root().bytes(self.size_mode).max(1);
                let bytes = sel.bytes(self.size_mode);
                ui.label(
                    RichText::new(format!(
                        "{} items · {} ({:.1} %)",
                        format::count(sel.items.len() as u64),
                        format::bytes(bytes),
                        bytes as f64 * 100.0 / total as f64
                    ))
                    .strong(),
                );
                if ui
                    .button("Select all")
                    .on_hover_text("Add the matches to the selection (200 at most; for duplicates, the extra copies only)")
                    .clicked()
                {
                    self.check_all_matches();
                }
                if ui.button("×").on_hover_text("Clear (Esc)").clicked() {
                    self.clear_selection();
                    self.query_text.clear();
                }
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui, tree: &SpaceTree) {
        let root = tree.root();
        let other = match self.size_mode {
            SizeMode::Logical => format!("on disk {}", format::bytes(root.on_disk)),
            SizeMode::OnDisk => format!("file size {}", format::bytes(root.size)),
        };
        let dirs = tree.len() as u64 - root.files;
        ui.label(
            RichText::new(format!(
                "{} files · {} ({other}) · {} folders scanned in {:.1} s · showing {}",
                format::count(root.files),
                format::bytes(root.bytes(self.size_mode)),
                format::count(dirs),
                tree.scan_ms() as f64 / 1000.0,
                self.size_mode.label().to_lowercase()
            ))
            .color(self.palette.muted)
            .small(),
        );
    }

    // ------------------------------------------------------------ sidebar

    fn sidebar(&mut self, ui: &mut Ui, tree: &SpaceTree) {
        let rect = ui.max_rect();
        ui.painter()
            .rect_filled(rect, Rounding::same(6.0), self.palette.panel_bg);
        let inner = rect.shrink(8.0);
        let mut ui = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut ui;
        ScrollArea::vertical().id_salt("spacemap-sidebar-scroll").show(ui, |ui| {
            ui.set_width(inner.width());
            if !self.checked.is_empty() {
                ui.label(RichText::new("Selection").strong());
                ui.label(
                    RichText::new(format!(
                        "{} items · {}",
                        format::count(self.checked.len() as u64),
                        format::bytes(self.checked_bytes())
                    ))
                    .color(self.palette.check),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("Move to Recycle Bin…")
                        .on_hover_text("Del · asks for confirmation first")
                        .clicked()
                    {
                        self.request_recycle(self.checked.clone());
                    }
                    if ui.button("Clear").clicked() {
                        self.clear_checked();
                    }
                });
                ui.add_space(10.0);
            }
            ui.label(RichText::new("Clean-up ideas").strong());
            ui.add_space(2.0);
            if self.ideas_pending {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label(RichText::new("Looking for ideas…").color(self.palette.muted));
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
                let (r, resp) = ui.allocate_exact_size(Vec2::new(inner.width(), 34.0), Sense::click());
                let bg = if active {
                    self.palette.active_bg
                } else if resp.hovered() {
                    self.palette.hover_bg
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(r, Rounding::same(4.0), bg);
                let size_txt = format::bytes(bytes);
                let font = FontId::proportional(13.0);
                let title_text = if idea.kind == IdeaKind::Duplicates && self.verify_duplicates_externally {
                    "Likely duplicates"
                } else {
                    idea.kind.title()
                };
                let title = fit_text(ui, title_text, &font, r.width() - text_width(ui, &size_txt, &font) - 20.0).unwrap_or_default();
                let p = ui.painter();
                p.text(r.left_top() + Vec2::new(6.0, 3.0), Align2::LEFT_TOP, title, font, Color32::from_gray(225));
                p.text(r.right_top() + Vec2::new(-6.0, 3.0), Align2::RIGHT_TOP, size_txt, FontId::proportional(13.0), Color32::from_gray(225));
                p.text(
                    r.left_top() + Vec2::new(6.0, 19.0),
                    Align2::LEFT_TOP,
                    format!("{} items", format::count(idea.items as u64)),
                    FontId::proportional(11.0),
                    self.palette.muted,
                );
                let tip = match idea.kind {
                    IdeaKind::Duplicates if self.verify_duplicates_externally => "Big files of exactly the same size: likely copies. Verify by hash confirms them.",
                    IdeaKind::Duplicates => "Same size and same content (first and last MiB compared). The size is what removing all but one copy frees.",
                    IdeaKind::Sleeping => "Files not modified for two years or more.",
                    IdeaKind::PreviousWindows => "Windows.old and upgrade leftovers. Remove them with Disk Cleanup.",
                    _ => "Click to light these up on the map.",
                };
                if resp.on_hover_text(tip).clicked() {
                    toggle = Some(idea.kind);
                }
            }
            if !self.ideas_pending && self.ideas.iter().all(|i| i.items == 0) {
                ui.label(RichText::new("Nothing stands out here.").color(self.palette.muted));
            }
            if let Some(k) = toggle {
                self.toggle_idea(k);
            }
            if self.verify_duplicates_externally
                && self.ideas.iter().any(|i| i.kind == IdeaKind::Duplicates && i.items > 0)
                && ui
                    .button("Verify duplicates by hash")
                    .on_hover_text("Opens the File finder: same size, sampled hash, then a full hash")
                    .clicked()
            {
                self.actions.push(ExplorerAction::VerifyDuplicates {
                    min_bytes: ideas::DUPLICATE_MIN,
                });
            }

            ui.add_space(12.0);
            ui.label(RichText::new("Change over time").strong());
            if self.diff_pending {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.label(RichText::new("Comparing with the last scan…").color(self.palette.muted));
                });
            }
            if self.snapshots.is_empty() && !self.diff_pending {
                ui.label(RichText::new("No earlier scan of this folder yet. Scan it again later to see what is new or grew.").color(self.palette.muted).small());
            } else if !self.snapshots.is_empty() {
                let now = tree.scanned_at();
                let label = |ts: u64| format!("{} ({} ago)", format::date(ts), format::age(now.saturating_sub(ts)));
                let current = self.baseline.map_or_else(|| "—".to_owned(), |i| label(self.snapshots[i].0));
                let mut pick = None;
                egui::ComboBox::from_id_salt("spacemap-baseline")
                    .width(inner.width() - 8.0)
                    .truncate()
                    .selected_text(format!("Since {current}"))
                    .show_ui(ui, |ui| {
                        for (i, (ts, _)) in self.snapshots.iter().enumerate().rev() {
                            if ui.selectable_label(self.baseline == Some(i), label(*ts)).clicked() {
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
                    ui.label(RichText::new(format!("{} since {}", format::delta(delta), format::date(d.since))).strong());
                }
            }
            if !self.snapshot_status.is_empty() {
                ui.label(RichText::new(&self.snapshot_status).color(self.palette.muted).small());
            }

            ui.add_space(12.0);
            ui.label(RichText::new("Displayed size").strong());
            let mut changed = ui.radio_value(&mut self.size_mode, SizeMode::Logical, "File size").changed();
            changed |= ui.radio_value(&mut self.size_mode, SizeMode::OnDisk, "Size on disk").changed();
            if changed {
                self.on_size_mode_changed();
            }
        });
    }

    // ------------------------------------------------------------ map

    fn ensure_layout(&mut self, tree: &Arc<SpaceTree>, wpx: usize, hpx: usize, ppp: f32) {
        let key = MapKey {
            tree: Arc::as_ptr(tree) as usize,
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
        let buf = cushion::render(
            &self.map_layout,
            wpx,
            hpx,
            (0.0, 0.0),
            &CushionStyle::default(),
            &paint,
        );
        let image = ColorImage::from_rgba_unmultiplied([wpx, hpx], &buf);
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
        let header_font = FontId::proportional(12.0);
        let tile_font = FontId::proportional(11.5);
        let mut hits = Vec::new();
        for h in &self.map_layout.headers {
            let strip = to_pt(h.strip);
            if strip.width() < 30.0 || self.faded(h.chain[0]) {
                continue;
            }
            let bg = color::scale(
                self.node_rgb(tree, *h.chain.last().unwrap_or(&h.chain[0]), h.hue),
                0.78,
            );
            let fg = c32(color::text_on(bg));
            let size = format::bytes(tree.node(h.chain[0]).bytes(self.size_mode));
            let mut x = strip.min.x + 4.0;
            let max_x = strip.max.x - 4.0;
            let size_w = text_width(ui, &size, &header_font);
            for (k, id) in h.chain.iter().enumerate() {
                let mut seg = tree.node(*id).name.to_string();
                if k > 0 {
                    seg = format!("› {seg}");
                }
                let room = max_x
                    - x
                    - if k + 1 == h.chain.len() {
                        size_w + 8.0
                    } else {
                        0.0
                    };
                let Some(fit) = fit_text(ui, &seg, &header_font, room) else {
                    break;
                };
                let r = painter.text(
                    Pos2::new(x, strip.center().y),
                    Align2::LEFT_CENTER,
                    &fit,
                    header_font.clone(),
                    fg,
                );
                hits.push((r, *id));
                x = r.max.x + 4.0;
                if fit != seg {
                    break;
                }
            }
            if x + size_w <= max_x {
                painter.text(
                    Pos2::new(x + 4.0, strip.center().y),
                    Align2::LEFT_CENTER,
                    &size,
                    header_font.clone(),
                    fg,
                );
            }
        }
        self.header_hits = hits;
        for t in &self.map_layout.tiles {
            let r = to_pt(t.rect);
            if r.width() < 46.0
                || r.height() < 26.0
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
            let mut y = r.min.y + 3.0;
            if let Some(fit) = fit_text(ui, &name, &tile_font, r.width() - 8.0) {
                painter.text(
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
                    painter.text(
                        Pos2::new(r.min.x + 4.0, y),
                        Align2::LEFT_TOP,
                        format::bytes(b),
                        tile_font.clone(),
                        fg,
                    );
                    y += 14.0;
                }
            }
            // The age is also written, so the information is not carried by colour alone.
            if self.color == ColorMode::Age
                && r.width() >= 70.0
                && y + 16.0 < r.max.y
                && node.modified > 0
            {
                let age = format::age(self.now().saturating_sub(node.modified));
                painter.text(
                    Pos2::new(r.min.x + 4.0, y + 2.0),
                    Align2::LEFT_TOP,
                    age,
                    FontId::proportional(15.0),
                    fg,
                );
            }
            if self.color == ColorMode::Change && r.width() >= 70.0 && y + 16.0 < r.max.y {
                if let Some(d) = &self.diff {
                    let (k, _, delta) = d.change(tree, t.node, self.size_mode);
                    let txt = match k {
                        Change::New => Some("new".to_owned()),
                        Change::Grew | Change::Shrank => Some(format::delta(delta)),
                        Change::Same => None,
                    };
                    if let Some(txt) = txt {
                        painter.text(
                            Pos2::new(r.min.x + 4.0, y + 2.0),
                            Align2::LEFT_TOP,
                            txt,
                            FontId::proportional(14.0),
                            fg,
                        );
                    }
                }
            }
        }

        // Hover: the branch under the cursor stays sharp, the rest fades.
        let mut action = None;
        self.hovered = None;
        let pointer = resp.hover_pos();
        let probe = pointer.map(|p| ((p.x - rect.min.x) * ppp, (p.y - rect.min.y) * ppp));
        let tree_hover_rect = self.tree_hover.and_then(|n| self.node_rect_px(n));
        let (hit_node, branch_rect) = if let Some((x, y)) = probe {
            let hn = self
                .map_layout
                .hit_tile(x, y)
                .map(|t| t.node)
                .or_else(|| self.map_layout.hit_header(x, y).map(|h| h.chain[0]));
            (hn, self.map_layout.branch_at(x, y).map(|h| h.frame))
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
        if let Some(n) = hit_node {
            self.hovered = Some(n);
            if let Some(r) = self.node_rect_px(n) {
                painter.rect_stroke(
                    to_pt(r),
                    Rounding::ZERO,
                    Stroke::new(1.5_f32, Color32::WHITE),
                );
            }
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
                    r.shrink(1.0),
                    Rounding::ZERO,
                    Stroke::new(2.0_f32, self.palette.check),
                );
            }
        }

        if let (Some(n), Some(_)) = (hit_node, pointer) {
            let resp = resp
                .clone()
                .on_hover_ui_at_pointer(|ui| self.tooltip(ui, tree, n));
            let header_click = pointer.and_then(|p| {
                self.header_hits
                    .iter()
                    .find(|(r, _)| r.contains(p))
                    .map(|(_, id)| *id)
            });
            if resp.double_clicked() {
                if tree.node(n).is_dir {
                    self.navigate(n);
                } else {
                    action = Some(ExplorerAction::Open(tree.path(n)));
                }
            } else if resp.clicked() && marks_on_click(&resp) {
                self.toggle_checked(header_click.unwrap_or(n));
            } else if resp.clicked() {
                if let Some(id) = header_click {
                    self.navigate(id);
                } else {
                    self.select_node(n);
                }
            }
            if resp.secondary_clicked() {
                self.context_node = Some(n);
            }
        } else if resp.double_clicked() {
            self.go_up();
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

    /// Rectangle (layout pixels) of a node drawn on the map: its tile or header frame.
    fn node_rect_px(&self, n: NodeId) -> Option<Rect> {
        self.map_layout
            .tiles
            .iter()
            .find(|t| t.node == n && !matches!(t.kind, TileKind::Rest { .. }))
            .map(|t| t.rect)
            .or_else(|| {
                self.map_layout
                    .headers
                    .iter()
                    .find(|h| h.chain.contains(&n))
                    .map(|h| h.frame)
            })
    }

    fn context_menu(&mut self, resp: &egui::Response, tree: &SpaceTree) -> Option<ExplorerAction> {
        let mut action = None;
        let node = self.context_node;
        resp.context_menu(|ui| {
            let Some(n) = node else {
                ui.close_menu();
                return;
            };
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

    fn tooltip(&self, ui: &mut Ui, tree: &SpaceTree, n: NodeId) {
        let node = tree.node(n);
        let total = tree.root().bytes(self.size_mode).max(1);
        ui.label(RichText::new(tree.path(n).to_string_lossy()).strong());
        let kind = if node.is_dir { "Folder" } else { "File" };
        let mut line = format!(
            "{kind} · {} (on disk: {}) · {:.2} % of the scan",
            format::bytes(node.size),
            format::bytes(node.on_disk),
            node.bytes(self.size_mode) as f64 * 100.0 / total as f64
        );
        if self.size_mode == SizeMode::OnDisk {
            line = format!(
                "{kind} · {} on disk (file size: {}) · {:.2} % of the scan",
                format::bytes(node.on_disk),
                format::bytes(node.size),
                node.on_disk as f64 * 100.0 / total as f64
            );
        }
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
        ui.label(
            RichText::new("Double-click: open · Click: select · Right-click: more · Backspace: up")
                .color(self.palette.muted)
                .small(),
        );
    }

    // ------------------------------------------------------------ rings & bands

    fn ensure_segments(&mut self, tree: &Arc<SpaceTree>, levels: u8, min_frac: f64) {
        let key = (
            Arc::as_ptr(tree) as usize,
            self.view_root,
            self.size_mode,
            levels,
        );
        if self.seg_key != Some(key) {
            self.segments =
                rings::partition(tree, self.view_root, self.size_mode, levels, min_frac);
            self.seg_key = Some(key);
        }
    }

    fn segment_color(&self, tree: &SpaceTree, s: &Segment, branch: Option<NodeId>) -> Color32 {
        let mut c = self.node_rgb(tree, s.node, s.hue);
        // Slightly lighter outwards gives the rings some depth.
        c = color::scale(c, 0.88 + 0.05 * f32::from(s.level.min(4)));
        let faded = self.faded(s.node)
            || branch.is_some_and(|b| {
                !tree.is_ancestor_or_self(b, s.node) && !tree.is_ancestor_or_self(s.node, b)
            });
        if faded {
            c = color::mix(c, color::BACKGROUND, 0.78);
        }
        c32(c)
    }

    fn draw_rings(
        &mut self,
        ui: &mut Ui,
        tree: &Arc<SpaceTree>,
        rect: ERect,
    ) -> Option<ExplorerAction> {
        let levels = rings::RING_LEVELS;
        self.ensure_segments(tree, levels, 0.0015);
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, Rounding::ZERO, c32(color::BACKGROUND));
        let c = rect.center();
        let radius = rect.width().min(rect.height()) / 2.0 - 10.0;
        let r0 = radius * 0.24;
        let rw = (radius - r0) / f32::from(levels);
        let resp = ui.interact(rect, Id::new("spacemap-rings"), Sense::click());

        let hit = resp.hover_pos().and_then(|p| {
            let d = p - c;
            rings::polar_to_level_frac(d.x, d.y, r0, rw)
                .filter(|(l, _)| *l <= levels)
                .and_then(|(l, f)| rings::hit(&self.segments, l, f).copied())
        });
        let branch = hit.map(|s| s.node).or(self.tree_hover);
        let point =
            |a: f64, r: f32| Pos2::new(c.x + (a.sin() as f32) * r, c.y - (a.cos() as f32) * r);
        let mut mesh = egui::Mesh::default();
        for s in &self.segments {
            let inner = r0 + f32::from(s.level - 1) * rw + 1.0;
            let outer = inner + rw - 2.0;
            let gap = 0.6 / f64::from(outer);
            let (a0, a1) = (
                s.start * std::f64::consts::TAU + gap,
                s.end * std::f64::consts::TAU - gap,
            );
            if a1 <= a0 {
                continue;
            }
            let col = self.segment_color(tree, s, branch);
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
        }
        painter.add(egui::Shape::mesh(mesh));
        // Labels where the arc is long enough.
        let font = FontId::proportional(11.0);
        for s in &self.segments {
            let mid_r = r0 + (f32::from(s.level) - 0.5) * rw;
            let arc = (s.span() * std::f64::consts::TAU) as f32 * mid_r;
            if arc < 70.0 || rw < 16.0 || self.faded(s.node) {
                continue;
            }
            let a = (s.start + s.end) / 2.0 * std::f64::consts::TAU;
            let bg = color::scale(self.node_rgb(tree, s.node, s.hue), 0.95);
            if let Some(fit) = fit_text(
                ui,
                &tree.node(s.node).name,
                &font,
                arc.min(rw * 1.9).min(130.0),
            ) {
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
        painter.circle_filled(c, r0 - 2.0, Color32::from_rgb(38, 41, 48));
        let name = if self.view_root == ROOT {
            tree.root_path().to_string_lossy().into_owned()
        } else {
            tree.node(self.view_root).name.to_string()
        };
        let name = fit_text(ui, &name, &FontId::proportional(13.0), r0 * 1.7).unwrap_or_default();
        painter.text(
            c - Vec2::new(0.0, 9.0),
            Align2::CENTER_CENTER,
            name,
            FontId::proportional(13.0),
            Color32::from_gray(230),
        );
        painter.text(
            c + Vec2::new(0.0, 9.0),
            Align2::CENTER_CENTER,
            format::bytes(tree.node(self.view_root).bytes(self.size_mode)),
            FontId::proportional(13.0),
            Color32::from_gray(200),
        );
        self.segment_interaction(resp, tree, hit, c, r0)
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
        let row_h = (rect.height() / f32::from(levels)).min(44.0);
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
                Pos2::new((x1 - 1.0).max(x0 + 0.5), y0 + row_h - 1.0),
            );
            let col = self.segment_color(tree, s, branch);
            painter.rect_filled(r, Rounding::ZERO, col);
            if r.width() > 46.0 && !self.faded(s.node) {
                let bg = color::scale(self.node_rgb(tree, s.node, s.hue), 0.95);
                let fg = c32(color::text_on(bg));
                let label = format!(
                    "{}  {}",
                    tree.node(s.node).name,
                    format::bytes(tree.node(s.node).bytes(self.size_mode))
                );
                if let Some(fit) = fit_text(ui, &label, &font, r.width() - 8.0) {
                    painter.text(
                        Pos2::new(r.min.x + 4.0, r.center().y),
                        Align2::LEFT_CENTER,
                        fit,
                        font.clone(),
                        fg,
                    );
                }
            }
            if Some(s.node) == self.selected {
                painter.rect_stroke(r, Rounding::ZERO, Stroke::new(2.0_f32, self.palette.accent));
            }
            if self.checked.contains(&s.node) {
                painter.rect_stroke(
                    r.shrink(1.0),
                    Rounding::ZERO,
                    Stroke::new(2.0_f32, self.palette.check),
                );
            }
        }
        self.segment_interaction(resp, tree, hit, Pos2::new(f32::NAN, f32::NAN), 0.0)
    }

    fn segment_interaction(
        &mut self,
        resp: egui::Response,
        tree: &SpaceTree,
        hit: Option<Segment>,
        centre: Pos2,
        r0: f32,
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
        } else if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                if centre.x.is_finite() && (p - centre).length() < r0 {
                    self.go_up();
                }
            }
        }
        if let Some(a) = self.context_menu(&resp, tree) {
            action = Some(a);
        }
        action
    }

    // ------------------------------------------------------------ legend

    fn legend(&self, ui: &mut Ui, tree: &SpaceTree, rect: ERect) {
        let painter = ui.painter_at(rect);
        let font = FontId::proportional(11.5);
        let pad = 8.0;
        let mut items: Vec<(Option<Color32>, String)> = Vec::new();
        let mut gradient: Option<(Vec<Color32>, String, String, String)> = None;
        match self.color {
            ColorMode::Folder => {
                let kids = tree.sorted_children(self.view_root, self.size_mode);
                for (i, k) in kids.iter().take(8).enumerate() {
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
                    "over 5 years".into(),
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
        let swatch = 10.0;
        // Drop trailing entries that would not fit, rather than clipping one mid-word.
        let max_w = rect.width() - 20.0;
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
        let grad_w = 120.0;
        let grad_galleys = gradient.as_ref().map(|(_, a, b, cc)| {
            let mk = |t: &String| {
                ui.fonts(|f| f.layout_no_wrap(t.clone(), font.clone(), Color32::from_gray(225)))
            };
            (mk(a), mk(b), mk(cc))
        });
        if let Some((a, b, cc)) = &grad_galleys {
            w += a.size().x + b.size().x + cc.size().x + grad_w + 26.0;
        }
        let h = 22.0;
        let box_rect = ERect::from_min_size(
            Pos2::new(rect.min.x + 10.0, rect.max.y - h - 10.0),
            Vec2::new(w.min(rect.width() - 20.0), h),
        );
        painter.rect_filled(
            box_rect,
            Rounding::same(5.0),
            Color32::from_rgba_unmultiplied(18, 19, 23, 225),
        );
        let mut x = box_rect.min.x + pad;
        let cy = box_rect.center().y;
        for (c, g) in galleys {
            if let Some(c) = c {
                painter.rect_filled(
                    ERect::from_center_size(Pos2::new(x + swatch / 2.0, cy), Vec2::splat(swatch)),
                    Rounding::same(2.0),
                    c,
                );
                x += swatch + 4.0;
            }
            let gw = g.size().x;
            painter.galley(Pos2::new(x, cy - g.size().y / 2.0), g, Color32::WHITE);
            x += gw + 10.0;
        }
        if let (Some((stops, ..)), Some((a, b, cc))) = (gradient, grad_galleys) {
            for g in [a, b] {
                let gw = g.size().x;
                painter.galley(Pos2::new(x, cy - g.size().y / 2.0), g, Color32::WHITE);
                x += gw + 6.0;
            }
            let n = stops.len() as f32;
            for (i, c) in stops.iter().enumerate() {
                let r = ERect::from_min_max(
                    Pos2::new(x + grad_w * i as f32 / n, cy - 5.0),
                    Pos2::new(x + grad_w * (i as f32 + 1.0) / n + 0.5, cy + 5.0),
                );
                painter.rect_filled(r, Rounding::ZERO, *c);
            }
            x += grad_w + 6.0;
            painter.galley(Pos2::new(x, cy - cc.size().y / 2.0), cc, Color32::WHITE);
        }
    }

    // ------------------------------------------------------------ tree panel

    fn tree_panel(&mut self, ui: &mut Ui, tree: &SpaceTree, rect: ERect) -> Option<ExplorerAction> {
        ui.painter()
            .rect_filled(rect, Rounding::same(6.0), self.palette.panel_bg);
        if !self.tree_panel_open {
            let r = ERect::from_min_size(rect.min + Vec2::new(2.0, 4.0), Vec2::new(22.0, 22.0));
            if ui
                .put(r, egui::Button::new("◀").frame(false))
                .on_hover_text("Show the tree")
                .clicked()
            {
                self.tree_panel_open = true;
            }
            return None;
        }
        let inner = rect.shrink(6.0);
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::top_down(Align::Min)),
        );
        let ui = &mut child;
        let mut nav = None;
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Tree").strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("▶").frame(false))
                    .on_hover_text("Hide the tree")
                    .clicked()
                {
                    self.tree_panel_open = false;
                }
            });
        });
        // Parents of what is shown stay pinned at the top; click one to go back up to it.
        let mut chain: Vec<NodeId> = tree.ancestors(self.view_root).collect();
        chain.reverse();
        for (depth, id) in chain.iter().enumerate() {
            let is_current = *id == self.view_root;
            let r = self.tree_row(ui, tree, *id, depth, inner.width(), true, is_current);
            if r.clicked() && !is_current {
                nav = Some(*id);
            }
        }
        ui.separator();
        self.tree_hover = None;
        let base_depth = chain.len();
        let width = inner.width();
        ScrollArea::vertical()
            .id_salt("spacemap-tree-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut stack: Vec<(NodeId, usize)> = Vec::new();
                let kids = tree.sorted_children(self.view_root, self.size_mode);
                for k in kids.iter().rev() {
                    stack.push((*k, base_depth));
                }
                let mut rows = 0usize;
                while let Some((id, depth)) = stack.pop() {
                    rows += 1;
                    if rows > 4000 {
                        ui.label(RichText::new("… more rows hidden").color(self.palette.muted));
                        break;
                    }
                    let resp = self.tree_row(ui, tree, id, depth, width, false, false);
                    if resp.hovered() {
                        self.tree_hover = Some(id);
                    }
                    if self.scroll_to_selected && self.selected == Some(id) {
                        resp.scroll_to_me(Some(Align::Center));
                        self.scroll_to_selected = false;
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
                        if tree.node(id).is_dir && !self.expanded.remove(&id) {
                            self.expanded.insert(id);
                        }
                    }
                    if tree.node(id).is_dir && self.expanded.contains(&id) {
                        let kids = tree.sorted_children(id, self.size_mode);
                        let shown = kids.len().min(300);
                        for k in kids[..shown].iter().rev() {
                            stack.push((*k, depth + 1));
                        }
                    }
                }
            });
        if let Some(id) = nav {
            if id != self.view_root {
                self.back.push(self.view_root);
                self.forward.clear();
                self.view_root = id;
            }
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
    ) -> egui::Response {
        let node = tree.node(id);
        let (r, resp) = ui.allocate_exact_size(Vec2::new(width, 19.0), Sense::click());
        let p = ui.painter_at(r);
        let lit = !self.faded(id);
        let hl = self.hovered.is_some_and(|h| h == id) || resp.hovered();
        if self.selected == Some(id) || current {
            p.rect_filled(r, Rounding::same(3.0), self.palette.active_bg);
        } else if hl {
            p.rect_filled(r, Rounding::same(3.0), self.palette.hover_bg);
        }
        if self.checked.contains(&id) {
            p.rect_filled(
                r,
                Rounding::same(3.0),
                self.palette.check.gamma_multiply(0.16),
            );
            p.text(
                Pos2::new(r.min.x + 1.0, r.center().y),
                Align2::LEFT_CENTER,
                "✔",
                FontId::proportional(10.0),
                self.palette.check,
            );
        }
        let text_col = if lit {
            Color32::from_gray(225)
        } else {
            Color32::from_gray(110)
        };
        let x = r.min.x + 4.0 + depth.min(14) as f32 * 11.0;
        if node.is_dir && !pinned {
            let open = self.expanded.contains(&id);
            let cy = r.center().y;
            let tri = if open {
                vec![
                    Pos2::new(x, cy - 3.0),
                    Pos2::new(x + 8.0, cy - 3.0),
                    Pos2::new(x + 4.0, cy + 3.0),
                ]
            } else {
                vec![
                    Pos2::new(x + 1.0, cy - 4.0),
                    Pos2::new(x + 7.0, cy),
                    Pos2::new(x + 1.0, cy + 4.0),
                ]
            };
            p.add(egui::Shape::convex_polygon(
                tri,
                self.palette.muted,
                Stroke::NONE,
            ));
        }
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
        // Narrow panels give the name column the room first.
        let bar_w = if width < 260.0 { 26.0 } else { 46.0 };
        let size_w = 62.0;
        let bar = ERect::from_min_size(
            Pos2::new(r.max.x - size_w - bar_w - 6.0, r.center().y - 3.5),
            Vec2::new(bar_w, 7.0),
        );
        p.rect_filled(bar, Rounding::same(2.0), Color32::from_rgb(48, 51, 60));
        let hue = top_hue(tree, self.view_root, id, self.size_mode);
        let fill = if self.color == ColorMode::Folder {
            c32(color::folder_hue(hue))
        } else {
            c32(self.node_rgb(tree, id, hue))
        };
        p.rect_filled(
            ERect::from_min_size(bar.min, Vec2::new(bar_w * share.clamp(0.0, 1.0), 7.0)),
            Rounding::same(2.0),
            fill,
        );
        p.text(
            Pos2::new(r.max.x - 4.0, r.center().y),
            Align2::RIGHT_CENTER,
            size_txt,
            font.clone(),
            text_col,
        );
        let name_x = x + if pinned { 0.0 } else { 12.0 };
        let name = if id == ROOT {
            tree.root_path().to_string_lossy().into_owned()
        } else {
            node.name.to_string()
        };
        if let Some(fit) = fit_text(ui, &name, &font, bar.min.x - name_x - 6.0) {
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
        resp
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

/// Palette index of the top-level item (under `root`) that contains `id`.
fn top_hue(tree: &SpaceTree, root: NodeId, id: NodeId, mode: SizeMode) -> u16 {
    let mut top = None;
    for a in tree.ancestors(id) {
        if a == root {
            break;
        }
        top = Some(a);
    }
    match top {
        Some(t) => tree
            .sorted_children(root, mode)
            .iter()
            .position(|c| *c == t)
            .unwrap_or(0) as u16,
        None => 0,
    }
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
}
