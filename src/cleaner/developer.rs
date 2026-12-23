use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use super::cache_catalog::{
    child_directories, editor_cache_paths, is_plain_dir, is_plain_dir_under_verified_base,
    EDITOR_ROOTS,
};
use super::scanner::{enumerate_dir_fast, FastDirEntry};
use super::targets::env_path;

pub(super) struct DeveloperCache {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub paths: Vec<PathBuf>,
}

pub(super) const EDITOR_DEVELOPER_IDS: &[&str] = &["dev-vscode", "dev-cursor", "dev-plugins"];

pub(super) fn discover(
    local: Option<&Path>,
    roaming: Option<&Path>,
    home: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> Vec<DeveloperCache> {
    discover_caches(local, roaming, home, false, cancel)
}

pub(super) fn storage_roots(
    local: Option<&Path>,
    roaming: Option<&Path>,
    home: Option<&Path>,
) -> Vec<DeveloperCache> {
    discover_caches(local, roaming, home, true, None)
}

fn discover_caches(
    local: Option<&Path>,
    roaming: Option<&Path>,
    home: Option<&Path>,
    roots_only: bool,
    cancel: Option<&AtomicBool>,
) -> Vec<DeveloperCache> {
    let mut categories = Vec::new();
    let mut add = |id, name, description, roots: &[(Option<&Path>, &[&str])]| {
        let mut paths = Vec::new();
        for &(base, leaves) in roots {
            let Some(base) = base else {
                continue;
            };
            if !is_plain_dir(base) {
                continue;
            }
            for leaf in leaves {
                let candidate = base.join(leaf);
                if is_plain_dir_under_verified_base(base, &candidate) {
                    paths.push(candidate);
                }
            }
        }
        categories.push(DeveloperCache {
            id,
            name,
            description,
            paths,
        });
    };

    let prog_data = env_path("PROGRAMDATA");
    add(
        "dev-caches",
        "General Developer Caches",
        "npm, uv, ruff, Poetry, Cypress, Turbo, Gradle, Deno, Composer, Chocolatey, Scoop and other developer downloads.",
        &[
            (
                local,
                &[
                    "npm-cache",
                    r"uv\cache",
                    r"ruff\cache",
                    r"pypoetry\Cache",
                    r"pdm\Cache",
                    r"hatch\cache",
                    r"Cypress\Cache",
                    "Turbo",
                    r"deno\deps",
                    r"deno\npm",
                    r"deno\gen",
                    r"electron\Cache",
                    r"Composer\files",
                    r"chocolatey\cache",
                    "ms-playwright",
                    r"node-gyp\Cache",
                ],
            ),
            (roaming, &["npm-cache"]),
            (
                home,
                &[
                    r".npm\_cacache",
                    r"scoop\cache",
                    r".gradle\wrapper\dists",
                    r".cache\puppeteer",
                    r".cache\ms-playwright",
                    r".cache\ruff",
                    r".cache\pre-commit",
                    r".cache\mypy",
                    r".cache\pytest",
                ],
            ),
            (prog_data.as_deref(), &[r"chocolatey\cache", r"chocolatey\logs"]),
            (
                env_path("GRADLE_USER_HOME")
                    .or_else(|| home.map(|p| p.join(".gradle")))
                    .as_deref(),
                &["caches"],
            ),
        ],
    );
    add(
        "dev-ml-caches",
        "PyTorch & Triton Compiler Caches",
        "JIT-compiled PyTorch Inductor kernels, Triton compiler caches, and HuggingFace transfer chunk caches. Downloaded ML model weights are never touched.",
        &[
            (
                home,
                &[
                    r".triton\cache",
                    r".cache\torch\inductor",
                    r".cache\huggingface\xet",
                ],
            ),
            (local, &[r"torch\inductor"]),
        ],
    );
    add("dev-pnpm", "pnpm Package Store & Cache", "Downloaded package content, store indexes and metadata. Offline installs may need to download packages again.",
        &[(local, &["pnpm-cache", r"pnpm\metadata-cache", r"pnpm\dlx"])]);
    add(
        "dev-yarn",
        "Yarn Download Cache",
        "Downloaded packages for Yarn Classic and Berry.",
        &[
            (local, &[r"Yarn\Cache"]),
            (home, &[r".cache\yarn", r".yarn\berry\cache"]),
        ],
    );
    add(
        "dev-bun",
        "Bun Package Cache",
        "Downloaded packages used by bun install.",
        &[(home, &[r".bun\install\cache"])],
    );
    add(
        "dev-pip",
        "Python pip Cache",
        "Downloaded packages, HTTP responses and built wheels.",
        &[
            (
                local,
                &[r"pip\Cache", r"pip\http-v2", r"pip\http", r"pip\wheels"],
            ),
            (home, &[r".cache\pip"]),
        ],
    );
    let go = std::env::var_os("GOPATH").map_or_else(
        || home.into_iter().map(|p| p.join("go")).collect(),
        |value| std::env::split_paths(&value).collect::<Vec<_>>(),
    );
    let go_modules = env_path("GOMODCACHE");
    let go_roots: Vec<_> = go
        .iter()
        .map(|path| (Some(path.as_path()), &[r"pkg\mod\cache\download"][..]))
        .chain([
            (local, &["go-build"][..]),
            (go_modules.as_deref(), &[r"cache\download"][..]),
        ])
        .collect();
    add(
        "dev-go",
        "Go Build & Module Downloads",
        "Go compiler cache and downloaded module archives.",
        &go_roots,
    );
    let cargo = env_path("CARGO_HOME").or_else(|| home.map(|p| p.join(".cargo")));
    add(
        "dev-cargo",
        "Rust Cargo Cache",
        "Downloaded registry archives, extracted crate sources and Git checkouts.",
        &[(
            cargo.as_deref(),
            &[
                r"registry\cache",
                r"registry\src",
                r"git\checkouts",
                r"git\db",
            ],
        )],
    );
    let rustup = env_path("RUSTUP_HOME").or_else(|| home.map(|p| p.join(".rustup")));
    add(
        "dev-rustup",
        "Rustup Download Cache",
        "Cached toolchain downloads and temporary extraction files.",
        &[(rustup.as_deref(), &["downloads", "tmp"])],
    );
    add(
        "dev-nuget",
        ".NET NuGet HTTP Cache",
        "NuGet HTTP responses, plugin operation cache and legacy download cache.",
        &[(
            local,
            &[
                r"NuGet\v3-cache",
                r"NuGet\Cache",
                r"NuGet\http-cache",
                r"NuGet\plugins-cache",
            ],
        )],
    );
    let java_low = home.map(|home| home.join(r"AppData\LocalLow"));
    add(
        "dev-java",
        "Java Deployment Cache & Crash Logs",
        "Cached Java Web Start resources and old JVM crash reports. Java re-downloads cached applications.",
        &[
            (local, &[r"Sun\Java\Deployment\cache"]),
            (java_low.as_deref(), &[r"Sun\Java\Deployment\cache"]),
        ],
    );
    add("dev-conda", "Conda Downloaded Archives", "Cached .conda and .tar.bz2 packages older than 30 days. Extracted packages can be referenced by environments.", &[]);
    add("dev-maven", "Maven Download Remnants", "Failed download markers and partial transfers older than 30 days.", &[]);
    add(
        "dev-visual-studio",
        "Visual Studio Component & Image Cache",
        "Per-user component model, image and designer caches.",
        &[],
    );
    add(
        EDITOR_DEVELOPER_IDS[0],
        "VS Code Editor Cache",
        "Editor runtime and compiled JavaScript caches.",
        &[],
    );
    add(
        EDITOR_DEVELOPER_IDS[1],
        "Cursor Editor Cache",
        "Cursor runtime and compiled JavaScript caches.",
        &[],
    );
    add(
        "dev-jetbrains",
        "JetBrains Cache & Indexing",
        "IDE caches, indexes and temporary files for installed JetBrains products.",
        &[],
    );
    add(
        EDITOR_DEVELOPER_IDS[2],
        "Developer Plugin Cache",
        "Downloaded editor extension packages.",
        &[],
    );
    add(
        "dev-gcloud",
        "Google Cloud CLI Logs",
        "Selected Google Cloud CLI log files older than seven days.",
        &[],
    );
    let hex = env_path("HEX_HOME").or_else(|| home.map(|p| p.join(".hex")));
    add(
        "dev-hex",
        "Elixir Hex Cache",
        "Downloaded Hex package archives.",
        &[(hex.as_deref(), &["packages"])],
    );
    let stack = env_path("STACK_ROOT").or_else(|| roaming.map(|p| p.join("stack")));
    add(
        "dev-haskell",
        "Haskell Temporary Files",
        "Temporary Stack files and downloaded Stack setup archives.",
        &[
            (stack.as_deref(), &["tmp", "setup-exe-cache"]),
            (local, &[r"Programs\stack\tmp"]),
        ],
    );
    let opam = env_path("OPAMROOT").or_else(|| home.map(|p| p.join(".opam")));
    add(
        "dev-opam",
        "OCaml Opam Cache",
        "Downloaded Opam source archives.",
        &[
            (opam.as_deref(), &["download-cache"]),
            (local, &[r"opam\download-cache"]),
        ],
    );

    let mut append = |id, paths: Vec<PathBuf>| {
        if let Some(category) = categories.iter_mut().find(|category| category.id == id) {
            category.paths.extend(paths);
        }
    };
    let npm = env_path("npm_config_cache").map(|root| root.join("_cacache"));
    append(
        "dev-caches",
        npm.into_iter().filter(|path| is_plain_dir(path)).collect(),
    );
    if let Some(pip) = env_path("PIP_CACHE_DIR") {
        if is_plain_dir(&pip) {
            let paths = ["http-v2", "http", "wheels"]
                .into_iter()
                .map(|leaf| pip.join(leaf))
                .filter(|path| is_plain_dir_under_verified_base(&pip, path))
                .collect();
            append("dev-pip", paths);
        }
    }
    if roots_only {
        for (id, variable) in [
            ("dev-caches", "UV_CACHE_DIR"),
            ("dev-yarn", "YARN_CACHE_FOLDER"),
            ("dev-nuget", "NUGET_HTTP_CACHE_PATH"),
        ] {
            let root = env_path(variable)
                .filter(|path| path.parent().is_some() && is_plain_dir(path));
            append(id, root.into_iter().collect());
        }
    }
    append("dev-pnpm", pnpm_store_paths(local));
    if let Some(home) = home {
        append("dev-java", old_jvm_crash_logs(home));
    }
    let conda_roots: Vec<_> = std::env::var_os("CONDA_PKGS_DIRS")
        .map_or_else(Vec::new, |paths| std::env::split_paths(&paths).collect())
        .into_iter()
        .chain(home.into_iter().flat_map(|home| {
            [r".conda\pkgs", r"miniconda3\pkgs", r"anaconda3\pkgs", r"miniforge3\pkgs", r"mambaforge\pkgs"]
                .map(|leaf| home.join(leaf))
        }))
        .chain(local.into_iter().map(|local| local.join(r"conda\conda\pkgs")))
        .filter(|path| is_plain_dir(path))
        .collect();
    let maven_root = home
        .map(|home| home.join(r".m2\repository"))
        .filter(|path| is_plain_dir(path));
    if roots_only {
        append("dev-conda", conda_roots);
        append("dev-maven", maven_root.into_iter().collect());
    } else {
        let now_unix = unix_now_secs();
        let conda_files: Vec<PathBuf> = conda_roots
            .iter()
            .flat_map(|root| {
                enumerate_dir_fast(root, cancel)
                    .into_iter()
                    .filter(|entry| is_old_conda_fast(entry, now_unix))
                    .map(|entry| root.join(entry.name))
            })
            .collect();
        append("dev-conda", conda_files);
        if let Some(root) = maven_root {
            if !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                append(
                    "dev-maven",
                    collect_old_maven_remnants_fast(&root, now_unix, cancel),
                );
            }
        }
    }
    if let Some(roaming) = roaming {
        for editor in EDITOR_ROOTS {
            let (runtime, extensions) = editor_cache_paths(&roaming.join(editor));
            let id = if *editor == "Cursor" {
                EDITOR_DEVELOPER_IDS[1]
            } else {
                EDITOR_DEVELOPER_IDS[0]
            };
            append(id, runtime);
            append(EDITOR_DEVELOPER_IDS[2], extensions);
        }
    }
    if let Some(local) = local {
        for (id, root, leaves) in [
            (
                "dev-visual-studio",
                r"Microsoft\VisualStudio",
                &[
                    "ComponentModelCache",
                    "ImageLibraryCache",
                    "ImageCache",
                    r"Designer\ShadowCache",
                ][..],
            ),
            (
                "dev-jetbrains",
                "JetBrains",
                &["caches", "index", "tmp", "log"][..],
            ),
        ] {
            append(
                id,
                child_directories(&local.join(root))
                    .flat_map(|profile| {
                        leaves
                            .iter()
                            .map(move |leaf| (profile.clone(), profile.join(leaf)))
                    })
                    .filter(|(profile, path)| is_plain_dir_under_verified_base(profile, path))
                    .map(|(_, path)| path)
                    .collect(),
            );
        }
        let roslyn = local.join(r"Microsoft\VisualStudio\Roslyn\Cache");
        if is_plain_dir(&roslyn) {
            append("dev-visual-studio", vec![roslyn]);
        }
    }
    let cloud = env_path("CLOUDSDK_CONFIG").or_else(|| roaming.map(|p| p.join("gcloud")));
    if let Some(cloud) = cloud {
        let logs = cloud.join("logs");
        let paths = if roots_only {
            is_plain_dir(&logs).then_some(logs).into_iter().collect()
        } else {
            old_matching_files(&logs, "log", 7, true)
        };
        append("dev-gcloud", paths);
    }
    categories
}

