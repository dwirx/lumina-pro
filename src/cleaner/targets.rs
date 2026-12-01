use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use rayon::prelude::*;

use crate::cleaner::cache_catalog::{
    browser_paths, child_directories, desktop_paths, is_local_absolute, is_plain_path,
    supported_locations,
};
use crate::cleaner::drives::{drive_free_bytes, is_elevated, system_volume, volume_root};
use crate::cleaner::scanner::{
    find_matching_files, merge_top_samples, normalize_display_path, scan_path_stats_with_samples,
};
use crate::types::{
    CleanCategory, CleanExecutionResult, CleanFileSample, CleanGroup, CleanerError, VolumeSpaceChange,
};

const TOP_ITEMS_PER_CATEGORY: usize = 25;
const DELIVERY_ID: &str = "delivery-optimization";
const OLD_AI_SCOOP_IDS: [&str; 2] = ["ai-scoop-versions", "ai-global-scoop-versions"];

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

pub(super) fn env_path(var: &str) -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os(var)?);
    is_local_absolute(&path).then(|| normalize_display_path(&path))
}

fn system_root() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = super::drives::windows_system_directory()
        .ok()
        .and_then(|system| system.parent().map(Path::to_path_buf))
    {
        return root;
    }
    PathBuf::from(r"C:\Windows")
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
            out.push(p);
        }
    }
    out
}

/// Removes exact duplicates AND any descendant path whose ancestor directory is already present,
/// preventing parallel deletion races and double-counted freed bytes.
fn dedup_nested_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let unique = dedup_paths(paths);
    let key = |path: &Path| {
        normalize_display_path(path)
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    let keyed: Vec<_> = unique.into_iter().map(|path| (key(&path), path)).collect();
    let keys: HashSet<_> = keyed.iter().map(|(key, _)| key.as_str()).collect();
    keyed
        .iter()
        .filter(|(key, _)| {
            !key.rmatch_indices('\\')
                .any(|(end, _)| keys.contains(&key[..end]))
        })
        .map(|(_, path)| path.clone())
        .collect()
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

/// Store app temporary directories can contain downloads awaiting completion.
fn discover_store_temp_states(local_app_data: Option<&Path>) -> Vec<PathBuf> {
    let Some(local) = local_app_data else {
        return Vec::new();
    };
    child_directories(&local.join("Packages"))
        .flat_map(|root| [root.join("TempState"), root.join(r"AC\INetCache")])
        .filter(|path| path.is_dir())
        .collect()
}

const OLD_TEMP_ID: &str = "aged-user-temp";
const TEMP_MIN_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn old_temp_file(path: &Path, meta: &std::fs::Metadata, now: SystemTime) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
        };
        if meta.file_attributes()
            & (FILE_ATTRIBUTE_OFFLINE.0 | FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_SYSTEM.0)
            != 0
        {
            return false;
        }
    }
    meta.is_file()
        && !meta.permissions().readonly()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
        && meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= TEMP_MIN_AGE)
}

// Direct children form disjoint categories so review totals do not count Temp twice.
fn partition_temp(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    if !is_plain_path(root) {
        return Default::default();
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return Default::default();
    };
    let now = SystemTime::now();
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            !path.file_name().is_some_and(|name| {
                name.eq_ignore_ascii_case("WinGet") || name.eq_ignore_ascii_case("SquirrelTemp")
            })
        })
        .partition(|path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| old_temp_file(path, &meta, now))
        })
}

