//! Space explorer demo (also used to take the README screenshots).
//!
//! cargo run -p spacemap --release --example explorer -- <folder>
//!     [--snapshots <dir>]            where scan snapshots live (default: the app's folder)
//!     [--save-snapshot-at <unix>]    scan, save a snapshot dated <unix>, exit (no window)
//!     [--snapshot-root <path>]       with --save-snapshot-at: file it under another root (e.g. D:\\)
//!     [--shots <dir>]                run the screenshot script and exit

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use spacemap::ideas::IdeaKind;
use spacemap::scan::scan_path;
use spacemap::tree::SpaceTreeBuilder;
use spacemap::ui::{ColorMode, ExplorerAction, SpaceExplorer, ViewKind};
use spacemap::{SizeMode, SpaceTree};

#[derive(Clone, Copy)]
enum Do {
    View(ViewKind),
    Color(ColorMode),
    Query(&'static str),
    Idea(IdeaKind),
    Size(SizeMode),
    Navigate(&'static str),
    Up,
    Hover(&'static str),
    NoHover,
    TreePanel(bool),
}

struct Shot {
    name: &'static str,
    steps: &'static [Do],
}

const SCRIPT: &[Shot] = &[
    Shot { name: "01-map-by-folder", steps: &[Do::NoHover, Do::View(ViewKind::Map), Do::Color(ColorMode::Folder)] },
    Shot { name: "02-map-hover-branch", steps: &[Do::Hover("Games/SteamLibrary/steamapps/common/Starfield/Data/Starfield - Textures01.ba2")] },
    Shot { name: "03-rings", steps: &[Do::NoHover, Do::View(ViewKind::Rings)] },
    Shot { name: "04-bands", steps: &[Do::View(ViewKind::Bands)] },
    Shot { name: "05-map-by-age", steps: &[Do::View(ViewKind::Map), Do::Color(ColorMode::Age)] },
    Shot { name: "06-map-change-over-time", steps: &[Do::Color(ColorMode::Change)] },
    Shot { name: "07-change-hover-new-file", steps: &[Do::Hover("Games/SteamLibrary/steamapps/common/Ready or Not/ReadyOrNot/Content/Paks/pakchunk2-Windows.pak")] },
    Shot { name: "08-filter-older-than-2y", steps: &[Do::NoHover, Do::Color(ColorMode::Folder), Do::Query(">2y")] },
    Shot { name: "09-idea-archives", steps: &[Do::Idea(IdeaKind::Archives)] },
    Shot { name: "10-idea-duplicates-rings", steps: &[Do::Idea(IdeaKind::Duplicates), Do::View(ViewKind::Rings)] },
    Shot { name: "11-size-on-disk", steps: &[Do::Query(""), Do::View(ViewKind::Map), Do::Size(SizeMode::OnDisk)] },
    Shot { name: "12-zoom-merged-header", steps: &[Do::Size(SizeMode::Logical), Do::Navigate("Games")] },
    Shot { name: "13-zoom-rings-by-age", steps: &[Do::Navigate("Games/SteamLibrary/steamapps/common"), Do::View(ViewKind::Rings), Do::Color(ColorMode::Age)] },
    Shot { name: "14-tree-collapsed", steps: &[Do::Up, Do::Up, Do::Up, Do::Up, Do::View(ViewKind::Map), Do::Color(ColorMode::Folder), Do::TreePanel(false)] },
];

struct App {
    ex: SpaceExplorer,
    pending: Option<Arc<SpaceTree>>,
    shots: Option<PathBuf>,
    index: usize,
    wait: u32,
    awaiting: bool,
    pointer: Option<egui::Pos2>,
}

impl App {
    fn apply(&mut self, d: Do) {
        let tree = self.ex.tree().cloned().expect("tree");
        match d {
            Do::View(v) => self.ex.view = v,
            Do::Color(c) => self.ex.color = c,
            Do::Query(q) => self.ex.set_query(q),
            Do::Idea(k) => self.ex.toggle_idea(k),
            Do::Size(m) => {
                self.ex.size_mode = m;
                self.ex.set_query("");
            }
            Do::Navigate(p) => {
                if let Some(id) = tree.find_rel(p) {
                    self.ex.navigate(id);
                }
            }
            Do::Up => self.ex.go_up(),
            Do::Hover(p) => {
                let id = tree.find_rel(p).unwrap_or_else(|| panic!("no node {p}"));
                self.pointer = self.ex.screen_rect_of(id).map(|r| r.center());
                if self.pointer.is_none() {
                    eprintln!("not on the map: {p}");
                }
            }
            Do::NoHover => self.pointer = Some(egui::Pos2::new(5.0, 5.0)),
            Do::TreePanel(open) => self.ex.tree_panel_open = open,
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(p) = self.pointer {
            raw.events.push(egui::Event::PointerMoved(p));
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(t) = self.pending.take() {
            self.ex.set_tree(t, ctx);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(20, 21, 25))
                    .inner_margin(10.0),
            )
            .show(ctx, |ui| {
                for action in self.ex.show(ui) {
                    match action {
                        ExplorerAction::Open(p) | ExplorerAction::Reveal(p) => {
                            eprintln!("open {}", p.display())
                        }
                        // The demo never deletes: it only takes the items off the map.
                        ExplorerAction::Recycle(paths) => {
                            let ctx = ui.ctx().clone();
                            self.ex.remove_paths(&paths, &ctx);
                        }
                        other => eprintln!("{other:?}"),
                    }
                }
            });

        let Some(dir) = self.shots.clone() else {
            return;
        };
        if self.index >= SCRIPT.len() {
            return;
        }
        // Save a screenshot that arrived.
        let shot = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = shot {
            let name = SCRIPT[self.index].name;
            let path = dir.join(format!("{name}.png"));
            let [w, h] = img.size;
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
            image::save_buffer(&path, &bytes, w as u32, h as u32, image::ColorType::Rgba8)
                .expect("save png");
            println!("saved {}", path.display());
            self.awaiting = false;
            self.index += 1;
            self.wait = 0;
            if self.index == SCRIPT.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        if self.awaiting || !self.ex.ideas_ready() || !self.ex.diff_ready() {
            ctx.request_repaint();
            return;
        }
        if self.wait == 0 {
            for d in SCRIPT[self.index].steps {
                self.apply(*d);
            }
        }
        self.wait += 1;
        // Hovers need the map drawn first to know where things are; re-aim once.
        if self.wait == 3 {
            for d in SCRIPT[self.index].steps {
                if matches!(d, Do::Hover(_)) {
                    self.apply(*d);
                }
            }
        }
        if self.wait >= 8 {
            self.awaiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
        }
        ctx.request_repaint();
    }
}

fn main() -> eframe::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut folder = None;
    let mut shots = None;
    let mut snapshots = None;
    let mut save_at: Option<u64> = None;
    let mut root_as: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--shots" => shots = args.next().map(PathBuf::from),
            "--snapshots" => snapshots = args.next().map(PathBuf::from),
            "--save-snapshot-at" => save_at = args.next().and_then(|s| s.parse().ok()),
            "--snapshot-root" => root_as = args.next().map(PathBuf::from),
            _ => folder = Some(PathBuf::from(a)),
        }
    }
    let folder = folder.unwrap_or_else(|| std::env::current_dir().expect("cwd"));
    let tree = scan_path(&folder, None).expect("scan");
    let tree = if let Some(ts) = save_at {
        retime(&tree, ts, root_as.as_deref())
    } else {
        tree
    };
    println!("{} files, {} nodes", tree.root().files, tree.len());
    if save_at.is_some() {
        let base = snapshots
            .clone()
            .or_else(spacemap::snapshot::base_dir)
            .expect("snapshot dir");
        let p = spacemap::snapshot::save(&tree, &base).expect("save snapshot");
        println!("saved snapshot {}", p.display());
        return Ok(());
    }
    if let Some(d) = &shots {
        std::fs::create_dir_all(d).expect("shots dir");
    }
    let mut ex = SpaceExplorer::new();
    ex.snapshot_base = snapshots;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1600.0, 940.0])
            .with_title("Lumina Pro — Space explorer"),
        #[cfg(windows)]
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            supported_backends: preferred_wgpu_backends(),
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        "spacemap-explorer",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(App {
                ex,
                pending: Some(Arc::new(tree)),
                shots,
                index: 0,
                wait: 0,
                awaiting: false,
                pointer: None,
            }))
        }),
    )
}

