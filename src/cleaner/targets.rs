use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use crate::cleaner::drives::drive_free_bytes;
use crate::cleaner::scanner::{
    find_matching_files, merge_top_samples, normalize_display_path, scan_path_stats_with_samples,
};
use crate::types::{
    format_bytes, CleanCategory, CleanExecutionResult, CleanFileSample, CleanGroup,
};

const TOP_ITEMS_PER_CATEGORY: usize = 15;

/// Internal definition of a CCleaner+ cleanup category prior to size/file scanning.
struct CategorySpec {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    group: CleanGroup,
    open_path: PathBuf,
    paths: Vec<PathBuf>,
    is_advanced: bool,
    is_recycle_bin: bool,
    requires_admin_hint: bool,
}

fn env_path(var: &str) -> Option<PathBuf> {
    let val = env::var_os(var)?;
    let s = val.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(normalize_display_path(Path::new(trimmed)))
    }
}

fn system_root() -> PathBuf {
    env_path("SystemRoot")
        .or_else(|| env_path("WINDIR"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn program_data() -> PathBuf {
    env_path("PROGRAMDATA").unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in paths {
        let norm = normalize_display_path(&p);
        let key = norm.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            out.push(norm);
        }
    }
    out
}

/// Removes exact duplicates AND any descendant path whose ancestor directory is already present,
/// preventing parallel deletion races and double-counted freed bytes.
fn dedup_nested_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = dedup_paths(paths);
    unique.sort_by_key(|p| p.to_string_lossy().len());

    let mut kept: Vec<(PathBuf, String)> = Vec::with_capacity(unique.len());
    for path in unique {
        let lower = path
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        let is_nested = kept.iter().any(|(_, parent_lower)| {
            lower == *parent_lower
                || (lower.starts_with(parent_lower.as_str())
                    && lower.as_bytes().get(parent_lower.len()) == Some(&b'\\'))
        });
        if !is_nested {
            kept.push((path, lower));
        }
    }
    kept.into_iter().map(|(p, _)| p).collect()
}

fn nearest_existing_path(path: PathBuf) -> PathBuf {
    let mut cur = path.as_path();
    loop {
        if cur.exists() {
            return cur.to_path_buf();
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() && parent != cur => cur = parent,
            _ => return path,
        }
    }
}

fn first_existing_or(paths: &[PathBuf], fallback: PathBuf) -> PathBuf {
    paths
        .iter()
        .find(|p| p.exists())
        .cloned()
        .unwrap_or_else(|| nearest_existing_path(fallback))
}

/// Discovers Chromium-family browser cache directories across all profiles (Default, Profile *),
/// strictly limited to cache directories (never touching bookmarks, cookies, history, or logins).
fn collect_chromium_caches(user_data_dir: &Path, out: &mut Vec<PathBuf>) {
    if !user_data_dir.is_dir() {
        return;
    }

    for top_cache in [
        "ShaderCache",
        "GrShaderCache",
        "GraphiteDawnCache",
        "Crashpad\\reports",
    ] {
        let candidate = user_data_dir.join(top_cache);
        if candidate.is_dir() {
            out.push(candidate);
        }
    }

    let Ok(entries) = std::fs::read_dir(user_data_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_profile = name.eq_ignore_ascii_case("Default")
            || name.eq_ignore_ascii_case("Guest Profile")
            || name.to_ascii_lowercase().starts_with("profile ");
        if !is_profile {
            continue;
        }

        let profile_dir = entry.path();
        for sub in [
            "Cache",
            "Code Cache",
            "GPUCache",
            "DawnCache",
            "DawnGraphiteCache",
            "DawnWebGPUCache",
            "GrShaderCache",
            r"Service Worker\CacheStorage",
            r"Service Worker\ScriptCache",
        ] {
            let candidate = profile_dir.join(sub);
            if candidate.is_dir() {
                out.push(candidate);
            }
        }
    }
}

/// Discovers all browser cache directories (Chrome, Edge, Brave, Vivaldi, Opera, Arc, Firefox).
fn discover_browser_caches(local_app_data: Option<&Path>) -> (PathBuf, Vec<PathBuf>) {
    let mut paths = Vec::new();
    let mut fallback_open = PathBuf::from(r"C:\Users");

    if let Some(lad) = local_app_data {
        fallback_open = lad.to_path_buf();

        let chromium_roots = [
            lad.join(r"Google\Chrome\User Data"),
            lad.join(r"Microsoft\Edge\User Data"),
            lad.join(r"BraveSoftware\Brave-Browser\User Data"),
            lad.join(r"Vivaldi\User Data"),
            lad.join(r"Arc\User Data"),
        ];
        for root in &chromium_roots {
            collect_chromium_caches(root, &mut paths);
        }

        for opera_dir in [
            lad.join(r"Opera Software\Opera Stable"),
            lad.join(r"Opera Software\Opera GX Stable"),
        ] {
            if opera_dir.is_dir() {
                for sub in [
                    "Cache",
                    "Code Cache",
                    "GPUCache",
                    r"Service Worker\CacheStorage",
                ] {
                    let candidate = opera_dir.join(sub);
                    if candidate.is_dir() {
                        paths.push(candidate);
                    }
                }
            }
        }

        let ff_profiles = lad.join(r"Mozilla\Firefox\Profiles");
        if ff_profiles.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&ff_profiles) {
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_dir() || ft.is_symlink() {
                        continue;
                    }
                    for sub in [r"cache2\entries", "startupCache", "thumbnails"] {
                        let candidate = entry.path().join(sub);
                        if candidate.is_dir() {
                            paths.push(candidate);
                        }
                    }
                }
            }
        }
    }

    let paths = dedup_nested_paths(paths);
    let open_path = first_existing_or(&paths, fallback_open);
    (open_path, paths)
}

