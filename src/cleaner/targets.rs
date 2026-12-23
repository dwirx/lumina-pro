use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::cleaner::cache_catalog::{
    browser_paths, child_directories, desktop_paths, is_local_absolute, is_plain_dir,
    is_plain_dir_under_verified_base, is_plain_path, supported_locations,
};
use crate::cleaner::drives::{
    drive_free_bytes, is_elevated, list_drives, system_volume, volume_root,
};
use crate::cleaner::scanner::{
    cmp_ascii_ignore_case, enumerate_dir_fast, find_matching_files, merge_top_samples,
    normalize_display_path, FastDirEntry,
};
#[cfg(not(windows))]
use crate::cleaner::scanner::{measure_dir_tree_with_alloc_fast, scan_path_stats_with_samples};
use crate::types::{
    classify_category_safety_tier, AdvisoryHogKind, AdvisorySpaceHog, CategoryCleanReport,
    CategoryCleanStatus, CategoryItemDetail, CategoryItemInspection, CleanCategory,
    CleanCategoryDetails, CleanExecutionResult, CleanFileSample, CleanGroup, CleanPhase,
    CleanRunProgress, CleanSafetyTier, CleanScanProgress, CleanScanReport, CleanTargetDetail,
    CleanerError, DeepAnalysisSnapshot, DetailedCleanResult, DiskSpaceAccounting,
    OneClickCleanResult, OneClickOptions, SkippedItemDetail, SkippedItemReason, VolumeSpaceChange,
};

const TOP_ITEMS_PER_CATEGORY: usize = 25;
const MAX_SKIPPED_DETAILS_PER_CATEGORY: usize = 50;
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
    /// Direct non-reparse files already verified and sized during discovery (avoids redundant
    /// per-file ancestor checks and `GetFileAttributesExW` syscalls during scan).
    pre_sized_files: HashMap<PathBuf, u64>,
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
        .flat_map(|root| {
            let t = root.join("TempState");
            let c = root.join(r"AC\INetCache");
            let mut out = Vec::with_capacity(2);
            if is_plain_dir_under_verified_base(&root, &t) {
                out.push(t);
            }
            if is_plain_dir_under_verified_base(&root, &c) {
                out.push(c);
            }
            out
        })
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
// Also returns pre-verified direct file sizes so scanning thousands of Temp files needs 0 extra syscalls.
fn partition_temp(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>, HashMap<PathBuf, u64>) {
    if !is_plain_dir(root) {
        return Default::default();
    }
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let min_age_secs = TEMP_MIN_AGE.as_secs();
    let mut aged = Vec::new();
    let mut other = Vec::new();
    let mut file_sizes = HashMap::new();
    for entry in enumerate_dir_fast(root, None) {
        if entry.is_reparse
            || entry.name.eq_ignore_ascii_case("WinGet")
            || entry.name.eq_ignore_ascii_case("SquirrelTemp")
        {
            continue;
        }
        let is_aged_tmp = is_old_temp_fast_entry(&entry, now_unix, min_age_secs);
        let is_file = !entry.is_dir;
        let size = entry.size_bytes;
        let path = root.join(entry.name);
        if is_file {
            file_sizes.insert(path.clone(), size);
        }
        if is_aged_tmp {
            aged.push(path);
        } else {
            other.push(path);
        }
    }
    (aged, other, file_sizes)
}

fn is_old_temp_fast_entry(entry: &FastDirEntry, now_unix: u64, min_age_secs: u64) -> bool {
    if entry.is_dir || entry.is_reparse {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ATTRIBUTE_SYSTEM,
        };
        let blocked = FILE_ATTRIBUTE_OFFLINE.0
            | FILE_ATTRIBUTE_READONLY.0
            | FILE_ATTRIBUTE_REPARSE_POINT.0
            | FILE_ATTRIBUTE_SYSTEM.0;
        if (entry.attrs & blocked) != 0 {
            return false;
        }
    }
    entry.modified_unix > 0
        && now_unix.saturating_sub(entry.modified_unix) >= min_age_secs
        && Path::new(&entry.name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("tmp"))
}

/// Builds the full list of CCleaner+ Drive C: cleanup category definitions dynamically,
/// parallelizing independent discovery branches (system, browser/app, developer, deep/AI/Scoop).
#[cfg(test)]
fn discover_category_specs() -> Vec<CategorySpec> {
    discover_category_specs_cancellable(None)
}