#[cfg(windows)]
/// Avoids initializing Vulkan alongside NVIDIA's OpenGL ICD (`nvoglv64.dll`), which can crash
/// ~4.5s after launch under `Backends::PRIMARY | Backends::GL`.
fn preferred_wgpu_backends() -> eframe::wgpu::Backends {
    if let Some(env_backends) = eframe::wgpu::util::backend_bits_from_env() {
        return env_backends;
    }
    let primary = eframe::wgpu::Backends::PRIMARY;
    let instance = eframe::wgpu::Instance::new(eframe::wgpu::InstanceDescriptor {
        backends: primary,
        ..Default::default()
    });
    if instance.enumerate_adapters(primary).is_empty() {
        eframe::wgpu::Backends::GL
    } else {
        primary
    }
}

/// Same tree with another scan time (to seed a dated baseline snapshot).
fn retime(t: &SpaceTree, ts: u64, root: Option<&std::path::Path>) -> SpaceTree {
    let root = root.unwrap_or(t.root_path());
    let mut b = SpaceTreeBuilder::new(root, &root.to_string_lossy()).scanned_at(ts);
    let mut map = vec![0u32; t.len()];
    for (i, n) in t.nodes().iter().enumerate().skip(1) {
        let p = map[n.parent as usize];
        map[i] = if n.is_dir {
            b.add_dir(p, std::sync::Arc::clone(&n.name), 0)
        } else {
            b.add_file(
                p,
                std::sync::Arc::clone(&n.name),
                n.size,
                n.on_disk,
                n.modified,
            )
        };
    }
    b.finish()
}
