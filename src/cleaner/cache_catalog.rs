//! Cache locations in the default Windows profiles of supported apps.
//! Chromium and Electron use shared layouts, so cache leaves are listed once per engine.
//! Every discovered path is a specific cache leaf below a known product root.

use std::path::{Component, Path, PathBuf};

const CHROMIUM_ROOTS: &[&str] = &[
    r"Google\Chrome\User Data",
    r"Google\Chrome Beta\User Data",
    r"Google\Chrome Dev\User Data",
    r"Google\Chrome SxS\User Data",
    r"Google\Chrome for Testing\User Data",
    r"Chromium\User Data",
    r"Microsoft\Edge\User Data",
    r"Microsoft\Edge Beta\User Data",
    r"Microsoft\Edge Dev\User Data",
    r"Microsoft\Edge SxS\User Data",
    r"BraveSoftware\Brave-Browser\User Data",
    r"BraveSoftware\Brave-Browser-Beta\User Data",
    r"BraveSoftware\Brave-Browser-Nightly\User Data",
    r"Vivaldi\User Data",
    r"Yandex\YandexBrowser\User Data",
    r"Comodo\Dragon\User Data",
    r"CentBrowser\User Data",
    r"Epic Privacy Browser\User Data",
    r"Avast Software\Browser\User Data",
    r"DuckDuckGo\EBWebView",
    r"Arc\User Data",
    r"Packages\TheBrowserCompany.Arc_ttt1ap7aakyb4\LocalCache\Local\Arc\User Data",
];

const OPERA_ROOTS: &[&str] = &[
    r"Opera Software\Opera Stable",
    r"Opera Software\Opera GX Stable",
    r"Opera Software\Opera Next",
    r"Opera Software\Opera Developer",
];

const GECKO_ROOTS: &[&str] = &[
    r"Mozilla\Firefox\Profiles",
    r"Waterfox\Profiles",
    r"LibreWolf\Profiles",
    r"Floorp\Profiles",
    r"Zen\Profiles",
];

const ELECTRON_ROOTS: &[&str] = &[
    r"Microsoft\Teams",
    "GitHub Desktop",
    "GitKraken",
    "Postman",
    "Insomnia",
    "Obsidian",
    "Notion",
    "Figma",
    "Element",
    "Joplin",
    "Mattermost",
    "Zulip",
    "draw.io",
    "Logseq",
    "Linear",
    "Bitwarden",
];

const AI_ROOTS: &[&str] = &[
    "Claude",
    "LM Studio",
    "Ollama",
    "Jan",
    "Msty",
    "ChatGPT",
    "AnythingLLM",
];

pub(super) const EDITOR_ROOTS: &[&str] = &[
    "Code",
    "Code - Insiders",
    "VSCodium",
    "VSCodium - Insiders",
    "Cursor",
    "Windsurf",
    "Antigravity",
    "Trae",
];

const CHROMIUM_ENGINE_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
];

const CHROMIUM_SHARED_CACHES: &[&str] = &[
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "DawnGraphiteCache",
];

const OFFLINE_WEB_CACHES: &[&str] = &[
    r"Service Worker\CacheStorage",
    r"Service Worker\ScriptCache",
];

const GECKO_CACHES: &[&str] = &[
    r"cache2\entries",
    "startupCache",
    "thumbnails",
    "shader-cache",
];

#[derive(Default)]
pub(super) struct CachePaths {
    pub(super) rebuildable: Vec<PathBuf>,
    pub(super) review: Vec<PathBuf>,
}

pub(super) fn supported_locations() -> usize {
    let chromium_profile = CHROMIUM_ENGINE_CACHES.len() + OFFLINE_WEB_CACHES.len();
    (CHROMIUM_ROOTS.len() + OPERA_ROOTS.len()) * (chromium_profile + CHROMIUM_SHARED_CACHES.len())
        + GECKO_ROOTS.len() * GECKO_CACHES.len()
        + (ELECTRON_ROOTS.len() + EDITOR_ROOTS.len() + AI_ROOTS.len()) * chromium_profile
        + EDITOR_ROOTS.len() * 2
}

pub(super) fn browser_paths(local: Option<&Path>) -> CachePaths {
    let mut paths = CachePaths::default();
    let Some(local) = local else { return paths };

    for root in CHROMIUM_ROOTS.iter().chain(OPERA_ROOTS) {
        collect_browser(&local.join(root), &mut paths);
    }
    for root in OPERA_ROOTS {
        // Older Opera releases stored these same caches directly beside profile data.
        let profile = local.join(root);
        collect_profile(&profile, &mut paths);
    }
    for root in GECKO_ROOTS {
        for profile in child_directories(&local.join(root)) {
            extend_existing(&profile, GECKO_CACHES, &mut paths.rebuildable);
        }
    }
    paths
}