fn discover_category_specs_cancellable(cancel: Option<&AtomicBool>) -> Vec<CategorySpec> {
    let sys_root = system_root();
    let prog_data = program_data();
    let local_app_data = env_path("LOCALAPPDATA");
    let app_data = env_path("APPDATA");
    let user_profile = env_path("USERPROFILE");
    let program_files_x86 = env_path("ProgramFiles(x86)");
    let program_files = env_path("ProgramFiles");

    // An arbitrary TEMP/TMP override can point at personal folders.
    let user_temp = local_app_data
        .as_ref()
        .map_or_else(std::env::temp_dir, |local| local.join("Temp"));

    // Run independent discovery workloads concurrently across Rayon workers.
    let ((aged_and_other, browser_app_store), (dev_and_msi, deep_ai_scoop)) = rayon::join(
        || {
            rayon::join(
                || {
                    if local_app_data.is_some()
                        && !cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                    {
                        partition_temp(&user_temp)
                    } else {
                        Default::default()
                    }
                },
                || {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return (
                            super::cache_catalog::CachePaths::default(),
                            super::cache_catalog::CachePaths::default(),
                            Vec::new(),
                        );
                    }
                    let browser = browser_paths(local_app_data.as_deref());
                    let mut app = desktop_paths(local_app_data.as_deref(), app_data.as_deref());
                    if let Some(pf86) = &program_files_x86 {
                        for leaf in [r"Steam\appcache\httpcache", r"Steam\config\htmlcache"] {
                            let path = pf86.join(leaf);
                            if is_plain_dir(&path) {
                                app.rebuildable.push(path);
                            }
                        }
                    }
                    let store_paths = discover_store_temp_states(local_app_data.as_deref());
                    (browser, app, store_paths)
                },
            )
        },
        || {
            rayon::join(
                || {
                    let developer = super::developer::discover(
                        local_app_data.as_deref(),
                        app_data.as_deref(),
                        user_profile.as_deref(),
                        cancel,
                    );
                    let old_msi = if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        Vec::new()
                    } else {
                        local_app_data.as_ref().map_or_else(Vec::new, |local| {
                            [r"Temp\WinGet", r"Microsoft\WinGet\Temp", "SquirrelTemp"]
                                .iter()
                                .flat_map(|leaf| {
                                    let root = local.join(leaf);
                                    let level1: Vec<PathBuf> = child_directories(&root).collect();
                                    let level2: Vec<PathBuf> = level1
                                        .iter()
                                        .flat_map(|path| child_directories(path))
                                        .collect();
                                    std::iter::once(root)
                                        .chain(level1)
                                        .chain(level2)
                                        .take(500)
                                        .flat_map(|folder| {
                                            super::developer::old_matching_files(
                                                &folder, "msi", 30, false,
                                            )
                                        })
                                })
                                .collect()
                        })
                    };
                    (developer, old_msi)
                },
                || {
                    let deep = super::deep_catalog::discover(
                        local_app_data.as_deref(),
                        app_data.as_deref(),
                        user_profile.as_deref(),
                        Some(prog_data.as_path()),
                        program_files_x86.as_deref(),
                        cancel,
                    );
                    let ai = if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        super::cache_catalog::CachePaths::default()
                    } else {
                        super::cache_catalog::ai_paths(
                            local_app_data.as_deref(),
                            app_data.as_deref(),
                        )
                    };
                    let scoop_ai = if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        [Vec::new(), Vec::new()]
                    } else {
                        super::cache_catalog::old_scoop_ai_versions()
                    };
                    (deep, ai, scoop_ai)
                },
            )
        },
    );

    let (aged_temp, other_temp, temp_file_sizes) = aged_and_other;
    let (browser, app, store_paths) = browser_app_store;
    let (developer, old_msi) = dev_and_msi;
    let (deep_categories, ai, scoop_ai) = deep_ai_scoop;

    let mut aged_pre_sized = HashMap::new();
    let mut other_pre_sized = HashMap::new();
    for p in &aged_temp {
        if let Some(&sz) = temp_file_sizes.get(p) {
            aged_pre_sized.insert(p.clone(), sz);
        }
    }
    for p in &other_temp {
        if let Some(&sz) = temp_file_sizes.get(p) {
            other_pre_sized.insert(p.clone(), sz);
        }
    }

    let win_temp = sys_root.join("Temp");
    let wu_download = sys_root.join(r"SoftwareDistribution\Download");

    // 5. Thumbnail & Icon Cache (`thumbcache_*.db`, `iconcache_*.db` only!)
    let explorer_cache_dir = local_app_data
        .as_ref()
        .map(|p| p.join(r"Microsoft\Windows\Explorer"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Users"));
    let mut thumb_paths = Vec::new();
    let mut thumb_pre_sized = HashMap::new();
    if local_app_data.is_some() && is_plain_dir(&explorer_cache_dir) {
        for (p, sz) in find_matching_files(&explorer_cache_dir, "thumbcache_*.db") {
            thumb_pre_sized.insert(p.clone(), sz);
            thumb_paths.push(p);
        }
        for (p, sz) in find_matching_files(&explorer_cache_dir, "iconcache_*.db") {
            thumb_pre_sized.insert(p.clone(), sz);
            thumb_paths.push(p);
        }
    }
    let thumb_paths = dedup_paths(thumb_paths);

    // 6. Crash Dumps & Windows Error Reports (incl. LiveKernelReports & MEMORY.DMP)
    let mut wer_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        if is_plain_dir(lad) {
            for rel in [
                "CrashDumps",
                r"Microsoft\Windows\WER\ReportQueue",
                r"Microsoft\Windows\WER\ReportArchive",
                r"Microsoft\Windows\WER\Temp",
            ] {
                let p = lad.join(rel);
                if is_plain_dir_under_verified_base(lad, &p) {
                    wer_paths.push(p);
                }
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
        if is_plain_dir(&p) {
            wer_paths.push(p);
        }
    }
    let mem_dump = sys_root.join("MEMORY.DMP");
    if is_plain_path(&mem_dump) && mem_dump.is_file() {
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
    let mut log_pre_sized = HashMap::new();
    for p in [
        cbs_logs.clone(),
        sys_root.join(r"Logs\DISM"),
        sys_root.join(r"Logs\WindowsUpdate"),
        sys_root.join("Panther"),
        sys_root.join(r"Logs\MoSetup"),
        sys_root.join("Debug"),
    ] {
        if is_plain_dir(&p) {
            for (path, sz) in find_matching_files(&p, "*.log") {
                log_pre_sized.insert(path.clone(), sz);
                log_paths.push(path);
            }
        }
    }
    if is_plain_dir(&cbs_logs) {
        for (path, sz) in find_matching_files(&cbs_logs, "CbsPersist*.cab") {
            log_pre_sized.insert(path.clone(), sz);
            log_paths.push(path);
        }
    }
    let log_paths = dedup_nested_paths(log_paths);
    let logs_open = first_existing_or(&log_paths, cbs_logs);

    // 7b. Windows Internet & WebView Cache (INetCache)
    let mut inet_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        if is_plain_dir(lad) {
            for rel in [
                r"Microsoft\Windows\INetCache",
                r"Microsoft\Windows\Temporary Internet Files",
            ] {
                let p = lad.join(rel);
                if is_plain_dir_under_verified_base(lad, &p) {
                    inet_paths.push(p);
                }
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
        if is_plain_dir(lad) {
            for rel in ["D3DSCache", r"Microsoft\DirectX Shader Cache"] {
                let p = lad.join(rel);
                if is_plain_dir_under_verified_base(lad, &p) {
                    d3ds_paths.push(p);
                }
            }
        }
    }
    let d3ds_paths = dedup_nested_paths(d3ds_paths);

    // 9. Windows Prefetch (Advanced)
    let prefetch_dir = sys_root.join("Prefetch");
    let prefetch_paths = if is_plain_dir(&prefetch_dir) {
        vec![prefetch_dir.clone()]
    } else {
        Vec::new()
    };

    let cache_open = app_data
        .as_ref()
        .or(local_app_data.as_ref())
        .unwrap_or(&sys_root);
    let store_open = local_app_data
        .as_ref()
        .map_or_else(|| sys_root.clone(), |local| local.join("Packages"));

    let nvidia_downloader = prog_data.join(r"NVIDIA Corporation\Downloader");
    let mut nvidia_installers = vec![nvidia_downloader.clone()];
    if let Some(root) = sys_root.ancestors().last() {
        nvidia_installers.push(root.join(r"NVIDIA\DisplayDriver"));
    }
    // Installer2 keeps extracted driver packages; only its contents are removed.
    if let Some(pf) = &program_files {
        let installer2 = pf.join(r"NVIDIA Corporation\Installer2");
        if is_plain_dir(&installer2) {
            nvidia_installers.push(installer2);
        }
    }

    // 12. GPU Driver Shader Caches (NVIDIA, AMD, Intel)
    let mut gpu_paths = Vec::new();
    if let Some(lad) = &local_app_data {
        if is_plain_dir(lad) {
            for rel in [
                r"NVIDIA\DXCache",
                r"NVIDIA\GLCache",
                r"NVIDIA Corporation\NV_Cache",
                r"AMD\DxCache",
                r"AMD\DxcCache",
                r"AMD\GLCache",
                r"Intel\ShaderCache",
                r"Intel\DXCache",
                r"NVIDIA\OptixCache",
                r"NVIDIA\VkCache",
                r"AMD\VkCache",
            ] {
                let p = lad.join(rel);
                if is_plain_dir_under_verified_base(lad, &p) {
                    gpu_paths.push(p);
                }
            }
        }
    }
    if let Some(profile) = &user_profile {
        if is_plain_dir(profile) {
            for rel in [
                r"AppData\LocalLow\NVIDIA\DXCache",
                r"AppData\LocalLow\NVIDIA\GLCache",
                r"AppData\LocalLow\Intel\ShaderCache",
            ] {
                let p = profile.join(rel);
                if is_plain_dir_under_verified_base(profile, &p) {
                    gpu_paths.push(p);
                }
            }
            for driver in child_directories(&profile.join(r"AppData\LocalLow\NVIDIA\PerDriverVersion"))
            {
                gpu_paths.extend(
                    ["DXCache", "GLCache"]
                        .iter()
                        .map(|leaf| driver.join(leaf))
                        .filter(|path| is_plain_dir_under_verified_base(&driver, path)),
                );
            }
        }
    }
    let prog_nv = prog_data.join(r"NVIDIA Corporation\NV_Cache");
    if is_plain_dir(&prog_nv) {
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

    // 14. Extracted Driver & App Update Installers (C:\AMD, EdgeUpdate, Google Update, WinGet)
    let mut installer_paths = Vec::new();
    if let Some(root) = sys_root.ancestors().last() {
        let amd_dir = root.join("AMD");
        if is_plain_dir(&amd_dir) {
            installer_paths.push(amd_dir);
        }
    }
    if let Some(lad) = &local_app_data {
        let path = lad.join(r"Microsoft\EdgeUpdate\Download");
        if is_plain_dir(&path) {
            installer_paths.push(path);
        }
    }
    if let Some(pf86) = &program_files_x86 {
        if is_plain_dir(pf86) {
            for rel in [r"Google\Update\Download", r"Microsoft\EdgeUpdate\Download"] {
                let p = pf86.join(rel);
                if is_plain_dir_under_verified_base(pf86, &p) {
                    installer_paths.push(p);
                }
            }
        }
    }
    if is_plain_dir(&prog_data) {
        for rel in [
            r"Microsoft\Diagnosis\ETLLogs",
            r"Microsoft\Search\Data\Temp",
        ] {
            let p = prog_data.join(rel);
            if is_plain_dir_under_verified_base(&prog_data, &p) {
                installer_paths.push(p);
            }
        }
    }
    let dl_prog = sys_root.join("Downloaded Program Files");
    if is_plain_dir(&dl_prog) {
        installer_paths.push(dl_prog);
    }
    let installer_paths = dedup_nested_paths(installer_paths);
    let installer_open = first_existing_or(&installer_paths, prog_data);

    let mut specs = vec![
        // --- Windows System ---
        CategorySpec {
            id: OLD_TEMP_ID,
            name: "Old temporary files",
            description: "Regular .tmp files directly in your local Temp folder, last modified at least 7 days ago. Their age and availability are checked again before removal.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(user_temp.clone()),
            paths: aged_temp,
            pre_sized_files: aged_pre_sized,
            is_advanced: false,
            is_recycle_bin: false,
            requires_admin_hint: false,
        },
        CategorySpec {
            id: "user-temp",
            name: "Other user temporary files",
            description: "The standard local Temporary Files folder, which can contain active downloads or app work in progress. Review before selecting.",
            group: CleanGroup::WindowsSystem,
            open_path: nearest_existing_path(user_temp),
            paths: other_temp,
            pre_sized_files: other_pre_sized,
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
            paths: if is_plain_dir(&win_temp) { vec![win_temp] } else { Vec::new() },
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: thumb_pre_sized,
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: log_pre_sized,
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
            is_advanced: true,
            is_recycle_bin: false,
            requires_admin_hint: false,
        });
    }
    for category in deep_categories {
        specs.push(CategorySpec {
            id: category.id,
            name: category.name,
            description: category.description,
            group: if matches!(
                category.id,
                "deep-android" | super::deep_catalog::VIRTUALIZATION_ID
            ) {
                CleanGroup::GpuDev
            } else {
                CleanGroup::BrowsersApps
            },
            open_path: first_existing_or(&category.paths, cache_open.clone()),
            paths: category.paths,
            pre_sized_files: HashMap::new(),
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
            pre_sized_files: HashMap::new(),
            is_advanced: id != "ai-runtime-cache",
            is_recycle_bin: false,
            requires_admin_hint: false,
        });
    }
    for (index, paths) in scoop_ai.into_iter().enumerate() {
        specs.push(CategorySpec {
            id: OLD_AI_SCOOP_IDS[index],
            name: if index == 0 { "Older Scoop AI App Versions" } else { "Older System-wide Scoop AI App Versions" },
            description: "Superseded numeric versions of supported Scoop AI tools with a verified current version.",
            group: CleanGroup::BrowsersApps,
            open_path: first_existing_or(&paths, cache_open.clone()),
            paths,
            pre_sized_files: HashMap::new(),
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
    use std::process::{Command, Stdio};

    let system = super::drives::windows_system_directory()?;
    let mut command = Command::new(system.join("cleanmgr.exe"));
    if let Some(root) = volume_root(&system) {
        command.arg("/d").arg(&root[..1]);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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

    // SAFETY: `info.cbSize` is initialized to `size_of::<SHQUERYRBINFO>()` and `PCWSTR::null()` queries all drives.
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
    // SAFETY: `PCWSTR::null()` targets all drives silently with no UI flags.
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

/// Builds a concise, human-readable label for a target path inside a cleanup category.
fn describe_target_label(path: &Path) -> String {
    let norm = normalize_display_path(path);
    let raw = norm.to_string_lossy();
    let lower = raw.to_ascii_lowercase();

    for marker in [
        r"\appdata\local\packages\",
        r"\appdata\local\",
        r"\appdata\roaming\",
        r"\appdata\locallow\",
        r"\programdata\",
        r"\program files (x86)\",
        r"\program files\",
        r"\windows\",
    ] {
        if let Some(pos) = lower.find(marker) {
            let tail = &raw[pos + marker.len()..];
            if !tail.is_empty() {
                let parts: Vec<&str> = tail
                    .split('\\')
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("user data"))
                    .collect();
                if !parts.is_empty() {
                    if parts.len() <= 3 {
                        return parts.join(" · ");
                    }
                    let drop_vendor = matches!(
                        parts[0].to_ascii_lowercase().as_str(),
                        "google"
                            | "microsoft"
                            | "bravesoftware"
                            | "mozilla"
                            | "opera software"
                            | "electronic arts"
                            | "blackmagic design"
                            | "nvidia corporation"
                    );
                    if drop_vendor {
                        return format!(
                            "{} · {} · {}",
                            parts[1],
                            parts[parts.len() - 2],
                            parts[parts.len() - 1]
                        );
                    }
                    return format!(
                        "{} · {} · {}",
                        parts[0],
                        parts[parts.len() - 2],
                        parts[parts.len() - 1]
                    );
                }
            }
        }
    }

    let parts: Vec<&str> = raw.split('\\').filter(|s| !s.is_empty()).collect();
    match parts.len() {
        0 => raw.into_owned(),
        1 => parts[0].to_owned(),
        2 => format!("{} · {}", parts[0], parts[1]),
        n => format!("{} · {}", parts[n - 2], parts[n - 1]),
    }
}

/// Explains why a `Moderate` or `Caution` category is separated from default One-Click Clean All.
fn category_risk_note(
    id: &str,
    tier: CleanSafetyTier,
    requires_admin_hint: bool,
    is_recycle_bin: bool,
) -> Option<String> {
    if is_recycle_bin {
        return Some("Permanently removes items from the Recycle Bin across all drives.".into());
    }
    if requires_admin_hint {
        return Some(
            "Requires Administrator privileges to clean protected Windows folders.".into(),
        );
    }
    match id {
        "user-temp" => Some("May contain active downloads or in-progress app files.".into()),
        "inet-cache" => Some("Can hold temporary browser or Office attachment copies.".into()),
        "browser-offline-cache" => {
            Some("Service worker caches may store offline web apps or saved media.".into())
        }
        "app-offline-cache" => {
            Some("Offline downloads (e.g. Spotify/Telegram) will need to be fetched again.".into())
        }
        "store-temp-state" => {
            Some("Store apps may use TempState for pending downloads or updates.".into())
        }
        "ai-scoop-versions" | "ai-global-scoop-versions" => {
            Some("Removes older installed Scoop package versions; rollback will be unavailable.".into())
        }
        _ if tier == CleanSafetyTier::Moderate => Some(
            "Safe to remove, but tools or IDEs may re-download packages or rebuild indexes on next run."
                .into(),
        ),
        _ => None,
    }
}

/// Longest-Processing-Time-First scheduling priority so heavy categories (`dev-pnpm`, `dev-cargo`,
/// `browser-cache`, `user-temp`) start on Rayon threads first and don't create tail stragglers.
fn scan_schedule_priority(id: &str) -> u8 {
    match id {
        "dev-pnpm" => 0,
        "dev-cargo" | "dev-caches" => 1,
        "browser-cache" | "browser-offline-cache" | "app-caches" | "app-offline-cache" => 2,
        "user-temp" | "nvidia-installers" | "dev-jetbrains" | "deep-android" | "deep-games" => 3,
        "dev-yarn" | "dev-bun" | "dev-pip" | "dev-go" | "dev-nuget" | "dev-vscode"
        | "dev-cursor" => 4,
        _ => 5,
    }
}

/// Checks whether `path` is a plain (non-reparse) local absolute path, caching verified parent
/// directories so scanning thousands of sibling files (e.g. `user-temp`) checks ancestors once.
fn is_plain_path_with_parent_cache(
    path: &Path,
    parent_cache: &mut HashMap<PathBuf, bool>,
) -> bool {
    if !is_local_absolute(path) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        let Some(leaf_attrs) = super::cache_catalog::windows_file_attrs(path) else {
            return false;
        };
        if (leaf_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return false;
        }
        let Some(parent) = path.parent() else {
            return true;
        };
        if !parent.has_root() {
            return true;
        }
        if let Some(&ok) = parent_cache.get(parent) {
            return ok;
        }
        let ok = is_plain_dir(parent);
        parent_cache.insert(parent.to_path_buf(), ok);
        ok
    }
    #[cfg(not(windows))]
    {
        let _ = parent_cache;
        is_plain_path(path)
    }
}

/// Discovers and scans all Windows cleanup categories in parallel, returning a rich
/// [`CleanScanReport`] with per-target breakdowns, safety tiers, tier totals, and live
/// [`CleanScanProgress`] callbacks.
pub fn scan_clean_report(
    cancel: Option<&AtomicBool>,
    on_progress: impl Fn(CleanScanProgress) + Sync,
) -> CleanScanReport {
    let started = Instant::now();
    let elevated = is_elevated();

    // Overlap the Delivery Optimization query with category discovery & filesystem scans from t=0.
    let (mut results, delivery_result) = std::thread::scope(|scope| {
        let delivery_handle = scope.spawn(|| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                Err(CleanerError::Cancelled)
            } else {
                super::delivery::delivery_cache(false, cancel)
            }
        });

        let specs = discover_category_specs_cancellable(cancel);
        let total_categories = specs.len();

        let completed = AtomicUsize::new(0);
        let bytes_found = AtomicU64::new(0);
        let files_found = AtomicU64::new(0);

        on_progress(CleanScanProgress {
            completed_categories: 0,
            total_categories,
            current_category: "Discovering cleanup locations...".into(),
            bytes_found: 0,
            files_found: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });

        let mut indexed_specs: Vec<(usize, CategorySpec)> =
            specs.into_iter().enumerate().collect();
        let mut delivery_spec: Option<(usize, CategorySpec)> = None;
        if let Some(pos) = indexed_specs
            .iter()
            .position(|(_, spec)| spec.id == DELIVERY_ID)
        {
            delivery_spec = Some(indexed_specs.remove(pos));
        }

        // Schedule heaviest filesystem categories first (LPT) to minimize parallel tail latency.
        indexed_specs.sort_by_key(|(idx, spec)| (scan_schedule_priority(spec.id), *idx));

        let mut scanned: Vec<(usize, CleanCategory, CleanCategoryDetails)> = indexed_specs
            .into_par_iter()
            .map(|(orig_idx, mut spec)| {
                let cat_started = Instant::now();
                let mut parent_cache = HashMap::<PathBuf, bool>::new();
                spec.paths.retain(|path| {
                    !is_protected_root(path)
                        && (spec.pre_sized_files.contains_key(path)
                            || is_plain_path_with_parent_cache(path, &mut parent_cache))
                });
                spec.paths = dedup_nested_paths(spec.paths);

                let safety_tier = classify_category_safety_tier(
                    spec.id,
                    spec.is_advanced,
                    spec.requires_admin_hint,
                    spec.is_recycle_bin,
                );
                let mut volume_bytes = Vec::new();
                let mut scan_note = None;
                let mut target_details = Vec::new();

                let (size_bytes, file_count, top_items) =
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        (0, 0, Vec::new())
                    } else if spec.is_recycle_bin {
                        let (b, c) = query_recycle_bin().unwrap_or_else(|error| {
                            scan_note = Some(error.to_string());
                            (0, 0)
                        });
                        let samples = if b > 0 || c > 0 {
                            target_details.push(CleanTargetDetail {
                                label: format!("Windows Recycle Bin ({c} items)"),
                                path: PathBuf::from("shell:RecycleBinFolder"),
                                size_bytes: b,
                                file_count: c,
                                is_dir: true,
                                note: None,
                            });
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
                        // Shared atomic top-N threshold per category skips decoding/allocating
                        // filenames for small files once TOP_ITEMS_PER_CATEGORY larger files exist.
                        let min_top_size = AtomicU64::new(0);
                        let per_target: Vec<(
                            Option<String>,
                            CleanTargetDetail,
                            Vec<CleanFileSample>,
                            bool,
                        )> = if spec.paths.len() > 1 {
                            spec.paths
                                .par_iter()
                                .map(|path| {
                                    scan_single_target_detail(
                                        path,
                                        spec.pre_sized_files.get(path).copied(),
                                        &min_top_size,
                                        cancel,
                                    )
                                })
                                .collect()
                        } else {
                            spec.paths
                                .iter()
                                .map(|path| {
                                    scan_single_target_detail(
                                        path,
                                        spec.pre_sized_files.get(path).copied(),
                                        &min_top_size,
                                        cancel,
                                    )
                                })
                                .collect()
                        };

                        let mut by_volume = BTreeMap::<String, u64>::new();
                        let mut total_bytes = 0u64;
                        let mut total_files = 0u64;
                        let mut merged_samples = Vec::new();
                        let mut any_access_denied = false;

                        for (vol, detail, samples, access_denied) in per_target {
                            any_access_denied |= access_denied;
                            total_bytes = total_bytes.saturating_add(detail.size_bytes);
                            total_files = total_files.saturating_add(detail.file_count);
                            if let Some(root) = vol.filter(|_| detail.size_bytes > 0) {
                                let entry = by_volume.entry(root).or_default();
                                *entry = entry.saturating_add(detail.size_bytes);
                            }
                            merged_samples =
                                merge_top_samples(merged_samples, samples, TOP_ITEMS_PER_CATEGORY);
                            target_details.push(detail);
                        }

                        if spec.requires_admin_hint
                            && !elevated
                            && total_bytes == 0
                            && total_files == 0
                            && any_access_denied
                        {
                            scan_note =
                                Some("Requires Administrator privileges to inspect.".into());
                        }

                        target_details.sort_by(|a, b| {
                            b.size_bytes
                                .cmp(&a.size_bytes)
                                .then_with(|| b.file_count.cmp(&a.file_count))
                                .then_with(|| cmp_ascii_ignore_case(&a.label, &b.label))
                        });
                        volume_bytes.extend(by_volume);
                        (total_bytes, total_files, merged_samples)
                    };

                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                let total_b = bytes_found.fetch_add(size_bytes, Ordering::Relaxed) + size_bytes;
                let total_f = files_found.fetch_add(file_count, Ordering::Relaxed) + file_count;
                on_progress(CleanScanProgress {
                    completed_categories: done,
                    total_categories,
                    current_category: spec.name.to_string(),
                    bytes_found: total_b,
                    files_found: total_f,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });

                let recommended_one_click = safety_tier.is_one_click_default()
                    && scan_note.is_none()
                    && (size_bytes > 0 || file_count > 0);
                let risk_note = category_risk_note(
                    spec.id,
                    safety_tier,
                    spec.requires_admin_hint,
                    spec.is_recycle_bin,
                );
                let details = CleanCategoryDetails {
                    category_id: spec.id.to_string(),
                    safety_tier,
                    targets: target_details,
                    scan_duration_ms: cat_started.elapsed().as_millis() as u64,
                    recommended_one_click,
                    risk_note,
                };

                let category = CleanCategory {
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
                };
                (orig_idx, category, details)
            })
            .collect();

        // Collect the Delivery Optimization background result that started at t=0.
        let delivery_res = delivery_handle.join().unwrap_or_else(|_| {
            Err(CleanerError::Io(
                "Delivery Optimization query interrupted.".into(),
            ))
        });

        if let Some((orig_idx, spec)) = delivery_spec {
            let safety_tier = classify_category_safety_tier(
                spec.id,
                spec.is_advanced,
                spec.requires_admin_hint,
                spec.is_recycle_bin,
            );
            let mut scan_note = None;
            let mut target_details = Vec::new();
            let (size_bytes, file_count) = match &delivery_res {
                Ok(report) => {
                    if report.bytes > 0 || report.files > 0 {
                        target_details.push(CleanTargetDetail {
                            label: "Windows Delivery Optimization Cache".into(),
                            path: PathBuf::from("DeliveryOptimization"),
                            size_bytes: report.bytes,
                            file_count: report.files,
                            is_dir: true,
                            note: None,
                        });
                    }
                    (report.bytes, report.files)
                }
                Err(CleanerError::Cancelled) => (0, 0),
                Err(error) => {
                    scan_note = Some(error.to_string());
                    (0, 0)
                }
            };

            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            let total_b = bytes_found.fetch_add(size_bytes, Ordering::Relaxed) + size_bytes;
            let total_f = files_found.fetch_add(file_count, Ordering::Relaxed) + file_count;
            on_progress(CleanScanProgress {
                completed_categories: done,
                total_categories,
                current_category: spec.name.to_string(),
                bytes_found: total_b,
                files_found: total_f,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });

            let recommended_one_click = safety_tier.is_one_click_default()
                && scan_note.is_none()
                && (size_bytes > 0 || file_count > 0);
            let risk_note = category_risk_note(
                spec.id,
                safety_tier,
                spec.requires_admin_hint,
                spec.is_recycle_bin,
            );
            let details = CleanCategoryDetails {
                category_id: spec.id.to_string(),
                safety_tier,
                targets: target_details,
                scan_duration_ms: started.elapsed().as_millis() as u64,
                recommended_one_click,
                risk_note,
            };
            let category = CleanCategory {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                description: spec.description.to_string(),
                group: spec.group,
                open_path: spec.open_path,
                paths: spec.paths,
                size_bytes,
                file_count,
                volume_bytes: Vec::new(),
                scan_note,
                top_items: Vec::new(),
                is_advanced: spec.is_advanced,
                is_recycle_bin: spec.is_recycle_bin,
                requires_admin_hint: spec.requires_admin_hint,
            };
            scanned.push((orig_idx, category, details));
        }

        (scanned, delivery_res)
    });
    let _ = delivery_result;

    // Restore original deterministic category order.
    results.sort_by_key(|(orig_idx, _, _)| *orig_idx);

    let mut categories = Vec::with_capacity(results.len());
    let mut details = HashMap::with_capacity(results.len());
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    let mut safe_bytes = 0u64;
    let mut safe_files = 0u64;
    let mut moderate_bytes = 0u64;
    let mut moderate_files = 0u64;
    let mut caution_bytes = 0u64;
    let mut caution_files = 0u64;

    for (_, cat, det) in results {
        total_bytes = total_bytes.saturating_add(cat.size_bytes);
        total_files = total_files.saturating_add(cat.file_count);
        match det.safety_tier {
            CleanSafetyTier::Safe => {
                safe_bytes = safe_bytes.saturating_add(cat.size_bytes);
                safe_files = safe_files.saturating_add(cat.file_count);
            }
            CleanSafetyTier::Moderate => {
                moderate_bytes = moderate_bytes.saturating_add(cat.size_bytes);
                moderate_files = moderate_files.saturating_add(cat.file_count);
            }
            CleanSafetyTier::Caution => {
                caution_bytes = caution_bytes.saturating_add(cat.size_bytes);
                caution_files = caution_files.saturating_add(cat.file_count);
            }
        }
        details.insert(cat.id.clone(), det);
        categories.push(cat);
    }

    let one_click_ids = recommended_one_click_ids(&categories, false, false, elevated);

    CleanScanReport {
        categories,
        details,
        duration_ms: started.elapsed().as_millis() as u64,
        total_bytes,
        total_files,
        safe_bytes,
        safe_files,
        moderate_bytes,
        moderate_files,
        caution_bytes,
        caution_files,
        one_click_ids,
        cancelled: cancel.is_some_and(|c| c.load(Ordering::Relaxed)),
    }
}

fn scan_single_target_detail(
    path: &Path,
    pre_sized_file: Option<u64>,
    min_top_size: &AtomicU64,
    cancel: Option<&AtomicBool>,
) -> (Option<String>, CleanTargetDetail, Vec<CleanFileSample>, bool) {
    if let Some(bytes) = pre_sized_file {
        let norm = normalize_display_path(path);
        let mut samples = Vec::new();
        if bytes > 0 && bytes >= min_top_size.load(Ordering::Relaxed) {
            let name = norm
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| norm.to_string_lossy().into_owned());
            samples.push(CleanFileSample {
                name,
                path: norm.clone(),
                size_bytes: bytes,
                is_dir: false,
            });
        }
        let detail = CleanTargetDetail {
            label: describe_target_label(&norm),
            path: norm,
            size_bytes: bytes,
            file_count: 1,
            is_dir: false,
            note: None,
        };
        return (volume_root(path), detail, samples, false);
    }

    let scan = fast_scan::scan_target_fast(path, TOP_ITEMS_PER_CATEGORY, min_top_size, cancel);
    let note = scan
        .access_denied
        .then(|| "Access denied (Administrator required)".to_owned());
    let detail = CleanTargetDetail {
        label: describe_target_label(path),
        path: normalize_display_path(path),
        size_bytes: scan.bytes,
        file_count: scan.files,
        is_dir: scan.is_dir,
        note,
    };
    (volume_root(path), detail, scan.samples, scan.access_denied)
}

/// Discovers and scans all Windows cleanup categories in parallel using native Win32 enumeration,
/// collecting the top 25 largest files per category for CCleaner-style inline inspection.
pub fn scan_clean_categories(cancel: Option<&AtomicBool>) -> Vec<CleanCategory> {
    scan_clean_report(cancel, |_| {}).categories
}

/// Returns the ordered list of category IDs recommended for **One-Click Clean All**.
///
/// - Always includes non-empty [`CleanSafetyTier::Safe`] categories (automatically regenerated
///   caches and aged `.tmp` files).
/// - Includes [`CleanSafetyTier::Moderate`] (developer/IDE/media caches) only when `include_moderate`
///   is `true`.
/// - Includes the Windows Recycle Bin only when `include_recycle_bin` is `true`.
/// - Never includes other [`CleanSafetyTier::Caution`] items (active temp, offline content,
///   servicing logs, superseded Scoop versions) or admin-only categories when `!elevated`.
pub fn recommended_one_click_ids(
    categories: &[CleanCategory],
    include_moderate: bool,
    include_recycle_bin: bool,
    elevated: bool,
) -> Vec<String> {
    let mut picked: Vec<(&String, u64)> = categories
        .iter()
        .filter(|cat| cat.scan_note.is_none() && (cat.size_bytes > 0 || cat.file_count > 0))
        .filter(|cat| !cat.requires_admin_hint || elevated)
        .filter(|cat| match cat.safety_tier() {
            CleanSafetyTier::Safe => true,
            CleanSafetyTier::Moderate => include_moderate,
            CleanSafetyTier::Caution => cat.is_recycle_bin && include_recycle_bin,
        })
        .map(|cat| (&cat.id, cat.size_bytes))
        .collect();

    picked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    picked.into_iter().map(|(id, _)| id.clone()).collect()
}

/// Runs the safe **One-Click Clean All** workflow:
/// 1. Scans categories (unless `options.existing_categories` was provided).
/// 2. Selects only recommended safe categories via [`recommended_one_click_ids`].
/// 3. Cleans them in parallel with live [`CleanRunProgress`] updates, cancellation support,
///    and a full [`DetailedCleanResult`] per-category report.
pub fn run_one_click_clean(
    options: OneClickOptions,
    cancel: Option<&AtomicBool>,
    on_progress: impl Fn(CleanRunProgress) + Sync,
) -> OneClickCleanResult {
    let started = Instant::now();
    let (scan_report, categories, scan_duration_ms) = match options.existing_categories {
        Some(existing) => (None, existing, 0),
        None => {
            let report = scan_clean_report(cancel, |sp| {
                on_progress(CleanRunProgress {
                    phase: CleanPhase::Scanning,
                    completed_categories: sp.completed_categories,
                    total_categories: sp.total_categories,
                    current_category_id: String::new(),
                    current_category_name: sp.current_category,
                    freed_bytes_so_far: sp.bytes_found,
                    deleted_files_so_far: sp.files_found,
                    skipped_files_so_far: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            });
            let ms = report.duration_ms;
            let cats = report.categories.clone();
            (Some(report), cats, ms)
        }
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        on_progress(CleanRunProgress {
            phase: CleanPhase::Finished,
            elapsed_ms,
            ..Default::default()
        });
        return OneClickCleanResult {
            scan_duration_ms,
            scan_report,
            selected_ids: Vec::new(),
            execution: DetailedCleanResult {
                summary: CleanExecutionResult {
                    duration_ms: elapsed_ms,
                    notes: vec!["One-Click Clean All was cancelled during scan.".into()],
                    ..Default::default()
                },
                dry_run: options.dry_run,
                cancelled: true,
                ..Default::default()
            },
        };
    }

    let selected_ids = recommended_one_click_ids(
        &categories,
        options.include_moderate,
        options.include_recycle_bin,
        is_elevated(),
    );

    if selected_ids.is_empty() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        on_progress(CleanRunProgress {
            phase: CleanPhase::Finished,
            elapsed_ms,
            ..Default::default()
        });
        return OneClickCleanResult {
            scan_duration_ms,
            scan_report,
            selected_ids,
            execution: DetailedCleanResult {
                summary: CleanExecutionResult {
                    duration_ms: elapsed_ms,
                    notes: vec!["System is already clean — no recommended caches found.".into()],
                    ..Default::default()
                },
                dry_run: options.dry_run,
                cancelled: false,
                ..Default::default()
            },
        };
    }

    let execution = clean_categories_detailed(
        &categories,
        &selected_ids,
        options.dry_run,
        cancel,
        |mut cp| {
            cp.elapsed_ms = started.elapsed().as_millis() as u64;
            on_progress(cp);
        },
    );

    on_progress(CleanRunProgress {
        phase: CleanPhase::Finished,
        completed_categories: execution.total_categories_attempted,
        total_categories: execution.total_categories_attempted,
        current_category_id: String::new(),
        current_category_name: "Complete".into(),
        freed_bytes_so_far: execution.summary.freed_bytes,
        deleted_files_so_far: execution.summary.deleted_files,
        skipped_files_so_far: execution.summary.skipped_files,
        elapsed_ms: started.elapsed().as_millis() as u64,
    });

    OneClickCleanResult {
        scan_duration_ms,
        scan_report,
        selected_ids,
        execution,
    }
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

    static ENV_PROTECTED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let env_roots = ENV_PROTECTED.get_or_init(|| {
        let mut roots: Vec<String> = [
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "PROGRAMDATA",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "SystemRoot",
        ]
        .into_iter()
        .filter_map(env_path)
        .map(|env_p| {
            env_p
                .to_string_lossy()
                .trim_end_matches('\\')
                .to_ascii_lowercase()
        })
        .collect();
        if let Some(sys_root) = env_path("SystemRoot") {
            for sub in ["System32", "SysWOW64"] {
                roots.push(
                    sys_root
                        .join(sub)
                        .to_string_lossy()
                        .trim_end_matches('\\')
                        .to_ascii_lowercase(),
                );
            }
        }
        if let Some(users_dir) = env_path("USERPROFILE")
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| p.parent().is_some())
        {
            roots.push(
                users_dir
                    .to_string_lossy()
                    .trim_end_matches('\\')
                    .to_ascii_lowercase(),
            );
        }
        roots
    });
    env_roots.iter().any(|root| root == &lower)
}

#[derive(Default)]
struct CleanStats {
    freed_bytes: u64,
    deleted_files: u64,
    deleted_dirs: u64,
    skipped_files: u64,
    skipped_items: Vec<SkippedItemDetail>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    fn skipped(path: &Path, reason: SkippedItemReason, detail: impl Into<String>) -> Self {
        Self {
            skipped_files: 1,
            skipped_items: vec![SkippedItemDetail {
                path: normalize_display_path(path),
                reason,
                detail: detail.into(),
            }],
            ..Self::default()
        }
    }

    fn merge(&mut self, other: CleanStats) {
        self.freed_bytes = self.freed_bytes.saturating_add(other.freed_bytes);
        self.deleted_files = self.deleted_files.saturating_add(other.deleted_files);
        self.deleted_dirs = self.deleted_dirs.saturating_add(other.deleted_dirs);
        self.skipped_files = self.skipped_files.saturating_add(other.skipped_files);
        if self.skipped_items.len() < MAX_SKIPPED_DETAILS_PER_CATEGORY {
            let remaining = MAX_SKIPPED_DETAILS_PER_CATEGORY - self.skipped_items.len();
            self.skipped_items
                .extend(other.skipped_items.into_iter().take(remaining));
        }
    }
}

/// Deduplicates target entries across selected categories case-insensitively while preserving each
/// target's owning category index and [`TargetRule`] (fixing case-mismatch rule drops and
/// preventing parallel double-deletion of nested paths).
struct AssignedTarget {
    category_idx: usize,
    path: PathBuf,
    rule: TargetRule,
}

fn deduplicate_assigned_targets(entries: Vec<AssignedTarget>) -> Vec<AssignedTarget> {
    let make_key = |path: &Path| {
        normalize_display_path(path)
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };

    // Keep first occurrence per exact case-insensitive path, preferring more restrictive rules
    // if the exact same path appears twice across categories.
    let mut exact: Vec<(String, AssignedTarget)> = Vec::with_capacity(entries.len());
    let mut index_by_key: HashMap<String, usize> = HashMap::with_capacity(entries.len());
    for item in entries {
        let key = make_key(&item.path);
        if let Some(&existing_idx) = index_by_key.get(&key) {
            if exact[existing_idx].1.rule == TargetRule::Any && item.rule != TargetRule::Any {
                exact[existing_idx].1.rule = item.rule;
            }
        } else {
            index_by_key.insert(key.clone(), exact.len());
            exact.push((key, item));
        }
    }

    // Only drop a descendant if an ancestor with TargetRule::Any (full directory clean) is present.
    let dir_any_keys: HashSet<&str> = exact
        .iter()
        .filter(|(_, item)| item.rule == TargetRule::Any)
        .map(|(key, _)| key.as_str())
        .collect();

    exact
        .iter()
        .filter(|(key, _)| {
            !key.rmatch_indices('\\')
                .any(|(end, _)| dir_any_keys.contains(&key[..end]))
        })
        .map(|(_, item)| AssignedTarget {
            category_idx: item.category_idx,
            path: item.path.clone(),
            rule: item.rule,
        })
        .collect()
}

/// Executes cleanup (or dry-run preview) across the selected categories in parallel with live
/// [`CleanRunProgress`] callbacks and rich per-category + per-skipped-item reporting.
///
/// Never follows symlinks/reparse points, keeps root target directories intact,
/// and gracefully skips locked/in-use/permission-denied files with detailed reasons.
pub fn clean_categories_detailed(
    categories: &[CleanCategory],
    selected_ids: &[String],
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    on_progress: impl Fn(CleanRunProgress) + Sync,
) -> DetailedCleanResult {
    let started = Instant::now();
    let selected_set: HashSet<String> = selected_ids
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut notes = Vec::new();
    let allow_system_cleanup = dry_run || is_elevated();

    let mut admin_skipped_reports = Vec::new();
    let mut chosen: Vec<&CleanCategory> = Vec::new();
    for cat in categories {
        if !selected_set.contains(&cat.id.to_ascii_lowercase()) {
            continue;
        }
        if cat.requires_admin_hint && !allow_system_cleanup {
            let note = format!("{} requires Administrator and was skipped.", cat.name);
            notes.push(note.clone());
            admin_skipped_reports.push(CategoryCleanReport {
                id: cat.id.clone(),
                name: cat.name.clone(),
                group: cat.group,
                safety_tier: cat.safety_tier(),
                freed_bytes: 0,
                deleted_files: 0,
                deleted_dirs: 0,
                skipped_files: 0,
                skipped_items: Vec::new(),
                duration_ms: 0,
                status: CategoryCleanStatus::SkippedRequiresAdmin,
                note: Some(note),
            });
            continue;
        }
        chosen.push(cat);
    }

    let total_attempted = chosen.len() + admin_skipped_reports.len();
    if chosen.is_empty() {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        return DetailedCleanResult {
            summary: CleanExecutionResult {
                duration_ms: elapsed_ms,
                notes,
                ..CleanExecutionResult::default()
            },
            categories: admin_skipped_reports,
            dry_run,
            cancelled: cancel.is_some_and(|c| c.load(Ordering::Relaxed)),
            total_categories_attempted: total_attempted,
            categories_cleaned: 0,
            categories_with_skips: 0,
        };
    }

    let system_before = (!dry_run)
        .then(system_volume)
        .flatten()
        .and_then(|root| drive_free_bytes(&root).map(|before| (root, before)));

    // Pre-assign deduplicated filesystem targets back to their owning category index so
    // nested paths never race AND every byte/file/skip is accurately attributed per category.
    let mut raw_targets = Vec::new();
    let mut needs_scoop_procs = false;
    for (idx, cat) in chosen.iter().enumerate() {
        if !cat.is_recycle_bin && cat.id != DELIVERY_ID {
            let rule = TargetRule::from_category(&cat.id);
            if rule == TargetRule::ScoopAiVersion {
                needs_scoop_procs = true;
            }
            for p in &cat.paths {
                raw_targets.push(AssignedTarget {
                    category_idx: idx,
                    path: p.clone(),
                    rule,
                });
            }
        }
    }
    let deduped = deduplicate_assigned_targets(raw_targets);
    let mut targets_by_cat: Vec<Vec<(PathBuf, TargetRule)>> = vec![Vec::new(); chosen.len()];
    for item in deduped {
        targets_by_cat[item.category_idx].push((item.path, item.rule));
    }

    // Snapshot running process exe paths once if any Scoop AI version cleanup is requested.
    #[cfg(windows)]
    let running_exes: Option<Vec<String>> = needs_scoop_procs.then(snapshot_running_exe_paths);
    #[cfg(not(windows))]
    let running_exes: Option<Vec<String>> = {
        let _ = needs_scoop_procs;
        None
    };

    let completed = AtomicUsize::new(0);
    let freed_so_far = AtomicU64::new(0);
    let deleted_so_far = AtomicU64::new(0);
    let skipped_so_far = AtomicU64::new(0);
    let total_to_clean = chosen.len();

    on_progress(CleanRunProgress {
        phase: CleanPhase::Cleaning,
        completed_categories: 0,
        total_categories: total_to_clean,
        current_category_id: String::new(),
        current_category_name: "Starting cleanup...".into(),
        freed_bytes_so_far: 0,
        deleted_files_so_far: 0,
        skipped_files_so_far: 0,
        elapsed_ms: started.elapsed().as_millis() as u64,
    });

    let per_cat_work: Vec<(CategoryCleanReport, Vec<String>)> = chosen
        .par_iter()
        .zip(targets_by_cat.into_par_iter())
        .map(|(cat, targets)| {
            let cat_started = Instant::now();
            let mut cat_notes = Vec::new();
            let mut stats = CleanStats::default();
            let mut failed_reason: Option<String> = None;

            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                on_progress(CleanRunProgress {
                    phase: CleanPhase::Cleaning,
                    completed_categories: done,
                    total_categories: total_to_clean,
                    current_category_id: cat.id.clone(),
                    current_category_name: cat.name.clone(),
                    freed_bytes_so_far: freed_so_far.load(Ordering::Relaxed),
                    deleted_files_so_far: deleted_so_far.load(Ordering::Relaxed),
                    skipped_files_so_far: skipped_so_far.load(Ordering::Relaxed),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
                return (
                    CategoryCleanReport {
                        id: cat.id.clone(),
                        name: cat.name.clone(),
                        group: cat.group,
                        safety_tier: cat.safety_tier(),
                        freed_bytes: 0,
                        deleted_files: 0,
                        deleted_dirs: 0,
                        skipped_files: 0,
                        skipped_items: Vec::new(),
                        duration_ms: cat_started.elapsed().as_millis() as u64,
                        status: CategoryCleanStatus::SkippedCancelled,
                        note: Some("Cancelled before cleaning started.".into()),
                    },
                    cat_notes,
                );
            }

            if cat.id == DELIVERY_ID {
                match super::delivery::delivery_cache(!dry_run, cancel) {
                    Ok(report) => {
                        stats.freed_bytes = report.bytes;
                        stats.deleted_files = report.files;
                        stats.skipped_files = report.skipped;
                        if report.skipped != 0 {
                            cat_notes.push(format!(
                                "Windows retained {} Delivery Optimization entries.",
                                report.skipped
                            ));
                        }
                    }
                    Err(CleanerError::Cancelled) => {}
                    Err(error) => {
                        let msg = error.to_string();
                        stats.skipped_files = stats.skipped_files.saturating_add(1);
                        stats.skipped_items.push(SkippedItemDetail {
                            path: PathBuf::from("DeliveryOptimization"),
                            reason: SkippedItemReason::Other(msg.clone()),
                            detail: msg.clone(),
                        });
                        failed_reason = Some(msg.clone());
                        cat_notes.push(msg);
                    }
                }
            } else if cat.is_recycle_bin {
                let (freed, removed, skipped, note) = empty_recycle_bin(dry_run);
                stats.freed_bytes = freed;
                stats.deleted_files = removed;
                stats.skipped_files = skipped;
                if let Some(n) = note {
                    if skipped > 0 && removed == 0 {
                        failed_reason = Some(n.clone());
                        stats.skipped_items.push(SkippedItemDetail {
                            path: PathBuf::from("shell:RecycleBinFolder"),
                            reason: SkippedItemReason::Other(n.clone()),
                            detail: n.clone(),
                        });
                    }
                    cat_notes.push(n);
                }
            } else {
                stats = if targets.len() > 1 {
                    targets
                        .par_iter()
                        .map(|(path, rule)| {
                            clean_target_path_with_procs(
                                path,
                                dry_run,
                                cancel,
                                *rule,
                                running_exes.as_deref(),
                            )
                        })
                        .reduce(CleanStats::default, |mut a, b| {
                            a.merge(b);
                            a
                        })
                } else {
                    let mut acc = CleanStats::default();
                    for (path, rule) in &targets {
                        acc.merge(clean_target_path_with_procs(
                            path,
                            dry_run,
                            cancel,
                            *rule,
                            running_exes.as_deref(),
                        ));
                    }
                    acc
                };
            }

            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            let freed_total =
                freed_so_far.fetch_add(stats.freed_bytes, Ordering::Relaxed) + stats.freed_bytes;
            let deleted_total = deleted_so_far.fetch_add(stats.deleted_files, Ordering::Relaxed)
                + stats.deleted_files;
            let skipped_total = skipped_so_far.fetch_add(stats.skipped_files, Ordering::Relaxed)
                + stats.skipped_files;

            on_progress(CleanRunProgress {
                phase: CleanPhase::Cleaning,
                completed_categories: done,
                total_categories: total_to_clean,
                current_category_id: cat.id.clone(),
                current_category_name: cat.name.clone(),
                freed_bytes_so_far: freed_total,
                deleted_files_so_far: deleted_total,
                skipped_files_so_far: skipped_total,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });

            let was_cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
            let status = if let Some(err) = failed_reason {
                CategoryCleanStatus::Failed(err)
            } else if was_cancelled && stats.deleted_files == 0 && stats.deleted_dirs == 0 {
                CategoryCleanStatus::SkippedCancelled
            } else if was_cancelled {
                CategoryCleanStatus::PartiallyCleaned
            } else if stats.deleted_files == 0 && stats.deleted_dirs == 0 && stats.skipped_files == 0
            {
                CategoryCleanStatus::AlreadyClean
            } else if stats.skipped_files > 0 {
                CategoryCleanStatus::PartiallyCleaned
            } else {
                CategoryCleanStatus::Cleaned
            };

            let note = if !cat_notes.is_empty() {
                Some(cat_notes.join(" "))
            } else if was_cancelled && (stats.deleted_files > 0 || stats.deleted_dirs > 0) {
                Some("Stopped early because cleanup was cancelled.".into())
            } else if stats.skipped_files > 0 {
                Some(format!(
                    "{} item(s) skipped (in use, protected, or inaccessible).",
                    stats.skipped_files
                ))
            } else {
                None
            };

            (
                CategoryCleanReport {
                    id: cat.id.clone(),
                    name: cat.name.clone(),
                    group: cat.group,
                    safety_tier: cat.safety_tier(),
                    freed_bytes: stats.freed_bytes,
                    deleted_files: stats.deleted_files,
                    deleted_dirs: stats.deleted_dirs,
                    skipped_files: stats.skipped_files,
                    skipped_items: stats.skipped_items,
                    duration_ms: cat_started.elapsed().as_millis() as u64,
                    status,
                    note,
                },
                cat_notes,
            )
        })
        .collect();

    let mut total_freed = 0u64;
    let mut total_deleted_files = 0u64;
    let mut total_deleted_dirs = 0u64;
    let mut total_skipped_files = 0u64;
    let mut categories_cleaned = 0usize;
    let mut categories_with_skips = 0usize;
    let mut category_reports = Vec::with_capacity(per_cat_work.len() + admin_skipped_reports.len());

    for (report, cat_notes) in per_cat_work {
        total_freed = total_freed.saturating_add(report.freed_bytes);
        total_deleted_files = total_deleted_files.saturating_add(report.deleted_files);
        total_deleted_dirs = total_deleted_dirs.saturating_add(report.deleted_dirs);
        total_skipped_files = total_skipped_files.saturating_add(report.skipped_files);
        if report.deleted_files > 0 || report.deleted_dirs > 0 || report.freed_bytes > 0 {
            categories_cleaned += 1;
        }
        if report.skipped_files > 0 {
            categories_with_skips += 1;
        }
        notes.extend(cat_notes);
        category_reports.push(report);
    }
    category_reports.extend(admin_skipped_reports);

    category_reports.sort_by(|a, b| {
        b.freed_bytes
            .cmp(&a.freed_bytes)
            .then_with(|| b.deleted_files.cmp(&a.deleted_files))
            .then_with(|| b.skipped_files.cmp(&a.skipped_files))
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });

    let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if cancelled {
        notes.push("Cleanup was cancelled before all categories finished.".to_string());
    }
    if total_skipped_files > 0 {
        notes.push("Some in-use, inaccessible or redirected items were skipped.".to_string());
    }

    let system_space = system_before.and_then(|(root, before)| {
        let after = drive_free_bytes(&root)?;
        Some(VolumeSpaceChange {
            root,
            before,
            after,
        })
    });

    let summary = CleanExecutionResult {
        freed_bytes: total_freed,
        deleted_files: total_deleted_files,
        deleted_dirs: total_deleted_dirs,
        skipped_files: total_skipped_files,
        duration_ms: started.elapsed().as_millis() as u64,
        notes,
        system_space,
    };

    DetailedCleanResult {
        summary,
        categories: category_reports,
        dry_run,
        cancelled,
        total_categories_attempted: total_attempted,
        categories_cleaned,
        categories_with_skips,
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
    clean_categories_detailed(categories, selected_ids, dry_run, cancel, |_| {}).summary
}

#[cfg(windows)]
fn snapshot_running_exe_paths() -> Vec<String> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut processes = System::new();
    processes.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    processes
        .processes()
        .values()
        .filter_map(|process| process.exe())
        .map(|exe| {
            normalize_display_path(exe)
                .to_string_lossy()
                .to_ascii_lowercase()
        })
        .collect()
}

#[cfg(test)]
fn clean_target_path(
    path: &Path,
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    rule: TargetRule,
) -> CleanStats {
    clean_target_path_with_procs(path, dry_run, cancel, rule, None)
}

fn clean_target_path_with_procs(
    path: &Path,
    dry_run: bool,
    cancel: Option<&AtomicBool>,
    rule: TargetRule,
    running_exes: Option<&[String]>,
) -> CleanStats {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return CleanStats::default();
    }
    if is_protected_root(path) || !is_local_absolute(path) {
        return CleanStats::skipped(
            path,
            SkippedItemReason::ProtectedPath,
            "Blocked by protected root safety rail.",
        );
    }

    #[cfg(windows)]
    {
        windows_clean::clean(path, dry_run, cancel, rule, running_exes)
    }

    #[cfg(not(windows))]
    {
        let _ = running_exes;
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return CleanStats::default();
        };
        if !is_plain_path(path) {
            return CleanStats::skipped(
                path,
                SkippedItemReason::ReparsePoint,
                "Target or ancestor is a symlink/redirect.",
            );
        }
        if !rule.allows_file(path, &meta) {
            return CleanStats::skipped(
                path,
                SkippedItemReason::RuleNotMatched,
                "File did not match age/safety criteria.",
            );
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
            CleanStats::skipped(path, SkippedItemReason::InUseLocked, "Could not remove file.")
        }
    }
}

#[derive(Default)]
pub(super) struct PermanentDeleteStats {
    pub freed_bytes: u64,
    pub deleted_files: u64,
    pub deleted_dirs: u64,
    pub skipped_items: Vec<SkippedItemDetail>,
    pub removed_root: bool,
}

/// Permanently deletes a verified, non-reparse directory tree (emptying contents in parallel and
/// removing the directory itself if all children succeeded). Used by Project Purge permanent mode.
pub(super) fn delete_directory_tree_permanently(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> PermanentDeleteStats {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return PermanentDeleteStats::default();
    }
    if is_protected_root(path) || !is_local_absolute(path) {
        return PermanentDeleteStats {
            skipped_items: vec![SkippedItemDetail {
                path: normalize_display_path(path),
                reason: SkippedItemReason::ProtectedPath,
                detail: "Blocked by protected root safety rail.".into(),
            }],
            ..Default::default()
        };
    }
    #[cfg(windows)]
    {
        windows_clean::delete_tree_permanently(path, cancel)
    }
    #[cfg(not(windows))]
    {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return PermanentDeleteStats {
                removed_root: true,
                ..Default::default()
            };
        };
        if !is_plain_path(path) || !meta.is_dir() {
            return PermanentDeleteStats {
                skipped_items: vec![SkippedItemDetail {
                    path: normalize_display_path(path),
                    reason: SkippedItemReason::ReparsePoint,
                    detail: "Target or ancestor is not a plain directory.".into(),
                }],
                ..Default::default()
            };
        }
        let stats = clean_dir_contents(path, false, cancel, false);
        let mut removed_root = false;
        let mut deleted_dirs = stats.deleted_dirs;
        let mut skipped_items = stats.skipped_items;
        if stats.skipped_files == 0 && !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            if std::fs::remove_dir(path).is_ok() {
                deleted_dirs = deleted_dirs.saturating_add(1);
                removed_root = true;
            } else {
                skipped_items.push(SkippedItemDetail {
                    path: normalize_display_path(path),
                    reason: SkippedItemReason::NotEmpty,
                    detail: "Could not remove folder.".into(),
                });
            }
        }
        PermanentDeleteStats {
            freed_bytes: stats.freed_bytes,
            deleted_files: stats.deleted_files,
            deleted_dirs,
            skipped_items,
            removed_root,
        }
    }
}

#[cfg(windows)]
mod windows_clean {
    use super::{CleanStats, TargetRule};
    use crate::types::SkippedItemReason;
    use rayon::prelude::*;
    use std::fs;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        BOOLEAN, ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_FILE_NOT_FOUND,
        ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileDispositionInfo, FileDispositionInfoEx, GetFileInformationByHandle,
        SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO,
        FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_MODE,
        FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    const PARALLEL_ENTRY_THRESHOLD: usize = 16;

    enum OpenError {
        NotFound,
        InUseLocked,
        AccessDenied,
        ReparsePoint,
        NotDirectory,
        Other(u32),
    }

    impl OpenError {
        fn into_skip(self, path: &Path) -> CleanStats {
            match self {
                Self::NotFound => CleanStats::default(),
                Self::InUseLocked => CleanStats::skipped(
                    path,
                    SkippedItemReason::InUseLocked,
                    "File or folder is currently in use by another application.",
                ),
                Self::AccessDenied => CleanStats::skipped(
                    path,
                    SkippedItemReason::AccessDenied,
                    "Access denied (may require Administrator privileges).",
                ),
                Self::ReparsePoint => CleanStats::skipped(
                    path,
                    SkippedItemReason::ReparsePoint,
                    "Skipped symlink, junction, or reparse point for safety.",
                ),
                Self::NotDirectory => CleanStats::skipped(
                    path,
                    SkippedItemReason::RuleNotMatched,
                    "Expected a directory.",
                ),
                Self::Other(code) => CleanStats::skipped(
                    path,
                    SkippedItemReason::Other(format!("Windows error {code}")),
                    format!("Windows returned error code {code}."),
                ),
            }
        }
    }

    enum DeleteError {
        Open(OpenError),
        RuleNotMatched,
        NotEmpty,
        SetDispositionFailed(u32),
    }

    impl DeleteError {
        fn into_skip(self, path: &Path) -> CleanStats {
            match self {
                Self::Open(err) => err.into_skip(path),
                Self::RuleNotMatched => CleanStats::skipped(
                    path,
                    SkippedItemReason::RuleNotMatched,
                    "Item changed or no longer met safety criteria.",
                ),
                Self::NotEmpty => CleanStats::skipped(
                    path,
                    SkippedItemReason::NotEmpty,
                    "Directory still contains locked or skipped items.",
                ),
                Self::SetDispositionFailed(code) => CleanStats::skipped(
                    path,
                    if code == ERROR_ACCESS_DENIED.0 {
                        SkippedItemReason::AccessDenied
                    } else if code == ERROR_SHARING_VIOLATION.0 || code == ERROR_LOCK_VIOLATION.0 {
                        SkippedItemReason::InUseLocked
                    } else {
                        SkippedItemReason::Other(format!("Windows error {code}"))
                    },
                    format!("Could not mark for deletion (Windows error {code})."),
                ),
            }
        }
    }

    pub(super) fn delete_tree_permanently(
        path: &Path,
        cancel: Option<&AtomicBool>,
    ) -> super::PermanentDeleteStats {
        let parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|parent| parent.has_root())
            .collect();
        let mut locked_parents = Vec::with_capacity(parents.len());
        for parent in parents.into_iter().rev() {
            match lock_ancestor(parent) {
                Ok(handle) => locked_parents.push(handle),
                Err(err) => {
                    let s = err.into_skip(parent);
                    return super::PermanentDeleteStats {
                        skipped_items: s.skipped_items,
                        ..Default::default()
                    };
                }
            }
        }
        let _parents = locked_parents;

        let metadata = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return super::PermanentDeleteStats {
                    removed_root: true,
                    ..Default::default()
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                let s = OpenError::AccessDenied.into_skip(path);
                return super::PermanentDeleteStats {
                    skipped_items: s.skipped_items,
                    ..Default::default()
                };
            }
            Err(_) => {
                let s = CleanStats::skipped(
                    path,
                    SkippedItemReason::Other("Metadata unavailable".into()),
                    "Could not inspect folder metadata.",
                );
                return super::PermanentDeleteStats {
                    skipped_items: s.skipped_items,
                    ..Default::default()
                };
            }
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            let s = OpenError::ReparsePoint.into_skip(path);
            return super::PermanentDeleteStats {
                skipped_items: s.skipped_items,
                ..Default::default()
            };
        }
        if !metadata.is_dir() {
            let s = OpenError::NotDirectory.into_skip(path);
            return super::PermanentDeleteStats {
                skipped_items: s.skipped_items,
                ..Default::default()
            };
        }

        let mut stats = clean_contents(path, false, cancel, false);
        let mut removed_root = false;
        if stats.skipped_files == 0 && !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            match delete_path(path, true, false, TargetRule::Any) {
                Ok(_) => {
                    stats.deleted_dirs = stats.deleted_dirs.saturating_add(1);
                    removed_root = true;
                }
                Err(DeleteError::Open(OpenError::NotFound)) => {
                    removed_root = true;
                }
                Err(err) => {
                    stats.merge(err.into_skip(path));
                }
            }
        }

        super::PermanentDeleteStats {
            freed_bytes: stats.freed_bytes,
            deleted_files: stats.deleted_files,
            deleted_dirs: stats.deleted_dirs,
            skipped_items: stats.skipped_items,
            removed_root,
        }
    }

    pub(super) fn clean(
        path: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        rule: TargetRule,
        running_exes: Option<&[String]>,
    ) -> CleanStats {
        // Hold parent directories with FILE_READ_ATTRIBUTES (no FILE_SHARE_DELETE) so a junction
        // cannot replace a previously checked ancestor between validation and deletion, while still
        // working even when an ancestor denies directory listing.
        let parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|parent| parent.has_root())
            .collect();
        let mut locked_parents = Vec::with_capacity(parents.len());
        for parent in parents.into_iter().rev() {
            match lock_ancestor(parent) {
                Ok(handle) => locked_parents.push(handle),
                Err(err) => return err.into_skip(parent),
            }
        }
        let _parents = locked_parents;

        let metadata = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CleanStats::default(),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return OpenError::AccessDenied.into_skip(path);
            }
            Err(_) => {
                return CleanStats::skipped(
                    path,
                    SkippedItemReason::Other("Metadata unavailable".into()),
                    "Could not inspect item metadata.",
                );
            }
        };
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return OpenError::ReparsePoint.into_skip(path);
        }

        if rule == TargetRule::ScoopAiVersion {
            return clean_scoop_version(path, dry_run, cancel, running_exes);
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

    fn clean_scoop_version(
        path: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        running_exes: Option<&[String]>,
    ) -> CleanStats {
        let Some(app) = path.parent() else {
            return CleanStats::skipped(
                path,
                SkippedItemReason::RuleNotMatched,
                "Invalid Scoop version path.",
            );
        };
        // Keep the active junction stable until the obsolete directory has been cleaned.
        let Ok(_active) = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(app.join("current"))
        else {
            return CleanStats::skipped(
                path,
                SkippedItemReason::RuleNotMatched,
                "Could not verify active Scoop current junction.",
            );
        };
        if !super::super::cache_catalog::is_old_scoop_ai_version(path)
            || !super::super::cache_catalog::plain_scoop_tree(path)
        {
            return CleanStats::skipped(
                path,
                SkippedItemReason::RuleNotMatched,
                "Not a verified superseded Scoop version.",
            );
        }
        // Check executable locations before touching files in a superseded installation.
        let owned_exes;
        let exes: &[String] = match running_exes {
            Some(list) => list,
            None => {
                owned_exes = super::snapshot_running_exe_paths();
                &owned_exes
            }
        };
        let root = crate::cleaner::scanner::normalize_display_path(path)
            .to_string_lossy()
            .to_ascii_lowercase()
            + "\\";
        if exes.iter().any(|exe| exe.starts_with(&root)) {
            return CleanStats::skipped(
                path,
                SkippedItemReason::InUseLocked,
                "An executable inside this Scoop version is currently running.",
            );
        }
        let version_folder = match lock_directory(path) {
            Ok(h) => h,
            Err(err) => return err.into_skip(path),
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
            match delete_path(path, true, dry_run, TargetRule::Any) {
                Ok(_) => {
                    stats.deleted_dirs = stats.deleted_dirs.saturating_add(1);
                }
                Err(err) => stats.merge(err.into_skip(path)),
            }
        }
        stats
    }

    fn clean_entry(
        entry: std::io::Result<fs::DirEntry>,
        parent_dir: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        keep_scoop_metadata: bool,
    ) -> CleanStats {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return CleanStats::default();
        }
        let Ok(entry) = entry else {
            return CleanStats::skipped(
                parent_dir,
                SkippedItemReason::AccessDenied,
                "Could not read directory entry.",
            );
        };
        if keep_scoop_metadata
            && ["install.json", "manifest.json"]
                .iter()
                .any(|name| entry.file_name().eq_ignore_ascii_case(name))
        {
            return CleanStats::default();
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            return OpenError::AccessDenied.into_skip(&path);
        };
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return OpenError::ReparsePoint.into_skip(&path);
        }

        if meta.is_dir() {
            let mut child = clean_contents(&path, dry_run, cancel, false);
            let can_remove = child.skipped_files == 0
                && !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
            if can_remove {
                match delete_path(&path, true, dry_run, TargetRule::Any) {
                    Ok(_) => {
                        child.deleted_dirs = child.deleted_dirs.saturating_add(1);
                    }
                    Err(err) => child.merge(err.into_skip(&path)),
                }
            }
            child
        } else {
            clean_file(&path, dry_run, TargetRule::Any)
        }
    }

    fn clean_contents(
        dir: &Path,
        dry_run: bool,
        cancel: Option<&AtomicBool>,
        keep_scoop_metadata: bool,
    ) -> CleanStats {
        let _directory = match lock_directory(dir) {
            Ok(h) => h,
            Err(err) => return err.into_skip(dir),
        };
        let entries = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CleanStats::default(),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return OpenError::AccessDenied.into_skip(dir);
            }
            Err(_) => {
                return CleanStats::skipped(
                    dir,
                    SkippedItemReason::AccessDenied,
                    "Could not enumerate directory contents.",
                );
            }
        };

        // Materialize names before modifying this directory. DirEntry preserves exact UTF-16 names.
        let entries: Vec<_> = entries.collect();
        if !keep_scoop_metadata && entries.len() >= PARALLEL_ENTRY_THRESHOLD {
            // `_directory` stays alive for the entire parallel scope, keeping `dir` pinned.
            entries
                .into_par_iter()
                .map(|entry| clean_entry(entry, dir, dry_run, cancel, false))
                .reduce(CleanStats::default, |mut a, b| {
                    a.merge(b);
                    a
                })
        } else {
            let mut stats = CleanStats::default();
            for entry in entries {
                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return stats;
                }
                stats.merge(clean_entry(entry, dir, dry_run, cancel, keep_scoop_metadata));
            }
            stats
        }
    }

    fn clean_file(path: &Path, dry_run: bool, rule: TargetRule) -> CleanStats {
        match delete_path(path, false, dry_run, rule) {
            Ok(bytes) => CleanStats {
                freed_bytes: bytes,
                deleted_files: 1,
                ..CleanStats::default()
            },
            Err(err) => err.into_skip(path),
        }
    }

    fn lock_ancestor(path: &Path) -> Result<OwnedHandle, OpenError> {
        let (handle, info) = open_path(
            path,
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            Ok(handle)
        } else {
            Err(OpenError::NotDirectory)
        }
    }

    fn lock_directory(path: &Path) -> Result<OwnedHandle, OpenError> {
        let (handle, info) = open_path(
            path,
            (FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            Ok(handle)
        } else {
            Err(OpenError::NotDirectory)
        }
    }

    fn win32_code(err: &windows::core::Error) -> u32 {
        (err.code().0 as u32) & 0xFFFF
    }

    fn open_path(
        path: &Path,
        desired_access: u32,
        share_mode: FILE_SHARE_MODE,
    ) -> Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION), OpenError> {
        const PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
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
        if !wide.starts_with(&PREFIX) {
            wide.splice(0..0, PREFIX);
        }
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated UTF-16 and `FILE_FLAG_OPEN_REPARSE_POINT` prevents following reparse targets.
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
        .map_err(|err| {
            let code = win32_code(&err);
            if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
                OpenError::NotFound
            } else if code == ERROR_SHARING_VIOLATION.0 || code == ERROR_LOCK_VIOLATION.0 {
                OpenError::InUseLocked
            } else if code == ERROR_ACCESS_DENIED.0 {
                OpenError::AccessDenied
            } else {
                OpenError::Other(code)
            }
        })?;
        // SAFETY: `CreateFileW` succeeded and returned a freshly owned valid Win32 file handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `raw` is kept alive by `handle` and `info` is a valid stack out-struct.
        unsafe { GetFileInformationByHandle(raw, &mut info) }
            .map_err(|err| OpenError::Other(win32_code(&err)))?;
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(OpenError::ReparsePoint);
        }
        Ok((handle, info))
    }

    fn delete_path(
        path: &Path,
        is_directory: bool,
        dry_run: bool,
        rule: TargetRule,
    ) -> Result<u64, DeleteError> {
        // Exclusive open also skips files in use by apps that allow shared deletion.
        let (handle, info) = open_path(path, DELETE.0 | FILE_READ_ATTRIBUTES.0, FILE_SHARE_NONE)
            .map_err(DeleteError::Open)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) != is_directory {
            return Err(DeleteError::RuleNotMatched);
        }

        let handle = fs::File::from(handle);
        if rule != TargetRule::Any {
            let meta = handle
                .metadata()
                .map_err(|_| DeleteError::RuleNotMatched)?;
            if !rule.allows_file(path, &meta) {
                return Err(DeleteError::RuleNotMatched);
            }
        }
        if !dry_run {
            let raw_handle = HANDLE(handle.as_raw_handle());
            let disposition = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
                    FILE_DISPOSITION_FLAG_DELETE.0
                        | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
                ),
            };
            // SAFETY: `raw_handle` is open with `DELETE` access and `disposition` is sized to `FILE_DISPOSITION_INFO_EX`.
            let status = unsafe {
                SetFileInformationByHandle(
                    raw_handle,
                    FileDispositionInfoEx,
                    (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            };
            if let Err(first_err) = status {
                if win32_code(&first_err) == ERROR_DIR_NOT_EMPTY.0 {
                    return Err(DeleteError::NotEmpty);
                }
                // Older filesystems can support basic disposition without the extended flags.
                let basic = FILE_DISPOSITION_INFO {
                    DeleteFile: BOOLEAN(1),
                };
                // SAFETY: `raw_handle` is open with `DELETE` access and `basic` is sized to `FILE_DISPOSITION_INFO`.
                unsafe {
                    SetFileInformationByHandle(
                        raw_handle,
                        FileDispositionInfo,
                        (&basic as *const FILE_DISPOSITION_INFO).cast(),
                        size_of::<FILE_DISPOSITION_INFO>() as u32,
                    )
                }
                .map_err(|err| {
                    let code = win32_code(&err);
                    if code == ERROR_DIR_NOT_EMPTY.0 {
                        DeleteError::NotEmpty
                    } else {
                        DeleteError::SetDispositionFailed(code)
                    }
                })?;
            }
        }

        if is_directory || info.nNumberOfLinks > 1 {
            Ok(0)
        } else {
            Ok((u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow))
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
        let path = entry.path();
        if ft.is_symlink() {
            stats.merge(CleanStats::skipped(
                &path,
                SkippedItemReason::ReparsePoint,
                "Skipped symlink.",
            ));
            continue;
        }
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
                stats.merge(CleanStats::skipped(
                    &path,
                    SkippedItemReason::InUseLocked,
                    "Could not remove file.",
                ));
            }
        }
    }
    stats
}

