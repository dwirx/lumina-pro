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

mod drives;
mod mft;
mod scanner;
mod targets;

pub use drives::{
    is_elevated, list_drives, move_to_recycle_bin, open_in_explorer, open_recycle_bin,
    relaunch_as_admin_for_tab,
};
pub use scanner::{scan_disk_tree, DiskTree};
pub use targets::{clean_categories, scan_clean_categories};
