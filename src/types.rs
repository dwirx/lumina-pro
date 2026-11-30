use std::fmt;
use std::path::PathBuf;

/// The underlying mechanism used to control a monitor's brightness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlMethod {
    /// Internal laptop/integrated display controlled via Windows WMI (`root\WMI`).
    Wmi,
    /// External monitor controlled via DDC/CI (`dxva2` physical monitor API).
    DdcCi,
    /// Fallback display brightness controlled via GDI device gamma ramp.
    SoftwareGamma,
}

impl fmt::Display for ControlMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            ControlMethod::Wmi => "WMI",
            ControlMethod::DdcCi => "DDC/CI",
            ControlMethod::SoftwareGamma => "Software",
        };
        f.pad(label)
    }
}

/// Metadata and current brightness state for a single detected monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Stable identifier used to address this monitor (e.g. `"wmi-0"`, `"ddc-0"`, `"gamma-0"`).
    pub id: String,
    /// Human-friendly monitor name shown in CLI and GUI.
    pub name: String,
    /// Normalized brightness percentage (`0..=100`).
    pub brightness: u8,
    /// Minimum normalized brightness percentage (typically `0`).
    pub min: u8,
    /// Maximum normalized brightness percentage (typically `100`).
    pub max: u8,
    /// Control method bound to this monitor.
    pub method: ControlMethod,
    /// Whether this monitor is the Windows primary display.
    pub is_primary: bool,
    /// Windows GDI device name (e.g. `\\.\DISPLAY1`).
    pub device_name: String,
}

/// Errors returned by brightness backend operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrightnessError {
    #[error("monitor not found: {0}")]
    NotFound(String),
    #[error("brightness control unsupported: {0}")]
    Unsupported(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("invalid brightness value {0}: expected 0..=100")]
    InvalidValue(u8),
}

/// Metadata and current state for the active Windows audio output endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInfo {
    /// Human-friendly Windows output device name (e.g. `"Speakers (Realtek Audio)"`).
    pub device_name: String,
    /// Master volume percentage (`0..=100`).
    pub volume: u8,
    /// Whether the active output endpoint is currently muted.
    pub muted: bool,
}

/// Errors returned by audio volume backend operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioError {
    #[error("no audio output device detected")]
    NoDevice,
    #[error("audio backend error: {0}")]
    Backend(String),
    #[error("invalid volume value {0}: expected 0..=100")]
    InvalidValue(u8),
}

/// Summary of a mounted Windows logical drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// Root path string such as `"C:\\"`.
    pub root: String,
    /// Volume label (e.g. `"Windows"` or `"Local Disk"`).
    pub label: String,
    /// Human-readable drive type (e.g. `"Fixed"`, `"Removable"`, `"Network"`).
    pub drive_type: String,
    /// Total capacity in bytes.
    pub total_bytes: u64,
    /// Available free space in bytes.
    pub free_bytes: u64,
    /// Used space in bytes (`total_bytes.saturating_sub(free_bytes)`).
    pub used_bytes: u64,
}

impl DriveInfo {
    /// Returns the percentage of drive space currently used (`0.0..=100.0`).
    pub fn used_percent(&self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        ((self.used_bytes as f64 / self.total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// Scanning engine used to produce a [`crate::cleaner::DiskTree`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ScanEngineKind {
    /// Direct NTFS Master File Table (`$MFT`) volume reader (requires elevation).
    NtfsMft,
    /// Multi-threaded Win32 `FindFirstFileExW` (`FindExInfoBasic` + `LARGE_FETCH`) fallback.
    #[default]
    Win32Parallel,
}

impl fmt::Display for ScanEngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            ScanEngineKind::NtfsMft => "NTFS MFT Turbo",
            ScanEngineKind::Win32Parallel => "Win32 Parallel",
        };
        f.pad(label)
    }
}

/// Logical grouping for CCleaner-style Drive C: cleanup categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CleanGroup {
    WindowsSystem,
    BrowsersApps,
    GpuDev,
}

impl fmt::Display for CleanGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            CleanGroup::WindowsSystem => "Windows System",
            CleanGroup::BrowsersApps => "Browsers & Apps",
            CleanGroup::GpuDev => "GPU & Developer",
        };
        f.pad(label)
    }
}

/// A preview item (largest file or subfolder) discovered inside a [`CleanCategory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanFileSample {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub is_dir: bool,
}