/// Discovers safe desktop application cache directories (Discord, Spotify, Slack, Teams,
/// VS Code, Cursor, Windsurf, Antigravity, Steam, Epic Games, Telegram, Adobe) —
/// strictly caches & logs only, never logins, settings, or game saves.
fn discover_app_caches(
    local_app_data: Option<&Path>,
    app_data: Option<&Path>,
) -> (PathBuf, Vec<PathBuf>) {
    let mut paths = Vec::new();
    let fallback_open = app_data
        .or(local_app_data)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(r"C:\Users"));

    if let Some(ad) = app_data {
        // Electron/Chromium desktop apps under %APPDATA%
        for app_root in [
            "discord",
            "discordcanary",
            "discordptb",
            "Slack",
            r"Microsoft\Teams",
            "Code",
            "Cursor",
            "Windsurf",
            "Antigravity",
        ] {
            let base = ad.join(app_root);
            if !base.is_dir() {
                continue;
            }
            for sub in [
                "Cache",
                "Code Cache",
                "GPUCache",
                "DawnCache",
                "DawnGraphiteCache",
                "DawnWebGPUCache",
                "CachedData",
                "CachedExtensionVSIXs",
                "logs",
            ] {
                let candidate = base.join(sub);
                if candidate.is_dir() {
                    paths.push(candidate);
                }
            }
        }

        // Telegram Desktop media cache & Adobe media cache (strictly cache folders)
        for rel in [
            r"Telegram Desktop\tdata\user_data\cache",
            r"Adobe\Common\Media Cache Files",
            r"Adobe\Common\Media Cache",
        ] {
            let p = ad.join(rel);
            if p.is_dir() {
                paths.push(p);
            }
        }
    }

    if let Some(lad) = local_app_data {
        // Spotify local cache data
        for rel in [r"Spotify\Data", r"Spotify\Storage", r"Spotify\Browser\Cache"] {
            let p = lad.join(rel);
            if p.is_dir() {
                paths.push(p);
            }
        }
        // New Microsoft Teams (MSIX) WebView cache
        let teams_pkg = lad.join(r"Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\Default\Cache");
        if teams_pkg.is_dir() {
            paths.push(teams_pkg);
        }
        // Steam & Epic Games Launcher web caches
        for rel in [
            r"Steam\htmlcache",
            r"Steam\appcache\httpcache",
            r"EpicGamesLauncher\Saved\webcache",
            r"EpicGamesLauncher\Saved\webcache_4430",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                paths.push(p);
            }
        }
    }

    // Standard Steam install directory CEF/HTTP caches
    for steam_cache in [
        PathBuf::from(r"C:\Program Files (x86)\Steam\appcache\httpcache"),
        PathBuf::from(r"C:\Program Files (x86)\Steam\config\htmlcache"),
    ] {
        if steam_cache.is_dir() {
            paths.push(steam_cache);
        }
    }

    let paths = dedup_nested_paths(paths);
    let open_path = first_existing_or(&paths, fallback_open);
    (open_path, paths)
}

/// Discovers UWP package `TempState` and `AC\INetCache` folders under `%LOCALAPPDATA%\Packages\*`.
fn discover_uwp_temp_states(local_app_data: Option<&Path>) -> Vec<PathBuf> {
    let Some(lad) = local_app_data else {
        return Vec::new();
    };
    let packages = lad.join("Packages");
    let Ok(entries) = std::fs::read_dir(&packages) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        for rel in ["TempState", r"AC\INetCache"] {
            let candidate = entry.path().join(rel);
            if candidate.is_dir() {
                out.push(candidate);
            }
        }
    }
    out
}