pub(super) fn desktop_paths(local: Option<&Path>, roaming: Option<&Path>) -> CachePaths {
    let mut paths = CachePaths::default();
    if let Some(roaming) = roaming {
        for root in ELECTRON_ROOTS {
            let app = roaming.join(root);
            collect_profile(&app, &mut paths);
            for profile in child_directories(&app.join("Partitions")) {
                collect_profile(&profile, &mut paths);
            }
        }
        for root in EDITOR_ROOTS {
            let app = roaming.join(root);
            extend_existing(&app, OFFLINE_WEB_CACHES, &mut paths.review);
            for profile in child_directories(&app.join("Partitions")) {
                extend_existing(&profile, OFFLINE_WEB_CACHES, &mut paths.review);
            }
        }
        extend_existing(
            roaming,
            &[
                r"Zoom\data\Cache",
            ],
            &mut paths.rebuildable,
        );
        for root in super::deep_catalog::CHAT_ROAMING {
            let app = roaming.join(root);
            extend_existing(&app, OFFLINE_WEB_CACHES, &mut paths.review);
            for profile in child_directories(&app.join("Partitions")) {
                extend_existing(&profile, OFFLINE_WEB_CACHES, &mut paths.review);
            }
        }
        extend_existing(
            roaming,
            &[r"Telegram Desktop\tdata\user_data\cache"],
            &mut paths.review,
        );
    }
    if let Some(local) = local {
        collect_profile(
            &local.join(
                r"Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\Default",
            ),
            &mut paths,
        );
        extend_existing(
            local,
            &[
                r"Spotify\Browser\Cache",
                r"Microsoft\OneDrive\logs",
                r"Google\DriveFS\Logs",
                r"Microsoft\Terminal Server Client\Cache",
            ],
            &mut paths.rebuildable,
        );
        extend_existing(
            local,
            &[r"Spotify\Data", r"Spotify\Storage"],
            &mut paths.review,
        );
    }
    paths
}

pub(super) fn editor_cache_paths(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut runtime = Vec::new();
    let mut extensions = Vec::new();
    extend_existing(root, CHROMIUM_ENGINE_CACHES, &mut runtime);
    extend_existing(root, &["CachedData"], &mut runtime);
    extend_existing(root, &["CachedExtensionVSIXs"], &mut extensions);
    for profile in child_directories(&root.join("Partitions")) {
        extend_existing(&profile, CHROMIUM_ENGINE_CACHES, &mut runtime);
    }
    (runtime, extensions)
}

pub(super) fn ai_paths(local: Option<&Path>, roaming: Option<&Path>) -> CachePaths {
    let mut paths = CachePaths::default();
    if let Some(roaming) = roaming {
        for root in AI_ROOTS {
            let app = roaming.join(root);
            extend_existing(&app, CHROMIUM_ENGINE_CACHES, &mut paths.rebuildable);
            for profile in child_directories(&app.join("Partitions")) {
                extend_existing(&profile, CHROMIUM_ENGINE_CACHES, &mut paths.rebuildable);
            }
        }
    }
    if let Some(local) = local {
        let chatgpt =
            local.join(r"Packages\OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0\LocalCache\Roaming\ChatGPT");
        extend_existing(&chatgpt, CHROMIUM_ENGINE_CACHES, &mut paths.rebuildable);
        for app in ["AnthropicClaude", "claude-desktop", "LM Studio"] {
            let packages = local.join(app).join("packages");
            paths.review.extend(
                super::developer::old_matching_files(&packages, "nupkg", 30, false)
                    .into_iter()
                    .filter(|path| is_unreferenced_ai_installer(path)),
            );
        }
    }
    paths
}