/// A discovered junk/cache cleanup category on Windows (primarily Drive C:).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanCategory {
    /// Stable identifier such as `"user-temp"`, `"browser-cache"`, `"recycle-bin"`.
    pub id: String,
    /// Human-friendly category name.
    pub name: String,
    /// Short explanation of what is cleaned and why it is safe.
    pub description: String,
    /// CCleaner-style category group.
    pub group: CleanGroup,
    /// Representative folder to open in Explorer when inspecting this category.
    pub open_path: PathBuf,
    /// Concrete filesystem paths cleaned by this category (empty for virtual Recycle Bin).
    pub paths: Vec<PathBuf>,
    /// Total reclaimable bytes discovered during scan.
    pub size_bytes: u64,
    /// Total number of files discovered during scan.
    pub file_count: u64,
    /// Estimated logical bytes by drive root. Native caches without a known drive stay unassigned.
    pub volume_bytes: Vec<(String, u64)>,
    /// Scanner limitation or error specific to this category.
    pub scan_note: Option<String>,
    /// Largest files/subfolders inside this category for inline preview before cleaning.
    pub top_items: Vec<CleanFileSample>,
    /// `false` = Safe (checked by default); `true` = Advanced / Developer cache (unchecked by default).
    pub is_advanced: bool,
    /// `true` when this category represents the Windows Recycle Bin (`SHEmptyRecycleBinW`).
    pub is_recycle_bin: bool,
    /// `true` when some items may require Administrator elevation to remove completely.
    pub requires_admin_hint: bool,
}

/// Summary returned after executing (or dry-running) a cleanup pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanExecutionResult {
    pub freed_bytes: u64,
    pub deleted_files: u64,
    pub deleted_dirs: u64,
    pub skipped_files: u64,
    pub duration_ms: u64,
    pub notes: Vec<String>,
    pub system_space: Option<VolumeSpaceChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpaceChange {
    pub root: String,
    pub before: u64,
    pub after: u64,
}

impl VolumeSpaceChange {
    pub fn free_space_change(&self) -> String {
        match self.after.cmp(&self.before) {
            std::cmp::Ordering::Greater => format!("+{}", format_bytes(self.after - self.before)),
            std::cmp::Ordering::Less => format!("−{}", format_bytes(self.before - self.after)),
            std::cmp::Ordering::Equal => format_bytes(0),
        }
    }
}

/// High-level file category used for WizTree-style color coding and extension breakdowns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FileCategory {
    Video,
    Audio,
    Image,
    Archive,
    Executable,
    Document,
    Code,
    DiskImage,
    System,
    #[default]
    Other,
}

impl fmt::Display for FileCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            FileCategory::Video => "Video",
            FileCategory::Audio => "Audio",
            FileCategory::Image => "Image",
            FileCategory::Archive => "Archive",
            FileCategory::Executable => "Executable",
            FileCategory::Document => "Document",
            FileCategory::Code => "Code",
            FileCategory::DiskImage => "Disk Image",
            FileCategory::System => "System",
            FileCategory::Other => "Other",
        };
        f.pad(label)
    }
}

/// Classifies a file extension (with or without leading `.`, case-insensitive) into a [`FileCategory`].
pub fn classify_extension(ext: &str) -> FileCategory {
    let cleaned = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    match cleaned.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg"
        | "mts" | "m2ts" | "3gp" => FileCategory::Video,

        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "aiff" | "mid"
        | "midi" => FileCategory::Audio,

        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" | "tif" | "tiff"
        | "psd" | "heic" | "avif" | "raw" | "cr2" | "nef" | "dds" | "tga" => FileCategory::Image,

        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst" | "cab" | "tgz" | "lz4"
        | "pak" | "jar" | "war" => FileCategory::Archive,

        "exe" | "msi" | "dll" | "bat" | "cmd" | "ps1" | "com" | "appx" | "msix" | "scr"
        | "ocx" | "so" | "dylib" => FileCategory::Executable,

        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "rtf" | "odt"
        | "ods" | "odp" | "csv" | "md" | "epub" | "chm" => FileCategory::Document,

        "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "cs" | "java" | "py" | "js" | "jsx" | "ts"
        | "tsx" | "go" | "rb" | "php" | "swift" | "kt" | "html" | "htm" | "css" | "scss"
        | "json" | "yaml" | "yml" | "toml" | "xml" | "sql" | "sh" | "lua" | "zig" | "vue"
        | "svelte" => FileCategory::Code,

        "iso" | "img" | "vhd" | "vhdx" | "vmdk" | "vdi" | "qcow2" | "wim" | "esd" | "dmg"
        | "bin" => FileCategory::DiskImage,

        "sys" | "tmp" | "log" | "dmp" | "etl" | "evtx" | "dat" | "reg" | "ini" | "cfg"
        | "inf" | "cat" | "mui" | "lnk" | "pf" | "db" | "sqlite" | "sqlite3" | "pdb" | "lib"
        | "obj" => FileCategory::System,

        _ => FileCategory::Other,
    }
}