/// Builds the full list of CCleaner+ Drive C: cleanup category definitions dynamically.
fn discover_category_specs() -> Vec<CategorySpec> {
    let sys_root = system_root();
    let prog_data = program_data();
    let local_app_data = env_path("LOCALAPPDATA");
    let app_data = env_path("APPDATA");
    let user_profile = env_path("USERPROFILE");

    // 1. User Temporary Files
    let mut user_temp_paths = Vec::new();
    if let Some(p) = env_path("TEMP") {
        user_temp_paths.push(p);
    }
    if let Some(p) = env_path("TMP") {
        user_temp_paths.push(p);
    }
    if let Some(lad) = &local_app_data {
        user_temp_paths.push(lad.join("Temp"));
    }
    let user_temp_paths = dedup_paths(user_temp_paths);
    let user_temp_open = first_existing_or(
        &user_temp_paths,
        local_app_data
            .as_ref()
            .map(|p| p.join("Temp"))
            .unwrap_or_else(std::env::temp_dir),
    );

    // 2. Windows Temporary Files
    let win_temp = sys_root.join("Temp");

    // 4. Windows Update & Delivery Optimization Cache
    let wu_download = sys_root.join(r"SoftwareDistribution\Download");
    let do_cache = sys_root.join(
        r"ServiceProfiles\NetworkService\AppData\Local\Microsoft\Windows\DeliveryOptimization\Cache",
    );
    let prog_do_cache = prog_data.join(r"Microsoft\Windows\DeliveryOptimization\Cache");
    let wu_paths = dedup_nested_paths(
        [wu_download.clone(), do_cache, prog_do_cache]
            .into_iter()
            .filter(|p| p.is_dir())
            .collect(),
    );

    // 5. Thumbnail & Icon Cache (`thumbcache_*.db`, `iconcache_*.db` only!)
    let explorer_cache_dir = local_app_data
        .as_ref()
        .map(|p| p.join(r"Microsoft\Windows\Explorer"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Users"));
    let mut thumb_paths = Vec::new();
    if explorer_cache_dir.is_dir() {
        for (p, _) in find_matching_files(&explorer_cache_dir, "thumbcache_*.db") {
            thumb_paths.push(p);
        }
        for (p, _) in find_matching_files(&explorer_cache_dir, "iconcache_*.db") {
            thumb_paths.push(p);
        }
    }
    let thumb_paths = dedup_paths(thumb_paths);

    // 6. Crash Dumps & Windows Error Reports (incl. LiveKernelReports & MEMORY.DMP)
    let mut wer_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        for rel in [
            "CrashDumps",
            r"Microsoft\Windows\WER\ReportQueue",
            r"Microsoft\Windows\WER\ReportArchive",
            r"Microsoft\Windows\WER\Temp",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                wer_paths.push(p);
            }
        }
    }
    for p in [
        prog_data.join(r"Microsoft\Windows\WER\ReportQueue"),
        prog_data.join(r"Microsoft\Windows\WER\ReportArchive"),
        prog_data.join(r"Microsoft\Windows\WER\Temp"),
        sys_root.join("Minidump"),
        sys_root.join("LiveKernelReports"),
    ] {
        if p.is_dir() {
            wer_paths.push(p);
        }
    }
    let mem_dump = sys_root.join("MEMORY.DMP");
    if mem_dump.is_file() {
        wer_paths.push(mem_dump);
    }
    let wer_paths = dedup_nested_paths(wer_paths);
    let wer_open = first_existing_or(
        &wer_paths,
        local_app_data
            .as_ref()
            .map(|p| p.join("CrashDumps"))
            .unwrap_or_else(|| prog_data.join(r"Microsoft\Windows\WER")),
    );

    // 7. Windows & App Temp Logs
    let cbs_logs = sys_root.join(r"Logs\CBS");
    let mut log_paths = Vec::new();
    for p in [
        cbs_logs.clone(),
        sys_root.join(r"Logs\DISM"),
        sys_root.join(r"Logs\WindowsUpdate"),
        sys_root.join("Panther"),
        sys_root.join("Debug"),
    ] {
        if p.is_dir() {
            log_paths.push(p);
        }
    }
    log_paths.extend(discover_uwp_temp_states(local_app_data.as_deref()));
    let log_paths = dedup_nested_paths(log_paths);
    let logs_open = first_existing_or(&log_paths, cbs_logs);

    // 7b. Windows Internet & WebView Cache (INetCache)
    let mut inet_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        for rel in [
            r"Microsoft\Windows\INetCache",
            r"Microsoft\Windows\Temporary Internet Files",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                inet_paths.push(p);
            }
        }
    }
    let inet_paths = dedup_nested_paths(inet_paths);
    let inet_open = first_existing_or(
        &inet_paths,
        local_app_data
            .as_ref()
            .map(|p| p.join(r"Microsoft\Windows\INetCache"))
            .unwrap_or_else(|| sys_root.clone()),
    );

    // 7c. Windows Defender Scan History & Font Cache (Admin)
    let mut defender_font_paths = Vec::new();
    for p in [
        prog_data.join(r"Microsoft\Windows Defender\Scans\History\Results\Quick"),
        prog_data.join(r"Microsoft\Windows Defender\Scans\History\Results\Resource"),
        sys_root.join(r"ServiceProfiles\LocalService\AppData\Local\FontCache"),
    ] {
        if p.is_dir() {
            defender_font_paths.push(p);
        }
    }
    let defender_font_paths = dedup_nested_paths(defender_font_paths);
    let defender_font_open = first_existing_or(
        &defender_font_paths,
        prog_data.join(r"Microsoft\Windows Defender\Scans\History"),
    );

    // 8. DirectX Shader Cache
    let d3ds_dir = local_app_data
        .as_ref()
        .map(|p| p.join("D3DSCache"))
        .unwrap_or_else(|| sys_root.clone());
    let d3ds_paths = if d3ds_dir.is_dir() {
        vec![d3ds_dir.clone()]
    } else {
        Vec::new()
    };

    // 9. Windows Prefetch (Advanced)
    let prefetch_dir = sys_root.join("Prefetch");
    let prefetch_paths = if prefetch_dir.is_dir() {
        vec![prefetch_dir.clone()]
    } else {
        Vec::new()
    };

    // 10. Browser Caches
    let (browser_open, browser_paths) = discover_browser_caches(local_app_data.as_deref());

    // 11. Desktop App Caches (Discord, Spotify, Slack, Teams, VS Code, Cursor, Steam, Epic, Telegram, Adobe)
    let (app_open, app_paths) =
        discover_app_caches(local_app_data.as_deref(), app_data.as_deref());

    // 12. GPU Driver Shader Caches (NVIDIA, AMD, Intel)
    let mut gpu_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        for rel in [
            r"NVIDIA\DXCache",
            r"NVIDIA\GLCache",
            r"NVIDIA Corporation\NV_Cache",
            r"AMD\DxCache",
            r"AMD\DxcCache",
            r"AMD\GLCache",
            r"Intel\ShaderCache",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                gpu_paths.push(p);
            }
        }
    }
    let prog_nv = prog_data.join(r"NVIDIA Corporation\NV_Cache");
    if prog_nv.is_dir() {
        gpu_paths.push(prog_nv);
    }
    let gpu_paths = dedup_nested_paths(gpu_paths);
    let gpu_open = first_existing_or(
        &gpu_paths,
        local_app_data
            .as_ref()
            .map(|p| p.join("NVIDIA"))
            .unwrap_or_else(|| sys_root.clone()),
    );

    // 13. Developer & Package Manager Caches (Advanced)
    let mut dev_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        for rel in [
            "npm-cache",
            r"pip\Cache",
            r"uv\cache",
            r"NuGet\v3-cache",
            r"NuGet\Cache",
            r"NuGet\http-cache",
            r"Yarn\Cache",
            "pnpm-cache",
            r"pnpm\metadata-cache",
            "go-build",
            "deno",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                dev_paths.push(p);
            }
        }
    }
    if let Some(ad) = &app_data {
        let p = ad.join("npm-cache");
        if p.is_dir() {
            dev_paths.push(p);
        }
    }
    if let Some(up) = &user_profile {
        let bun_cache = up.join(r".bun\install\cache");
        if bun_cache.is_dir() {
            dev_paths.push(bun_cache);
        }
    }
    let cargo_cache = env_path("CARGO_HOME")
        .map(|p| p.join(r"registry\cache"))
        .or_else(|| user_profile.as_ref().map(|p| p.join(r".cargo\registry\cache")));
    if let Some(cc) = cargo_cache {
        if cc.is_dir() {
            dev_paths.push(cc);
        }
    }
    let gradle_cache = env_path("GRADLE_USER_HOME")
        .map(|p| p.join("caches"))
        .or_else(|| user_profile.as_ref().map(|p| p.join(r".gradle\caches")));
    if let Some(gc) = gradle_cache {
        if gc.is_dir() {
            dev_paths.push(gc);
        }
    }
    let dev_paths = dedup_nested_paths(dev_paths);
    let dev_open = first_existing_or(
        &dev_paths,
        local_app_data.unwrap_or_else(|| PathBuf::from(r"C:\Users")),
    );

    vec![
        // --- Windows System ---
        CategorySpec {
            id: "user-temp",
            name: "User Temporary Files",
            description: "Temporary files created by apps in %TEMP% and %LOCALAPPDATA%\\Temp. In-use files are skipped automatically.",
            group: CleanGroup::WindowsSystem,
            open_path: user_temp_open,
            paths: dedup_nested_paths(user_temp_paths),
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "win-temp",
            name: "Windows Temporary Files",
            description: "System-wide temporary files stored in C:\\Windows\\Temp.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(win_temp.clone()),
            paths: if win_temp.is_dir() { vec![win_temp] } else { Vec::new() },
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "recycle-bin",
            name: "Recycle Bin",
            description: "Deleted files waiting in the Windows Recycle Bin across mounted drives.",
            group: CleanGroup::WindowsSystem,
            open_path: PathBuf::from("shell:RecycleBinFolder"),
            paths: Vec::new(),
            is_advanced: false,
            is_recycle_bin: true,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "win-update-cache",
            name: "Windows Update & Delivery Cache",
            description: "Downloaded Windows Update packages and Delivery Optimization peer cache.",
            group: CleanGroup::WindowsSystem,
            open_path: first_existing_or(&wu_paths, wu_download),
            paths: wu_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "inet-cache",
            name: "Windows Internet & WebView Cache",
            description: "Windows INetCache and temporary web cache files safely rebuilt by Windows.",
            group: CleanGroup::WindowsSystem,
            open_path: inet_open,
            paths: inet_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "thumb-cache",
            name: "Thumbnail & Icon Cache",
            description: "Explorer thumbnail and icon database files (thumbcache_*.db, iconcache_*.db).",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(explorer_cache_dir),
            paths: thumb_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "crash-wer",
            name: "Crash Dumps & Error Reports",
            description: "Application crash dumps, Windows Error Reporting archives, LiveKernelReports, Minidumps, and MEMORY.DMP.",
            group: CleanGroup::WindowsSystem,
            open_path: wer_open,
            paths: wer_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "win-logs",
            name: "Windows & App Temp Logs",
            description: "CBS/DISM/WindowsUpdate servicing logs, setup logs, and UWP app TempState/INetCache directories.",
            group: CleanGroup::WindowsSystem,
            open_path: logs_open,
            paths: log_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "win-defender-font-cache",
            name: "Defender History & Font Cache",
            description: "Windows Defender scan history cache and system FontCache files (rebuilt automatically by Windows).",
            group: CleanGroup::WindowsSystem,
            open_path: defender_font_open,
            paths: defender_font_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "directx-cache",
            name: "DirectX Shader Cache",
            description: "Windows Direct3D compiled shader cache (%LOCALAPPDATA%\\D3DSCache), safely rebuilt on demand.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(d3ds_dir),
            paths: d3ds_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "prefetch",
            name: "Windows Prefetch",
            description: "Windows app launch prefetch traces (C:\\Windows\\Prefetch). Windows rebuilds them over time.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(prefetch_dir),
            paths: prefetch_paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        // --- Browsers & Apps ---
        CategorySpec {
            id: "browser-cache",
            name: "Browser Caches",
            description: "Web & Service Worker caches only (Chrome, Edge, Brave, Vivaldi, Opera, Arc, Firefox). Never touches bookmarks, passwords, cookies, or history.",
            group: CleanGroup::BrowsersApps,
            open_path: browser_open,
            paths: browser_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "app-caches",
            name: "Desktop App Caches",
            description: "Safe cache folders for Discord, Spotify, Slack, Teams, VS Code, Cursor, Windsurf, Steam, Epic, Telegram & Adobe (never touches logins or settings).",
            group: CleanGroup::BrowsersApps,
            open_path: app_open,
            paths: app_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        // --- GPU & Developer ---
        CategorySpec {
            id: "gpu-shader-cache",
            name: "GPU Driver Shader Caches",
            description: "Compiled NVIDIA, AMD, and Intel shader caches safely rebuilt by graphics drivers.",
            group: CleanGroup::GpuDev,
            open_path: gpu_open,
            paths: gpu_paths,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "dev-caches",
            name: "Developer & Package Caches",
            description: "npm, Yarn, pnpm, Bun, pip, uv, Cargo registry, NuGet, Go build, Deno, and Gradle caches (re-downloaded when needed).",
            group: CleanGroup::GpuDev,
            open_path: dev_open,
            paths: dev_paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
    ]
}

/// Queries total Recycle Bin size (bytes) and item count via `SHQueryRecycleBinW`.
#[cfg(windows)]
fn query_recycle_bin() -> (u64, u64) {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};

    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };

    if unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info) }.is_ok() {
        (
            info.i64Size.max(0) as u64,
            info.i64NumItems.max(0) as u64,
        )
    } else {
        (0, 0)
    }
}

