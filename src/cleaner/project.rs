use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use super::cache_catalog::{child_directories, is_plain_path};
use super::{is_analyze_recyclable, move_to_recycle_bin};
use crate::types::CleanerError;

const MAX_DIRECTORIES: usize = 40_000;
const MAX_DEPTH: usize = 24;

#[derive(Debug)]
pub struct ProjectArtifact {
    pub path: PathBuf,
    pub kind: &'static str,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Default, Debug)]
pub struct ProjectScan {
    pub artifacts: Vec<ProjectArtifact>,
    pub limited: bool,
}

struct Rule {
    marker: &'static str,
    folder: &'static str,
    kind: &'static str,
    requires_git_ignore: bool,
}

const RULES: &[Rule] = &[
    Rule {
        marker: "package.json",
        folder: "node_modules",
        kind: "JavaScript dependencies",
        requires_git_ignore: false,
    },
    Rule {
        marker: "package.json",
        folder: ".next",
        kind: "Next.js build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "package.json",
        folder: ".nuxt",
        kind: "Nuxt build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "package.json",
        folder: ".turbo",
        kind: "Turborepo cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "package.json",
        folder: "dist",
        kind: "JavaScript build",
        requires_git_ignore: true,
    },
    Rule {
        marker: "package.json",
        folder: "build",
        kind: "JavaScript build",
        requires_git_ignore: true,
    },
    Rule {
        marker: "Cargo.toml",
        folder: "target",
        kind: "Cargo build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "pom.xml",
        folder: "target",
        kind: "Maven build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "build.gradle",
        folder: ".gradle",
        kind: "Gradle cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "build.gradle.kts",
        folder: ".gradle",
        kind: "Gradle cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "build.gradle",
        folder: "build",
        kind: "Gradle build",
        requires_git_ignore: true,
    },
    Rule {
        marker: "build.gradle.kts",
        folder: "build",
        kind: "Gradle build",
        requires_git_ignore: true,
    },
    Rule {
        marker: "pyproject.toml",
        folder: ".pytest_cache",
        kind: "pytest cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "pyproject.toml",
        folder: ".mypy_cache",
        kind: "mypy cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "pyproject.toml",
        folder: ".ruff_cache",
        kind: "Ruff cache",
        requires_git_ignore: false,
    },
    Rule {
        marker: "pyproject.toml",
        folder: "__pycache__",
        kind: "Python bytecode",
        requires_git_ignore: false,
    },
    Rule {
        marker: "requirements.txt",
        folder: "__pycache__",
        kind: "Python bytecode",
        requires_git_ignore: false,
    },
    Rule {
        marker: "mix.exs",
        folder: "_build",
        kind: "Elixir build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "stack.yaml",
        folder: ".stack-work",
        kind: "Haskell Stack build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "cabal.project",
        folder: "dist-newstyle",
        kind: "Haskell Cabal build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "dune-project",
        folder: "_build",
        kind: "OCaml Dune build",
        requires_git_ignore: false,
    },
    Rule {
        marker: "*.csproj",
        folder: "obj",
        kind: ".NET intermediates",
        requires_git_ignore: false,
    },
    Rule {
        marker: "*.csproj",
        folder: "bin",
        kind: ".NET build",
        requires_git_ignore: true,
    },
];

pub fn validate_root(root: &Path) -> Result<(), CleanerError> {
    if !is_analyze_recyclable(root) || !is_plain_path(root) || !root.is_dir() {
        return Err(CleanerError::InvalidPath(
            "Choose an existing local project or workspace folder.".into(),
        ));
    }
    for env in ["USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
        if super::targets::env_path(env).is_some_and(|path| {
            path.to_string_lossy()
                .eq_ignore_ascii_case(&root.to_string_lossy())
        }) {
            return Err(CleanerError::InvalidPath(
                "Choose a specific project or workspace folder.".into(),
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;

        let drive: Vec<u16> = root
            .ancestors()
            .last()
            .unwrap_or(root)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        if unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != 3 {
            return Err(CleanerError::InvalidPath(
                "Project Purge uses the Recycle Bin on fixed local drives.".into(),
            ));
        }
    }
    Ok(())
}

pub fn scan(root: &Path, cancel: &AtomicBool) -> Result<ProjectScan, CleanerError> {
    validate_root(root)?;
    let mut result = ProjectScan::default();
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut visited = 0;
    while let Some((project, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }
        if visited == MAX_DIRECTORIES {
            result.limited = true;
            break;
        }
        visited += 1;
        let mut matches = HashSet::new();
        {
            let mut paths = RULES.iter().filter(|rule| {
                let candidate = project.join(rule.folder);
                candidate.is_dir() && marker_exists(&project, rule.marker)
            });
            for rule in &mut paths {
                let candidate = project.join(rule.folder);
                if !matches.insert(candidate.clone()) || !allowed(&candidate, rule) {
                    continue;
                }
                let (bytes, files, _) =
                    super::scanner::scan_path_stats_with_samples(&candidate, 0, Some(cancel));
                result.artifacts.push(ProjectArtifact {
                    path: candidate,
                    kind: rule.kind,
                    bytes,
                    files,
                });
            }
        }
        let children = child_directories(&project).filter(|child| {
            child
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    !name.starts_with('.')
                        && ![
                            "node_modules",
                            "target",
                            "dist",
                            "build",
                            "_build",
                            "dist-newstyle",
                            "bin",
                            "obj",
                            "__pycache__",
                        ]
                        .iter()
                        .any(|skip| name.eq_ignore_ascii_case(skip))
                })
        });
        if depth < MAX_DEPTH {
            pending.extend(children.map(|child| (child, depth + 1)));
        } else if children.count() != 0 {
            result.limited = true;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }
    result
        .artifacts
        .sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    Ok(result)
}

pub fn recycle(root: &Path, paths: Vec<PathBuf>) -> Vec<(PathBuf, Result<(), CleanerError>)> {
    let valid_root = validate_root(root).is_ok();
    paths
        .into_iter()
        .map(|path| {
            let valid = valid_root
                && path.starts_with(root)
                && path != root
                && path.parent().is_some_and(|parent| {
                    RULES.iter().any(|rule| {
                        path.file_name()
                            .is_some_and(|name| name.eq_ignore_ascii_case(rule.folder))
                            && marker_exists(parent, rule.marker)
                            && allowed(&path, rule)
                    })
                });
            let result = if valid {
                move_to_recycle_bin(&path).and_then(|()| match std::fs::symlink_metadata(&path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(CleanerError::Io(
                        "Windows did not confirm that the folder moved.".into(),
                    )),
                })
            } else {
                Err(CleanerError::InvalidPath(
                    "The artifact changed or could not be verified. Scan again.".into(),
                ))
            };
            (path, result)
        })
        .collect()
}

fn marker_exists(project: &Path, marker: &str) -> bool {
    if marker == "*.csproj" {
        return std::fs::read_dir(project).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("csproj"))
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
            })
        });
    }
    let path = project.join(marker);
    path.is_file() && is_plain_path(&path)
}