/// Aggregated space statistics for a single file extension across a scanned [`crate::cleaner::DiskTree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionStat {
    /// Lowercase extension without leading dot (or `"(no ext)"` for extensionless files).
    pub ext: String,
    pub size_bytes: u64,
    pub file_count: u64,
    pub category: FileCategory,
}

/// A single file match returned by WizTree-style instant file search (`DiskTree::top_files`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSearchItem {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub ext: String,
    pub category: FileCategory,
    pub modified_unix: u64,
}

/// A single directory or file entry returned from a scanned [`crate::cleaner::DiskTree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskEntry {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub file_count: u64,
    pub dir_count: u64,
    pub is_dir: bool,
    pub modified_unix: u64,
    pub category: FileCategory,
}

/// Shared progress snapshot updated while scanning a drive or folder tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub files_scanned: u64,
    pub dirs_scanned: u64,
    pub bytes_scanned: u64,
    pub elapsed_ms: u64,
    pub current_path: String,
    pub engine: ScanEngineKind,
    pub finished: bool,
    pub cancelled: bool,
}

/// Errors returned by disk scanning, cleanup, or Explorer launch operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CleanerError {
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("operation cancelled")]
    Cancelled,
}

/// Formats a byte count into a compact, human-readable string (`B`, `KB`, `MB`, `GB`, `TB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit_idx = 0usize;
    while value >= 1024.0 && unit_idx + 1 < UNITS.len() {
        value /= 1024.0;
        unit_idx += 1;
    }

    if value < 10.0 {
        format!("{value:.2} {}", UNITS[unit_idx])
    } else if value < 100.0 {
        format!("{value:.1} {}", UNITS[unit_idx])
    } else {
        format!("{value:.0} {}", UNITS[unit_idx])
    }
}

