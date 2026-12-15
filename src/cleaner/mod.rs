//! Ultra-fast Windows Drive C: Cleaner (CCleaner+) & Hybrid NTFS MFT / Parallel Disk Analyzer (WizTree Pro).
//!
//! - [`drives`]: Win32 logical drive enumeration, Windows Explorer launching, Admin elevation
//!   helpers, and safe `SHFileOperationW` Recycle Bin deletion.
//! - [`mft`]: Direct NTFS Master File Table (`$MFT`) volume reader (NTFS MFT Turbo engine).
//! - [`scanner`]: Hybrid NTFS MFT + multi-threaded `rayon` / Win32 `FindFirstFileExW` disk scanner
//!   with compact [`DiskTree`], instant `<1ms` drill-down, extension analytics, treemap data, and
//!   instant file search.
//! - [`targets`]: Dynamic CCleaner+ category discovery with inline largest-item previews,
//!   Recycle Bin integration, and safe parallel deletion engine.

mod analyze;
mod cache_catalog;
mod deep_catalog;
mod delivery;
mod developer;
mod drives;
pub(crate) mod finder;
mod mft;
pub mod project;
mod scanner;
pub(crate) mod storage_inventory;
pub(crate) mod storage_review;
pub(crate) mod system_cleanup;
mod targets;

pub use analyze::{file_context, find_file_users, is_analyze_recyclable, recycle_analyze_items};
pub(crate) use cache_catalog::{is_local_absolute, is_plain_path, is_reparse};
pub(crate) use drives::system_volume;
#[cfg(windows)]
pub(crate) use drives::windows_system_directory;
pub(crate) use targets::volume_estimates;
pub use drives::{
    is_elevated, list_drives, move_to_recycle_bin, open_in_explorer, open_recycle_bin,
    relaunch_as_admin_for_tab,
};
pub use scanner::{scan_disk_tree, DiskTree};
#[cfg(test)]
pub(crate) use scanner::disk_tree_for_tests;
pub use targets::{
    clean_categories, clean_categories_detailed, compute_disk_space_accounting,
    inspect_category_items, open_windows_disk_cleanup, recommended_one_click_ids,
    run_one_click_clean, scan_advisory_space_hogs, scan_clean_categories, scan_clean_report,
    scan_deep_analysis, supported_cache_locations,
};
