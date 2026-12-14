use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::types::DriveInfo;

use super::storage_review;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Models,
    Developer,
    Backups,
    Downloads,
    Managed,
}

impl Group {
    pub const ALL: [Self; 5] = [
        Self::Models,
        Self::Developer,
        Self::Backups,
        Self::Downloads,
        Self::Managed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Models => "AI models",
            Self::Developer => "Developer",
            Self::Backups => "Device backups",
            Self::Downloads => "Downloads",
            Self::Managed => "Managed tools",
        }
    }
}

pub enum Source {
    Provider(storage_review::Location),
    Developer {
        category: &'static str,
        name: &'static str,
        note: &'static str,
        path: PathBuf,
    },
    Downloads(PathBuf),
}

impl Source {
    pub fn group(&self) -> Group {
        match self {
            Self::Provider(location) => match location.kind {
                storage_review::LocationKind::Backup => Group::Backups,
                storage_review::LocationKind::Model => Group::Models,
                storage_review::LocationKind::Managed => Group::Managed,
            },
            Self::Developer { .. } => Group::Developer,
            Self::Downloads(_) => Group::Downloads,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Provider(location) => location.name,
            Self::Developer { name, .. } => name,
            Self::Downloads(_) => "Downloads",
        }
    }

    pub fn path(&self) -> &std::path::Path {
        match self {
            Self::Provider(location) => &location.path,
            Self::Developer { path, .. } => path,
            Self::Downloads(path) => path,
        }
    }

    pub fn note(&self) -> &'static str {
        match self {
            Self::Provider(location) => location.note,
            Self::Developer { note, .. } => note,
            Self::Downloads(_) => "Review downloads by size and modification date.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Pending,
    Measured(u64),
    Unavailable,
}

pub struct Folder {
    pub source: Source,
    pub size: Size,
    key: String,
}

pub struct Inventory {
    pub folders: Vec<Folder>,
    pub system_drive: Option<DriveInfo>,
}

impl Inventory {
    pub fn measured(&self) -> (usize, u64) {
        let mut unique: Vec<&str> = Vec::new();
        let mut measured = 0;
        let mut footprint = 0u64;
        for folder in &self.folders {
            if let Size::Measured(bytes) = folder.size {
                measured += 1;
                if unique
                    .iter()
                    .all(|root| !storage_review::within(&folder.key, root))
                {
                    unique.push(&folder.key);
                    footprint = footprint.saturating_add(bytes);
                }
            }
        }
        (measured, footprint)
    }
}

pub enum Update {
    Found(Inventory),
    Size { index: usize, size: Size },
    Finished,
}

pub fn discover(cancel: &AtomicBool, send: impl Fn(Update) + Sync) {
    let list = super::drives::list_fixed_drives();
    let system_drive = super::system_volume().and_then(|root| {
        list.into_iter()
            .find(|drive| drive.root.eq_ignore_ascii_case(&root))
    });
    let appdata = storage_review::local_env("LOCALAPPDATA");
    let roaming = storage_review::local_env("APPDATA");
    let home = storage_review::local_env("USERPROFILE");
    let providers = storage_review::locations()
        .into_iter()
        .map(Source::Provider);
    let developer =
        super::developer::storage_roots(appdata.as_deref(), roaming.as_deref(), home.as_deref())
            .into_iter()
            .flat_map(|cache| {
                cache.paths.into_iter().map(move |path| Source::Developer {
                    category: cache.id,
                    name: cache.name,
                    note: cache.description,
                    path,
                })
            });
    let downloads = storage_review::downloads()
        .filter(|path| {
            storage_review::on_fixed_drive(path) && super::is_plain_path(path) && path.is_dir()
        })
        .map(Source::Downloads);
    let folders = inventory_folders(
        providers
            .chain(developer)
            .chain(downloads)
            .filter(|source| storage_review::on_fixed_drive(source.path())),
    );
    let roots: Vec<_> = folders
        .iter()
        .map(|folder| folder.source.path().to_owned())
        .collect();
    send(Update::Found(Inventory {
        folders,
        system_drive,
    }));
    let deadline = Instant::now() + Duration::from_secs(22);
    let measure = |(index, root): (usize, &PathBuf)| {
        let size = if !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
            let (bytes, _) = super::scanner::measure_dir_tree_fast(root, Some(cancel));
            if cancel.load(Ordering::Relaxed) {
                Size::Unavailable
            } else {
                Size::Measured(bytes)
            }
        } else {
            Size::Unavailable
        };
        send(Update::Size { index, size });
    };
    if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(3).build() {
        pool.install(|| roots.par_iter().enumerate().for_each(measure));
    } else {
        roots.iter().enumerate().for_each(measure);
    }
    send(Update::Finished);
}

fn inventory_folders(sources: impl Iterator<Item = Source>) -> Vec<Folder> {
    let mut seen = HashSet::new();
    let mut folders: Vec<_> = sources
        .filter_map(|source| {
            let key = storage_review::normalize(source.path());
            seen.insert(key.clone()).then_some(Folder {
                source,
                size: Size::Pending,
                key,
            })
        })
        .collect();
    folders.sort_by(|a, b| a.key.cmp(&b.key));
    folders
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_nested_folders_without_double_counting_measured_bytes() {
        let parent = Source::Downloads(PathBuf::from(r"C:\Downloads"));
        let duplicate = Source::Downloads(PathBuf::from(r"c:\downloads"));
        let nested = Source::Developer {
            category: "dev-caches",
            name: "Package cache",
            note: "Package downloads",
            path: PathBuf::from(r"C:\Downloads\cache"),
        };
        let sibling = Source::Downloads(PathBuf::from(r"C:\Downloads-old"));
        let mut inventory = Inventory {
            folders: inventory_folders([nested, parent, duplicate, sibling].into_iter()),
            system_drive: None,
        };
        assert_eq!(inventory.folders.len(), 3);
        for folder in &mut inventory.folders {
            folder.size = Size::Measured(match folder.key.as_str() {
                r"c:\downloads" => 200,
                r"c:\downloads-old" => 75,
                _ => 60,
            });
        }
        assert_eq!(inventory.measured(), (3, 275));
        inventory.folders[0].size = Size::Unavailable;
        assert_eq!(inventory.measured(), (2, 135));
    }
}