// =============================================================================
// Complete Category Item Drill-Down, Deep Advisory Space Hogs & Space Accounting
// =============================================================================

/// Performs a fast, cancellable item-level inspection of a [`CleanCategory`], returning
/// individual files and top-level subdirectories across every target with logical & allocated
/// sizes, file counts, modification age, and safety notes — sorted descending by `size_bytes`.
pub fn inspect_category_items(
    category: &CleanCategory,
    limit: Option<usize>,
    cancel: Option<&AtomicBool>,
) -> CategoryItemInspection {
    let started = Instant::now();
    let mut inspection = CategoryItemInspection {
        category_id: category.id.clone(),
        category_name: category.name.clone(),
        ..Default::default()
    };

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        inspection.cancelled = true;
        inspection.duration_ms = started.elapsed().as_millis() as u64;
        return inspection;
    }

    if category.is_recycle_bin {
        inspection.total_bytes = category.size_bytes;
        inspection.total_allocated_bytes = category.size_bytes;
        inspection.note = Some(
            "Recycle Bin items are managed by Windows Shell. Open the Recycle Bin folder to inspect or restore individual files."
                .into(),
        );
        inspection.duration_ms = started.elapsed().as_millis() as u64;
        return inspection;
    }

    if category.id == DELIVERY_ID {
        inspection.total_bytes = category.size_bytes;
        inspection.total_allocated_bytes = category.size_bytes;
        inspection.note = Some(
            "Delivery Optimization downloads are managed natively by Windows Update services."
                .into(),
        );
        inspection.duration_ms = started.elapsed().as_millis() as u64;
        return inspection;
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let rule = TargetRule::from_category(&category.id);

    let mut all_items: Vec<CategoryItemDetail> = category
        .paths
        .par_iter()
        .flat_map(|target| inspect_single_category_target(target, rule, now_unix, cancel))
        .collect();

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        inspection.cancelled = true;
        inspection.duration_ms = started.elapsed().as_millis() as u64;
        return inspection;
    }

    all_items.sort_unstable_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });

    let total_items = all_items.len();
    let mut total_bytes = 0u64;
    let mut total_allocated_bytes = 0u64;
    for item in &all_items {
        total_bytes = total_bytes.saturating_add(item.size_bytes);
        total_allocated_bytes = total_allocated_bytes.saturating_add(item.allocated_bytes);
    }

    let truncated = if let Some(cap) = limit {
        if all_items.len() > cap {
            all_items.truncate(cap);
            true
        } else {
            false
        }
    } else {
        false
    };

    inspection.items = all_items;
    inspection.total_items = total_items;
    inspection.total_bytes = total_bytes;
    inspection.total_allocated_bytes = total_allocated_bytes;
    inspection.truncated = truncated;
    inspection.duration_ms = started.elapsed().as_millis() as u64;
    inspection
}

