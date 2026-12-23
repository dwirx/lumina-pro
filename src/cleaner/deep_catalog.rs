use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::cache_catalog::{child_directories, is_plain_dir, is_plain_dir_under_verified_base};
use super::developer::old_file_metadata;
use super::scanner::{enumerate_dir_fast, FastDirEntry};

/// Chromium/CEF cache leaves shared by every Electron and webview product below.
const WEB_LEAVES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
];
const AI_ROAMING: &[&str] = &["Codex", "OpenAI Codex", "Claude Code", "Gemini"];
const AI_LOCAL: &[&str] = &[
    r"Codex",
    r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Roaming\Codex",
    r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Local\Codex",
];
pub(super) const CHAT_ROAMING: &[&str] =
    &["discord", "discordcanary", "discordptb", "Slack", "Signal"];
/// Chat clients whose only safe cache leaves are the Chromium ones.
const CHAT_WEB_ROAMING: &[&str] = &["WhatsApp"];
const CHAT_LOCAL: &[&str] = &[
    r"Packages\5319275A.WhatsAppDesktop_cv1g1gvanyjgm\LocalCache\Roaming\WhatsApp",
    r"Packages\5319275A.WhatsAppDesktop_cv1g1gvanyjgm\LocalCache\Local\WhatsApp\EBWebView\Default",
    r"WhatsApp",
];
/// Telegram stores the account database beside these folders, so only the named leaves are used.
const TELEGRAM_ROAMING: &[&str] = &[
    r"Telegram Desktop\tdata\dumps",
    r"Telegram Desktop\tdata\temp",
];
const TELEGRAM_WEB_ROAMING: &[&str] = &["Telegram Desktop\\tdata\\webview\\EBWebView\\Default"];
const GAMES_LOCAL: &[&str] = &[
    r"Steam\htmlcache",
    r"EpicGamesLauncher\Saved\webcache",
    r"Electronic Arts\EA Desktop\WebCache",
    r"Electronic Arts\EA app\WebCache",
    r"Ubisoft Game Launcher\webcache",
    r"Battle.net\BrowserCache",
    r"Battle.net\Cache",
];
const GAMES_ROAMING: &[&str] = &["Origin"];
/// Launcher content/download caches that are a single directory instead of an engine profile.
const GAMES_LOCAL_CACHE: &[&str] = &[
    r"Electronic Arts\EA app\CMCache",
    r"Electronic Arts\EA Desktop\CMCache",
];
/// Machine-wide launcher caches. Game content (Origin LocalContent, Battle.net games) is never listed.
const GAMES_PROGRAMDATA: &[&str] = &[
    r"Battle.net\Cache",
    r"Battle.net\Agent\data\cache",
    r"Blizzard Entertainment\Battle.net\Cache",
    r"EA Desktop\CMCache",
    r"EA Desktop\Logs",
    r"Origin\CMCache",
];
/// Ubisoft Connect stores its launcher web cache inside Program Files.
const UBISOFT_CACHE: &[&str] = &[r"Ubisoft\Ubisoft Game Launcher\cache"];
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
    r"Zoom\data\logs",
    r"Blackmagic Design\DaVinci Resolve\Support\logs",
];
const LOG_LOCAL: &[&str] = &[
    r"Discord\logs",
    r"Roblox\logs",
    r"Riot Games\Riot Client\Logs",
    r"EpicGamesLauncher\Saved\Logs",
    r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\DiagOutputDir",
    "VMware",
];
/// Docker keeps only diagnostics here; container, image and volume data lives in .vhdx disks.
const VIRTUALIZATION_LOCAL: &[&str] = &[r"Docker\log"];
const VIRTUALIZATION_ROAMING: &[&str] = &[r"VMware\caches"];
const VIRTUALIZATION_LOCAL_EXTRA: &[&str] = &[r"VMware\Roaming VM cache"];
const ANDROID_STUDIO_LEAVES: &[&str] = &["caches", "index", "log"];
const ANDROID_HOME_LEAVES: &[&str] = &[r".android\cache", r".android\build-cache"];

pub(super) const LARGE_LOG_ID: &str = "deep-large-logs";
pub(super) const INSTALLER_ID: &str = "deep-installers";
pub(super) const VIRTUALIZATION_ID: &str = "deep-virtualization";

pub(super) struct Category {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub paths: Vec<PathBuf>,
}