#[cfg(not(windows))]
fn query_recycle_bin() -> (u64, u64) {
    (0, 0)
}

/// Empties the Windows Recycle Bin silently via `SHEmptyRecycleBinW`.
#[cfg(windows)]
fn empty_recycle_bin(dry_run: bool) -> (u64, u64, u64, Option<String>) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND,
    };

    let (before_bytes, before_items) = query_recycle_bin();
    if before_bytes == 0 && before_items == 0 {
        return (0, 0, 0, None);
    }
    if dry_run {
        return (before_bytes, before_items, 0, None);
    }

    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
    match unsafe { SHEmptyRecycleBinW(HWND::default(), PCWSTR::null(), flags) } {
        Ok(()) => {
            let (after_bytes, after_items) = query_recycle_bin();
            let freed = before_bytes.saturating_sub(after_bytes);
            let removed = before_items.saturating_sub(after_items);
            (freed, removed, after_items, None)
        }
        Err(e) => (
            0,
            0,
            before_items,
            Some(format!("Recycle Bin could not be emptied: {e}")),
        ),
    }
}

#[cfg(not(windows))]
fn empty_recycle_bin(_dry_run: bool) -> (u64, u64, u64, Option<String>) {
    (0, 0, 0, None)
}

/// Discovers and scans all Windows cleanup categories in parallel using native Win32 enumeration,
/// collecting the top 15 largest files per category for CCleaner-style inline inspection.
pub fn scan_clean_categories(cancel: Option<&AtomicBool>) -> Vec<CleanCategory> {
    let specs = discover_category_specs();

    specs
        .into_par_iter()
        .map(|spec| {
            let (size_bytes, file_count, top_items) =
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    (0, 0, Vec::new())
                } else if spec.is_recycle_bin {
                    let (b, c) = query_recycle_bin();
                    let samples = if b > 0 || c > 0 {
                        vec![CleanFileSample {
                            name: format!("Recycle Bin ({c} items)"),
                            path: PathBuf::from("shell:RecycleBinFolder"),
                            size_bytes: b,
                            is_dir: true,
                        }]
                    } else {
                        Vec::new()
                    };
                    (b, c, samples)
                } else {
                    spec.paths
                        .par_iter()
                        .map(|p| scan_path_stats_with_samples(p, TOP_ITEMS_PER_CATEGORY, cancel))
                        .reduce(
                            || (0, 0, Vec::new()),
                            |(b1, f1, s1), (b2, f2, s2)| {
                                (
                                    b1.saturating_add(b2),
                                    f1.saturating_add(f2),
                                    merge_top_samples(s1, s2, TOP_ITEMS_PER_CATEGORY),
                                )
                            },
                        )
                };

            CleanCategory {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                group: spec.group,
                open_path: spec.open_path,
                paths: spec.paths,
                size_bytes,
                file_count,
                top_items,
                is_advanced: spec.is_advanced,
                is_recycle_bin: spec.is_recycle_bin,
                requires_admin_hint: spec.requires_admin_hint,
            }
        })
        .collect()
}