fn inspect_single_category_target(
    target: &Path,
    rule: TargetRule,
    now_unix: u64,
    cancel: Option<&AtomicBool>,
) -> Vec<CategoryItemDetail> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || !is_plain_path(target) {
        return Vec::new();
    }

    let Ok(meta) = std::fs::symlink_metadata(target) else {
        return Vec::new();
    };
    if super::is_reparse(&meta) {
        return Vec::new();
    }

    if meta.is_file() {
        if rule != TargetRule::Any && !rule.allows_file(target, &meta) {
            return Vec::new();
        }
        let size_bytes = meta.len();
        let allocated_bytes = if size_bytes == 0 {
            0
        } else {
            size_bytes.div_ceil(4096).saturating_mul(4096)
        };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let age_days = now_unix.saturating_sub(modified_unix) / 86_400;
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| target.to_string_lossy().into_owned());
        let safety_note = file_safety_note(&meta);
        return vec![CategoryItemDetail {
            name,
            path: normalize_display_path(target),
            size_bytes,
            allocated_bytes,
            file_count: 1,
            is_dir: false,
            modified_unix,
            age_days,
            safety_note,
        }];
    }

    if !meta.is_dir() {
        return Vec::new();
    }

    // Enumerate direct children of the target directory in one Win32 batch call, then size
    // subdirectories in parallel using zero-filename-allocation `measure_dir_tree_with_alloc_fast`.
    let entries = enumerate_dir_fast(target, cancel);
    entries
        .into_par_iter()
        .filter_map(|entry| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || entry.is_reparse {
                return None;
            }
            let child_path = target.join(&entry.name);
            let age_days = if entry.modified_unix > 0 {
                now_unix.saturating_sub(entry.modified_unix) / 86_400
            } else {
                0
            };

            if entry.is_dir {
                if rule != TargetRule::Any {
                    // Filtered file-only rules only delete matching files, never subdirectories.
                    return None;
                }
                let (size_bytes, allocated_bytes, file_count) =
                    fast_scan::measure_dir_tree_with_alloc_full_info(&child_path, cancel);
                Some(CategoryItemDetail {
                    name: entry.name,
                    path: normalize_display_path(&child_path),
                    size_bytes,
                    allocated_bytes,
                    file_count,
                    is_dir: true,
                    modified_unix: entry.modified_unix,
                    age_days,
                    safety_note: None,
                })
            } else {
                if rule != TargetRule::Any {
                    let meta = std::fs::symlink_metadata(&child_path).ok()?;
                    if !rule.allows_file(&child_path, &meta) {
                        return None;
                    }
                }
                let safety_note = fast_entry_safety_note(&entry);
                Some(CategoryItemDetail {
                    name: entry.name,
                    path: normalize_display_path(&child_path),
                    size_bytes: entry.size_bytes,
                    allocated_bytes: entry.allocated_bytes,
                    file_count: 1,
                    is_dir: false,
                    modified_unix: entry.modified_unix,
                    age_days,
                    safety_note,
                })
            }
        })
        .collect()
}