/// Builds the full list of CCleaner+ Drive C: cleanup category definitions dynamically.
fn discover_category_specs() -> Vec<CategorySpec> {
    let sys_root = system_root();
    let prog_data = program_data();
    let local_app_data = env_path("LOCALAPPDATA");
    let app_data = env_path("APPDATA");
    let user_profile = env_path("USERPROFILE");

    // An arbitrary TEMP/TMP override can point at personal folders.
    let user_temp = local_app_data
        .as_ref()
        .map_or_else(std::env::temp_dir, |local| local.join("Temp"));

    let (aged_temp, other_temp) = if local_app_data.is_some() {
        partition_temp(&user_temp)
    } else {
        Default::default()
    };
    let win_temp = sys_root.join("Temp");

    let wu_download = sys_root.join(r"SoftwareDistribution\Download");

    // 5. Thumbnail & Icon Cache (`thumbcache_*.db`, `iconcache_*.db` only!)
    let explorer_cache_dir = local_app_data
        .as_ref()
        .map(|p| p.join(r"Microsoft\Windows\Explorer"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Users"));
    let mut thumb_paths = Vec::new();
    if local_app_data.is_some() && is_plain_path(&explorer_cache_dir) && explorer_cache_dir.is_dir()
    {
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
        sys_root.join(r"Logs\MoSetup"),
        sys_root.join("Debug"),
    ] {
        if is_plain_path(&p) && p.is_dir() {
            log_paths.extend(
                find_matching_files(&p, "*.log")
                    .into_iter()
                    .map(|(path, _)| path),
            );
        }
    }
    if is_plain_path(&cbs_logs) && cbs_logs.is_dir() {
        log_paths.extend(
            find_matching_files(&cbs_logs, "CbsPersist*.cab")
                .into_iter()
                .map(|(path, _)| path),
        );
    }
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

    // Keep the legacy category ID for CLI scripts. Only font cache files are cleaned.
    let font_cache = sys_root.join(r"ServiceProfiles\LocalService\AppData\Local\FontCache");

    // 8. DirectX Shader Cache
    let d3ds_dir = local_app_data
        .as_ref()
        .map(|p| p.join("D3DSCache"))
        .unwrap_or_else(|| sys_root.clone());
    let mut d3ds_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        for rel in ["D3DSCache", r"Microsoft\DirectX Shader Cache"] {
            let p = lad.join(rel);
            if p.is_dir() {
                d3ds_paths.push(p);
            }
        }
    }
    let d3ds_paths = dedup_nested_paths(d3ds_paths);

    // 9. Windows Prefetch (Advanced)
    let prefetch_dir = sys_root.join("Prefetch");
    let prefetch_paths = if prefetch_dir.is_dir() {
        vec![prefetch_dir.clone()]
    } else {
        Vec::new()
    };

    // Product-specific cache roots are partitioned by whether they can hold offline data.
    let browser = browser_paths(local_app_data.as_deref());
    let mut app = desktop_paths(local_app_data.as_deref(), app_data.as_deref());
    if let Some(program_files) = env_path("ProgramFiles(x86)") {
        for leaf in [r"Steam\appcache\httpcache", r"Steam\config\htmlcache"] {
            let path = program_files.join(leaf);
            if is_plain_path(&path) && path.is_dir() {
                app.rebuildable.push(path);
            }
        }
    }
    let cache_open = app_data
        .as_ref()
        .or(local_app_data.as_ref())
        .unwrap_or(&sys_root);
    let store_paths = discover_store_temp_states(local_app_data.as_deref());
    let store_open = local_app_data
        .as_ref()
        .map_or_else(|| sys_root.clone(), |local| local.join("Packages"));

    let nvidia_downloader = prog_data.join(r"NVIDIA Corporation\Downloader");
    let mut nvidia_installers = vec![nvidia_downloader.clone()];
    if let Some(root) = sys_root.ancestors().last() {
        nvidia_installers.push(root.join(r"NVIDIA\DisplayDriver"));
    }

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
            r"NVIDIA\OptixCache",
            r"NVIDIA\VkCache",
            r"AMD\VkCache",
        ] {
            let p = lad.join(rel);
            if p.is_dir() {
                gpu_paths.push(p);
            }
        }
    }
    if let Some(profile) = &user_profile {
        for driver in child_directories(&profile.join(r"AppData\LocalLow\NVIDIA\PerDriverVersion"))
        {
            gpu_paths.extend(
                ["DXCache", "GLCache"]
                    .iter()
                    .map(|leaf| driver.join(leaf))
                    .filter(|path| is_plain_path(path) && path.is_dir()),
            );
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

    let developer = super::developer::discover(
        local_app_data.as_deref(),
        app_data.as_deref(),
        user_profile.as_deref(),
    );
    let ai = super::cache_catalog::ai_paths(local_app_data.as_deref(), app_data.as_deref());
    let old_msi = local_app_data.as_ref().map_or_else(Vec::new, |local| {
        [r"Temp\WinGet", r"Microsoft\WinGet\Temp", "SquirrelTemp"]
            .iter()
            .flat_map(|leaf| {
                let root = local.join(leaf);
                std::iter::once(root.clone())
                    .chain(child_directories(&root))
                    .chain(child_directories(&root).flat_map(|path| child_directories(&path)))
                    .take(500)
                    .flat_map(|folder| {
                        super::developer::old_matching_files(&folder, "msi", 30, false)
                    })
            })
            .collect()
    });

    // 14. Extracted Driver & App Update Installers (C:\AMD, EdgeUpdate, Google Update, WinGet)
    let mut installer_paths = Vec::new();
    if let Some(root) = sys_root.ancestors().last() {
        let amd_dir = root.join("AMD");
        if amd_dir.is_dir() {
            installer_paths.push(amd_dir);
        }
    }
    if let Some(lad) = &local_app_data {
        let path = lad.join(r"Microsoft\EdgeUpdate\Download");
        if path.is_dir() {
            installer_paths.push(path);
        }
    }
    if let Some(pf86) = env_path("ProgramFiles(x86)") {
        for rel in [r"Google\Update\Download", r"Microsoft\EdgeUpdate\Download"] {
            let p = pf86.join(rel);
            if p.is_dir() {
                installer_paths.push(p);
            }
        }
    }
    for rel in [
        r"Microsoft\Diagnosis\ETLLogs",
        r"Microsoft\Search\Data\Temp",
    ] {
        let p = prog_data.join(rel);
        if p.is_dir() {
            installer_paths.push(p);
        }
    }
    let dl_prog = sys_root.join("Downloaded Program Files");
    if dl_prog.is_dir() {
        installer_paths.push(dl_prog);
    }
    let installer_paths = dedup_nested_paths(installer_paths);
    let installer_open = first_existing_or(&installer_paths, prog_data.clone());

    let mut specs = vec![
        // --- Windows System ---
        CategorySpec {
            id: OLD_TEMP_ID,
            name: "Old temporary files",
            description: "Regular .tmp files directly in your local Temp folder, last modified at least 7 days ago. Their age and availability are checked again before removal.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(user_temp.clone()),
            paths: aged_temp,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "user-temp",
            name: "Other user temporary files",
            description: "The standard local Temporary Files folder, which can contain active downloads or app work in progress. Review before selecting.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(user_temp.clone()),
            paths: other_temp,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "win-temp",
            name: "Windows Temporary Files",
            description: "System-wide temporary files in the Windows folder. Requires Administrator and explicit selection.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(win_temp.clone()),
            paths: if win_temp.is_dir() { vec![win_temp] } else { Vec::new() },
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "recycle-bin",
            name: "Recycle Bin",
            description: "Files in the Windows Recycle Bin across all drives. Emptying the bin permanently removes them.",
            group: CleanGroup::WindowsSystem,
            open_path: PathBuf::from("shell:RecycleBinFolder"),
            paths: Vec::new(),
            is_advanced: true,
            is_recycle_bin: true,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "win-update-cache",
            name: "Windows Update Download Cache",
            description: "Downloaded Windows Update packages.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(wu_download.clone()),
            paths: vec![wu_download],
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: DELIVERY_ID,
            name: "Delivery Optimization Cache",
            description: "Completed, unpinned downloads managed by Windows Delivery Optimization.",
            group: CleanGroup::WindowsSystem,
            open_path: PathBuf::new(),
            paths: Vec::new(),
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "inet-cache",
            name: "Windows Internet & WebView Cache",
            description: "Windows web cache, which can include temporary browser or Office attachments. Review before selecting.",
            group: CleanGroup::WindowsSystem,
            open_path: inet_open,
            paths: inet_paths,
            is_advanced: true,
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
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "win-logs",
            name: "Windows Servicing & Setup Logs",
            description: "Windows servicing and setup diagnostics. Preserve these when troubleshooting Windows.",
            group: CleanGroup::WindowsSystem,
            open_path: logs_open,
            paths: log_paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "win-defender-font-cache",
            name: "Windows Font Cache",
            description: "Compiled font cache. Windows rebuilds it as needed.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(font_cache.clone()),
            paths: vec![font_cache],
            is_advanced: true,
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
            description: "Regenerable browser HTTP, code and shader caches across installed profiles. Offline web content has its own selection.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&browser.rebuildable, cache_open.clone()),
            paths: browser.rebuildable,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "app-caches",
            name: "Desktop App Caches",
            description: "Regenerable desktop app HTTP, code, media preview and GPU caches. Offline downloads and extension packages have their own selection.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&app.rebuildable, cache_open.clone()),
            paths: app.rebuildable,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "browser-offline-cache",
            name: "Browser Offline Content",
            description: "Service worker caches can hold offline web apps or saved content. Select only when you can download it again.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&browser.review, cache_open.clone()),
            paths: browser.review,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "app-offline-cache",
            name: "App Offline Content & Packages",
            description: "Offline media and desktop app service worker caches. Removing them may require downloading again.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&app.review, cache_open.clone()),
            paths: app.review,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "store-temp-state",
            name: "Store App Temporary State",
            description: "Temporary Store app state and web cache. Some apps use these folders for pending transfers.",
            group: CleanGroup::BrowsersApps,
            open_path: nearest_existing_path(store_open),
            paths: store_paths,
            is_advanced: true,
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
            id: "nvidia-installers",
            name: "NVIDIA Downloaded Installers",
            description: "Downloaded or extracted NVIDIA installer packages. Requires Administrator and explicit selection.",
            group: CleanGroup::GpuDev,
            open_path: first_existing_or(&nvidia_installers, nvidia_downloader),
            paths: nvidia_installers,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
        CategorySpec {
            id: "update-installer-leftovers",
            name: "Updater, Driver & Telemetry Leftovers",
            description: "Leftover updater downloads (EdgeUpdate, Google Update, WinGet, Squirrel, C:\\AMD) and Windows diagnostic ETL logs.",
            group: CleanGroup::WindowsSystem,
            open_path: installer_open,
            paths: installer_paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: true,
        },
    ];
    for cache in developer {
        specs.push(CategorySpec {
            id: cache.id,
            name: cache.name,
            description: cache.description,
            group: CleanGroup::GpuDev,
            open_path: first_existing_or(&cache.paths, cache_open.clone()),
            paths: cache.paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        });
    }
    for category in super::deep_catalog::discover(local_app_data.as_deref(), app_data.as_deref()) {
        specs.push(CategorySpec {
            id: category.id,
            name: category.name,
            description: category.description,
            group: if category.id == "deep-android" { CleanGroup::GpuDev } else { CleanGroup::BrowsersApps },
            open_path: first_existing_or(&category.paths, cache_open.clone()),
            paths: category.paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        });
    }
    for (id, name, description, paths) in [
        (
            "ai-runtime-cache",
            "AI Application Cache",
            "Rebuildable UI and shader caches for supported AI apps.",
            ai.rebuildable,
        ),
        (
            "ai-version-cache",
            "Old AI Installer Downloads",
            "Older cached installer versions for supported AI apps.",
            ai.review,
        ),
        (
            "old-msi-downloads",
            "Old Downloaded MSI Installers",
            "MSI downloads older than 30 days in known updater staging folders.",
            old_msi,
        ),
    ] {
        specs.push(CategorySpec {
            id,
            name,
            description,
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&paths, cache_open.clone()),
            paths,
            is_advanced: id != "ai-runtime-cache",
            is_recycle_bin: false,
            requires_admin_hint: false,
        });
    }
    for (index, paths) in super::cache_catalog::old_scoop_ai_versions()
        .into_iter()
        .enumerate()
    {
        specs.push(CategorySpec {
            id: OLD_AI_SCOOP_IDS[index],
            name: if index == 0 { "Older Scoop AI App Versions" } else { "Older System-wide Scoop AI App Versions" },
            description: "Superseded numeric versions of supported Scoop AI tools with a verified current version.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&paths, cache_open.clone()),
            paths,
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: index != 0,
        });
    }
    specs
}

/// Number of configured product and cache path rules supported by the discovery catalog.
pub fn supported_cache_locations() -> usize {
    supported_locations() + super::deep_catalog::rule_count()
}

/// Open Windows Disk Cleanup on the Windows drive.
#[cfg(windows)]
pub fn open_windows_disk_cleanup() -> Result<(), CleanerError> {
    use std::process::Command;

    let system = super::drives::windows_system_directory()?;
    let mut command = Command::new(system.join("cleanmgr.exe"));
    if let Some(root) = volume_root(&system) {
        command.arg("/d").arg(&root[..1]);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| CleanerError::Io(format!("Could not open Windows Disk Cleanup: {error}")))
}

#[cfg(not(windows))]
pub fn open_windows_disk_cleanup() -> Result<(), CleanerError> {
    Err(CleanerError::Io(
        "Disk Cleanup is available on Windows.".into(),
    ))
}

/// Queries total Recycle Bin size (bytes) and item count via `SHQueryRecycleBinW`.
#[cfg(windows)]
fn query_recycle_bin() -> Result<(u64, u64), CleanerError> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};

    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };

    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info) }
        .map_err(|error| CleanerError::Io(format!("Could not read the Recycle Bin: {error}")))?;
    Ok((info.i64Size.max(0) as u64, info.i64NumItems.max(0) as u64))
}