/// Safety rail: refuses to ever delete or recycle critical top-level Windows roots
/// even if an environment variable is misconfigured or a caller passes a system folder.
pub(crate) fn is_protected_root(path: &Path) -> bool {
    let norm = normalize_display_path(path);
    let s = norm.to_string_lossy();
    let trimmed = s.trim_end_matches('\\');

    // Empty or drive root like "C:" / "C:\"
    if trimmed.is_empty() || (trimmed.len() == 2 && trimmed.ends_with(':')) {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();
    let static_protected = [
        r"c:\windows",
        r"c:\windows\system32",
        r"c:\windows\syswow64",
        r"c:\users",
        r"c:\program files",
        r"c:\program files (x86)",
        r"c:\programdata",
    ];
    if static_protected.contains(&lower.as_str()) {
        return true;
    }

    for var in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMDATA", "SystemRoot"] {
        if let Some(env_p) = env_path(var) {
            let env_trimmed = env_p
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_ascii_lowercase();
            if lower == env_trimmed {
                return true;
            }
        }
    }

    false
}

#[derive(Default)]
struct CleanStats {
    freed_bytes: u64,
    deleted_files: u64,
    deleted_dirs: u64,
    skipped_files: u64,
}

impl CleanStats {
    fn merge(&mut self, other: CleanStats) {
        self.freed_bytes = self.freed_bytes.saturating_add(other.freed_bytes);
        self.deleted_files = self.deleted_files.saturating_add(other.deleted_files);
        self.deleted_dirs = self.deleted_dirs.saturating_add(other.deleted_dirs);
        self.skipped_files = self.skipped_files.saturating_add(other.skipped_files);
    }
}