pub(super) fn discover(
    local: Option<&Path>,
    roaming: Option<&Path>,
    home: Option<&Path>,
    program_data: Option<&Path>,
    program_files_x86: Option<&Path>,
    cancel: Option<&AtomicBool>,
) -> Vec<Category> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Vec::new();
    }
    let mut coding = web_caches(local, AI_LOCAL);
    coding.extend(web_caches(roaming, AI_ROAMING));
    let mut communication = web_caches(local, CHAT_LOCAL);
    communication.extend(web_caches(roaming, CHAT_ROAMING));
    communication.extend(web_caches(roaming, CHAT_WEB_ROAMING));
    communication.extend(web_caches(roaming, TELEGRAM_WEB_ROAMING));
    communication.extend(directories(roaming, TELEGRAM_ROAMING));
    let mut games = web_caches(local, GAMES_LOCAL);
    games.extend(web_caches(roaming, GAMES_ROAMING));
    games.extend(directories(local, GAMES_LOCAL_CACHE));
    games.extend(directories(program_data, GAMES_PROGRAMDATA));
    games.extend(directories(program_files_x86, UBISOFT_CACHE));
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
        for profile in child_directories(&local.join(r"Battle.net\BrowserCaches")) {
            games.extend(directories(Some(&profile), WEB_LEAVES));
        }
    }
    let mut video = directories(local, VIDEO_LOCAL);
    video.extend(directories(roaming, VIDEO_ROAMING));
    let mut android = directories(home, ANDROID_HOME_LEAVES);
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
                installers.extend(filtered_fast_files(&stage, is_old_installer_fast, cancel));
            }
        }
    }
    let mut virtualization = directories(local, VIRTUALIZATION_LOCAL);
    virtualization.extend(directories(roaming, VIRTUALIZATION_ROAMING));
    virtualization.extend(directories(local, VIRTUALIZATION_LOCAL_EXTRA));
    if let Some(local) = local {
        // VMware keeps per-run download and telemetry folders beside its logs.
        virtualization.extend(child_directories(&local.join("VMware")).filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("vmware-download-") || name.starts_with("vmware-custData-")
                })
        }));
    }
    let mut logs = Vec::new();
    for (base, roots) in [(local, LOG_LOCAL), (roaming, LOG_ROAMING)] {
        for folder in directories(base, roots) {
            logs.extend(filtered_fast_files(&folder, is_old_large_log_fast, cancel));
        }
    }
    [
        ("deep-ai-coding", "AI Coding Runtime Caches", "Selected desktop UI and shader caches. CLI sessions and user settings are managed in Storage.", coding),
        ("deep-video", "Video Editor Caches", "Default Adobe media accelerators and CapCut runtime caches.", video),
        ("deep-graphics", "Graphics Application Caches", "Blender asset indexing and supported graphics UI caches.", directories(local, GRAPHICS_LOCAL)),
        ("deep-games", "Game Launcher Caches", "Browser, content and download caches for Steam, Epic, EA app, Origin, Ubisoft Connect and Battle.net. Installed games and login state are never touched.", games),
        ("deep-communication", "Communication App Caches", "Browser rendering caches, Telegram media/dump caches and supported chat client runtime caches.", communication),
        ("deep-android", "Android Studio & SDK Caches", "IDE caches and indexes, the SDK metadata cache and the Gradle build cache. SDK packages, emulator images and app signing keys are managed in Storage.", android),
        (VIRTUALIZATION_ID, "Virtualization Logs & Download Caches", "Docker Desktop diagnostics and VMware download, telemetry and Unity caches. Container disks (.vhdx), WSL distros, Hyper-V state and VM disks are never touched.", virtualization),
        (INSTALLER_ID, "Old Staged App Installers", "Package installers older than 45 days in verified WinGet and updater staging folders.", installers),
        (LARGE_LOG_ID, "Large Old Diagnostic Logs", "Selected application logs at least 10 MB and older than 30 days.", logs),
    ].into_iter().map(|(id, name, description, paths)| Category { id, name, description, paths }).collect()
}

pub(super) fn rule_count() -> usize {
    (GAMES_LOCAL.len()
        + GAMES_ROAMING.len()
        + CHAT_WEB_ROAMING.len()
        + TELEGRAM_WEB_ROAMING.len()
        + TELEGRAM_ROAMING.len()
        + AI_LOCAL.len()
        + AI_ROAMING.len()
        + CHAT_LOCAL.len()
        + CHAT_ROAMING.len())
        * WEB_LEAVES.len()
        + GAMES_LOCAL_CACHE.len()
        + GAMES_PROGRAMDATA.len()
        + UBISOFT_CACHE.len()
        + 1
        + VIDEO_ROAMING.len()
        + VIDEO_LOCAL.len()
        + GRAPHICS_LOCAL.len()
        + ANDROID_STUDIO_LEAVES.len()
        + ANDROID_HOME_LEAVES.len()
        + VIRTUALIZATION_LOCAL.len()
        + VIRTUALIZATION_ROAMING.len()
        + VIRTUALIZATION_LOCAL_EXTRA.len()
        + INSTALLER_ROOTS.len()
        + LOG_ROAMING.len()
        + LOG_LOCAL.len()
}

pub(super) fn old_installer(path: &Path, metadata: &Metadata) -> bool {
    // `.msi` files in these staging folders are owned by `old-msi-downloads` (>= 30 days)
    // to prevent cross-category double counting.
    ["msix", "msixbundle", "appx", "appxbundle", "exe"]
        .into_iter()
        .any(|extension| old_file_metadata(path, metadata, extension, 45))
}