pub(super) fn is_old_conda_archive(path: &Path, meta: &std::fs::Metadata) -> bool {
    if old_file_metadata(path, meta, "conda", 30) {
        return true;
    }
    path.file_name().is_some_and(|leaf| leaf.to_string_lossy().to_ascii_lowercase().ends_with(".tar.bz2"))
        && old_file_metadata(path, meta, "bz2", 30)
}

pub(super) fn is_old_maven_remnant(path: &Path, meta: &std::fs::Metadata) -> bool {
    old_file_metadata(path, meta, "lastUpdated", 30)
        || old_file_metadata(path, meta, "part", 30)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_old_fast_entry(entry: &FastDirEntry, extension: &str, days: u64, now_unix: u64) -> bool {
    !entry.is_dir
        && !entry.is_reparse
        && entry.modified_unix > 0
        && now_unix.saturating_sub(entry.modified_unix) >= days.saturating_mul(86_400)
        && Path::new(&entry.name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

fn is_old_conda_fast(entry: &FastDirEntry, now_unix: u64) -> bool {
    if is_old_fast_entry(entry, "conda", 30, now_unix) {
        return true;
    }
    entry.name.to_ascii_lowercase().ends_with(".tar.bz2")
        && is_old_fast_entry(entry, "bz2", 30, now_unix)
}

fn is_old_maven_fast(entry: &FastDirEntry, now_unix: u64) -> bool {
    is_old_fast_entry(entry, "lastUpdated", 30, now_unix)
        || is_old_fast_entry(entry, "part", 30, now_unix)
}

/// Parallel Win32 `FindFirstFileExW` Maven remnant collector (replaces single-threaded `walkdir`).
fn collect_old_maven_remnants_fast(
    root: &Path,
    now_unix: u64,
    cancel: Option<&AtomicBool>,
) -> Vec<PathBuf> {
    const MAX_MAVEN_ENTRIES: usize = 100_000;
    const MAX_MAVEN_DEPTH: usize = 32;

    fn walk(
        dir: &Path,
        depth: usize,
        now_unix: u64,
        cancel: Option<&AtomicBool>,
        seen: &AtomicUsize,
        out: &Mutex<Vec<PathBuf>>,
    ) {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || depth > MAX_MAVEN_DEPTH
            || seen.load(Ordering::Relaxed) >= MAX_MAVEN_ENTRIES
        {
            return;
        }
        let entries = enumerate_dir_fast(dir, cancel);
        let prev = seen.fetch_add(entries.len(), Ordering::Relaxed);
        if prev >= MAX_MAVEN_ENTRIES {
            return;
        }
        let mut local_matches = Vec::new();
        let mut subdirs = Vec::new();
        for entry in entries {
            if entry.is_reparse {
                continue;
            }
            if entry.is_dir {
                if depth < MAX_MAVEN_DEPTH {
                    subdirs.push(dir.join(entry.name));
                }
            } else if is_old_maven_fast(&entry, now_unix) {
                local_matches.push(dir.join(entry.name));
            }
        }
        if !local_matches.is_empty() {
            if let Ok(mut guard) = out.lock() {
                guard.extend(local_matches);
            }
        }
        if subdirs.len() > 1 {
            subdirs.par_iter().for_each(|sub| {
                walk(sub, depth + 1, now_unix, cancel, seen, out);
            });
        } else if let Some(sub) = subdirs.first() {
            walk(sub, depth + 1, now_unix, cancel, seen, out);
        }
    }

    let seen = AtomicUsize::new(0);
    let out = Mutex::new(Vec::new());
    walk(root, 0, now_unix, cancel, &seen, &out);
    out.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// JVM fatal-error reports written to the working directory. Keep recent ones for diagnosis.
fn old_jvm_crash_logs(home: &Path) -> Vec<PathBuf> {
    let now_unix = unix_now_secs();
    enumerate_dir_fast(home, None)
        .into_iter()
        .filter(|entry| {
            (entry.name.starts_with("hs_err_pid") || entry.name.starts_with("replay_pid"))
                && is_old_fast_entry(entry, "log", 30, now_unix)
        })
        .map(|entry| home.join(entry.name))
        .collect()
}

fn pnpm_store_paths(local: Option<&Path>) -> Vec<PathBuf> {
    let mut stores: Vec<_> = [
        local.map(|p| p.join(r"pnpm\store")),
        env_path("PNPM_HOME").map(|p| p.join("store")),
        env_path("XDG_DATA_HOME").map(|p| p.join(r"pnpm\store")),
        env_path("PNPM_STORE_DIR"),
    ]
    .into_iter()
    .flatten()
    .collect();
    #[cfg(windows)]
    stores.extend(
        super::drives::list_fixed_drive_roots()
            .into_iter()
            .map(|root| PathBuf::from(root).join(".pnpm-store")),
    );
    // Leave the global virtual store, which installed projects can reference via symlinks.
    stores
        .iter()
        .flat_map(|root| {
            std::iter::once(root.clone()).chain(child_directories(root).filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.strip_prefix('v').is_some_and(|version| {
                            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())
                        })
                    })
            }))
        })
        .flat_map(|version| [version.join("files"), version.join("index")])
        .filter(|path| is_plain_dir(path))
        .collect()
}

pub(super) fn old_matching_files(
    root: &Path,
    extension: &str,
    days: u64,
    dated_folders: bool,
) -> Vec<PathBuf> {
    if !is_plain_dir(root) {
        return Vec::new();
    }
    let now_unix = unix_now_secs();
    let folders = dated_folders
        .then(|| {
            child_directories(root).filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.len() == 10
                            && name.bytes().enumerate().all(|(i, byte)| {
                                if matches!(i, 4 | 7) {
                                    byte == b'-'
                                } else {
                                    byte.is_ascii_digit()
                                }
                            })
                    })
            })
        })
        .into_iter()
        .flatten();
    std::iter::once(root.to_path_buf())
        .chain(folders)
        .flat_map(|folder| {
            enumerate_dir_fast(&folder, None)
                .into_iter()
                .filter(|entry| is_old_fast_entry(entry, extension, days, now_unix))
                .map(move |entry| folder.join(entry.name))
        })
        .collect()
}

pub(super) fn old_file_metadata(
    path: &Path,
    meta: &std::fs::Metadata,
    extension: &str,
    days: u64,
) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        && meta.is_file()
        && meta
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|elapsed| elapsed >= Duration::from_secs(days.saturating_mul(24 * 3600)))
}
