//! A small portable scanner that never follows links. Lumina Pro builds its tree from its own
//! (MFT / FindFirstFileEx) scanner instead; this one serves tests, the demo and non-Windows use.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::sizes;
use crate::tree::{NodeId, SpaceTree, SpaceTreeBuilder, ROOT};

pub fn scan_path(root: &Path, cancel: Option<&AtomicBool>) -> std::io::Result<SpaceTree> {
    let started = Instant::now();
    let meta = std::fs::symlink_metadata(root)?;
    let name = root.to_string_lossy().into_owned();
    let mut b = SpaceTreeBuilder::new(root, &name);
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a folder",
        ));
    }
    let mut stack: Vec<(std::path::PathBuf, NodeId)> = vec![(root.to_path_buf(), ROOT)];
    while let Some((dir, id)) = stack.pop() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(m) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if m.file_type().is_symlink() {
                continue;
            }
            if m.is_dir() {
                let child = b.add_dir(id, name.as_str(), 0);
                stack.push((path, child));
            } else {
                let modified = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                b.add_file(
                    id,
                    name.as_str(),
                    m.len(),
                    sizes::allocated(&m, &path),
                    modified,
                );
            }
        }
    }
    Ok(b.scan_ms(started.elapsed().as_millis() as u64).finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_a_folder() {
        let dir = std::env::temp_dir().join(format!("spacemap-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/x.bin"), vec![0u8; 5000]).unwrap();
        std::fs::write(dir.join("a/y.txt"), b"hello").unwrap();
        let t = scan_path(&dir, None).unwrap();
        assert_eq!(t.root().size, 5005);
        assert_eq!(t.root().files, 2);
        let x = t.find_rel("a/b/x.bin").unwrap();
        assert!(t.node(x).modified > 0);
        assert_eq!(t.path(x), dir.join("a").join("b").join("x.bin"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