#[cfg(not(windows))]
fn query_recycle_bin() -> Result<(u64, u64), CleanerError> {
    Ok((0, 0))
}

/// Empties the Windows Recycle Bin silently via `SHEmptyRecycleBinW`.
#[cfg(windows)]
fn empty_recycle_bin(dry_run: bool) -> (u64, u64, u64, Option<String>) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND,
    };

    let (before_bytes, before_items) = match query_recycle_bin() {
        Ok(counts) => counts,
        Err(error) => return (0, 0, 1, Some(error.to_string())),
    };
    if before_bytes == 0 && before_items == 0 {
        return (0, 0, 0, None);
    }
    if dry_run {
        return (before_bytes, before_items, 0, None);
    }

    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
    match unsafe { SHEmptyRecycleBinW(HWND::default(), PCWSTR::null(), flags) } {
        Ok(()) => {
            let (after_bytes, after_items) = match query_recycle_bin() {
                Ok(counts) => counts,
                Err(error) => return (0, 0, 1, Some(format!("Windows completed the Recycle Bin action. Final counts are unavailable. {error}"))),
            };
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
        .map(|mut spec| {
            spec.paths
                .retain(|path| !is_protected_root(path) && is_plain_path(path));
            spec.paths = dedup_nested_paths(spec.paths);
            let mut volume_bytes = Vec::new();
            let mut scan_note = None;
            let (size_bytes, file_count, top_items) =
                if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    (0, 0, Vec::new())
                } else if spec.id == DELIVERY_ID {
                    match super::delivery::delivery_cache(false) {
                        Ok(report) => (report.bytes, report.files, Vec::new()),
                        Err(error) => {
                            scan_note = Some(error.to_string());
                            (0, 0, Vec::new())
                        }
                    }
                } else if spec.is_recycle_bin {
                    let (b, c) = query_recycle_bin().unwrap_or_else(|error| {
                        scan_note = Some(error.to_string());
                        (0, 0)
                    });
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
                    let mut by_volume = BTreeMap::<_, Vec<_>>::new();
                    for path in &spec.paths {
                        by_volume.entry(volume_root(path)).or_default().push(path);
                    }
                    let mut totals = (0, 0, Vec::new());
                    for (root, paths) in by_volume {
                        let stats = paths
                            .par_iter()
                            .map(|path| scan_path_stats_with_samples(path, TOP_ITEMS_PER_CATEGORY, cancel))
                            .reduce(|| (0, 0, Vec::new()), merge_scan_stats);
                        if let Some(root) = root.filter(|_| stats.0 > 0) {
                            volume_bytes.push((root, stats.0));
                        }
                        totals = merge_scan_stats(totals, stats);
                    }
                    totals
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
                volume_bytes,
                scan_note,
                top_items,
                is_advanced: spec.is_advanced,
                is_recycle_bin: spec.is_recycle_bin,
                requires_admin_hint: spec.requires_admin_hint,
            }
        })
        .collect()
}