pub(super) fn is_unreferenced_ai_installer(path: &Path) -> bool {
    let Some(packages) = path.parent() else {
        return false;
    };
    let releases = packages.join("RELEASES");
    if !is_plain_path(&releases)
        || !std::fs::metadata(&releases)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 256 * 1024)
    {
        return false;
    }
    let Ok(manifest) = std::fs::read_to_string(releases) else {
        return false;
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    // Keep packages referenced by the updater and require a valid retained download.
    let entries: Vec<_> = manifest
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            let file = fields.next()?;
            let size = fields.next()?.parse::<u64>().ok()?;
            (hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) && size != 0)
                .then_some((file, size))
        })
        .collect();
    !entries
        .iter()
        .any(|(file, _)| file.eq_ignore_ascii_case(name))
        && entries.iter().any(|(file, size)| {
            let retained = packages.join(file);
            retained.parent() == Some(packages)
                && is_plain_path(&retained)
                && std::fs::metadata(retained)
                    .is_ok_and(|meta| meta.is_file() && meta.len() == *size)
        })
}

#[cfg(windows)]
const SCOOP_AI_APPS: &[&str] = &[
    "cursor",
    "windsurf",
    "lm-studio",
    "ollama",
    "claude",
    "jan",
    "zed",
    "aider",
];

#[cfg(windows)]
pub(super) fn old_scoop_ai_versions() -> [Vec<PathBuf>; 2] {
    crate::backend::apps::scoop_cleanup_roots().map(|root| {
        let Some(root) = root else {
            return Vec::new();
        };
        SCOOP_AI_APPS
            .iter()
            .flat_map(|app| child_directories(&root.join("apps").join(app)))
            .filter(|path| is_old_scoop_ai_version(path) && plain_scoop_tree(path))
            .collect()
    })
}

#[cfg(not(windows))]
pub(super) fn old_scoop_ai_versions() -> [Vec<PathBuf>; 2] {
    [Vec::new(), Vec::new()]
}

#[cfg(windows)]
pub(super) fn is_old_scoop_ai_version(path: &Path) -> bool {
    fn version(path: &Path) -> Option<[u32; 4]> {
        let name = path.file_name()?.to_str()?;
        let mut result = [0; 4];
        let parts: Vec<_> = name.split('.').collect();
        if !(2..=4).contains(&parts.len()) {
            return None;
        }
        for (index, part) in parts.into_iter().enumerate() {
            if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            result[index] = part.parse().ok()?;
        }
        Some(result)
    }

    fn has_scoop_manifest(path: &Path) -> bool {
        let manifest = path.join("manifest.json");
        if !is_plain_path(&manifest)
            || !std::fs::metadata(&manifest)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= 256 * 1024)
        {
            return false;
        }
        std::fs::read(&manifest)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|manifest| {
                manifest["version"].as_str().map(std::ffi::OsStr::new) == path.file_name()
            })
    }

    let Some(app) = path.parent() else {
        return false;
    };
    let Some(name) = app.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !SCOOP_AI_APPS
        .iter()
        .any(|supported| name.eq_ignore_ascii_case(supported))
        || !is_plain_dir(path)
        || !has_scoop_manifest(path)
    {
        return false;
    }
    let current = app.join("current");
    if !std::fs::symlink_metadata(&current).is_ok_and(|meta| is_reparse(&meta)) {
        return false;
    }
    let (Ok(active), Ok(app)) = (std::fs::canonicalize(current), std::fs::canonicalize(app)) else {
        return false;
    };
    let install = active.join("install.json");
    active.parent() == Some(app.as_path())
        && is_plain_dir(&active)
        && has_scoop_manifest(&active)
        && is_plain_path(&install)
        && install.is_file()
        && version(path)
            .zip(version(&active))
            .is_some_and(|(old, active)| old < active)
}

#[cfg(windows)]
pub(super) fn plain_scoop_tree(root: &Path) -> bool {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return false;
            };
            if is_reparse(&meta) {
                return false;
            }
            if meta.is_dir() {
                pending.push(path);
            }
        }
    }
    true
}

fn collect_browser(root: &Path, paths: &mut CachePaths) {
    extend_existing(root, CHROMIUM_SHARED_CACHES, &mut paths.rebuildable);
    for profile in child_directories(root) {
        let Some(name) = profile.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        let numbered = name.strip_prefix("profile ").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        });
        if numbered
            || matches!(
                name.as_str(),
                "default" | "guest profile" | "system profile"
            )
        {
            collect_profile(&profile, paths);
        }
    }
}

fn collect_profile(profile: &Path, paths: &mut CachePaths) {
    extend_existing(profile, CHROMIUM_ENGINE_CACHES, &mut paths.rebuildable);
    extend_existing(profile, OFFLINE_WEB_CACHES, &mut paths.review);
}