fn allowed(path: &Path, rule: &Rule) -> bool {
    // Treat any source-controlled artifact or nested repository root as project data.
    if !path.is_dir()
        || !is_plain_path(path)
        || !is_analyze_recyclable(path)
        || path.join(".git").exists()
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(repo) = parent.ancestors().find(|dir| dir.join(".git").exists()) else {
        return !rule.requires_git_ignore;
    };
    if !is_plain_path(&repo.join(".git")) {
        return false;
    }
    // Disable fsmonitor and use literal pathspecs for paths supplied to Git.
    let Some(name) = path.file_name() else {
        return false;
    };
    let Some(git_path) = installed_git() else {
        return false;
    };
    let git = || {
        let mut command = crate::backend::tools::hidden_program(&git_path);
        command
            .current_dir(parent)
            .args(["-c", "core.fsmonitor=false"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    let output = git()
        .args(["--literal-pathspecs", "ls-files", "-z", "--"])
        .arg(name)
        .output();
    if !output.is_ok_and(|result| result.status.success() && result.stdout.is_empty()) {
        return false;
    }
    if !rule.requires_git_ignore {
        return true;
    }
    git()
        .args(["check-ignore", "-q", "--"])
        .arg(format!("{}/", rule.folder))
        .status()
        .is_ok_and(|status| status.success())
        && git()
            .args([
                "--literal-pathspecs",
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
            ])
            .arg(name)
            .output()
            .is_ok_and(|result| result.status.success() && result.stdout.is_empty())
}

fn installed_git() -> Option<PathBuf> {
    [
        super::targets::env_path("ProgramFiles").map(|base| base.join("Git")),
        super::targets::env_path("ProgramFiles(x86)").map(|base| base.join("Git")),
        super::targets::env_path("LOCALAPPDATA").map(|base| base.join(r"Programs\Git")),
    ]
    .into_iter()
    .flatten()
    .map(|root| root.join(r"cmd\git.exe"))
    .find(|path| is_plain_path(path) && path.is_file())
}

pub fn pick_folder() -> Result<Option<PathBuf>, CleanerError> {
    pick_folder_with_owner(0)
}

#[cfg(windows)]
pub(crate) fn pick_folder_with_owner(owner: isize) -> Result<Option<PathBuf>, CleanerError> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
        SIGDN_FILESYSPATH,
    };

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let error = |error: windows::core::Error| CleanerError::Io(format!("Folder picker: {error}"));
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(error)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        dialog
            .SetOptions(
                dialog.GetOptions().map_err(error)?
                    | FOS_PICKFOLDERS
                    | FOS_FORCEFILESYSTEM
                    | FOS_PATHMUSTEXIST,
            )
            .map_err(error)?;
        if let Err(failure) = dialog.Show(HWND(owner as _)) {
            return if failure.code().0 as u32 == 0x800704c7 {
                Ok(None)
            } else {
                Err(error(failure))
            };
        }
        let name = dialog
            .GetResult()
            .map_err(error)?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(error)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}

#[cfg(not(windows))]
pub(crate) fn pick_folder_with_owner(_owner: isize) -> Result<Option<PathBuf>, CleanerError> {
    Err(CleanerError::Io(
        "The folder picker is available on Windows.".into(),
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn only_manifest_backed_and_untracked_outputs_are_candidates() {
        let root = std::env::temp_dir().join(format!(
            "lumina-project-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::create_dir_all(root.join("manual").join("target")).unwrap();
        fs::write(root.join("package.json"), b"{}").unwrap();
        fs::write(
            root.join("node_modules").join("dependency.js"),
            b"generated",
        )
        .unwrap();
        fs::write(root.join("dist").join("bundle.js"), b"generated").unwrap();
        fs::write(root.join("build").join("source.js"), b"project").unwrap();
        fs::write(root.join(".gitignore"), b"/dist/\n").unwrap();
        let cancel = AtomicBool::new(false);

        let result = scan(&root, &cancel).unwrap();
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].path, root.join("node_modules"));
        if let Some(git) = installed_git() {
            let git = || {
                let mut command = crate::backend::tools::hidden_program(&git);
                command
                    .current_dir(&root)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                command
            };
            assert!(git().args(["init", "--quiet"]).status().unwrap().success());
            assert!(git()
                .args(["add", "--force", "node_modules/dependency.js"])
                .status()
                .unwrap()
                .success());
            let result = scan(&root, &cancel).unwrap();
            assert_eq!(result.artifacts.len(), 1);
            assert_eq!(result.artifacts[0].path, root.join("dist"));
            let skipped = recycle(&root, vec![root.join("node_modules")]);
            assert!(skipped[0].1.is_err());
            assert!(root.join("node_modules").join("dependency.js").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }
}