pub(super) fn old_large_log(path: &Path, metadata: &Metadata) -> bool {
    metadata.len() >= 10 * 1024 * 1024 && old_file_metadata(path, metadata, "log", 30)
}

fn directories(base: Option<&Path>, leaves: &[&str]) -> Vec<PathBuf> {
    let Some(base) = base else {
        return Vec::new();
    };
    if !super::storage_review::on_fixed_drive(base) || !is_plain_dir(base) {
        return Vec::new();
    }
    leaves
        .iter()
        .map(|leaf| base.join(leaf))
        .filter(|path| is_plain_dir_under_verified_base(base, path))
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

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_old_entry_fast(entry: &FastDirEntry, extension: &str, days: u64, now_unix: u64) -> bool {
    !entry.is_dir
        && !entry.is_reparse
        && entry.modified_unix > 0
        && now_unix.saturating_sub(entry.modified_unix) >= days.saturating_mul(86_400)
        && Path::new(&entry.name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

fn is_old_installer_fast(entry: &FastDirEntry, now_unix: u64) -> bool {
    ["msix", "msixbundle", "appx", "appxbundle", "exe"]
        .into_iter()
        .any(|ext| is_old_entry_fast(entry, ext, 45, now_unix))
}

fn is_old_large_log_fast(entry: &FastDirEntry, now_unix: u64) -> bool {
    entry.size_bytes >= 10 * 1024 * 1024 && is_old_entry_fast(entry, "log", 30, now_unix)
}

fn filtered_fast_files(
    folder: &Path,
    rule: fn(&FastDirEntry, u64) -> bool,
    cancel: Option<&AtomicBool>,
) -> Vec<PathBuf> {
    let now_unix = now_unix_secs();
    enumerate_dir_fast(folder, cancel)
        .into_iter()
        .take(10_000)
        .filter(|entry| rule(entry, now_unix))
        .map(|entry| folder.join(entry.name))
        .collect()
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    #[test]
    fn discovers_specific_cache_leaves_and_only_aged_diagnostics() {
        let root = std::env::temp_dir().join(format!("lumina-deep-catalog-{}", std::process::id()));
        let cache = root.join(r"Steam\htmlcache\Cache");
        let cookies = root.join(r"Steam\htmlcache\Cookies");
        let studio = root.join(r"Google\AndroidStudio2026.1\caches");
        let sdk = root.join(r"Android\Sdk\system-images");
        let logs = root.join(r"obs-studio\logs");
        let telegram = root.join(r"Telegram Desktop\tdata\temp");
        let vmware = root.join(r"VMware\vmware-download-1680");
        let android_cache = root.join(r".android\cache");
        for path in [
            &cache,
            &studio,
            &sdk,
            &logs,
            &telegram,
            &vmware,
            &android_cache,
        ] {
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
        let categories = discover(
            Some(&root),
            Some(&root),
            Some(&root),
            Some(&root),
            Some(&root),
            None,
        );
        let paths = |id| {
            &categories
                .iter()
                .find(|category| category.id == id)
                .unwrap()
                .paths
        };
        assert!(paths("deep-games").contains(&cache));
        assert!(paths("deep-android").contains(&studio));
        assert!(paths("deep-android").contains(&android_cache));
        assert!(paths("deep-communication").contains(&telegram));
        assert!(paths(VIRTUALIZATION_ID).contains(&vmware));
        assert_eq!(paths(LARGE_LOG_ID), &[old]);
        assert!(cookies.exists() && sdk.is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deep_installers_excludes_msi_to_avoid_overlap_with_old_msi_downloads() {
        let root = std::env::temp_dir().join(format!(
            "lumina-deep-installers-{}",
            std::process::id()
        ));
        let stage = root.join(r"Temp\WinGet");
        fs::create_dir_all(&stage).unwrap();

        let old_exe = stage.join("setup.exe");
        let old_msix = stage.join("pkg.msix");
        let old_msi = stage.join("installer.msi");
        let fresh_exe = stage.join("fresh.exe");

        for (path, days) in [
            (&old_exe, 60u64),
            (&old_msix, 50),
            (&old_msi, 60),
            (&fresh_exe, 10),
        ] {
            let file = fs::File::create(path).unwrap();
            file.set_len(1024).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
                .unwrap();
        }

        let categories = discover(Some(&root), None, None, None, None, None);
        let installers = &categories
            .iter()
            .find(|c| c.id == INSTALLER_ID)
            .unwrap()
            .paths;
        assert!(installers.contains(&old_exe));
        assert!(installers.contains(&old_msix));
        assert!(
            !installers.contains(&old_msi),
            "msi files must belong exclusively to old-msi-downloads"
        );
        assert!(!installers.contains(&fresh_exe));

        let _ = fs::remove_dir_all(root);
    }
}
