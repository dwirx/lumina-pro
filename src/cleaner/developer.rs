use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::cache_catalog::{child_directories, editor_cache_paths, is_plain_path, EDITOR_ROOTS};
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
) -> Vec<DeveloperCache> {
    let mut categories = Vec::new();
    let mut add = |id, name, description, roots: &[(Option<&Path>, &[&str])]| {
        categories.push(DeveloperCache {
            id,
            name,
            description,
            paths: roots
                .iter()
                .flat_map(|(base, leaves)| {
                    base.iter()
                        .flat_map(move |base| leaves.iter().map(move |leaf| base.join(leaf)))
                })
                .filter(|path| is_plain_path(path) && path.is_dir())
                .collect(),
        });
    };

    add(
        "dev-caches",
        "General Developer Caches",
        "npm, uv, Gradle, Deno, Composer, Scoop and other developer downloads.",
        &[
            (
                local,
                &[
                    "npm-cache",
                    r"uv\cache",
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
                ],
            ),
            (
                env_path("GRADLE_USER_HOME")
                    .or_else(|| home.map(|p| p.join(".gradle")))
                    .as_deref(),
                &["caches"],
            ),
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
        "NuGet HTTP responses and legacy download cache.",
        &[(
            local,
            &[r"NuGet\v3-cache", r"NuGet\Cache", r"NuGet\http-cache"],
        )],
    );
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
    append("dev-pnpm", pnpm_store_paths(local));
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
                    .flat_map(|profile| leaves.iter().map(move |leaf| profile.join(leaf)))
                    .filter(|path| is_plain_path(path) && path.is_dir())
                    .collect(),
            );
        }
    }
    let cloud = env_path("CLOUDSDK_CONFIG").or_else(|| roaming.map(|p| p.join("gcloud")));
    if let Some(cloud) = cloud {
        append(
            "dev-gcloud",
            old_matching_files(&cloud.join("logs"), "log", 7, true),
        );
    }
    categories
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
        super::drives::list_drives()
            .into_iter()
            .filter(|drive| drive.drive_type == "Fixed")
            .map(|drive| PathBuf::from(drive.root).join(".pnpm-store")),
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
        .filter(|path| is_plain_path(path) && path.is_dir())
        .collect()
}

pub(super) fn old_matching_files(
    root: &Path,
    extension: &str,
    days: u64,
    dated_folders: bool,
) -> Vec<PathBuf> {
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
        .filter(|path| is_plain_path(path))
        .filter_map(|path| std::fs::read_dir(path).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| still_old(path, extension, days))
        .collect()
}

pub(super) fn still_old(path: &Path, extension: &str, days: u64) -> bool {
    is_plain_path(path)
        && std::fs::symlink_metadata(path)
            .is_ok_and(|meta| old_file_metadata(path, &meta, extension, days))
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
            .is_some_and(|elapsed| elapsed >= Duration::from_secs(days * 24 * 3600))
}
