use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};

use super::cache_catalog::{child_directories, is_plain_path};
use super::developer::old_file_metadata;

const WEB_LEAVES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
];
const AI_ROAMING: &[&str] = &["Codex", "OpenAI Codex", "Claude Code", "Gemini"];
const AI_LOCAL: &[&str] = &[
    r"Codex",
    r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Roaming\Codex",
    r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Local\Codex",
];
pub(super) const CHAT_ROAMING: &[&str] =
    &["discord", "discordcanary", "discordptb", "Slack", "Signal"];
const CHAT_LOCAL: &[&str] = &[
    r"Packages\5319275A.WhatsAppDesktop_cv1g1gvanyjgm\LocalCache\Roaming\WhatsApp",
    r"Packages\5319275A.WhatsAppDesktop_cv1g1gvanyjgm\LocalCache\Local\WhatsApp\EBWebView\Default",
    r"WhatsApp",
];
const GAMES_LOCAL: &[&str] = &[
    r"Steam\htmlcache",
    r"EpicGamesLauncher\Saved\webcache",
    r"Electronic Arts\EA Desktop\WebCache",
    r"Ubisoft Game Launcher\webcache",
    r"Battle.net\BrowserCache",
];
const VIDEO_ROAMING: &[&str] = &[
    r"Adobe\Common\Media Cache",
    r"Adobe\Common\Media Cache Files",
    r"Adobe\Common\Peak Files",
];
const VIDEO_LOCAL: &[&str] = &[
    r"CapCut\User Data\Cache",
    r"CapCut\User Data\GPUCache",
    r"CapCut\User Data\Code Cache",
];
const GRAPHICS_LOCAL: &[&str] = &[
    r"Blender Foundation\Blender\Cache",
    r"Adobe\UXP\PluginsStorage\PHSP\Shared\WebView2\EBWebView\Default\GPUCache",
];
const INSTALLER_ROOTS: &[&str] = &[r"Temp\WinGet", r"Microsoft\WinGet\Temp", "SquirrelTemp"];
const LOG_ROAMING: &[&str] = &[
    r"obs-studio\logs",
    r"Zoom\logs",
    r"Blackmagic Design\DaVinci Resolve\Support\logs",
];
const LOG_LOCAL: &[&str] = &[
    r"Docker\log\host",
    r"Discord\logs",
    r"Roblox\logs",
    r"Riot Games\Riot Client\Logs",
];
const ANDROID_STUDIO_LEAVES: &[&str] = &["caches", "index"];

pub(super) const LARGE_LOG_ID: &str = "deep-large-logs";
pub(super) const INSTALLER_ID: &str = "deep-installers";

pub(super) struct Category {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub paths: Vec<PathBuf>,
}