// Contract implemented by `crate::backend::BrightnessManager` (in `src/backend/mod.rs`):
//
// pub struct BrightnessManager { ... } // must be `Send`
// impl BrightnessManager {
//     pub fn new() -> Self;
//     pub fn refresh(&mut self) -> Result<Vec<MonitorInfo>, BrightnessError>;
//     pub fn monitors(&self) -> &[MonitorInfo];
//     pub fn set_brightness(&mut self, monitor_id: &str, percent: u8) -> Result<u8, BrightnessError>;
//     pub fn set_all_brightness(&mut self, percent: u8) -> Vec<(String, Result<u8, BrightnessError>)>;
//     pub fn adjust_brightness(&mut self, monitor_id: &str, delta: i16) -> Result<u8, BrightnessError>;
//     pub fn reset_software_gamma(&mut self) -> Result<(), BrightnessError>;
// }
//
// Contract implemented by `crate::backend::AudioManager` (re-exported from `src/backend/mod.rs`):
//
// pub struct AudioManager { ... } // must be `Send`
// impl AudioManager {
//     pub fn new() -> Self;
//     pub fn refresh(&mut self) -> Result<AudioInfo, AudioError>;
//     pub fn info(&self) -> Option<&AudioInfo>;
//     pub fn set_volume(&mut self, percent: u8) -> Result<AudioInfo, AudioError>;
//     pub fn adjust_volume(&mut self, delta: i16) -> Result<AudioInfo, AudioError>;
//     pub fn set_muted(&mut self, muted: bool) -> Result<AudioInfo, AudioError>;
//     pub fn toggle_mute(&mut self) -> Result<AudioInfo, AudioError>;
// }
//
// Contract implemented by `crate::cleaner` (in `src/cleaner/mod.rs`):
//
// pub fn list_drives() -> Vec<DriveInfo>;
// pub fn open_in_explorer(path: &std::path::Path) -> Result<(), CleanerError>;
// pub fn open_recycle_bin() -> Result<(), CleanerError>;
// pub fn is_elevated() -> bool;
// pub fn relaunch_as_admin() -> Result<(), CleanerError>;
// pub fn move_to_recycle_bin(path: &std::path::Path) -> Result<(), CleanerError>;
// pub fn scan_clean_categories(cancel: Option<&std::sync::atomic::AtomicBool>) -> Vec<CleanCategory>;
// pub fn clean_categories(
//     categories: &[CleanCategory],
//     selected_ids: &[String],
//     dry_run: bool,
//     cancel: Option<&std::sync::atomic::AtomicBool>,
// ) -> CleanExecutionResult;
//
// pub struct DiskTree { ... } // must be `Send + Sync`
// impl DiskTree {
//     pub fn root(&self) -> &std::path::Path;
//     pub fn engine(&self) -> ScanEngineKind;
//     pub fn total_bytes(&self) -> u64;
//     pub fn total_allocated_bytes(&self) -> u64;
//     pub fn total_files(&self) -> u64;
//     pub fn total_dirs(&self) -> u64;
//     pub fn duration_ms(&self) -> u64;
//     pub fn children_of(&self, dir: &std::path::Path) -> Vec<DiskEntry>; // sorted descending by size
//     pub fn extension_stats(&self) -> &[ExtensionStat]; // sorted descending by size_bytes
//     pub fn top_files(
//         &self,
//         query: &str,
//         ext_filter: Option<&str>,
//         limit: usize,
//     ) -> Vec<FileSearchItem>; // instant search (substring & *.ext), sorted descending by size_bytes
//     pub fn treemap_entries(&self, dir: &std::path::Path, limit: usize) -> Vec<DiskEntry>;
// }
//
// pub fn scan_disk_tree(
//     root: &std::path::Path,
//     progress: std::sync::Arc<std::sync::Mutex<ScanProgress>>,
//     cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
// ) -> Result<DiskTree, CleanerError>;
//
// Contract implemented by `crate::ui` (in `src/ui/mod.rs`):
//
// pub fn run_gui(
//     brightness: crate::backend::BrightnessManager,
//     audio: crate::backend::AudioManager,
// ) -> anyhow::Result<()>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_covers_all_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(10 * 1024), "10.0 KB");
        assert_eq!(format_bytes(512 * 1024), "512 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(2_630_667_469), "2.45 GB");
        assert_eq!(format_bytes(1024u64.pow(4)), "1.00 TB");
    }

    #[test]
    fn drive_info_used_percent_handles_zero_and_normal_totals() {
        let empty = DriveInfo {
            root: "X:\\".into(),
            label: "Empty".into(),
            drive_type: "Fixed".into(),
            total_bytes: 0,
            free_bytes: 0,
            used_bytes: 0,
        };
        assert_eq!(empty.used_percent(), 0.0);

        let half = DriveInfo {
            root: "C:\\".into(),
            label: "Windows".into(),
            drive_type: "Fixed".into(),
            total_bytes: 1000,
            free_bytes: 250,
            used_bytes: 750,
        };
        assert!((half.used_percent() - 75.0).abs() < 0.01);
    }

    #[test]
    fn classify_extension_handles_dots_case_and_all_categories() {
        assert_eq!(classify_extension("mp4"), FileCategory::Video);
        assert_eq!(classify_extension(".MKV"), FileCategory::Video);
        assert_eq!(classify_extension("flac"), FileCategory::Audio);
        assert_eq!(classify_extension(".PNG"), FileCategory::Image);
        assert_eq!(classify_extension("7z"), FileCategory::Archive);
        assert_eq!(classify_extension(".exe"), FileCategory::Executable);
        assert_eq!(classify_extension("PDF"), FileCategory::Document);
        assert_eq!(classify_extension(".rs"), FileCategory::Code);
        assert_eq!(classify_extension("tsx"), FileCategory::Code);
        assert_eq!(classify_extension("vhdx"), FileCategory::DiskImage);
        assert_eq!(classify_extension(".sys"), FileCategory::System);
        assert_eq!(classify_extension("unknown_ext"), FileCategory::Other);
        assert_eq!(classify_extension(""), FileCategory::Other);
    }
}