fn merge_scan_stats(
    (bytes, files, samples): (u64, u64, Vec<CleanFileSample>),
    (more_bytes, more_files, more_samples): (u64, u64, Vec<CleanFileSample>),
) -> (u64, u64, Vec<CleanFileSample>) {
    (
        bytes.saturating_add(more_bytes),
        files.saturating_add(more_files),
        merge_top_samples(samples, more_samples, TOP_ITEMS_PER_CATEGORY),
    )
}

pub(crate) fn volume_estimates<'a>(
    categories: impl IntoIterator<Item = &'a CleanCategory>,
) -> (BTreeMap<String, u64>, u64) {
    let mut volumes = BTreeMap::<String, u64>::new();
    let mut unassigned = 0u64;
    for category in categories {
        let mut assigned = 0u64;
        for (root, bytes) in &category.volume_bytes {
            let total = volumes.entry(root.clone()).or_default();
            *total = total.saturating_add(*bytes);
            assigned = assigned.saturating_add(*bytes);
        }
        unassigned = unassigned.saturating_add(category.size_bytes.saturating_sub(assigned));
    }
    (volumes, unassigned)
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

    for var in [
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMDATA",
        "SystemRoot",
    ] {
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TargetRule {
    #[default]
    Any,
    OldTemp,
    CloudLog,
    CondaArchive,
    MavenRemnant,
    DownloadedMsi,
    AiInstaller,
    ScoopAiVersion,
    OldDeepInstaller,
    OldLargeLog,
}

impl TargetRule {
    fn from_category(id: &str) -> Self {
        match id {
            OLD_TEMP_ID => Self::OldTemp,
            "dev-gcloud" => Self::CloudLog,
            "dev-conda" => Self::CondaArchive,
            "dev-maven" => Self::MavenRemnant,
            "old-msi-downloads" => Self::DownloadedMsi,
            "ai-version-cache" => Self::AiInstaller,
            super::deep_catalog::INSTALLER_ID => Self::OldDeepInstaller,
            super::deep_catalog::LARGE_LOG_ID => Self::OldLargeLog,
            id if OLD_AI_SCOOP_IDS.contains(&id) => Self::ScoopAiVersion,
            _ => Self::Any,
        }
    }

    fn allows_file(self, path: &Path, meta: &std::fs::Metadata) -> bool {
        use super::developer::old_file_metadata;
        match self {
            Self::Any => true,
            Self::OldTemp => old_temp_file(path, meta, SystemTime::now()),
            Self::CloudLog => old_file_metadata(path, meta, "log", 7),
            Self::CondaArchive => super::developer::is_old_conda_archive(path, meta),
            Self::MavenRemnant => super::developer::is_old_maven_remnant(path, meta),
            Self::DownloadedMsi => old_file_metadata(path, meta, "msi", 30),
            Self::AiInstaller => {
                old_file_metadata(path, meta, "nupkg", 30)
                    && super::cache_catalog::is_unreferenced_ai_installer(path)
            }
            Self::ScoopAiVersion => false,
            Self::OldDeepInstaller => super::deep_catalog::old_installer(path, meta),
            Self::OldLargeLog => super::deep_catalog::old_large_log(path, meta),
        }
    }
}

impl CleanStats {
    fn skipped() -> Self {
        Self {
            skipped_files: 1,
            ..Self::default()
        }
    }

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

    let mut notes = Vec::new();
    let allow_system_cleanup = dry_run || is_elevated();
    let chosen: Vec<&CleanCategory> = categories
        .iter()
        .filter(|cat| selected_set.contains(&cat.id.to_ascii_lowercase()))
        .filter(|cat| {
            if cat.requires_admin_hint && !allow_system_cleanup {
                notes.push(format!(
                    "{} requires Administrator and was skipped.",
                    cat.name
                ));
                return false;
            }
            true
        })
        .collect();

    if chosen.is_empty() {
        return CleanExecutionResult {
            duration_ms: started.elapsed().as_millis() as u64,
            notes,
            ..CleanExecutionResult::default()
        };
    }
    let include_recycle = chosen.iter().any(|c| c.is_recycle_bin);
    let include_delivery = chosen.iter().any(|c| c.id == DELIVERY_ID);
    let system_before = (!dry_run).then(system_volume).flatten()
        .and_then(|root| drive_free_bytes(&root).map(|before| (root, before)));

    let mut rules = HashMap::new();
    let mut target_paths = Vec::new();
    for cat in &chosen {
        if !cat.is_recycle_bin {
            for p in &cat.paths {
                let rule = TargetRule::from_category(&cat.id);
                if rule != TargetRule::Any {
                    rules.insert(p.clone(), rule);
                }
                target_paths.push(p.clone());
            }
        }
    }
    let target_paths = dedup_nested_paths(target_paths);

    let mut total = target_paths
        .par_iter()
        .map(|path| {
            clean_target_path(
                path,
                dry_run,
                cancel,
                rules.get(path).copied().unwrap_or_default(),
            )
        })
        .reduce(CleanStats::default, |mut a, b| {
            a.merge(b);
            a
        });

    if include_delivery && !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        match super::delivery::delivery_cache(!dry_run) {
            Ok(report) => {
                total.freed_bytes = total.freed_bytes.saturating_add(report.bytes);
                total.deleted_files = total.deleted_files.saturating_add(report.files);
                total.skipped_files = total.skipped_files.saturating_add(report.skipped);
                if report.skipped != 0 {
                    notes.push(format!(
                        "Windows retained {} Delivery Optimization entries.",
                        report.skipped
                    ));
                }
            }
            Err(error) => {
                total.skipped_files = total.skipped_files.saturating_add(1);
                notes.push(error.to_string());
            }
        }
    }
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
        notes.push("Some in-use, inaccessible or redirected items were skipped.".to_string());
    }

    let system_space = system_before.and_then(|(root, before)| {
        let after = drive_free_bytes(&root)?;
        Some(VolumeSpaceChange { root, before, after })
    });

    CleanExecutionResult {
        freed_bytes: total.freed_bytes,
        deleted_files: total.deleted_files,
        deleted_dirs: total.deleted_dirs,
        skipped_files: total.skipped_files,
        duration_ms: started.elapsed().as_millis() as u64,
        notes,
        system_space,
    }
}