/// Executes cleanup (or dry-run preview) across the selected categories in parallel.
///
/// Never follows symlinks/reparse points, keeps root target directories intact,
/// and gracefully skips locked/in-use/permission-denied files.
pub fn clean_categories(
    categories: &[CleanCategory],
    selected_ids: &[String],
    dry_run: bool,
    cancel: Option<&AtomicBool>,
) -> CleanExecutionResult {
    let started = Instant::now();
    let selected_set: HashSet<String> = selected_ids
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let chosen: Vec<&CleanCategory> = categories
        .iter()
        .filter(|cat| selected_set.contains(&cat.id.to_ascii_lowercase()))
        .collect();

    if chosen.is_empty() {
        return CleanExecutionResult {
            duration_ms: started.elapsed().as_millis() as u64,
            ..CleanExecutionResult::default()
        };
    }

    let any_admin_hint = chosen.iter().any(|c| c.requires_admin_hint);
    let include_recycle = chosen.iter().any(|c| c.is_recycle_bin);

    let mut target_paths = Vec::new();
    for cat in &chosen {
        if !cat.is_recycle_bin {
            for p in &cat.paths {
                target_paths.push(p.clone());
            }
        }
    }
    let target_paths = dedup_nested_paths(target_paths);

    let mut total = target_paths
        .par_iter()
        .map(|path| clean_target_path(path, dry_run, cancel))
        .reduce(CleanStats::default, |mut a, b| {
            a.merge(b);
            a
        });

    let mut notes = Vec::new();

    if include_recycle && !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let (freed, removed, skipped, note) = empty_recycle_bin(dry_run);
        total.freed_bytes = total.freed_bytes.saturating_add(freed);
        total.deleted_files = total.deleted_files.saturating_add(removed);
        total.skipped_files = total.skipped_files.saturating_add(skipped);
        if let Some(n) = note {
            notes.push(n);
        }
    }

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        notes.push("Cleanup was cancelled before all categories finished.".to_string());
    }

    if total.skipped_files > 0 {
        if any_admin_hint {
            notes.push(
                "Some in-use or protected items were safely skipped (Administrator rights may clean additional Windows caches)."
                    .to_string(),
            );
        } else {
            notes.push("Some in-use files were safely skipped.".to_string());
        }
    }

    if !dry_run {
        if let Some(free) = drive_free_bytes("C:\\") {
            notes.push(format!("Drive C:\\ now has {} free.", format_bytes(free)));
        }
    }

    CleanExecutionResult {
        freed_bytes: total.freed_bytes,
        deleted_files: total.deleted_files,
        deleted_dirs: total.deleted_dirs,
        skipped_files: total.skipped_files,
        duration_ms: started.elapsed().as_millis() as u64,
        notes,
    }
}

fn clean_target_path(path: &Path, dry_run: bool, cancel: Option<&AtomicBool>) -> CleanStats {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return CleanStats::default();
    }
    if is_protected_root(path) {
        return CleanStats::default();
    }

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            INVALID_FILE_ATTRIBUTES,
        };

        let wide = crate::cleaner::scanner::to_extended_wide(path, None);
        let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return CleanStats::default();
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            clean_dir_contents(path, dry_run, cancel, false)
        } else {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let mut stats = CleanStats::default();
            if dry_run || delete_file_safe(path, attrs) {
                stats.freed_bytes = size;
                stats.deleted_files = 1;
            } else {
                stats.skipped_files = 1;
            }
            stats
        }
    }

    #[cfg(not(windows))]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return CleanStats::default();
        };
        if meta.file_type().is_symlink() {
            return CleanStats::default();
        }
        if meta.is_dir() {
            clean_dir_contents(path, dry_run, cancel, false)
        } else {
            let size = meta.len();
            let mut stats = CleanStats::default();
            if dry_run || std::fs::remove_file(path).is_ok() {
                stats.freed_bytes = size;
                stats.deleted_files = 1;
            } else {
                stats.skipped_files = 1;
            }
            stats
        }
    }
}

#[cfg(windows)]
fn delete_file_safe(path: &Path, attrs: u32) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        DeleteFileW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES,
    };

    let wide = crate::cleaner::scanner::to_extended_wide(path, None);
    let pcw = PCWSTR(wide.as_ptr());

    if unsafe { DeleteFileW(pcw) }.is_ok() {
        return true;
    }

    if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
        let cleared = FILE_FLAGS_AND_ATTRIBUTES(attrs & !FILE_ATTRIBUTE_READONLY.0);
        if unsafe { SetFileAttributesW(pcw, cleared) }.is_ok()
            && unsafe { DeleteFileW(pcw) }.is_ok()
        {
            return true;
        }
    }

    false
}