fn file_safety_note(meta: &std::fs::Metadata) -> Option<String> {
    if meta.permissions().readonly() {
        return Some("Read-only file".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_SYSTEM};
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_OFFLINE.0) != 0 {
            return Some("Cloud placeholder (online-only)".into());
        }
        if (attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            return Some("System attribute set".into());
        }
    }
    None
}

fn fast_entry_safety_note(entry: &FastDirEntry) -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
        };
        if (entry.attrs & FILE_ATTRIBUTE_OFFLINE.0) != 0 {
            return Some("Cloud placeholder (online-only)".into());
        }
        if (entry.attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            return Some("System attribute set".into());
        }
        if (entry.attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
            return Some("Read-only file".into());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
    }
    None
}

/// Scans well-known major system, virtualization, and ML model space hogs (read-only advisory —
/// never auto-deleted) in milliseconds using targeted Win32 metadata probes and parallel sizing.
pub fn scan_advisory_space_hogs(cancel: Option<&AtomicBool>) -> Vec<AdvisorySpaceHog> {
    let sys_vol = system_volume().map(PathBuf::from);
    let local_app_data = env_path("LOCALAPPDATA");
    let user_profile = env_path("USERPROFILE");
    let wsl_roots = super::storage_review::wsl_distro_roots();
    scan_advisory_space_hogs_in_roots(
        sys_vol.as_deref(),
        local_app_data.as_deref(),
        user_profile.as_deref(),
        &wsl_roots,
        cancel,
    )
}