fn clean_target_path(
    path: &Path,
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    rule: TargetRule,
) -> CleanStats {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return CleanStats::default();
    }
    if is_protected_root(path) || !is_local_absolute(path) {
        return CleanStats::skipped();
    }

    #[cfg(windows)]
    {
        windows_clean::clean(path, dry_run, cancel, rule)
    }

    #[cfg(not(windows))]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return CleanStats::default();
        };
        if !is_plain_path(path) || !rule.allows_file(path, &meta) {
            return CleanStats::skipped();
        }
        if meta.is_dir() {
            clean_dir_contents(path, dry_run, cancel, false)
        } else if dry_run || std::fs::remove_file(path).is_ok() {
            CleanStats {
                freed_bytes: meta.len(),
                deleted_files: 1,
                ..CleanStats::default()
            }
        } else {
            CleanStats::skipped()
        }
    }
}

#[cfg(windows)]
mod windows_clean {
    use super::{CleanStats, TargetRule};
    use std::fs;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOLEAN, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileDispositionInfo, FileDispositionInfoEx, GetFileInformationByHandle,
        SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_MODE,
        FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    pub(super) fn clean(
        path: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        rule: TargetRule,
    ) -> CleanStats {
        // Hold parent directories without FILE_SHARE_DELETE so a junction cannot replace a
        // previously checked ancestor between validation and deletion.
        let parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|parent| parent.has_root())
            .collect();
        let Some(_parents) = parents
            .into_iter()
            .rev()
            .map(lock_directory)
            .collect::<Option<Vec<_>>>()
        else {
            return CleanStats::skipped();
        };