#[cfg(windows)]
fn remove_dir_safe(path: &Path, attrs: u32) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        RemoveDirectoryW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES,
    };

    let wide = crate::cleaner::scanner::to_extended_wide(path, None);
    let pcw = PCWSTR(wide.as_ptr());

    if unsafe { RemoveDirectoryW(pcw) }.is_ok() {
        return true;
    }

    if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
        let cleared = FILE_FLAGS_AND_ATTRIBUTES(attrs & !FILE_ATTRIBUTE_READONLY.0);
        if unsafe { SetFileAttributesW(pcw, cleared) }.is_ok()
            && unsafe { RemoveDirectoryW(pcw) }.is_ok()
        {
            return true;
        }
    }

    false
}

#[cfg(windows)]
fn clean_dir_contents(
    dir: &Path,
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    remove_self: bool,
) -> CleanStats {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    use crate::cleaner::scanner::{
        decode_wide_name, is_dot_or_dotdot, to_extended_wide, FindHandleGuard,
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return CleanStats::default();
    }

    let pattern = to_extended_wide(dir, Some("*"));
    let mut data = WIN32_FIND_DATAW::default();

    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        Err(err) => {
            use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
            let mut stats = CleanStats::default();
            if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                stats.skipped_files = 1;
            }
            return stats;
        }
        _ => return CleanStats::default(),
    };

    let mut files_to_delete: Vec<(PathBuf, u64, u32)> = Vec::new();
    let mut subdirs_to_clean: Vec<(PathBuf, u32)> = Vec::new();

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }

        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                let name = decode_wide_name(&data.cFileName);
                let child = dir.join(name);
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    subdirs_to_clean.push((child, attrs));
                } else {
                    let size =
                        ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    files_to_delete.push((child, size, attrs));
                }
            }
        }

        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    drop(handle);

    let mut stats = CleanStats::default();

    for (file_path, size, attrs) in files_to_delete {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return stats;
        }
        if dry_run || delete_file_safe(&file_path, attrs) {
            stats.freed_bytes = stats.freed_bytes.saturating_add(size);
            stats.deleted_files = stats.deleted_files.saturating_add(1);
        } else {
            stats.skipped_files = stats.skipped_files.saturating_add(1);
        }
    }

    for (sub_path, sub_attrs) in subdirs_to_clean {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return stats;
        }
        let child_stats = clean_dir_contents(&sub_path, dry_run, cancel, true);
        let child_had_skipped = child_stats.skipped_files > 0;
        stats.merge(child_stats);

        if dry_run || (!child_had_skipped && remove_dir_safe(&sub_path, sub_attrs)) {
            stats.deleted_dirs = stats.deleted_dirs.saturating_add(1);
        }
    }

    let _ = remove_self;
    stats
}