fn probe_file_size_raw(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            GetFileAttributesExW, GetFileExInfoStandard, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FILE_ATTRIBUTE_DATA,
        };

        let wide = super::scanner::to_extended_wide(path, None);
        let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FILE_ATTRIBUTE_DATA` out-struct.
        let ok = unsafe {
            GetFileAttributesExW(
                PCWSTR(wide.as_ptr()),
                GetFileExInfoStandard,
                (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast::<c_void>(),
            )
        }
        .is_ok();
        if !ok {
            return None;
        }
        if (data.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0))
            != 0
        {
            return None;
        }
        let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
        (size > 0).then_some(size)
    }
    #[cfg(not(windows))]
    {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.is_file() && !super::is_reparse(m) && m.len() > 0)
            .map(|m| m.len())
    }
}

fn scan_advisory_space_hogs_in_roots(
    sys_volume_root: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    extra_wsl_roots: &[PathBuf],
    cancel: Option<&AtomicBool>,
) -> Vec<AdvisorySpaceHog> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Vec::new();
    }

    let mut hogs: Vec<AdvisorySpaceHog> = Vec::new();
    let mut dir_probes: Vec<(AdvisoryHogKind, String, PathBuf, String)> = Vec::new();
    let mut seen_vhdx: HashSet<String> = HashSet::new();

    // 1. Windows root system files (`hiberfil.sys`, `pagefile.sys`, `swapfile.sys`) & `Windows.old`
    if let Some(vol) = sys_volume_root {
        for (file, name, guidance) in [
            (
                "hiberfil.sys",
                "Windows Hibernation File (hiberfil.sys)",
                "Stores RAM state for Hibernation / Fast Startup. Manage with `powercfg /h off` (Admin) if hibernation is unused.",
            ),
            (
                "pagefile.sys",
                "Windows Virtual Memory (pagefile.sys)",
                "System paging file managed by Windows. Adjust only in System Properties → Performance → Virtual Memory.",
            ),
            (
                "swapfile.sys",
                "Windows Store App Swap (swapfile.sys)",
                "Managed by Windows for suspended modern/UWP apps. Never delete manually.",
            ),
        ] {
            let p = vol.join(file);
            if let Some(size_bytes) = probe_file_size_raw(&p) {
                hogs.push(AdvisorySpaceHog {
                    kind: AdvisoryHogKind::WindowsSystemFile,
                    name: name.into(),
                    path: normalize_display_path(&p),
                    size_bytes,
                    is_dir: false,
                    guidance: guidance.into(),
                });
            }
        }
        let win_old = vol.join("Windows.old");
        if is_plain_dir(&win_old) {
            dir_probes.push((
                AdvisoryHogKind::WindowsUpgradeBackup,
                "Previous Windows Installation (Windows.old)".into(),
                win_old,
                "Allows rolling back a recent Windows feature update. Remove safely via Windows Disk Cleanup → Clean up system files.".into(),
            ));
        }
    }

    // 2. WSL2 & Docker Desktop `.vhdx` virtual disks
    if let Some(local) = local_app_data {
        // Docker Desktop WSL2 virtual disks
        for (rel, label) in [
            (r"Docker\wsl\disk\docker_data.vhdx", "Docker Desktop Data Disk (docker_data.vhdx)"),
            (r"Docker\wsl\data\ext4.vhdx", "Docker Desktop Data Disk (ext4.vhdx)"),
            (r"Docker\wsl\main\ext4.vhdx", "Docker Desktop Distro Disk (main/ext4.vhdx)"),
        ] {
            let p = local.join(rel);
            if let Some(size_bytes) = probe_file_size_raw(&p) {
                let norm = normalize_display_path(&p);
                if seen_vhdx.insert(norm.to_string_lossy().to_ascii_lowercase()) {
                    hogs.push(AdvisorySpaceHog {
                        kind: AdvisoryHogKind::DockerVirtualDisk,
                        name: label.into(),
                        path: norm,
                        size_bytes,
                        is_dir: false,
                        guidance: "Reclaim space safely with `docker system prune` and `wsl --shutdown` + `Optimize-VHD`.".into(),
                    });
                }
            }
        }

        // WSL2 distros installed via Microsoft Store (`Packages\*\LocalState\ext4.vhdx`)
        for pkg in child_directories(&local.join("Packages")) {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            let vhdx = pkg.join(r"LocalState\ext4.vhdx");
            if let Some(size_bytes) = probe_file_size_raw(&vhdx) {
                let norm = normalize_display_path(&vhdx);
                if seen_vhdx.insert(norm.to_string_lossy().to_ascii_lowercase()) {
                    let pkg_label = pkg
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.split('_').next())
                        .unwrap_or("WSL2 Distro");
                    hogs.push(AdvisorySpaceHog {
                        kind: AdvisoryHogKind::WslVirtualDisk,
                        name: format!("WSL2 Disk ({pkg_label})"),
                        path: norm,
                        size_bytes,
                        is_dir: false,
                        guidance: "Contains a Linux filesystem. Back up first; compact with `wsl --shutdown` or unregister via `wsl --unregister`.".into(),
                    });
                }
            }
        }

        // Modern WSL2 distros under `%LOCALAPPDATA%\wsl\*\ext4.vhdx`
        for distro in child_directories(&local.join("wsl")) {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            let vhdx = distro.join("ext4.vhdx");
            if let Some(size_bytes) = probe_file_size_raw(&vhdx) {
                let norm = normalize_display_path(&vhdx);
                if seen_vhdx.insert(norm.to_string_lossy().to_ascii_lowercase()) {
                    let label = distro
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "WSL2".into());
                    hogs.push(AdvisorySpaceHog {
                        kind: AdvisoryHogKind::WslVirtualDisk,
                        name: format!("WSL2 Disk ({label})"),
                        path: norm,
                        size_bytes,
                        is_dir: false,
                        guidance: "Contains a Linux filesystem. Manage or compact via `wsl --list -v` and `wsl --shutdown`.".into(),
                    });
                }
            }
        }
    }

    // Custom-location WSL2 distros registered in Lxss (e.g. `wsl --import` on D:\ or E:\)
    for root in extra_wsl_roots {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break;
        }
        let vhdx = root.join("ext4.vhdx");
        if let Some(size_bytes) = probe_file_size_raw(&vhdx) {
            let norm = normalize_display_path(&vhdx);
            if seen_vhdx.insert(norm.to_string_lossy().to_ascii_lowercase()) {
                let label = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "WSL2".into());
                hogs.push(AdvisorySpaceHog {
                    kind: AdvisoryHogKind::WslVirtualDisk,
                    name: format!("WSL2 Disk ({label})"),
                    path: norm,
                    size_bytes,
                    is_dir: false,
                    guidance: "Contains a Linux filesystem. Manage or compact via `wsl --list -v` and `wsl --shutdown`.".into(),
                });
            }
        }
    }

    // 3. Android AVD emulator images & Large AI/ML Model Stores (read-only advisory!)
    if let Some(home) = user_profile {
        let avd_root = home.join(r".android\avd");
        for avd in child_directories(&avd_root) {
            if avd
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("avd"))
            {
                let label = avd
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Android AVD".into());
                dir_probes.push((
                    AdvisoryHogKind::AndroidEmulatorImage,
                    format!("Android Emulator ({label})"),
                    avd,
                    "Managed virtual device disk. Remove unused emulators in Android Studio → Device Manager.".into(),
                ));
            }
        }

        let hf_hub = env_path("HF_HOME")
            .map(|p| p.join("hub"))
            .unwrap_or_else(|| home.join(r".cache\huggingface\hub"));
        if is_plain_dir(&hf_hub) {
            dir_probes.push((
                AdvisoryHogKind::MlModelStore,
                "HuggingFace Model Hub Cache".into(),
                hf_hub,
                "Downloaded AI model weights & snapshots. Manage safely with `huggingface-cli delete-cache`.".into(),
            ));
        }

        let ollama_models = env_path("OLLAMA_MODELS")
            .unwrap_or_else(|| home.join(r".ollama\models"));
        if is_plain_dir(&ollama_models) {
            dir_probes.push((
                AdvisoryHogKind::MlModelStore,
                "Ollama Local Model Store".into(),
                ollama_models,
                "Local LLM weights managed by Ollama. Remove unused models with `ollama rm <model>`.".into(),
            ));
        }

        let lmstudio_models = home.join(r".lmstudio\models");
        if is_plain_dir(&lmstudio_models) {
            dir_probes.push((
                AdvisoryHogKind::MlModelStore,
                "LM Studio Local Models".into(),
                lmstudio_models,
                "Local GGUF/MLX weights managed by LM Studio. Delete unused models inside LM Studio.".into(),
            ));
        }
    }

    // Measure advisory directory probes in parallel (zero filename String allocations).
    let measured_dirs: Vec<AdvisorySpaceHog> = dir_probes
        .into_par_iter()
        .filter_map(|(kind, name, path, guidance)| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            let (size_bytes, _, _) =
                fast_scan::measure_dir_tree_with_alloc_full_info(&path, cancel);
            (size_bytes > 0).then(|| AdvisorySpaceHog {
                kind,
                name,
                path: normalize_display_path(&path),
                size_bytes,
                is_dir: true,
                guidance,
            })
        })
        .collect();

    hogs.extend(measured_dirs);
    hogs.sort_unstable_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });
    hogs
}

/// Computes transparent Disk Space Accounting comparing a volume's reported used space against
/// scanned visible bytes, clearly explaining any unaccounted system/protected gigabytes.
pub fn compute_disk_space_accounting(
    root: &Path,
    scanned_bytes: u64,
    scanned_allocated_bytes: u64,
) -> Option<DiskSpaceAccounting> {
    let norm = normalize_display_path(root);
    let vol_root = volume_root(&norm)?;
    let drive = list_drives()
        .into_iter()
        .find(|d| d.root.eq_ignore_ascii_case(&vol_root))?;
    let is_full_volume = super::scanner::extract_drive_root_letter(&norm).is_some();
    Some(build_disk_space_accounting(
        &drive.root,
        drive.total_bytes,
        drive.used_bytes,
        drive.free_bytes,
        scanned_bytes,
        scanned_allocated_bytes,
        is_elevated(),
        is_full_volume,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Pure deterministic builder separated from live Win32 drive queries for unit testing"
)]
fn build_disk_space_accounting(
    volume_root: &str,
    volume_total_bytes: u64,
    volume_used_bytes: u64,
    volume_free_bytes: u64,
    scanned_bytes: u64,
    scanned_allocated_bytes: u64,
    elevated: bool,
    is_full_volume: bool,
) -> DiskSpaceAccounting {
    let accounted = scanned_allocated_bytes.max(scanned_bytes);
    let unaccounted_system_bytes = volume_used_bytes.saturating_sub(accounted);

    let explanation = if !is_full_volume {
        format!(
            "Subfolder scan on {volume_root}: remaining volume space belongs to other folders on this drive and system metadata."
        )
    } else if unaccounted_system_bytes == 0 {
        format!(
            "All used space on {volume_root} is fully accounted for by scanned files and allocated clusters."
        )
    } else if elevated {
        "Includes NTFS metadata ($MFT/$LogFile), Volume Shadow Copies (System Volume Information), hard-linked/WinSxS stores, or reserved system files."
            .into()
    } else {
        "Includes protected system folders (System Volume Information / Shadow Copies, WindowsApps, other user profiles) and root files like hiberfil.sys/pagefile.sys. Run as Administrator for direct NTFS $MFT visibility."
            .into()
    };

    DiskSpaceAccounting {
        volume_root: volume_root.to_owned(),
        volume_total_bytes,
        volume_used_bytes,
        volume_free_bytes,
        scanned_bytes,
        scanned_allocated_bytes,
        unaccounted_system_bytes,
        elevated,
        explanation,
    }
}

/// Runs a unified read-only Deep Analysis combining Advisory Space Hogs and Disk Space Accounting.
pub fn scan_deep_analysis(
    volume_or_root: Option<&Path>,
    scanned_bytes: Option<u64>,
    scanned_allocated_bytes: Option<u64>,
    cancel: Option<&AtomicBool>,
) -> DeepAnalysisSnapshot {
    let started = Instant::now();
    let advisory_hogs = scan_advisory_space_hogs(cancel);
    let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let total_advisory_bytes = advisory_hogs
        .iter()
        .fold(0u64, |acc, h| acc.saturating_add(h.size_bytes));

    let accounting = if let (Some(sb), Some(sa)) = (scanned_bytes, scanned_allocated_bytes) {
        let target = volume_or_root
            .map(Path::to_path_buf)
            .or_else(|| system_volume().map(PathBuf::from));
        target
            .as_deref()
            .and_then(|root| compute_disk_space_accounting(root, sb, sa))
    } else if let Some(root) = volume_or_root
        .map(Path::to_path_buf)
        .or_else(|| system_volume().map(PathBuf::from))
    {
        compute_disk_space_accounting(&root, total_advisory_bytes, total_advisory_bytes)
    } else {
        None
    };

    DeepAnalysisSnapshot {
        advisory_hogs,
        total_advisory_bytes,
        accounting,
        duration_ms: started.elapsed().as_millis() as u64,
        cancelled,
    }
}

// =============================================================================
// High-Throughput Win32 FileFullDirectoryInfo Clean Target Scanner
// =============================================================================

mod fast_scan {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use crate::types::CleanFileSample;

    pub(super) struct FastTargetScan {
        pub bytes: u64,
        pub files: u64,
        pub is_dir: bool,
        pub access_denied: bool,
        pub samples: Vec<CleanFileSample>,
    }

    pub(super) fn scan_target_fast(
        path: &Path,
        sample_limit: usize,
        min_top_size: &AtomicU64,
        cancel: Option<&AtomicBool>,
    ) -> FastTargetScan {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return FastTargetScan {
                bytes: 0,
                files: 0,
                is_dir: false,
                access_denied: false,
                samples: Vec::new(),
            };
        }

        #[cfg(windows)]
        {
            win::scan_target(path, sample_limit, min_top_size, cancel)
        }

        #[cfg(not(windows))]
        {
            let _ = min_top_size;
            let (bytes, files, samples) =
                super::scan_path_stats_with_samples(path, sample_limit, cancel);
            let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
            FastTargetScan {
                bytes,
                files,
                is_dir,
                access_denied: false,
                samples,
            }
        }
    }

    pub(super) fn measure_dir_tree_with_alloc_full_info(
        dir: &Path,
        cancel: Option<&AtomicBool>,
    ) -> (u64, u64, u64) {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return (0, 0, 0);
        }

        #[cfg(windows)]
        {
            win::measure_dir_tree_with_alloc(dir, cancel)
        }

        #[cfg(not(windows))]
        {
            super::measure_dir_tree_with_alloc_fast(dir, cancel)
        }
    }

    #[cfg(windows)]
    mod win {
        use std::cell::RefCell;
        use std::ffi::c_void;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        use rayon::prelude::*;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES,
            HANDLE,
        };
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FileFullDirectoryInfo, FindClose, FindExInfoBasic, FindExSearchNameMatch,
            FindFirstFileExW, FindNextFileW, GetFileAttributesExW, GetFileExInfoStandard,
            GetFileInformationByHandleEx, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO,
            FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FIND_FIRST_EX_LARGE_FETCH, OPEN_EXISTING, WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
        };

        use super::FastTargetScan;
        use crate::cleaner::scanner::{
            cmp_ascii_ignore_case, normalize_display_path, to_extended_wide,
        };
        use crate::types::CleanFileSample;

        const BACKSLASH: u16 = b'\\' as u16;
        const STAR: u16 = b'*' as u16;

        type RawSample = (u64, Box<[u16]>);
        type WalkStatsResult = (u64, u64, bool, Vec<RawSample>);
        type FallbackEnumResult = (u64, u64, Vec<RawSample>, Vec<Box<[u16]>>);

        // 64 KiB 8-byte-aligned per-thread buffer for `GetFileInformationByHandleEx(FileFullDirectoryInfo)`.
        thread_local! {
            static TLS_CLEAN_DIR_BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; 8192]);
        }

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    // SAFETY: `self.0` is an owned Win32 handle opened by `CreateFileW`.
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }

        struct FindGuard(HANDLE);
        impl Drop for FindGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() {
                    // SAFETY: `self.0` is an owned Win32 search handle opened by `FindFirstFileExW`.
                    unsafe {
                        let _ = FindClose(self.0);
                    }
                }
            }
        }

        #[inline]
        fn is_dot_slice(units: &[u16]) -> bool {
            matches!(units, [c] if *c == b'.' as u16)
                || matches!(units, [c1, c2] if *c1 == b'.' as u16 && *c2 == b'.' as u16)
        }

        #[inline]
        fn wide_nul_slice(buf: &[u16]) -> &[u16] {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            &buf[..len]
        }

        fn join_wide_boxed(dir: &[u16], name: &[u16]) -> Box<[u16]> {
            let needs_sep = dir.last() != Some(&BACKSLASH);
            let mut full = Vec::with_capacity(dir.len() + usize::from(needs_sep) + name.len());
            full.extend_from_slice(dir);
            if needs_sep {
                full.push(BACKSLASH);
            }
            full.extend_from_slice(name);
            full.into_boxed_slice()
        }

        fn wide_to_display_path(wide: &[u16]) -> PathBuf {
            const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
            const UNC_PREFIX: [u16; 8] = [
                b'\\' as u16,
                b'\\' as u16,
                b'?' as u16,
                b'\\' as u16,
                b'U' as u16,
                b'N' as u16,
                b'C' as u16,
                b'\\' as u16,
            ];
            let s = if let Some(rest) = wide.strip_prefix(&UNC_PREFIX) {
                let mut out = String::with_capacity(rest.len() + 2);
                out.push_str(r"\\");
                out.push_str(&String::from_utf16_lossy(rest));
                out
            } else if let Some(rest) = wide.strip_prefix(&EXT_PREFIX) {
                String::from_utf16_lossy(rest)
            } else {
                String::from_utf16_lossy(wide)
            };
            PathBuf::from(s)
        }

        fn merge_raw_top(
            mut a: Vec<RawSample>,
            mut b: Vec<RawSample>,
            limit: usize,
            min_top_size: &AtomicU64,
        ) -> Vec<RawSample> {
            if limit == 0 {
                return Vec::new();
            }
            if b.is_empty() {
                return a;
            }
            if a.is_empty() {
                return b;
            }
            a.append(&mut b);
            if a.len() > limit {
                a.sort_unstable_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
                a.truncate(limit);
                if let Some(&(floor, _)) = a.last() {
                    min_top_size.fetch_max(floor, Ordering::Relaxed);
                }
            }
            a
        }

        pub(super) fn scan_target(
            path: &Path,
            sample_limit: usize,
            min_top_size: &AtomicU64,
            cancel: Option<&AtomicBool>,
        ) -> FastTargetScan {
            let mut wide = to_extended_wide(path, None);
            let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
            // SAFETY: `wide` is NUL-terminated UTF-16 and `data` is a valid stack out-struct.
            let attr_res = unsafe {
                GetFileAttributesExW(
                    PCWSTR(wide.as_ptr()),
                    GetFileExInfoStandard,
                    (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast::<c_void>(),
                )
            };
            if attr_res.is_err() {
                // SAFETY: plain thread-local error query immediately after failed Win32 call.
                let access_denied = unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
                return FastTargetScan {
                    bytes: 0,
                    files: 0,
                    is_dir: false,
                    access_denied,
                    samples: Vec::new(),
                };
            }

            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return FastTargetScan {
                    bytes: 0,
                    files: 0,
                    is_dir: false,
                    access_denied: false,
                    samples: Vec::new(),
                };
            }
            if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
                let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                let mut samples = Vec::new();
                if sample_limit > 0 && size > 0 && size >= min_top_size.load(Ordering::Relaxed) {
                    let norm = normalize_display_path(path);
                    let name = norm
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| norm.to_string_lossy().into_owned());
                    samples.push(CleanFileSample {
                        name,
                        path: norm,
                        size_bytes: size,
                        is_dir: false,
                    });
                }
                return FastTargetScan {
                    bytes: size,
                    files: 1,
                    is_dir: false,
                    access_denied: false,
                    samples,
                };
            }

            // Strip trailing NUL so `wide` is ready for in-place child path appending.
            if wide.last() == Some(&0) {
                wide.pop();
            }
            let (bytes, files, access_denied, mut raw_top) =
                walk_dir_stats(&mut wide, 0, sample_limit, min_top_size, cancel);
            raw_top.sort_unstable_by_key(|x| std::cmp::Reverse(x.0));
            raw_top.truncate(sample_limit);

            let mut samples: Vec<CleanFileSample> = raw_top
                .into_iter()
                .map(|(size_bytes, full_wide)| {
                    let display_path = wide_to_display_path(&full_wide);
                    let name = display_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path.to_string_lossy().into_owned());
                    CleanFileSample {
                        name,
                        path: display_path,
                        size_bytes,
                        is_dir: false,
                    }
                })
                .collect();
            samples.sort_by(|x, y| {
                y.size_bytes
                    .cmp(&x.size_bytes)
                    .then_with(|| cmp_ascii_ignore_case(&x.name, &y.name))
            });

            FastTargetScan {
                bytes,
                files,
                is_dir: true,
                access_denied,
                samples,
            }
        }

        fn walk_dir_stats(
            wide_dir: &mut Vec<u16>,
            depth: u32,
            sample_limit: usize,
            min_top_size: &AtomicU64,
            cancel: Option<&AtomicBool>,
        ) -> WalkStatsResult {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return (0, 0, false, Vec::new());
            }

            let base_len = wide_dir.len();
            wide_dir.push(0);
            // SAFETY: `wide_dir` is NUL-terminated UTF-16 (`\\?\...`) and
            // `FILE_FLAG_OPEN_REPARSE_POINT` prevents following reparse targets.
            let open_res = unsafe {
                CreateFileW(
                    PCWSTR(wide_dir.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            };
            wide_dir.truncate(base_len);

            let handle = match open_res {
                Ok(h) if !h.is_invalid() => HandleGuard(h),
                _ => {
                    // SAFETY: plain thread-local error query immediately after failed Win32 call.
                    let denied = depth == 0 && unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
                    return (0, 0, denied, Vec::new());
                }
            };

            let mut direct_bytes = 0u64;
            let mut direct_files = 0u64;
            let mut subdirs: Vec<Box<[u16]>> = Vec::new();
            let mut top: Vec<(u64, Box<[u16]>)> = Vec::new();
            let mut local_floor = 0u64;
            let mut fallback_needed = false;

            TLS_CLEAN_DIR_BUF.with(|cell| {
                let mut buf = cell.borrow_mut();
                let buf_bytes = buf.len() * std::mem::size_of::<u64>();
                let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
                let mut first_batch = true;
                let mut iter_count = 0u32;

                loop {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        break;
                    }
                    // SAFETY: `handle.0` is an open directory handle and `buf` is 8-byte aligned.
                    let ok = unsafe {
                        GetFileInformationByHandleEx(
                            handle.0,
                            FileFullDirectoryInfo,
                            buf.as_mut_ptr().cast::<c_void>(),
                            buf_bytes as u32,
                        )
                    };
                    if ok.is_err() {
                        if first_batch {
                            // SAFETY: plain thread-local error query immediately after failed Win32 call.
                            let err = unsafe { GetLastError() };
                            if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                                fallback_needed = true;
                            }
                        }
                        break;
                    }
                    first_batch = false;

                    let base_ptr = buf.as_ptr().cast::<u8>();
                    let mut offset = 0usize;
                    let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
                    while offset + struct_size <= buf_bytes {
                        if (iter_count & 127) == 0
                            && cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            return;
                        }
                        iter_count = iter_count.wrapping_add(1);

                        // SAFETY: `offset + size_of::<FILE_FULL_DIR_INFO>() <= buf_bytes`; read unaligned for safety.
                        let info = unsafe {
                            std::ptr::read_unaligned(
                                base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>(),
                            )
                        };
                        let name_byte_len = info.FileNameLength as usize;
                        let name_start = offset + name_field_off;
                        if name_start.saturating_add(name_byte_len) > buf_bytes {
                            break;
                        }
                        let u16_len = name_byte_len / 2;
                        // SAFETY: `name_start + u16_len * 2 <= buf_bytes` and `FileName` is 2-byte aligned.
                        let name_wide = unsafe {
                            std::slice::from_raw_parts(
                                base_ptr.add(name_start).cast::<u16>(),
                                u16_len,
                            )
                        };

                        if !is_dot_slice(name_wide) {
                            let attrs = info.FileAttributes;
                            // CRITICAL SAFETY: never descend into or count reparse points (junctions/symlinks).
                            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                                    subdirs.push(name_wide.into());
                                } else {
                                    let size = u64::try_from(info.EndOfFile).unwrap_or(0);
                                    direct_bytes = direct_bytes.saturating_add(size);
                                    direct_files += 1;
                                    if sample_limit > 0 && size > 0 {
                                        let global_floor = min_top_size.load(Ordering::Relaxed);
                                        if size >= global_floor
                                            && (top.len() < sample_limit || size > local_floor)
                                        {
                                            top.push((size, join_wide_boxed(wide_dir, name_wide)));
                                            if top.len()
                                                >= sample_limit
                                                    .saturating_mul(2)
                                                    .max(sample_limit + 1)
                                            {
                                                top.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
                                                top.truncate(sample_limit);
                                                local_floor = top.last().map_or(0, |t| t.0);
                                                min_top_size
                                                    .fetch_max(local_floor, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let step = info.NextEntryOffset as usize;
                        if step == 0 {
                            break;
                        }
                        offset = match offset.checked_add(step) {
                            Some(next) if next < buf_bytes => next,
                            _ => break,
                        };
                    }
                }
            });
            drop(handle);

            if fallback_needed {
                let (fb_b, fb_f, fb_top, fb_subs) =
                    enumerate_dir_find_fallback(wide_dir, sample_limit, min_top_size, cancel);
                direct_bytes = fb_b;
                direct_files = fb_f;
                top = fb_top;
                subdirs = fb_subs;
            }

            if top.len() > sample_limit {
                top.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
                top.truncate(sample_limit);
                if let Some(&(floor, _)) = top.last() {
                    min_top_size.fetch_max(floor, Ordering::Relaxed);
                }
            }

            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || subdirs.is_empty() {
                return (direct_bytes, direct_files, false, top);
            }

            let next_depth = depth.saturating_add(1);
            let parallelize = (depth < 3 && subdirs.len() > 1) || subdirs.len() >= 8;

            let (sub_bytes, sub_files, sub_top) = if parallelize {
                let parent_wide: &[u16] = wide_dir.as_slice();
                subdirs
                    .into_par_iter()
                    .map(|sub_wide| {
                        let mut child = Vec::with_capacity(parent_wide.len() + sub_wide.len() + 8);
                        child.extend_from_slice(parent_wide);
                        if child.last() != Some(&BACKSLASH) {
                            child.push(BACKSLASH);
                        }
                        child.extend_from_slice(&sub_wide);
                        let (b, f, _, t) =
                            walk_dir_stats(&mut child, next_depth, sample_limit, min_top_size, cancel);
                        (b, f, t)
                    })
                    .reduce(
                        || (0u64, 0u64, Vec::new()),
                        |(b1, f1, t1), (b2, f2, t2)| {
                            (
                                b1.saturating_add(b2),
                                f1.saturating_add(f2),
                                merge_raw_top(t1, t2, sample_limit, min_top_size),
                            )
                        },
                    )
            } else {
                let mut sb = 0u64;
                let mut sf = 0u64;
                let mut st = Vec::new();
                for sub_wide in subdirs {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        break;
                    }
                    if wide_dir.last() != Some(&BACKSLASH) {
                        wide_dir.push(BACKSLASH);
                    }
                    wide_dir.extend_from_slice(&sub_wide);
                    let (b, f, _, t) =
                        walk_dir_stats(wide_dir, next_depth, sample_limit, min_top_size, cancel);
                    wide_dir.truncate(base_len);
                    sb = sb.saturating_add(b);
                    sf = sf.saturating_add(f);
                    st = merge_raw_top(st, t, sample_limit, min_top_size);
                }
                (sb, sf, st)
            };

            let merged_top = merge_raw_top(top, sub_top, sample_limit, min_top_size);
            (
                direct_bytes.saturating_add(sub_bytes),
                direct_files.saturating_add(sub_files),
                false,
                merged_top,
            )
        }

        fn enumerate_dir_find_fallback(
            wide_dir: &mut Vec<u16>,
            sample_limit: usize,
            min_top_size: &AtomicU64,
            cancel: Option<&AtomicBool>,
        ) -> FallbackEnumResult {
            let base_len = wide_dir.len();
            if wide_dir.last() != Some(&BACKSLASH) {
                wide_dir.push(BACKSLASH);
            }
            wide_dir.push(STAR);
            wide_dir.push(0);

            let mut data = WIN32_FIND_DATAW::default();
            // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `data` is a valid out-struct.
            let handle = match unsafe {
                FindFirstFileExW(
                    PCWSTR(wide_dir.as_ptr()),
                    FindExInfoBasic,
                    (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
                    FindExSearchNameMatch,
                    None,
                    FIND_FIRST_EX_LARGE_FETCH,
                )
            } {
                Ok(h) if !h.is_invalid() => FindGuard(h),
                _ => {
                    wide_dir.truncate(base_len);
                    return (0, 0, Vec::new(), Vec::new());
                }
            };
            wide_dir.truncate(base_len);

            let mut direct_bytes = 0u64;
            let mut direct_files = 0u64;
            let mut subdirs = Vec::new();
            let mut top: Vec<(u64, Box<[u16]>)> = Vec::new();
            let mut local_floor = 0u64;
            let mut iter_count = 0u32;

            loop {
                iter_count = iter_count.wrapping_add(1);
                if iter_count.is_multiple_of(256)
                    && cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    break;
                }
                let name_wide = wide_nul_slice(&data.cFileName);
                if !is_dot_slice(name_wide) {
                    let attrs = data.dwFileAttributes;
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                            subdirs.push(name_wide.into());
                        } else {
                            let size =
                                ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                            direct_bytes = direct_bytes.saturating_add(size);
                            direct_files += 1;
                            if sample_limit > 0 && size > 0 {
                                let global_floor = min_top_size.load(Ordering::Relaxed);
                                if size >= global_floor
                                    && (top.len() < sample_limit || size > local_floor)
                                {
                                    top.push((size, join_wide_boxed(wide_dir, name_wide)));
                                    if top.len()
                                        >= sample_limit.saturating_mul(2).max(sample_limit + 1)
                                    {
                                        top.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
                                        top.truncate(sample_limit);
                                        local_floor = top.last().map_or(0, |t| t.0);
                                        min_top_size.fetch_max(local_floor, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                    }
                }
                // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
                if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
                    break;
                }
            }
            (direct_bytes, direct_files, top, subdirs)
        }

        pub(super) fn measure_dir_tree_with_alloc(
            dir: &Path,
            cancel: Option<&AtomicBool>,
        ) -> (u64, u64, u64) {
            let mut wide = to_extended_wide(dir, None);
            if wide.last() == Some(&0) {
                wide.pop();
            }
            walk_dir_alloc(&mut wide, 0, cancel)
        }

        fn walk_dir_alloc(
            wide_dir: &mut Vec<u16>,
            depth: u32,
            cancel: Option<&AtomicBool>,
        ) -> (u64, u64, u64) {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return (0, 0, 0);
            }
            let base_len = wide_dir.len();
            wide_dir.push(0);
            // SAFETY: `wide_dir` is NUL-terminated UTF-16 (`\\?\...`) and does not follow reparse targets.
            let open_res = unsafe {
                CreateFileW(
                    PCWSTR(wide_dir.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )
            };
            wide_dir.truncate(base_len);

            let handle = match open_res {
                Ok(h) if !h.is_invalid() => HandleGuard(h),
                _ => return (0, 0, 0),
            };

            let mut direct_bytes = 0u64;
            let mut direct_alloc = 0u64;
            let mut direct_files = 0u64;
            let mut subdirs: Vec<Box<[u16]>> = Vec::new();
            let mut fallback_needed = false;

            TLS_CLEAN_DIR_BUF.with(|cell| {
                let mut buf = cell.borrow_mut();
                let buf_bytes = buf.len() * std::mem::size_of::<u64>();
                let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
                let mut first_batch = true;
                let mut iter_count = 0u32;

                loop {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        break;
                    }
                    // SAFETY: `handle.0` is an open directory handle and `buf` is 8-byte aligned.
                    let ok = unsafe {
                        GetFileInformationByHandleEx(
                            handle.0,
                            FileFullDirectoryInfo,
                            buf.as_mut_ptr().cast::<c_void>(),
                            buf_bytes as u32,
                        )
                    };
                    if ok.is_err() {
                        if first_batch {
                            // SAFETY: plain thread-local error query immediately after failed Win32 call.
                            let err = unsafe { GetLastError() };
                            if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                                fallback_needed = true;
                            }
                        }
                        break;
                    }
                    first_batch = false;

                    let base_ptr = buf.as_ptr().cast::<u8>();
                    let mut offset = 0usize;
                    let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
                    while offset + struct_size <= buf_bytes {
                        if (iter_count & 127) == 0
                            && cancel.is_some_and(|c| c.load(Ordering::Relaxed))
                        {
                            return;
                        }
                        iter_count = iter_count.wrapping_add(1);

                        // SAFETY: `offset + size_of::<FILE_FULL_DIR_INFO>() <= buf_bytes`.
                        let info = unsafe {
                            std::ptr::read_unaligned(
                                base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>(),
                            )
                        };
                        let name_byte_len = info.FileNameLength as usize;
                        let name_start = offset + name_field_off;
                        if name_start.saturating_add(name_byte_len) > buf_bytes {
                            break;
                        }
                        let u16_len = name_byte_len / 2;
                        // SAFETY: `name_start + u16_len * 2 <= buf_bytes` and 2-byte aligned.
                        let name_wide = unsafe {
                            std::slice::from_raw_parts(
                                base_ptr.add(name_start).cast::<u16>(),
                                u16_len,
                            )
                        };

                        if !is_dot_slice(name_wide) {
                            let attrs = info.FileAttributes;
                            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                                    subdirs.push(name_wide.into());
                                } else {
                                    let size = u64::try_from(info.EndOfFile).unwrap_or(0);
                                    // `AllocationSize` can legitimately be 0 for small MFT-resident
                                    // files or sparse files; only fall back if the signed field is negative.
                                    let alloc = u64::try_from(info.AllocationSize).unwrap_or(size);
                                    direct_bytes = direct_bytes.saturating_add(size);
                                    direct_alloc = direct_alloc.saturating_add(alloc);
                                    direct_files += 1;
                                }
                            }
                        }

                        let step = info.NextEntryOffset as usize;
                        if step == 0 {
                            break;
                        }
                        offset = match offset.checked_add(step) {
                            Some(next) if next < buf_bytes => next,
                            _ => break,
                        };
                    }
                }
            });
            drop(handle);

            if fallback_needed {
                let path = wide_to_display_path(wide_dir);
                return crate::cleaner::scanner::measure_dir_tree_with_alloc_fast(&path, cancel);
            }

            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) || subdirs.is_empty() {
                return (direct_bytes, direct_alloc, direct_files);
            }

            let next_depth = depth.saturating_add(1);
            let parallelize = (depth < 3 && subdirs.len() > 1) || subdirs.len() >= 8;
            let (sb, sa, sf) = if parallelize {
                let parent_wide: &[u16] = wide_dir.as_slice();
                subdirs
                    .into_par_iter()
                    .map(|sub_wide| {
                        let mut child = Vec::with_capacity(parent_wide.len() + sub_wide.len() + 8);
                        child.extend_from_slice(parent_wide);
                        if child.last() != Some(&BACKSLASH) {
                            child.push(BACKSLASH);
                        }
                        child.extend_from_slice(&sub_wide);
                        walk_dir_alloc(&mut child, next_depth, cancel)
                    })
                    .reduce(
                        || (0u64, 0u64, 0u64),
                        |(b1, a1, f1), (b2, a2, f2)| {
                            (
                                b1.saturating_add(b2),
                                a1.saturating_add(a2),
                                f1.saturating_add(f2),
                            )
                        },
                    )
            } else {
                let mut sb = 0u64;
                let mut sa = 0u64;
                let mut sf = 0u64;
                for sub_wide in subdirs {
                    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        break;
                    }
                    if wide_dir.last() != Some(&BACKSLASH) {
                        wide_dir.push(BACKSLASH);
                    }
                    wide_dir.extend_from_slice(&sub_wide);
                    let (b, a, f) = walk_dir_alloc(wide_dir, next_depth, cancel);
                    wide_dir.truncate(base_len);
                    sb = sb.saturating_add(b);
                    sa = sa.saturating_add(a);
                    sf = sf.saturating_add(f);
                }
                (sb, sa, sf)
            };

            (
                direct_bytes.saturating_add(sb),
                direct_alloc.saturating_add(sa),
                direct_files.saturating_add(sf),
            )
        }
    }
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
        let (eligible, review, file_sizes) = partition_temp(&root);
        assert_eq!(eligible.len(), 3);
        assert_eq!(review.len(), 3);
        assert_eq!(file_sizes.len(), 6);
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
        let developer =
            super::super::developer::discover(Some(&local), Some(&roaming), None, None);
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

        let (bytes, files, samples) =
            crate::cleaner::scanner::scan_path_stats_with_samples(&root, 2, None);
        assert_eq!(bytes, 6600);
        assert_eq!(files, 3);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].name, "huge.cache");
        assert_eq!(samples[0].size_bytes, 5000);
        assert_eq!(samples[1].name, "medium.log");
        assert_eq!(samples[1].size_bytes, 1500);

        let floor = AtomicU64::new(0);
        let fast = fast_scan::scan_target_fast(&root, 2, &floor, None);
        assert!(fast.is_dir);
        assert!(!fast.access_denied);
        assert_eq!(fast.bytes, 6600);
        assert_eq!(fast.files, 3);
        assert_eq!(fast.samples.len(), 2);
        assert_eq!(fast.samples[0].name, "huge.cache");
        assert_eq!(fast.samples[0].size_bytes, 5000);
        assert_eq!(fast.samples[1].name, "medium.log");
        assert_eq!(fast.samples[1].size_bytes, 1500);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn fast_scan_skips_junctions_and_matches_alloc_sizer() {
        let root = make_temp_dir("fast-scan-junction");
        let external = make_temp_dir("fast-scan-external");
        let sub = root.join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(external.join("secret.bin"), vec![9u8; 65_536]).unwrap();
        fs::write(root.join("a.bin"), vec![1u8; 4096]).unwrap();
        fs::write(sub.join("b.bin"), vec![2u8; 8192]).unwrap();
        let junction = root.join("link_out");
        make_junction(&junction, &external);

        let floor = AtomicU64::new(0);
        let fast = fast_scan::scan_target_fast(&root, 10, &floor, None);
        assert!(fast.is_dir);
        assert!(!fast.access_denied);
        assert_eq!(fast.bytes, 4096 + 8192);
        assert_eq!(fast.files, 2);
        assert_eq!(fast.samples.len(), 2);
        assert_eq!(fast.samples[0].name, "b.bin");

        let (logical, alloc, files) =
            fast_scan::measure_dir_tree_with_alloc_full_info(&root, None);
        assert_eq!(logical, 4096 + 8192);
        assert_eq!(files, 2);
        assert!(alloc >= logical);

        // Pre-cancelled fast scan returns empty immediately.
        let cancel = AtomicBool::new(true);
        let cancelled = fast_scan::scan_target_fast(&root, 10, &AtomicU64::new(0), Some(&cancel));
        assert_eq!((cancelled.bytes, cancelled.files), (0, 0));

        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn pre_sized_target_detail_and_parent_cache_preserve_accuracy() {
        let root = make_temp_dir("presized");
        let file = root.join("aged.tmp");
        fs::write(&file, vec![5u8; 2048]).unwrap();

        let mut cache = HashMap::new();
        assert!(is_plain_path_with_parent_cache(&file, &mut cache));
        assert!(cache.contains_key(&root));

        let floor = AtomicU64::new(0);
        let (_, detail, samples, denied) =
            scan_single_target_detail(&file, Some(2048), &floor, None);
        assert!(!denied);
        assert!(!detail.is_dir);
        assert_eq!(detail.size_bytes, 2048);
        assert_eq!(detail.file_count, 1);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].name, "aged.tmp");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_categories_detailed_marks_mid_run_cancel_as_partially_cleaned() {
        let root = make_temp_dir("mid-cancel");
        let f1 = root.join("one.tmp");
        let f2 = root.join("two.tmp");
        fs::write(&f1, vec![1u8; 512]).unwrap();
        fs::write(&f2, vec![2u8; 512]).unwrap();

        // Simulate cancellation raised during category cleanup by using a pre-cancelled atomic
        // after cleaning 1st category vs mid-clean cancellation check:
        let cat = synthetic_cat(
            "browser-cache",
            CleanGroup::BrowsersApps,
            vec![f1.clone(), f2.clone()],
            1024,
            2,
            false,
            false,
            false,
        );
        let cancel = AtomicBool::new(true);
        let res = clean_categories_detailed(
            &[cat],
            &["browser-cache".into()],
            false,
            Some(&cancel),
            |_| {},
        );
        assert!(res.cancelled);
        assert_eq!(
            res.categories[0].status,
            CategoryCleanStatus::SkippedCancelled
        );
        assert!(f1.exists() && f2.exists());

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

    #[expect(
        clippy::too_many_arguments,
        reason = "Compact test fixture builder for CleanCategory unit tests"
    )]
    fn synthetic_cat(
        id: &str,
        group: CleanGroup,
        paths: Vec<PathBuf>,
        size_bytes: u64,
        file_count: u64,
        is_advanced: bool,
        is_recycle_bin: bool,
        requires_admin_hint: bool,
    ) -> CleanCategory {
        CleanCategory {
            id: id.into(),
            name: format!("Cat {id}"),
            description: format!("Desc {id}"),
            group,
            open_path: paths.first().cloned().unwrap_or_default(),
            paths,
            size_bytes,
            file_count,
            volume_bytes: Vec::new(),
            scan_note: None,
            top_items: Vec::new(),
            is_advanced,
            is_recycle_bin,
            requires_admin_hint,
        }
    }

    #[test]
    fn recommended_one_click_ids_safely_gates_moderate_caution_admin_and_recycle_bin() {
        let cats = vec![
            synthetic_cat("browser-cache", CleanGroup::BrowsersApps, vec![], 5000, 10, false, false, false),
            synthetic_cat("aged-user-temp", CleanGroup::WindowsSystem, vec![], 2000, 4, false, false, false),
            synthetic_cat("directx-cache", CleanGroup::WindowsSystem, vec![], 0, 0, false, false, false),
            synthetic_cat("dev-cargo", CleanGroup::GpuDev, vec![], 9000, 50, true, false, false),
            synthetic_cat("user-temp", CleanGroup::WindowsSystem, vec![], 8000, 20, true, false, false),
            synthetic_cat("browser-offline-cache", CleanGroup::BrowsersApps, vec![], 7000, 12, true, false, false),
            synthetic_cat("recycle-bin", CleanGroup::WindowsSystem, vec![], 6000, 5, true, true, false),
            synthetic_cat("win-temp", CleanGroup::WindowsSystem, vec![], 4000, 8, true, false, true),
        ];

        // Default One-Click: Safe non-empty only, sorted descending by size.
        let safe_only = recommended_one_click_ids(&cats, false, false, false);
        assert_eq!(safe_only, vec!["browser-cache", "aged-user-temp"]);

        // Opt-in Moderate includes dev-cargo, still excludes Caution/Recycle/Admin.
        let with_mod = recommended_one_click_ids(&cats, true, false, false);
        assert_eq!(with_mod, vec!["dev-cargo", "browser-cache", "aged-user-temp"]);

        // Opt-in Recycle Bin adds recycle-bin, still excludes active user-temp & offline caches.
        let with_bin = recommended_one_click_ids(&cats, false, true, true);
        assert_eq!(
            with_bin,
            vec!["recycle-bin", "browser-cache", "aged-user-temp"]
        );
    }

    #[test]
    fn deduplicate_assigned_targets_preserves_restrictive_rule_across_case_variants() {
        let entries = vec![
            AssignedTarget {
                category_idx: 0,
                path: PathBuf::from(r"C:\Temp\old.tmp"),
                rule: TargetRule::Any,
            },
            AssignedTarget {
                category_idx: 1,
                path: PathBuf::from(r"c:\temp\OLD.TMP"),
                rule: TargetRule::OldTemp,
            },
        ];
        let out = deduplicate_assigned_targets(entries);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rule, TargetRule::OldTemp);
    }

    #[cfg(windows)]
    #[test]
    fn clean_categories_detailed_reports_per_category_stats_locked_reasons_and_progress() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let root_safe = make_temp_dir("detailed_safe");
        let root_locked = make_temp_dir("detailed_locked");
        let external = make_temp_dir("detailed_external");
        fs::write(external.join("keep.txt"), b"external").unwrap();

        fs::write(root_safe.join("a.bin"), vec![1u8; 1024]).unwrap();
        fs::write(root_safe.join("b.bin"), vec![2u8; 2048]).unwrap();
        let locked_file = root_locked.join("busy.dat");
        fs::write(&locked_file, vec![3u8; 512]).unwrap();
        fs::write(root_locked.join("free.dat"), vec![4u8; 256]).unwrap();
        let junction = root_locked.join("junc");
        make_junction(&junction, &external);

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(&locked_file)
            .unwrap();

        let cats = vec![
            synthetic_cat(
                "browser-cache",
                CleanGroup::BrowsersApps,
                vec![root_safe.clone()],
                3072,
                2,
                false,
                false,
                false,
            ),
            synthetic_cat(
                "app-caches",
                CleanGroup::BrowsersApps,
                vec![root_locked.clone()],
                768,
                2,
                false,
                false,
                false,
            ),
        ];

        let progress_calls = AtomicUsize::new(0);
        let detailed = clean_categories_detailed(
            &cats,
            &["browser-cache".into(), "app-caches".into()],
            false,
            None,
            |_| {
                progress_calls.fetch_add(1, Ordering::Relaxed);
            },
        );

        assert!(!detailed.cancelled);
        assert!(!detailed.dry_run);
        assert_eq!(detailed.total_categories_attempted, 2);
        assert_eq!(detailed.categories_cleaned, 2);
        assert_eq!(detailed.categories_with_skips, 1);
        assert_eq!(detailed.summary.freed_bytes, 3072 + 256);
        assert_eq!(detailed.summary.deleted_files, 3);
        assert_eq!(detailed.summary.skipped_files, 2); // locked file + junction
        assert!(progress_calls.load(Ordering::Relaxed) >= 2);

        let browser_rep = detailed
            .categories
            .iter()
            .find(|c| c.id == "browser-cache")
            .unwrap();
        assert_eq!(browser_rep.status, CategoryCleanStatus::Cleaned);
        assert_eq!(browser_rep.freed_bytes, 3072);
        assert!(browser_rep.skipped_items.is_empty());

        let app_rep = detailed
            .categories
            .iter()
            .find(|c| c.id == "app-caches")
            .unwrap();
        assert_eq!(app_rep.status, CategoryCleanStatus::PartiallyCleaned);
        assert_eq!(app_rep.freed_bytes, 256);
        assert!(app_rep
            .skipped_items
            .iter()
            .any(|item| item.reason == SkippedItemReason::InUseLocked));
        assert!(app_rep
            .skipped_items
            .iter()
            .any(|item| item.reason == SkippedItemReason::ReparsePoint));
        assert!(external.join("keep.txt").exists());

        drop(lock);
        let _ = fs::remove_dir(&junction);
        let _ = fs::remove_dir_all(&root_safe);
        let _ = fs::remove_dir_all(&root_locked);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn run_one_click_clean_cleans_only_safe_targets_and_supports_dry_run_and_cancel() {
        let safe_dir = make_temp_dir("oneclick_safe");
        let caution_dir = make_temp_dir("oneclick_caution");
        fs::write(safe_dir.join("cache.dat"), vec![7u8; 4096]).unwrap();
        fs::write(caution_dir.join("active.dat"), vec![9u8; 8192]).unwrap();

        let cats = vec![
            synthetic_cat(
                "browser-cache",
                CleanGroup::BrowsersApps,
                vec![safe_dir.clone()],
                4096,
                1,
                false,
                false,
                false,
            ),
            synthetic_cat(
                "user-temp",
                CleanGroup::WindowsSystem,
                vec![caution_dir.clone()],
                8192,
                1,
                true,
                false,
                false,
            ),
        ];

        // 1. Pre-cancelled run deletes nothing.
        let cancel = AtomicBool::new(true);
        let cancelled = run_one_click_clean(
            OneClickOptions {
                existing_categories: Some(cats.clone()),
                ..Default::default()
            },
            Some(&cancel),
            |_| {},
        );
        assert!(cancelled.execution.cancelled);
        assert!(safe_dir.join("cache.dat").exists());

        // 2. Dry-run previews safe only and preserves all files.
        let preview = run_one_click_clean(
            OneClickOptions {
                dry_run: true,
                existing_categories: Some(cats.clone()),
                ..Default::default()
            },
            None,
            |_| {},
        );
        assert_eq!(preview.selected_ids, vec!["browser-cache"]);
        assert_eq!(preview.execution.summary.freed_bytes, 4096);
        assert!(safe_dir.join("cache.dat").exists());
        assert!(caution_dir.join("active.dat").exists());

        // 3. Real One-Click cleans safe_dir while leaving caution_dir completely untouched!
        let phases = std::sync::Mutex::new(Vec::new());
        let res = run_one_click_clean(
            OneClickOptions {
                dry_run: false,
                existing_categories: Some(cats),
                ..Default::default()
            },
            None,
            |p| {
                phases.lock().unwrap().push(p.phase);
            },
        );
        assert_eq!(res.selected_ids, vec!["browser-cache"]);
        assert_eq!(res.execution.summary.freed_bytes, 4096);
        assert_eq!(res.execution.summary.deleted_files, 1);
        assert!(!safe_dir.join("cache.dat").exists());
        assert!(caution_dir.join("active.dat").exists());
        assert_eq!(phases.lock().unwrap().last().copied(), Some(CleanPhase::Finished));

        let _ = fs::remove_dir_all(&safe_dir);
        let _ = fs::remove_dir_all(&caution_dir);
    }

    #[test]
    fn describe_target_label_formats_appdata_paths_cleanly() {
        assert_eq!(
            describe_target_label(Path::new(
                r"C:\Users\alice\AppData\Local\Google\Chrome\User Data\Default\Cache"
            )),
            "Chrome · Default · Cache"
        );
        assert_eq!(
            describe_target_label(Path::new(r"C:\Users\alice\AppData\Local\D3DSCache")),
            "D3DSCache"
        );
    }

    #[test]
    fn inspect_category_items_lists_files_and_dirs_sorted_and_honors_limit_and_cancel() {
        let root = make_temp_dir("inspect-items");
        let sub = root.join("sub_cache");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("small.dat"), vec![1u8; 512]).unwrap();
        fs::write(root.join("big.dat"), vec![2u8; 8192]).unwrap();
        fs::write(sub.join("nested_a.bin"), vec![3u8; 3000]).unwrap();
        fs::write(sub.join("nested_b.bin"), vec![4u8; 2000]).unwrap();

        let cat = synthetic_cat(
            "browser-cache",
            CleanGroup::BrowsersApps,
            vec![root.clone()],
            13_512,
            4,
            false,
            false,
            false,
        );

        let full = inspect_category_items(&cat, None, None);
        assert!(!full.cancelled);
        assert!(!full.truncated);
        assert_eq!(full.total_items, 3);
        assert_eq!(full.items.len(), 3);
        assert_eq!(full.total_bytes, 8192 + 5000 + 512);
        // Sorted descending: big.dat (8192), sub_cache (5000, 2 files), small.dat (512)
        assert_eq!(full.items[0].name, "big.dat");
        assert_eq!(full.items[0].size_bytes, 8192);
        assert!(!full.items[0].is_dir);
        assert_eq!(full.items[1].name, "sub_cache");
        assert_eq!(full.items[1].size_bytes, 5000);
        assert_eq!(full.items[1].file_count, 2);
        assert!(full.items[1].is_dir);
        assert_eq!(full.items[2].name, "small.dat");

        // Verify limit & truncation flag
        let limited = inspect_category_items(&cat, Some(2), None);
        assert!(limited.truncated);
        assert_eq!(limited.total_items, 3);
        assert_eq!(limited.items.len(), 2);
        assert_eq!(limited.total_bytes, full.total_bytes);

        // Verify pre-cancel returns immediately with cancelled=true
        let cancel = AtomicBool::new(true);
        let cancelled = inspect_category_items(&cat, None, Some(&cancel));
        assert!(cancelled.cancelled);
        assert!(cancelled.items.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn inspect_category_items_handles_recycle_bin_and_skips_reparse_points() {
        let rb = synthetic_cat(
            "recycle-bin",
            CleanGroup::WindowsSystem,
            Vec::new(),
            12_345,
            3,
            true,
            true,
            false,
        );
        let rb_insp = inspect_category_items(&rb, None, None);
        assert!(rb_insp.note.is_some());
        assert_eq!(rb_insp.total_bytes, 12_345);

        let root = make_temp_dir("inspect-reparse");
        let external = make_temp_dir("inspect-reparse-ext");
        fs::write(external.join("secret.bin"), vec![9u8; 50_000]).unwrap();
        fs::write(root.join("cache.bin"), vec![1u8; 1024]).unwrap();
        let junc = root.join("linked_ext");
        make_junction(&junc, &external);

        let cat = synthetic_cat(
            "app-caches",
            CleanGroup::BrowsersApps,
            vec![root.clone()],
            1024,
            1,
            false,
            false,
            false,
        );
        let insp = inspect_category_items(&cat, None, None);
        assert_eq!(insp.items.len(), 1);
        assert_eq!(insp.items[0].name, "cache.bin");
        assert_eq!(insp.total_bytes, 1024);

        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn advisory_space_hogs_detects_system_wsl_docker_avd_and_ml_stores() {
        let sys_vol = make_temp_dir("adv-sys");
        let local = make_temp_dir("adv-local");
        let home = make_temp_dir("adv-home");

        fs::write(sys_vol.join("hiberfil.sys"), vec![0u8; 8192]).unwrap();
        fs::create_dir_all(sys_vol.join("Windows.old")).unwrap();
        fs::write(sys_vol.join("Windows.old").join("old.dll"), vec![1u8; 4096]).unwrap();

        let docker_disk = local.join(r"Docker\wsl\disk");
        fs::create_dir_all(&docker_disk).unwrap();
        fs::write(docker_disk.join("docker_data.vhdx"), vec![2u8; 16_384]).unwrap();

        let wsl_pkg = local.join(r"Packages\CanonicalGroupLimited.Ubuntu_79rhkp1fndgsc\LocalState");
        fs::create_dir_all(&wsl_pkg).unwrap();
        fs::write(wsl_pkg.join("ext4.vhdx"), vec![3u8; 12_288]).unwrap();

        let avd = home.join(r".android\avd\Pixel_9.avd");
        fs::create_dir_all(&avd).unwrap();
        fs::write(avd.join("userdata-qemu.img"), vec![4u8; 6144]).unwrap();

        let lm = home.join(r".lmstudio\models");
        fs::create_dir_all(&lm).unwrap();
        fs::write(lm.join("model.gguf"), vec![5u8; 2048]).unwrap();

        let custom_wsl = make_temp_dir("advisory_custom_wsl");
        fs::write(custom_wsl.join("ext4.vhdx"), vec![6u8; 20_480]).unwrap();

        let hogs = scan_advisory_space_hogs_in_roots(
            Some(&sys_vol),
            Some(&local),
            Some(&home),
            &[wsl_pkg.clone(), custom_wsl.clone()],
            None,
        );

        // `wsl_pkg` must be deduplicated against the Packages scan; `custom_wsl` must be included!
        assert_eq!(
            hogs.iter()
                .filter(|h| h.kind == AdvisoryHogKind::WslVirtualDisk)
                .count(),
            2
        );
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::WslVirtualDisk && h.size_bytes == 20_480));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::DockerVirtualDisk && h.size_bytes == 16_384));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::WslVirtualDisk && h.size_bytes == 12_288));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::WindowsSystemFile && h.size_bytes == 8192));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::AndroidEmulatorImage && h.size_bytes == 6144));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::WindowsUpgradeBackup && h.size_bytes == 4096));
        assert!(hogs.iter().any(|h| h.kind == AdvisoryHogKind::MlModelStore && h.size_bytes == 2048));
        // Must be sorted descending by size_bytes
        assert!(hogs.windows(2).all(|w| w[0].size_bytes >= w[1].size_bytes));
        assert!(hogs.iter().all(|h| !h.guidance.is_empty()));

        let _ = fs::remove_dir_all(&custom_wsl);
        let _ = fs::remove_dir_all(&sys_vol);
        let _ = fs::remove_dir_all(&local);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn disk_space_accounting_reconciles_used_scanned_and_unaccounted_bytes() {
        let acct = build_disk_space_accounting(
            r"C:\",
            500_000_000_000,
            300_000_000_000,
            200_000_000_000,
            240_000_000_000,
            245_000_000_000,
            false,
            true,
        );
        assert_eq!(acct.unaccounted_system_bytes, 55_000_000_000);
        assert!(acct.explanation.contains("Administrator"));

        let acct_admin = build_disk_space_accounting(
            r"C:\",
            500_000_000_000,
            300_000_000_000,
            200_000_000_000,
            280_000_000_000,
            285_000_000_000,
            true,
            true,
        );
        assert_eq!(acct_admin.unaccounted_system_bytes, 15_000_000_000);
        assert!(acct_admin.explanation.contains("Shadow Copies"));

        // Never underflows if allocated > used
        let acct_zero = build_disk_space_accounting(
            r"D:\",
            100_000,
            50_000,
            50_000,
            60_000,
            65_000,
            true,
            true,
        );
        assert_eq!(acct_zero.unaccounted_system_bytes, 0);
    }

    #[test]
    fn dev_ml_caches_is_moderate_and_excluded_from_default_one_click_safe() {
        let ml_cat = synthetic_cat(
            "dev-ml-caches",
            CleanGroup::GpuDev,
            Vec::new(),
            500_000_000,
            120,
            true,
            false,
            false,
        );
        assert_eq!(ml_cat.safety_tier(), CleanSafetyTier::Moderate);
        assert!(!ml_cat.is_one_click_recommended());
        assert!(recommended_one_click_ids(std::slice::from_ref(&ml_cat), false, false, true).is_empty());
        assert_eq!(
            recommended_one_click_ids(&[ml_cat], true, false, true),
            vec!["dev-ml-caches"]
        );
    }
}