fn extend_existing(base: &Path, leaves: &[&str], output: &mut Vec<PathBuf>) {
    if is_plain_dir(base) {
        output.extend(
            leaves
                .iter()
                .map(|leaf| base.join(leaf))
                .filter(|path| is_plain_dir_under_verified_base(base, path)),
        );
    }
}

/// Faster check when `base` has already passed [`is_plain_dir`]: only inspects `path`
/// and any intermediate directories strictly below `base` (never re-checking ancestors of `base`).
fn is_plain_dir_under_verified_base(base: &Path, path: &Path) -> bool {
    if !is_local_absolute(path) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let Some(leaf_attrs) = windows_file_attrs(path) else {
            return false;
        };
        if (leaf_attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            || (leaf_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        {
            return false;
        }
        for ancestor in path.ancestors().skip(1) {
            if ancestor == base {
                return true;
            }
            if !ancestor.has_root() {
                break;
            }
            let Some(attrs) = windows_file_attrs(ancestor) else {
                return false;
            };
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = base;
        is_plain_dir(path)
    }
}

pub(super) fn child_directories(root: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = is_plain_dir(root)
        .then(|| std::fs::read_dir(root).ok())
        .flatten();
    entries.into_iter().flatten().filter_map(|entry| {
        let entry = entry.ok()?;
        let path = entry.path();
        #[cfg(windows)]
        {
            use windows::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            };
            // On Windows, DirEntry::metadata uses WIN32_FIND_DATAW (does not follow symlinks).
            use std::os::windows::fs::MetadataExt;
            let meta = entry.metadata().ok()?;
            let attrs = meta.file_attributes();
            ((attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0)
                .then_some(path)
        }
        #[cfg(not(windows))]
        {
            std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_dir() && !is_reparse(&meta))
                .then_some(path)
        }
    })
}

pub(super) fn is_plain_dir(path: &Path) -> bool {
    if !is_local_absolute(path) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let Some(leaf_attrs) = windows_file_attrs(path) else {
            return false;
        };
        if (leaf_attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            || (leaf_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        {
            return false;
        }
        for ancestor in path.ancestors().skip(1) {
            if !ancestor.has_root() {
                break;
            }
            let Some(attrs) = windows_file_attrs(ancestor) else {
                return false;
            };
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        is_plain_path(path) && path.is_dir()
    }
}

#[cfg(windows)]
fn windows_file_attrs(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};

    const PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let mut stack = [0u16; 320];
    let mut len = 0usize;
    let mut overflow = Vec::<u16>::new();

    let mut push = |unit: u16| {
        if overflow.is_empty() && len < stack.len() {
            stack[len] = unit;
            len += 1;
        } else {
            if overflow.is_empty() {
                overflow.reserve(len + 64);
                overflow.extend_from_slice(&stack[..len]);
            }
            overflow.push(unit);
        }
    };

    let mut raw = path.as_os_str().encode_wide();
    let mut head = [0u16; 4];
    let mut head_len = 0usize;
    while head_len < 4 {
        if let Some(u) = raw.next() {
            head[head_len] = if u == b'/' as u16 { b'\\' as u16 } else { u };
            head_len += 1;
        } else {
            break;
        }
    }
    if !(head_len == 4 && head == PREFIX) {
        for &p in &PREFIX {
            push(p);
        }
    }
    for &u in &head[..head_len] {
        push(u);
    }
    for u in raw {
        push(if u == b'/' as u16 { b'\\' as u16 } else { u });
    }
    push(0);

    let ptr = if overflow.is_empty() {
        stack.as_ptr()
    } else {
        overflow.as_ptr()
    };
    let attrs = unsafe { GetFileAttributesW(PCWSTR(ptr)) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

/// Reject roots outside local volumes and paths whose target or ancestors are redirected.
/// Checks leaf-first without heap allocation for fast rejection of missing or reparse paths.
pub(crate) fn is_plain_path(path: &Path) -> bool {
    if !is_local_absolute(path) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        for ancestor in path.ancestors() {
            if !ancestor.has_root() {
                break;
            }
            let Some(attrs) = windows_file_attrs(ancestor) else {
                return false;
            };
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        path.ancestors()
            .take_while(|ancestor| ancestor.has_root())
            .all(|ancestor| std::fs::symlink_metadata(ancestor).is_ok_and(|meta| !is_reparse(&meta)))
    }
}

pub(crate) fn is_local_absolute(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return false;
    }
    #[cfg(windows)]
    if !matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))
    ) {
        return false;
    }
    true
}

pub(crate) fn is_reparse(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