#[cfg(not(windows))]
fn clean_dir_contents(
    dir: &Path,
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    _remove_self: bool,
) -> CleanStats {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return CleanStats::default();
    };
    let mut stats = CleanStats::default();
    for entry in read_dir.flatten() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            let child = clean_dir_contents(&path, dry_run, cancel, true);
            let skipped = child.skipped_files > 0;
            stats.merge(child);
            if dry_run || (!skipped && std::fs::remove_dir(&path).is_ok()) {
                stats.deleted_dirs = stats.deleted_dirs.saturating_add(1);
            }
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if dry_run || std::fs::remove_file(&path).is_ok() {
                stats.freed_bytes = stats.freed_bytes.saturating_add(size);
                stats.deleted_files = stats.deleted_files.saturating_add(1);
            } else {
                stats.skipped_files = stats.skipped_files.saturating_add(1);
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lumina_cleaner_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn protected_roots_are_blocked_from_deletion() {
        assert!(is_protected_root(Path::new(r"C:\")));
        assert!(is_protected_root(Path::new(r"C:")));
        assert!(is_protected_root(Path::new(r"C:\Windows")));
        assert!(is_protected_root(Path::new(r"C:\Users")));
        assert!(is_protected_root(Path::new(r"C:\Program Files")));
        assert!(is_protected_root(Path::new(r"C:\Program Files (x86)")));
        assert!(!is_protected_root(Path::new(r"C:\Windows\Temp")));
        assert!(!is_protected_root(Path::new(r"C:\Users\demo\AppData\Local\Temp")));
    }

    #[test]
    fn top_items_preview_populates_sorted_largest_files() {
        let root = make_temp_dir("top_items");
        let sub = root.join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("small.tmp"), vec![0u8; 100]).unwrap();
        fs::write(sub.join("huge.cache"), vec![1u8; 5000]).unwrap();
        fs::write(root.join("medium.log"), vec![2u8; 1500]).unwrap();

        let (bytes, files, samples) = scan_path_stats_with_samples(&root, 2, None);
        assert_eq!(bytes, 6600);
        assert_eq!(files, 3);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].name, "huge.cache");
        assert_eq!(samples[0].size_bytes, 5000);
        assert_eq!(samples[1].name, "medium.log");
        assert_eq!(samples[1].size_bytes, 1500);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_categories_dry_run_preserves_all_files_and_reports_exact_totals() {
        let root = make_temp_dir("dryrun");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let f1 = root.join("a.tmp");
        let f2 = sub.join("b.tmp");
        fs::write(&f1, vec![0u8; 1200]).unwrap();
        fs::write(&f2, vec![1u8; 800]).unwrap();

        let cat = CleanCategory {
            id: "test-temp".into(),
            name: "Test Temp".into(),
            description: "Synthetic test category".into(),
            group: CleanGroup::WindowsSystem,
            open_path: root.clone(),
            paths: vec![root.clone()],
            size_bytes: 2000,
            file_count: 2,
            top_items: Vec::new(),
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        };

        let result = clean_categories(&[cat], &["test-temp".into()], true, None);
        assert_eq!(result.freed_bytes, 2000);
        assert_eq!(result.deleted_files, 2);
        assert_eq!(result.deleted_dirs, 1);
        assert_eq!(result.skipped_files, 0);

        assert!(f1.exists());
        assert!(f2.exists());
        assert!(sub.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_categories_real_delete_empties_contents_and_preserves_root_and_junctions() {
        let root = make_temp_dir("realclean");
        let external = make_temp_dir("external_keep");
        let external_file = external.join("precious.txt");
        fs::write(&external_file, b"do not touch").unwrap();

        let sub = root.join("cache_sub");
        fs::create_dir_all(&sub).unwrap();
        let f1 = root.join("junk1.tmp");
        let f2 = sub.join("junk2.tmp");
        fs::write(&f1, vec![9u8; 1500]).unwrap();
        fs::write(&f2, vec![8u8; 2500]).unwrap();

        let mut perms = fs::metadata(&f1).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&f1, perms).unwrap();

        #[cfg(windows)]
        let junction = {
            use std::os::windows::process::CommandExt;
            use std::process::{Command, Stdio};

            let j = root.join("link_to_external");
            let status = Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &j.to_string_lossy(),
                    &external.to_string_lossy(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x0800_0000)
                .status()
                .expect("invoke mklink /J");
            assert!(status.success());
            j
        };

        let cat = CleanCategory {
            id: "test-temp".into(),
            name: "Test Temp".into(),
            description: "Synthetic test category".into(),
            group: CleanGroup::WindowsSystem,
            open_path: root.clone(),
            paths: vec![root.clone()],
            size_bytes: 4000,
            file_count: 2,
            top_items: Vec::new(),
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        };

        let result = clean_categories(&[cat], &["test-temp".into()], false, None);
        assert_eq!(result.freed_bytes, 4000);
        assert_eq!(result.deleted_files, 2);
        assert_eq!(result.deleted_dirs, 1);
        assert_eq!(result.skipped_files, 0);

        assert!(root.exists());
        assert!(!f1.exists());
        assert!(!f2.exists());
        assert!(!sub.exists());
        assert!(external_file.exists());

        #[cfg(windows)]
        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn clean_categories_ignores_unselected_ids() {
        let root = make_temp_dir("unselected");
        let f = root.join("keep.tmp");
        fs::write(&f, vec![0u8; 256]).unwrap();

        let cat = CleanCategory {
            id: "dev-caches".into(),
            name: "Dev Caches".into(),
            description: "Advanced".into(),
            group: CleanGroup::GpuDev,
            open_path: root.clone(),
            paths: vec![root.clone()],
            size_bytes: 256,
            file_count: 1,
            top_items: Vec::new(),
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        };

        let result = clean_categories(&[cat], &["user-temp".into()], false, None);
        assert_eq!(result.freed_bytes, 0);
        assert_eq!(result.deleted_files, 0);
        assert!(f.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dedup_nested_paths_removes_descendants_without_false_prefix_matches() {
        let input = vec![
            PathBuf::from(r"C:\Temp\Sub\Deep"),
            PathBuf::from(r"C:\Temp"),
            PathBuf::from(r"C:\Temp2\Keep"),
            PathBuf::from(r"c:\temp\sub"),
        ];
        let out = dedup_nested_paths(input);
        assert_eq!(out.len(), 2);
        assert!(out.iter().any(|p| p.to_string_lossy().eq_ignore_ascii_case(r"C:\Temp")));
        assert!(out.iter().any(|p| p.to_string_lossy().eq_ignore_ascii_case(r"C:\Temp2\Keep")));
    }

    #[test]
    fn discover_category_specs_contains_all_required_ccleaner_groups_and_categories() {
        let specs = discover_category_specs();
        let ids: Vec<&str> = specs.iter().map(|s| s.id).collect();
        for expected in [
            "user-temp",
            "win-temp",
            "recycle-bin",
            "win-update-cache",
            "inet-cache",
            "thumb-cache",
            "crash-wer",
            "win-logs",
            "win-defender-font-cache",
            "directx-cache",
            "prefetch",
            "browser-cache",
            "app-caches",
            "gpu-shader-cache",
            "dev-caches",
        ] {
            assert!(ids.contains(&expected), "missing category {expected}");
        }
        assert_eq!(
            specs.iter().find(|s| s.id == "user-temp").unwrap().group,
            CleanGroup::WindowsSystem
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "browser-cache").unwrap().group,
            CleanGroup::BrowsersApps
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "app-caches").unwrap().group,
            CleanGroup::BrowsersApps
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "gpu-shader-cache").unwrap().group,
            CleanGroup::GpuDev
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "dev-caches").unwrap().group,
            CleanGroup::GpuDev
        );
        assert!(specs.iter().find(|s| s.id == "dev-caches").unwrap().is_advanced);
        assert!(specs.iter().find(|s| s.id == "prefetch").unwrap().is_advanced);
        assert!(specs.iter().find(|s| s.id == "recycle-bin").unwrap().is_recycle_bin);
    }
}