        let Ok(metadata) = fs::symlink_metadata(path) else {
            return CleanStats::skipped();
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return CleanStats::skipped();
        }

        if rule == TargetRule::ScoopAiVersion {
            return clean_scoop_version(path, dry_run, cancel);
        }
        if rule != TargetRule::Any {
            return clean_file(path, dry_run, rule);
        }
        if metadata.is_dir() {
            clean_contents(path, dry_run, cancel, false)
        } else {
            clean_file(path, dry_run, TargetRule::Any)
        }
    }

    fn clean_scoop_version(path: &Path, dry_run: bool, cancel: Option<&AtomicBool>) -> CleanStats {
        let Some(app) = path.parent() else {
            return CleanStats::skipped();
        };
        // Keep the active junction stable until the obsolete directory has been cleaned.
        let Ok(_active) = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(app.join("current"))
        else {
            return CleanStats::skipped();
        };
        if !super::super::cache_catalog::is_old_scoop_ai_version(path)
            || !super::super::cache_catalog::plain_scoop_tree(path)
        {
            return CleanStats::skipped();
        }
        // Check executable locations before touching files in a superseded installation.
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut processes = System::new();
        processes.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
        );
        let root = crate::cleaner::scanner::normalize_display_path(path)
            .to_string_lossy()
            .to_ascii_lowercase()
            + "\\";
        if processes
            .processes()
            .values()
            .filter_map(|process| process.exe())
            .any(|exe| {
                crate::cleaner::scanner::normalize_display_path(exe)
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with(&root)
            })
        {
            return CleanStats::skipped();
        }
        let Some(version_folder) = lock_directory(path) else {
            return CleanStats::skipped();
        };
        let mut stats = clean_contents(path, dry_run, cancel, true);
        if stats.skipped_files == 0 && !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            let install = path.join("install.json");
            if install.is_file() {
                stats.merge(clean_file(&install, dry_run, TargetRule::Any));
            }
            if stats.skipped_files == 0 {
                stats.merge(clean_file(
                    &path.join("manifest.json"),
                    dry_run,
                    TargetRule::Any,
                ));
            }
            if stats.skipped_files != 0 {
                return stats;
            }
            drop(version_folder);
            if delete_path(path, true, dry_run, TargetRule::Any).is_some() {
                stats.deleted_dirs += 1;
            } else {
                stats.merge(CleanStats::skipped());
            }
        }
        stats
    }

    fn clean_contents(
        dir: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        keep_scoop_metadata: bool,
    ) -> CleanStats {
        let Some(_directory) = lock_directory(dir) else {
            return CleanStats::skipped();
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return CleanStats::skipped();
        };

        // Materialize names before modifying this directory. DirEntry preserves exact UTF-16 names.
        let entries: Vec<_> = entries.collect();
        let mut stats = CleanStats::default();
        for entry in entries {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return stats;
            }
            let Ok(entry) = entry else {
                stats.merge(CleanStats::skipped());
                continue;
            };
            if keep_scoop_metadata
                && ["install.json", "manifest.json"]
                    .iter()
                    .any(|name| entry.file_name().eq_ignore_ascii_case(name))
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                stats.merge(CleanStats::skipped());
                continue;
            };
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                stats.merge(CleanStats::skipped());
                continue;
            }

            let path = entry.path();
            if meta.is_dir() {
                let child = clean_contents(&path, dry_run, cancel, false);
                let can_remove = child.skipped_files == 0
                    && !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
                stats.merge(child);
                if can_remove {
                    if delete_path(&path, true, dry_run, TargetRule::Any).is_some() {
                        stats.deleted_dirs = stats.deleted_dirs.saturating_add(1);
                    } else {
                        stats.merge(CleanStats::skipped());
                    }
                }
            } else {
                stats.merge(clean_file(&path, dry_run, TargetRule::Any));
            }
        }
        stats
    }

    fn clean_file(path: &Path, dry_run: bool, rule: TargetRule) -> CleanStats {
        delete_path(path, false, dry_run, rule).map_or_else(CleanStats::skipped, |bytes| {
            CleanStats {
                freed_bytes: bytes,
                deleted_files: 1,
                ..CleanStats::default()
            }
        })
    }

    fn lock_directory(path: &Path) -> Option<OwnedHandle> {
        let (handle, info) = open_path(
            path,
            (FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )?;
        (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0).then_some(handle)
    }

    fn open_path(
        path: &Path,
        desired_access: u32,
        share_mode: FILE_SHARE_MODE,
    ) -> Option<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
        let mut wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|unit| {
                if unit == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    unit
                }
            })
            .collect();
        let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
        if !wide.starts_with(&prefix) {
            wide.splice(0..0, prefix);
        }
        wide.push(0);
        let raw = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                desired_access,
                share_mode,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        }
        .ok()?;
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(raw, &mut info) }.ok()?;
        (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0).then_some((handle, info))
    }

    fn delete_path(
        path: &Path,
        is_directory: bool,
        dry_run: bool,
        rule: TargetRule,
    ) -> Option<u64> {
        // Exclusive open also skips files in use by apps that allow shared deletion.
        let (handle, info) = open_path(path, DELETE.0 | FILE_READ_ATTRIBUTES.0, FILE_SHARE_NONE)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) != is_directory {
            return None;
        }

        let handle = fs::File::from(handle);
        if rule != TargetRule::Any && !rule.allows_file(path, &handle.metadata().ok()?) {
            return None;
        }
        if !dry_run {
            let raw_handle = HANDLE(handle.as_raw_handle());
            let disposition = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
                    FILE_DISPOSITION_FLAG_DELETE.0
                        | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
                ),
            };
            let status = unsafe {
                SetFileInformationByHandle(
                    raw_handle,
                    FileDispositionInfoEx,
                    (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            };
            if status.is_err() {
                // Older filesystems can support basic disposition without the extended flags.
                let basic = FILE_DISPOSITION_INFO {
                    DeleteFile: BOOLEAN(1),
                };
                unsafe {
                    SetFileInformationByHandle(
                        raw_handle,
                        FileDispositionInfo,
                        (&basic as *const FILE_DISPOSITION_INFO).cast(),
                        size_of::<FILE_DISPOSITION_INFO>() as u32,
                    )
                }
                .ok()?;
            }
        }

        if is_directory || info.nNumberOfLinks > 1 {
            Some(0)
        } else {
            Some((u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow))
        }
    }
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

    #[cfg(windows)]
    fn make_junction(link: &Path, destination: &Path) {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(destination)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success());
    }

    #[cfg(windows)]
    #[test]
    fn temp_recommendations_revalidate_files_before_removal() {
        let root = make_temp_dir("aged-temp");
        let old = std::time::SystemTime::now() - TEMP_MIN_AGE - Duration::from_secs(60);
        for name in [
            "old.TMP",
            "changed.tmp",
            "replaced.tmp",
            "fresh.tmp",
            "archive.zip",
            "partial.crdownload",
        ] {
            let path = root.join(name);
            let file = std::fs::File::create(path).unwrap();
            if name != "fresh.tmp" {
                file.set_modified(old).unwrap();
            }
        }
        let (eligible, review) = partition_temp(&root);
        assert_eq!(eligible.len(), 3);
        assert_eq!(review.len(), 3);
        assert!(eligible.contains(&root.join("old.TMP")));
        let locked = std::fs::File::open(root.join("old.TMP")).unwrap();
        assert_eq!(
            clean_target_path(&root.join("old.TMP"), false, None, TargetRule::OldTemp)
                .skipped_files,
            1
        );
        drop(locked);
        std::fs::write(root.join("changed.tmp"), b"active").unwrap();
        let replaced = root.join("replaced.tmp");
        std::fs::remove_file(&replaced).unwrap();
        std::fs::create_dir(&replaced).unwrap();
        std::fs::write(replaced.join("keep"), b"data").unwrap();
        assert_eq!(
            clean_target_path(&replaced, false, None, TargetRule::OldTemp).skipped_files,
            1
        );
        assert_eq!(
            clean_target_path(&root.join("changed.tmp"), false, None, TargetRule::OldTemp)
                .skipped_files,
            1
        );
        assert_eq!(
            clean_target_path(&root.join("old.TMP"), true, None, TargetRule::OldTemp).deleted_files,
            1
        );
        assert_eq!(
            clean_target_path(&root.join("old.TMP"), false, None, TargetRule::OldTemp)
                .deleted_files,
            1
        );
        assert!(replaced.join("keep").exists() && root.join("fresh.tmp").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn scoop_cleanup_preserves_active_version_and_unrelated_data() {
        let root = make_temp_dir("scoop-ai");
        let app = root.join("cursor");
        let old = app.join("1.2.3");
        let active = app.join("1.2.4");
        for (version, path) in [("1.2.3", &old), ("1.2.4", &active)] {
            fs::create_dir_all(path).unwrap();
            fs::write(
                path.join("manifest.json"),
                format!(r#"{{"version":"{version}"}}"#),
            )
            .unwrap();
            fs::write(path.join("install.json"), b"{}").unwrap();
            fs::write(path.join("app.txt"), b"package files").unwrap();
        }
        let current = app.join("current");
        make_junction(&current, &active);
        assert!(crate::cleaner::cache_catalog::is_old_scoop_ai_version(&old));
        assert_eq!(
            clean_target_path(&old, true, None, TargetRule::ScoopAiVersion).deleted_files,
            3
        );
        assert!(old.join("app.txt").exists());
        let protected = clean_target_path(&active, false, None, TargetRule::ScoopAiVersion);
        assert_eq!(protected.skipped_files, 1);
        let cleaned = clean_target_path(&old, false, None, TargetRule::ScoopAiVersion);
        assert_eq!(cleaned.deleted_files, 3);
        assert_eq!(cleaned.deleted_dirs, 1);
        assert!(
            !old.exists() && active.join("app.txt").exists() && current.join("app.txt").exists()
        );
        fs::remove_dir(&current).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn skips_an_open_file_even_if_the_handle_shares_delete_access() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let root = make_temp_dir("locked");
        let locked = root.join("in-use.bin");
        let free = root.join("available.bin");
        fs::write(&locked, b"in use").unwrap();
        fs::write(&free, b"ready").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(&locked)
            .unwrap();

        let preview = clean_target_path(&root, true, None, TargetRule::Any);
        assert_eq!(
            (
                preview.freed_bytes,
                preview.deleted_files,
                preview.skipped_files
            ),
            (5, 1, 1)
        );
        assert!(free.exists());

        let result = clean_target_path(&root, false, None, TargetRule::Any);
        assert_eq!(
            (
                result.freed_bytes,
                result.deleted_files,
                result.skipped_files
            ),
            (5, 1, 1)
        );
        assert!(locked.exists());
        assert!(!free.exists());

        drop(lock);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn skips_a_target_below_a_junction_ancestor() {
        let root = make_temp_dir("redirect");
        let destination = make_temp_dir("redirect_destination");
        let cache = destination.join("Cache");
        fs::create_dir(&cache).unwrap();
        let important = cache.join("keep.txt");
        fs::write(&important, b"keep").unwrap();
        let junction = root.join("RedirectedProfile");
        make_junction(&junction, &destination);

        let redirected_cache = junction.join("Cache");
        assert!(!is_plain_path(&redirected_cache));
        let result = clean_target_path(&redirected_cache, false, None, TargetRule::Any);
        assert_eq!((result.deleted_files, result.skipped_files), (0, 1));
        assert!(important.exists());

        fs::remove_dir(&junction).unwrap();
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&destination).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn catalog_keeps_offline_content_and_application_data_out_of_default_caches() {
        let root = make_temp_dir("catalog");
        let local = root.join("Local");
        let roaming = root.join("Roaming");
        let chrome = local.join(r"Google\Chrome\User Data\Default");
        let shader = chrome.join("GPUCache");
        let offline_browser = chrome.join(r"Service Worker\CacheStorage");
        let session = chrome.join("Local Storage");
        let spotify_media = local.join(r"Spotify\Storage");
        let editor_cache = roaming.join(r"Code\CachedData");
        let editor_extensions = roaming.join(r"Code\CachedExtensionVSIXs");
        for folder in [
            &shader,
            &offline_browser,
            &session,
            &spotify_media,
            &editor_cache,
            &editor_extensions,
        ] {
            fs::create_dir_all(folder).unwrap();
        }

        let browser = browser_paths(Some(&local));
        assert_eq!(browser.rebuildable, vec![shader]);
        assert_eq!(browser.review, vec![offline_browser]);

        let desktop = desktop_paths(Some(&local), Some(&roaming));
        assert!(desktop.rebuildable.is_empty());
        assert_eq!(desktop.review, vec![spotify_media]);
        let developer = super::super::developer::discover(Some(&local), Some(&roaming), None);
        assert_eq!(
            developer
                .iter()
                .find(|category| category.id == "dev-vscode")
                .unwrap()
                .paths,
            vec![editor_cache]
        );
        assert_eq!(
            developer
                .iter()
                .find(|category| category.id == "dev-plugins")
                .unwrap()
                .paths,
            vec![editor_extensions]
        );
        assert!(supported_cache_locations() > 200);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn admin_and_mixed_data_categories_require_an_explicit_selection() {
        let specs = discover_category_specs();
        assert!(specs
            .iter()
            .filter(|spec| spec.requires_admin_hint)
            .all(|spec| spec.is_advanced));
        for id in [
            "browser-offline-cache",
            "app-offline-cache",
            "store-temp-state",
            "user-temp",
            "recycle-bin",
        ] {
            assert!(specs.iter().any(|spec| spec.id == id && spec.is_advanced));
        }
        for id in ["win-temp", "crash-wer", "nvidia-installers"] {
            assert!(specs
                .iter()
                .any(|spec| spec.id == id && spec.requires_admin_hint));
        }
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
        assert!(!is_protected_root(Path::new(
            r"C:\Users\demo\AppData\Local\Temp"
        )));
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
            volume_bytes: Vec::new(),
            scan_note: None,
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
            let link = root.join("link_to_external");
            make_junction(&link, &external);
            link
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
            volume_bytes: Vec::new(),
            scan_note: None,
            top_items: Vec::new(),
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        };

        let result = clean_categories(&[cat], &["test-temp".into()], false, None);
        assert_eq!(result.freed_bytes, 4000);
        assert_eq!(result.deleted_files, 2);
        assert_eq!(result.deleted_dirs, 1);
        assert_eq!(result.skipped_files, u64::from(cfg!(windows)));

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
            volume_bytes: Vec::new(),
            scan_note: None,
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
        assert!(out
            .iter()
            .any(|p| p.to_string_lossy().eq_ignore_ascii_case(r"C:\Temp")));
        assert!(out
            .iter()
            .any(|p| p.to_string_lossy().eq_ignore_ascii_case(r"C:\Temp2\Keep")));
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
            specs
                .iter()
                .find(|s| s.id == "browser-cache")
                .unwrap()
                .group,
            CleanGroup::BrowsersApps
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "app-caches").unwrap().group,
            CleanGroup::BrowsersApps
        );
        assert_eq!(
            specs
                .iter()
                .find(|s| s.id == "gpu-shader-cache")
                .unwrap()
                .group,
            CleanGroup::GpuDev
        );
        assert_eq!(
            specs.iter().find(|s| s.id == "dev-caches").unwrap().group,
            CleanGroup::GpuDev
        );
        assert!(
            specs
                .iter()
                .find(|s| s.id == "dev-caches")
                .unwrap()
                .is_advanced
        );
        assert!(
            specs
                .iter()
                .find(|s| s.id == "prefetch")
                .unwrap()
                .is_advanced
        );
        assert!(
            specs
                .iter()
                .find(|s| s.id == "recycle-bin")
                .unwrap()
                .is_recycle_bin
        );
    }
}