pub(super) fn discover(local: Option<&Path>, roaming: Option<&Path>) -> Vec<Category> {
    let mut coding = web_caches(local, AI_LOCAL);
    coding.extend(web_caches(roaming, AI_ROAMING));
    let mut communication = web_caches(local, CHAT_LOCAL);
    communication.extend(web_caches(roaming, CHAT_ROAMING));
    let mut games = web_caches(local, GAMES_LOCAL);
    games.extend(directories(local, &[r"Steam\appcache\httpcache"]));
    if let Some(local) = local {
        for profile in child_directories(&local.join(r"EpicGamesLauncher\Saved")) {
            let name = profile.file_name().unwrap_or_default().to_string_lossy();
            if name.strip_prefix("webcache_").is_some_and(|version| {
                !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                games.extend(directories(Some(&profile), WEB_LEAVES));
            }
        }
    }
    let mut video = directories(local, VIDEO_LOCAL);
    video.extend(directories(roaming, VIDEO_ROAMING));
    let mut android = Vec::new();
    let mut installers = Vec::new();
    if let Some(local) = local {
        for profile in child_directories(&local.join("Google")) {
            let name = profile.file_name().unwrap_or_default().to_string_lossy();
            if name.strip_prefix("AndroidStudio").is_some_and(|version| {
                version.starts_with(|c: char| c.is_ascii_digit()) || version.starts_with("Preview")
            }) {
                android.extend(directories(Some(&profile), ANDROID_STUDIO_LEAVES));
            }
        }
        for root in directories(Some(local), INSTALLER_ROOTS) {
            for stage in std::iter::once(root.clone())
                .chain(child_directories(&root))
                .take(512)
            {
                installers.extend(filtered_files(&stage, old_installer));
            }
        }
    }
    let mut logs = Vec::new();
    for (base, roots) in [(local, LOG_LOCAL), (roaming, LOG_ROAMING)] {
        for folder in directories(base, roots) {
            logs.extend(filtered_files(&folder, old_large_log));
        }
    }
    [
        ("deep-ai-coding", "AI Coding Runtime Caches", "Selected desktop UI and shader caches. CLI sessions and user settings are managed in Storage.", coding),
        ("deep-video", "Video Editor Caches", "Default Adobe media accelerators and CapCut runtime caches.", video),
        ("deep-graphics", "Graphics Application Caches", "Blender asset indexing and supported graphics UI caches.", directories(local, GRAPHICS_LOCAL)),
        ("deep-games", "Game Launcher Web Caches", "Browser rendering caches and Steam HTTP cache under supported launchers.", games),
        ("deep-communication", "Communication App Caches", "Browser rendering caches for supported chat clients.", communication),
        ("deep-android", "Android Studio Caches", "IDE caches and indexes. SDK packages and emulator data are managed in Storage.", android),
        (INSTALLER_ID, "Old Staged App Installers", "Package installers older than 45 days in verified WinGet and updater staging folders.", installers),
        (LARGE_LOG_ID, "Large Old Diagnostic Logs", "Selected application logs at least 10 MB and older than 30 days.", logs),
    ].into_iter().map(|(id, name, description, paths)| Category { id, name, description, paths }).collect()
}

pub(super) fn rule_count() -> usize {
    (AI_LOCAL.len()
        + AI_ROAMING.len()
        + CHAT_LOCAL.len()
        + CHAT_ROAMING.len()
        + GAMES_LOCAL.len()
        + 1)
        * WEB_LEAVES.len()
        + VIDEO_ROAMING.len()
        + VIDEO_LOCAL.len()
        + GRAPHICS_LOCAL.len()
        + 1
        + INSTALLER_ROOTS.len()
        + LOG_ROAMING.len()
        + LOG_LOCAL.len()
        + ANDROID_STUDIO_LEAVES.len()
}

pub(super) fn old_installer(path: &Path, metadata: &Metadata) -> bool {
    ["msix", "msixbundle", "appx", "appxbundle"]
        .into_iter()
        .any(|extension| old_file_metadata(path, metadata, extension, 45))
}

pub(super) fn old_large_log(path: &Path, metadata: &Metadata) -> bool {
    metadata.len() >= 10 * 1024 * 1024 && old_file_metadata(path, metadata, "log", 30)
}

fn directories(base: Option<&Path>, leaves: &[&str]) -> Vec<PathBuf> {
    base.into_iter()
        .flat_map(|base| leaves.iter().map(move |leaf| base.join(leaf)))
        .filter(|path| {
            super::storage_review::on_fixed_drive(path) && is_plain_path(path) && path.is_dir()
        })
        .collect()
}

fn web_caches(base: Option<&Path>, roots: &[&str]) -> Vec<PathBuf> {
    directories(base, roots)
        .iter()
        .flat_map(|root| {
            directories(Some(root), WEB_LEAVES).into_iter().chain(
                child_directories(&root.join("Partitions"))
                    .flat_map(|partition| directories(Some(&partition), WEB_LEAVES)),
            )
        })
        .collect()
}

fn filtered_files(folder: &Path, rule: fn(&Path, &Metadata) -> bool) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .take(10_000)
        .filter_map(|entry| {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).ok()?;
            rule(&path, &metadata).then_some(path)
        })
        .collect()
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn discovers_specific_cache_leaves_and_only_aged_diagnostics() {
        let root = std::env::temp_dir().join(format!("lumina-deep-catalog-{}", std::process::id()));
        let cache = root.join(r"Steam\htmlcache\Cache");
        let cookies = root.join(r"Steam\htmlcache\Cookies");
        let studio = root.join(r"Google\AndroidStudio2026.1\caches");
        let sdk = root.join(r"Android\Sdk\system-images");
        let logs = root.join(r"obs-studio\logs");
        for path in [&cache, &studio, &sdk, &logs] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(&cookies, b"account data").unwrap();
        let old = logs.join("old.log");
        for (path, mib, days) in [
            (old.clone(), 11, 40),
            (logs.join("fresh.log"), 11, 2),
            (logs.join("small.log"), 1, 40),
        ] {
            let file = fs::File::create(path).unwrap();
            file.set_len(mib * 1024 * 1024).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
                .unwrap();
        }
        let categories = discover(Some(&root), Some(&root));
        let paths = |id| {
            &categories
                .iter()
                .find(|category| category.id == id)
                .unwrap()
                .paths
        };
        assert_eq!(paths("deep-games"), &[cache]);
        assert_eq!(paths("deep-android"), &[studio]);
        assert_eq!(paths(LARGE_LOG_ID), &[old]);
        assert!(cookies.exists() && sdk.is_dir());
        fs::remove_dir_all(root).unwrap();
    }
}
