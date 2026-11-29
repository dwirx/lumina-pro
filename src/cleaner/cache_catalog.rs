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
];

const ELECTRON_ROOTS: &[&str] = &[
    "discord",
    "discordcanary",
    "discordptb",
    "Slack",
    r"Microsoft\Teams",
    "GitHub Desktop",
    "GitKraken",
    "Postman",
    "Insomnia",
    "Obsidian",
    "Notion",
    "Figma",
    "Signal",
    "Element",
    "Joplin",
    "Mattermost",
    "Zulip",
    "draw.io",
    "Logseq",
    "Linear",
    "Bitwarden",
    "Claude",
    "LM Studio",
];

const EDITOR_ROOTS: &[&str] = &[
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
        + (ELECTRON_ROOTS.len() + EDITOR_ROOTS.len()) * chromium_profile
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
        for root in ELECTRON_ROOTS.iter().chain(EDITOR_ROOTS) {
            let app = roaming.join(root);
            collect_profile(&app, &mut paths);
            for profile in child_directories(&app.join("Partitions")) {
                collect_profile(&profile, &mut paths);
            }
        }
        for root in EDITOR_ROOTS {
            let app = roaming.join(root);
            extend_existing(&app, &["CachedData"], &mut paths.rebuildable);
            // Extension packages are useful for reinstalling when offline.
            extend_existing(&app, &["CachedExtensionVSIXs"], &mut paths.review);
        }
        extend_existing(
            roaming,
            &[
                r"Adobe\Common\Media Cache Files",
                r"Adobe\Common\Media Cache",
                r"Adobe\Common\Peak Files",
                r"obs-studio\logs",
                r"Zoom\logs",
                r"Zoom\data\Cache",
            ],
            &mut paths.rebuildable,
        );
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
                r"Steam\htmlcache",
                r"Steam\appcache\httpcache",
                r"EpicGamesLauncher\Saved\webcache",
                r"EpicGamesLauncher\Saved\webcache_4147",
                r"EpicGamesLauncher\Saved\webcache_4430",
                r"CapCut\User Data\Cache",
                r"Microsoft\OneDrive\logs",
                r"Google\DriveFS\Logs",
                r"Microsoft\Terminal Server Client\Cache",
                r"Roblox\logs",
                r"Riot Games\Riot Client\Logs",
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
                .filter(|path| is_plain_dir(path)),
        );
    }
}

pub(super) fn child_directories(root: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = is_plain_dir(root)
        .then(|| std::fs::read_dir(root).ok())
        .flatten();
    entries.into_iter().flatten().filter_map(|entry| {
        let entry = entry.ok()?;
        let path = entry.path();
        std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_dir() && !is_reparse(&meta))
            .then_some(path)
    })
}

fn is_plain_dir(path: &Path) -> bool {
    is_plain_path(path) && path.is_dir()
}

/// Reject roots outside local volumes and paths whose target or ancestors are redirected.
pub(super) fn is_plain_path(path: &Path) -> bool {
    if !is_local_absolute(path) {
        return false;
    }
    let parents: Vec<_> = path
        .ancestors()
        .filter(|ancestor| ancestor.has_root())
        .collect();
    parents
        .into_iter()
        .rev()
        .all(|ancestor| std::fs::symlink_metadata(ancestor).is_ok_and(|meta| !is_reparse(&meta)))
}

pub(super) fn is_local_absolute(path: &Path) -> bool {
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

fn is_reparse(metadata: &std::fs::Metadata) -> bool {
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
