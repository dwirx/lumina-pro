//! Direct NTFS Master File Table (`$MFT`) volume scanner.
//!
//! Reads the raw NTFS `$MFT` extents sequentially in large aligned chunks via Win32
//! volume handles (`\\.\X:` + `FSCTL_GET_NTFS_VOLUME_DATA` + `$MFT` Record 0 data runs)
//! and parses MFT records in parallel across CPU cores with `rayon`.
//!
//! On non-admin launches (`ERROR_ACCESS_DENIED`) or non-NTFS volumes, returns a typed
//! [`MftError`] so [`crate::cleaner::scanner`] can fall back seamlessly to the parallel
//! Win32 `FindFirstFileExW` scanner.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::types::{ScanEngineKind, ScanProgress};

/// NTFS standard MFT record number for the volume root directory (`X:\`).
pub const NTFS_ROOT_RECORD_ID: u64 = 5;

/// First non-metafile MFT record number in NTFS (`0..16` are reserved system metafiles).
const NTFS_FIRST_USER_RECORD_ID: u64 = 16;

/// Magic bytes (`"FILE"`) at offset 0 of every valid NTFS MFT file record segment.
const MFT_RECORD_MAGIC: [u8; 4] = *b"FILE";

/// MFT record header flag: record is currently allocated / in-use (not deleted).
const MFT_FLAG_IN_USE: u16 = 0x0001;
/// MFT record header flag: record is a directory (`FILE_FILE_NAME_INDEX_PRESENT`).
const MFT_FLAG_DIRECTORY: u16 = 0x0002;
/// Reparse-point bit (checked on both record flags and Win32 file attributes).
const FILE_ATTR_REPARSE_POINT_U32: u32 = 0x0000_0400;
const MFT_FLAG_REPARSE_U16: u16 = 0x0400;

/// NTFS attribute type identifiers.
const ATTR_TYPE_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_TYPE_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_TYPE_FILE_NAME: u32 = 0x30;
const ATTR_TYPE_DATA: u32 = 0x80;
const ATTR_TYPE_REPARSE_POINT: u32 = 0xC0;
const ATTR_TYPE_END: u32 = 0xFFFF_FFFF;

/// Attribute flags for compressed (`0x0001`) or sparse (`0x8000`) non-resident `$DATA`.
const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_SPARSE: u16 = 0x8000;

/// Mask extracting the 48-bit MFT record number from a 64-bit NTFS file reference.
const FILE_REF_RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Difference between the Windows FILETIME epoch (`1601-01-01`) and Unix epoch (`1970-01-01`)
/// in 100-nanosecond ticks.
pub const FILETIME_UNIX_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;

/// Number of 100-nanosecond FILETIME ticks per second.
pub const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;

/// Target I/O buffer size (8 MiB) for sequential `$MFT` chunk reads.
#[cfg(windows)]
const MFT_READ_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Errors returned by [`scan_ntfs_volume`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MftError {
    #[error("access denied opening volume (run as Administrator for NTFS MFT Turbo)")]
    AccessDenied,
    #[error("volume is not NTFS")]
    NotNtfs,
    #[error("scan cancelled")]
    Cancelled,
    #[error("MFT I/O error: {0}")]
    Io(String),
}

/// Compact summary of a single live, non-reparse NTFS file or directory extracted from `$MFT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftRecordSummary {
    /// 48-bit NTFS MFT file record number.
    pub record_id: u64,
    /// 48-bit NTFS MFT record number of the parent directory (`5` = volume root `X:\`).
    pub parent_id: u64,
    /// Preferred filename (`Win32` / `Win32&DOS` / `POSIX` preferred over DOS 8.3), shared as
    /// `Arc<str>` straight into `DiskTree` and `SpaceTree` with zero extra copies.
    pub name: Arc<str>,
    /// Logical file size in bytes (`0` for directories).
    pub size_bytes: u64,
    /// On-disk allocated bytes (`0` for directories).
    pub allocated_bytes: u64,
    /// Last-modified timestamp in seconds since the Unix epoch (`1970-01-01T00:00:00Z`).
    pub modified_unix: u64,
    /// `true` when this MFT record represents a directory.
    pub is_dir: bool,
}

/// Complete result of a direct NTFS `$MFT` volume scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftScanOutput {
    /// All live, non-reparse user files and directories (direct root children have `parent_id == 5`).
    pub records: Vec<MftRecordSummary>,
    /// Wall-clock scan duration in milliseconds.
    pub duration_ms: u64,
}

/// A single decoded extent from an NTFS non-resident attribute data runlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DataRun {
    /// Starting Logical Cluster Number, or `None` for a sparse (unallocated) run.
    pub lcn: Option<u64>,
    /// Number of clusters covered by this run.
    pub cluster_count: u64,
}

/// Internal parsed representation of a single MFT record before extension merging and final filtering.
#[derive(Debug, Clone)]
struct ParsedRecord {
    record_id: u64,
    base_record_id: u64,
    parent_id: u64,
    name: Option<Arc<str>>,
    name_priority: u8,
    size_bytes: u64,
    allocated_bytes: u64,
    has_unnamed_data: bool,
    fn_size_bytes: u64,
    fn_allocated_bytes: u64,
    modified_unix: u64,
    is_dir: bool,
    is_reparse: bool,
    /// Tag from the `$REPARSE_POINT` attribute (0 when unknown).
    reparse_tag: u32,
    /// Allocation of the `WofCompressedData` stream (CompactOS-compressed files keep their
    /// data there while the main stream is empty and sparse).
    wof_allocated_bytes: u64,
}

/// Converts a Windows `FILETIME` (100-ns intervals since 1601-01-01 UTC) to Unix seconds.
///
/// Timestamps before the Unix epoch (`1970-01-01`) saturate cleanly to `0`.
#[inline]
pub fn filetime_to_unix_secs(filetime: u64) -> u64 {
    filetime.saturating_sub(FILETIME_UNIX_EPOCH_DIFF_100NS) / FILETIME_TICKS_PER_SEC
}

/// Assigns priority to an NTFS `$FILE_NAME` namespace byte so long Windows/POSIX names
/// always win over 8.3 DOS short names.
#[inline]
fn namespace_priority(namespace: u8) -> u8 {
    match namespace {
        3 => 4, // Win32 & DOS
        1 => 3, // Win32
        0 => 2, // POSIX
        2 => 1, // DOS 8.3 short name
        _ => 0,
    }
}

#[inline]
fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[inline]
fn read_u64_le(buf: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// Applies NTFS Update Sequence Array (USA) fixups in place to a single MFT record buffer.
///
/// Verifies all offsets, counts, and per-sector USN signatures before patching the last 2 bytes
/// of each sector with their original saved values. Returns `false` if the record header or USA
/// is malformed or a sector tail does not match the USN (torn write).
pub(crate) fn apply_usa_fixups(record: &mut [u8], sector_size_hint: usize) -> bool {
    if record.len() < 48 || record[0..4] != MFT_RECORD_MAGIC {
        return false;
    }

    let Some(usa_offset) = read_u16_le(record, 0x04).map(usize::from) else {
        return false;
    };
    let Some(usa_count) = read_u16_le(record, 0x06).map(usize::from) else {
        return false;
    };

    if usa_count == 0 {
        return false;
    }

    let Some(usa_byte_len) = usa_count.checked_mul(2) else {
        return false;
    };
    let Some(usa_end) = usa_offset.checked_add(usa_byte_len) else {
        return false;
    };
    if usa_offset < 42 || usa_end > record.len() {
        return false;
    }

    let Some(usn) = read_u16_le(record, usa_offset) else {
        return false;
    };

    let num_sectors = usa_count - 1;
    if num_sectors == 0 {
        return true;
    }

    // NTFS MFT fixup blocks are 512 bytes for standard 1024-byte records (even on 4K drives),
    // and otherwise evenly divide the record length into `num_sectors` blocks.
    let stride = if record.len().is_multiple_of(num_sectors) {
        let candidate = record.len() / num_sectors;
        if candidate >= 512 {
            candidate
        } else {
            sector_size_hint.max(512)
        }
    } else {
        sector_size_hint.max(512)
    };

    for sector_idx in 0..num_sectors {
        let Some(sector_end) = (sector_idx + 1).checked_mul(stride) else {
            return false;
        };
        if sector_end < 2 || sector_end > record.len() {
            return false;
        }

        let fixup_pos = usa_offset + 2 + sector_idx * 2;
        let Some(orig_low) = record.get(fixup_pos).copied() else {
            return false;
        };
        let Some(orig_high) = record.get(fixup_pos + 1).copied() else {
            return false;
        };

        let tail_offset = sector_end - 2;
        let Some(sector_tail) = read_u16_le(record, tail_offset) else {
            return false;
        };
        if sector_tail != usn {
            return false;
        }

        record[tail_offset] = orig_low;
        record[tail_offset + 1] = orig_high;
    }

    true
}

/// Decodes an NTFS non-resident attribute data runlist (mapping pairs) into a list of [`DataRun`]s.
///
/// Supports multi-extent runs, signed positive/negative LCN deltas, and sparse runs (`off_size == 0`).
pub(crate) fn decode_data_runs(runs: &[u8]) -> Result<Vec<DataRun>, MftError> {
    let mut result = Vec::new();
    let mut pos = 0usize;
    let mut current_lcn: i64 = 0;

    while pos < runs.len() {
        let header = runs[pos];
        pos += 1;

        if header == 0x00 {
            break;
        }

        let len_size = usize::from(header & 0x0F);
        let off_size = usize::from((header >> 4) & 0x0F);

        if len_size == 0 || len_size > 8 || off_size > 8 {
            return Err(MftError::Io(format!(
                "invalid NTFS data run header 0x{header:02x}"
            )));
        }

        let Some(next_pos) = pos
            .checked_add(len_size)
            .and_then(|p| p.checked_add(off_size))
        else {
            return Err(MftError::Io("NTFS data run offset overflow".into()));
        };
        if next_pos > runs.len() {
            return Err(MftError::Io("truncated NTFS data runlist".into()));
        }

        let mut len_bytes = [0u8; 8];
        len_bytes[..len_size].copy_from_slice(&runs[pos..pos + len_size]);
        let cluster_count = u64::from_le_bytes(len_bytes);
        pos += len_size;

        let lcn = if off_size == 0 {
            None
        } else {
            let sign_fill = if (runs[pos + off_size - 1] & 0x80) != 0 {
                0xFF
            } else {
                0x00
            };
            let mut off_bytes = [sign_fill; 8];
            off_bytes[..off_size].copy_from_slice(&runs[pos..pos + off_size]);
            let delta = i64::from_le_bytes(off_bytes);
            pos += off_size;

            current_lcn = current_lcn
                .checked_add(delta)
                .ok_or_else(|| MftError::Io("NTFS data run LCN overflow".into()))?;
            if current_lcn < 0 {
                return Err(MftError::Io(format!(
                    "negative NTFS LCN ({current_lcn}) in data runlist"
                )));
            }
            Some(current_lcn as u64)
        };

        if cluster_count > 0 {
            result.push(DataRun { lcn, cluster_count });
        }
    }

    Ok(result)
}

type VcnRunList = Vec<(u64, Vec<DataRun>)>;

/// Extracts unnamed non-resident `$DATA` (`0x80`) runs (tagged with their `LowestVcn`) and
/// optional `$ATTRIBUTE_LIST` (`0x20`) `$DATA` extension record IDs from a fixup-applied MFT
/// record (used on `$MFT` Record 0).
#[cfg(test)]
fn extract_mft_data_runs_and_ext_ids(record: &[u8]) -> Result<(Vec<DataRun>, Vec<u64>), MftError> {
    let (vcn_runs, ext_ids) = extract_mft_vcn_runs_and_ext_ids(record)?;
    let runs = vcn_runs.into_iter().flat_map(|(_, runs)| runs).collect();
    Ok((runs, ext_ids))
}

fn extract_mft_vcn_runs_and_ext_ids(record: &[u8]) -> Result<(VcnRunList, Vec<u64>), MftError> {
    if record.len() < 48 || record[0..4] != MFT_RECORD_MAGIC {
        return Err(MftError::NotNtfs);
    }

    let first_attr_offset = read_u16_le(record, 0x14).unwrap_or(0) as usize;
    let bytes_in_use = read_u32_le(record, 0x18).unwrap_or(0) as usize;
    let limit = if bytes_in_use >= 48 && bytes_in_use <= record.len() {
        bytes_in_use
    } else {
        record.len()
    };

    if first_attr_offset < 42 || first_attr_offset >= limit {
        return Err(MftError::Io("invalid $MFT Record 0 attribute offset".into()));
    }

    let mut vcn_runs = Vec::new();
    let mut ext_record_ids = Vec::new();
    let mut offset = first_attr_offset;

    while offset + 8 <= limit {
        let Some(attr_type) = read_u32_le(record, offset) else {
            break;
        };
        if attr_type == ATTR_TYPE_END {
            break;
        }
        let Some(attr_len) = read_u32_le(record, offset + 4).map(|v| v as usize) else {
            break;
        };
        if attr_len < 16 {
            break;
        }
        let Some(attr_end) = offset.checked_add(attr_len) else {
            break;
        };
        if attr_end > limit {
            break;
        }

        let attr = &record[offset..attr_end];
        let non_resident = attr[0x08];
        let name_len = attr[0x09];

        if attr_type == ATTR_TYPE_DATA && name_len == 0 && non_resident != 0 && attr.len() >= 64 {
            let lowest_vcn = read_u64_le(attr, 0x10).unwrap_or(0);
            let mapping_offset = read_u16_le(attr, 0x20).unwrap_or(0) as usize;
            if mapping_offset >= 64 && mapping_offset < attr.len() {
                let decoded = decode_data_runs(&attr[mapping_offset..])?;
                vcn_runs.push((lowest_vcn, decoded));
            }
        } else if attr_type == ATTR_TYPE_ATTRIBUTE_LIST && non_resident == 0 && attr.len() >= 24 {
            let val_len = read_u32_le(attr, 0x10).unwrap_or(0) as usize;
            let val_off = read_u16_le(attr, 0x14).unwrap_or(0) as usize;
            if let Some(val_end) = val_off.checked_add(val_len) {
                if val_end <= attr.len() {
                    let list = &attr[val_off..val_end];
                    let mut p = 0usize;
                    while p + 26 <= list.len() {
                        let entry_type = read_u32_le(list, p).unwrap_or(0);
                        let entry_len = read_u16_le(list, p + 4).unwrap_or(0) as usize;
                        let entry_name_len = list[p + 6];
                        if entry_len < 26 || p + entry_len > list.len() {
                            break;
                        }
                        if entry_type == ATTR_TYPE_DATA && entry_name_len == 0 {
                            if let Some(ref_val) = read_u64_le(list, p + 16) {
                                let ext_id = ref_val & FILE_REF_RECORD_MASK;
                                if ext_id != 0 && !ext_record_ids.contains(&ext_id) {
                                    ext_record_ids.push(ext_id);
                                }
                            }
                        }
                        p += entry_len;
                    }
                }
            }
        }

        offset = attr_end;
    }

    vcn_runs.sort_by_key(|(vcn, _)| *vcn);
    Ok((vcn_runs, ext_record_ids))
}

/// Decodes an NTFS UTF-16LE `$FILE_NAME` byte slice directly into a shared `Arc<str>` with a
/// zero-intermediate-allocation stack fast-path for pure ASCII filenames (>99% of entries).
#[inline]
fn decode_utf16_le_to_arc_str(utf16_le: &[u8]) -> Arc<str> {
    let chunks = utf16_le.as_chunks::<2>().0;
    if chunks.is_empty() {
        return Arc::from("");
    }
    let mut ascii = [0u8; 256];
    if chunks.len() <= ascii.len() {
        let mut all_ascii = true;
        for (dst, &[lo, hi]) in ascii[..chunks.len()].iter_mut().zip(chunks) {
            if hi != 0 || lo >= 0x80 {
                all_ascii = false;
                break;
            }
            *dst = lo;
        }
        if all_ascii {
            if let Ok(s) = std::str::from_utf8(&ascii[..chunks.len()]) {
                return Arc::from(s);
            }
        }
    }
    // Non-ASCII fallback: NTFS `$FILE_NAME` length is a u8 (<= 255 UTF-16 code units).
    let mut units = [0u16; 256];
    let count = chunks.len().min(units.len());
    for (dst, &c) in units[..count].iter_mut().zip(&chunks[..count]) {
        *dst = u16::from_le_bytes(c);
    }
    Arc::from(String::from_utf16_lossy(&units[..count]))
}

/// Parses a single raw MFT record buffer in place (mutating the owned chunk slice directly for
/// USA fixups — zero 1024-byte stack copy per record across `rayon` threads).
///
/// Returns `None` for deleted, unused, corrupted, or non-`FILE` records.
fn parse_raw_mft_record_in_place(
    raw: &mut [u8],
    record_id: u64,
    sector_size_hint: usize,
) -> Option<ParsedRecord> {
    if raw.len() < 48 || raw[0..4] != MFT_RECORD_MAGIC {
        return None;
    }

    // Fast-path skip for deleted/unused records before applying USA fixups.
    let flags = read_u16_le(raw, 0x16)?;
    if (flags & MFT_FLAG_IN_USE) == 0 {
        return None;
    }

    if !apply_usa_fixups(raw, sector_size_hint) {
        return None;
    }
    parse_fixed_mft_record(raw, record_id)
}

/// Test helper that parses an immutable raw MFT record buffer by copying into a local buffer first.
#[cfg(test)]
fn parse_raw_mft_record(
    raw: &[u8],
    record_id: u64,
    sector_size_hint: usize,
) -> Option<ParsedRecord> {
    if raw.len() == 1024 {
        let mut local = [0u8; 1024];
        local.copy_from_slice(raw);
        parse_raw_mft_record_in_place(&mut local, record_id, sector_size_hint)
    } else {
        let mut local = raw.to_vec();
        parse_raw_mft_record_in_place(&mut local, record_id, sector_size_hint)
    }
}

/// Parses an MFT record that has already passed USA fixup restoration.
fn parse_fixed_mft_record(record: &[u8], record_id: u64) -> Option<ParsedRecord> {
    if record.len() < 48 || record[0..4] != MFT_RECORD_MAGIC {
        return None;
    }

    let first_attr_offset = read_u16_le(record, 0x14)? as usize;
    let flags = read_u16_le(record, 0x16)?;
    if (flags & MFT_FLAG_IN_USE) == 0 {
        return None;
    }

    let bytes_in_use = read_u32_le(record, 0x18)? as usize;
    let limit = if bytes_in_use >= 48 && bytes_in_use <= record.len() {
        bytes_in_use
    } else {
        record.len()
    };

    if first_attr_offset < 42 || first_attr_offset >= limit {
        return None;
    }

    let base_record_id = read_u64_le(record, 0x20)? & FILE_REF_RECORD_MASK;
    let is_dir = (flags & MFT_FLAG_DIRECTORY) != 0;
    let mut is_reparse = (flags & MFT_FLAG_REPARSE_U16) != 0;

    let mut parent_id = 0u64;
    // Defer UTF-16 -> Arc<str> decoding until after the attribute loop so discarded DOS 8.3
    // short names never allocate when a Win32/POSIX name follows in the same record.
    let mut best_name_utf16: &[u8] = &[];
    let mut name_priority = 0u8;
    let mut size_bytes = 0u64;
    let mut allocated_bytes = 0u64;
    let mut has_unnamed_data = false;
    let mut fn_size_bytes = 0u64;
    let mut fn_allocated_bytes = 0u64;
    let mut modified_unix = 0u64;
    let mut si_modified_set = false;
    let mut reparse_tag = 0u32;
    let mut wof_allocated_bytes = 0u64;

    let mut offset = first_attr_offset;

    while offset + 8 <= limit {
        let Some(attr_type) = read_u32_le(record, offset) else {
            break;
        };
        if attr_type == ATTR_TYPE_END {
            break;
        }
        let Some(attr_len) = read_u32_le(record, offset + 4).map(|v| v as usize) else {
            break;
        };
        if attr_len < 16 {
            break;
        }
        let Some(attr_end) = offset.checked_add(attr_len) else {
            break;
        };
        if attr_end > limit {
            break;
        }

        let attr = &record[offset..attr_end];
        let non_resident = attr[0x08];
        let name_len = attr[0x09];
        let attr_flags = read_u16_le(attr, 0x0C).unwrap_or(0);

        match attr_type {
            ATTR_TYPE_STANDARD_INFORMATION if non_resident == 0 && attr.len() >= 24 => {
                let val_len = read_u32_le(attr, 0x10).unwrap_or(0) as usize;
                let val_off = read_u16_le(attr, 0x14).unwrap_or(0) as usize;
                if let Some(val_end) = val_off.checked_add(val_len) {
                    if val_end <= attr.len() {
                        let val = &attr[val_off..val_end];
                        if let Some(mod_ft) = read_u64_le(val, 0x08) {
                            modified_unix = filetime_to_unix_secs(mod_ft);
                            si_modified_set = true;
                        }
                        if let Some(file_attrs) = read_u32_le(val, 0x20) {
                            if (file_attrs & FILE_ATTR_REPARSE_POINT_U32) != 0 {
                                is_reparse = true;
                            }
                        }
                    }
                }
            }
            ATTR_TYPE_FILE_NAME if non_resident == 0 && attr.len() >= 24 => {
                let val_len = read_u32_le(attr, 0x10).unwrap_or(0) as usize;
                let val_off = read_u16_le(attr, 0x14).unwrap_or(0) as usize;
                if let Some(val_end) = val_off.checked_add(val_len) {
                    if val_end <= attr.len() {
                        let val = &attr[val_off..val_end];
                        if val.len() >= 0x42 {
                            let fn_name_len = usize::from(val[0x40]);
                            let namespace = val[0x41];
                            let fn_byte_len = fn_name_len * 2;
                            if let Some(name_end) = 0x42usize.checked_add(fn_byte_len) {
                                if name_end <= val.len() {
                                    if let Some(file_attrs) = read_u32_le(val, 0x38) {
                                        if (file_attrs & FILE_ATTR_REPARSE_POINT_U32) != 0 {
                                            is_reparse = true;
                                        }
                                    }

                                    let prio = namespace_priority(namespace);
                                    if prio > name_priority {
                                        parent_id =
                                            read_u64_le(val, 0x00).unwrap_or(0) & FILE_REF_RECORD_MASK;
                                        best_name_utf16 = &val[0x42..name_end];
                                        name_priority = prio;

                                        fn_allocated_bytes = read_u64_le(val, 0x28).unwrap_or(0);
                                        fn_size_bytes = read_u64_le(val, 0x30).unwrap_or(0);
                                        if !si_modified_set {
                                            if let Some(mod_ft) = read_u64_le(val, 0x10) {
                                                modified_unix = filetime_to_unix_secs(mod_ft);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ATTR_TYPE_DATA if name_len == 0 => {
                if non_resident == 0 {
                    if attr.len() >= 24 {
                        let val_len = u64::from(read_u32_le(attr, 0x10).unwrap_or(0));
                        size_bytes = val_len;
                        allocated_bytes = val_len;
                        has_unnamed_data = true;
                    }
                } else if attr.len() >= 64 {
                    let lowest_vcn = read_u64_le(attr, 0x10).unwrap_or(0);
                    if lowest_vcn == 0 {
                        let alloc = read_u64_le(attr, 0x28).unwrap_or(0);
                        let logical = read_u64_le(attr, 0x30).unwrap_or(0);
                        let mapping_off = read_u16_le(attr, 0x20).unwrap_or(0) as usize;
                        let is_compressed_or_sparse =
                            (attr_flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE)) != 0;
                        let effective_alloc = if is_compressed_or_sparse
                            && mapping_off >= 72
                            && attr.len() >= 72
                        {
                            read_u64_le(attr, 0x40).unwrap_or(alloc)
                        } else {
                            alloc
                        };
                        size_bytes = logical;
                        allocated_bytes = effective_alloc;
                        has_unnamed_data = true;
                    }
                }
            }
            ATTR_TYPE_DATA if non_resident != 0 && attr_name_is(attr, WOF_STREAM_NAME) => {
                // Allocation of the compressed copy (resident copies take no clusters).
                if attr.len() >= 64 && read_u64_le(attr, 0x10).unwrap_or(1) == 0 {
                    let alloc = read_u64_le(attr, 0x28).unwrap_or(0);
                    let mapping_off = read_u16_le(attr, 0x20).unwrap_or(0) as usize;
                    let is_compressed_or_sparse =
                        (attr_flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE)) != 0;
                    wof_allocated_bytes = if is_compressed_or_sparse
                        && mapping_off >= 72
                        && attr.len() >= 72
                    {
                        read_u64_le(attr, 0x40).unwrap_or(alloc)
                    } else {
                        alloc
                    };
                }
            }
            ATTR_TYPE_REPARSE_POINT => {
                is_reparse = true;
                if non_resident == 0 && attr.len() >= 24 {
                    let val_off = read_u16_le(attr, 0x14).unwrap_or(0) as usize;
                    if let Some(tag) = read_u32_le(attr, val_off) {
                        reparse_tag = tag;
                    }
                }
            }
            _ => {}
        }

        offset = attr_end;
    }

    let name = if best_name_utf16.is_empty() {
        None
    } else {
        Some(decode_utf16_le_to_arc_str(best_name_utf16))
    };

    Some(ParsedRecord {
        record_id,
        base_record_id,
        parent_id,
        name,
        name_priority,
        size_bytes,
        allocated_bytes,
        has_unnamed_data,
        fn_size_bytes,
        fn_allocated_bytes,
        modified_unix,
        is_dir,
        is_reparse,
        reparse_tag,
        wof_allocated_bytes,
    })
}

/// Name of the stream where Windows Overlay Filter (CompactOS) keeps a compressed file's data.
const WOF_STREAM_NAME: &str = "WofCompressedData";

/// Whether an attribute header carries the given (UTF-16) attribute name.
fn attr_name_is(attr: &[u8], want: &str) -> bool {
    let len = usize::from(attr[0x09]);
    if len == 0 || len != want.len() {
        return false;
    }
    let off = read_u16_le(attr, 0x0A).unwrap_or(0) as usize;
    let Some(bytes) = off.checked_add(len * 2).and_then(|end| attr.get(off..end)) else {
        return false;
    };
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .eq(want.encode_utf16())
}

/// Merges extension MFT records (`base_record_id != 0`) into their base records, filters out
/// reparse points and NTFS internal metafiles, and returns `(summaries, files, dirs, bytes)`.
fn finalize_parsed_records_with_stats(
    mut base_records: Vec<ParsedRecord>,
    extension_records: Vec<ParsedRecord>,
) -> (Vec<MftRecordSummary>, u64, u64, u64) {
    if !extension_records.is_empty() {
        // `base_records` is typically already sorted by `record_id`, so check before sorting.
        let is_sorted = base_records
            .windows(2)
            .all(|w| w[0].record_id < w[1].record_id);
        if !is_sorted {
            base_records.sort_unstable_by_key(|r| r.record_id);
        }

        for ext in extension_records {
            if let Ok(idx) =
                base_records.binary_search_by_key(&ext.base_record_id, |r| r.record_id)
            {
                let base = &mut base_records[idx];
                if ext.is_reparse {
                    base.is_reparse = true;
                }
                if ext.reparse_tag != 0 {
                    base.reparse_tag = ext.reparse_tag;
                }
                if ext.wof_allocated_bytes != 0 {
                    base.wof_allocated_bytes = ext.wof_allocated_bytes;
                }
                if ext.name_priority > base.name_priority {
                    base.name = ext.name;
                    base.parent_id = ext.parent_id;
                    base.name_priority = ext.name_priority;
                    if ext.fn_size_bytes > 0 && base.fn_size_bytes == 0 {
                        base.fn_size_bytes = ext.fn_size_bytes;
                        base.fn_allocated_bytes = ext.fn_allocated_bytes;
                    }
                }
                if ext.has_unnamed_data && !base.has_unnamed_data {
                    base.size_bytes = ext.size_bytes;
                    base.allocated_bytes = ext.allocated_bytes;
                    base.has_unnamed_data = true;
                }
                if base.modified_unix == 0 && ext.modified_unix > 0 {
                    base.modified_unix = ext.modified_unix;
                }
            }
        }
    }

    let mut summaries = Vec::with_capacity(base_records.len());
    let mut files_count = 0u64;
    let mut dirs_count = 0u64;
    let mut total_bytes = 0u64;

    for rec in base_records {
        // Skip links (symlinks, junctions, mount points); keep files stored as reparse points
        // (cloud placeholders, CompactOS, dedup) and OneDrive folders, like the Win32 walk.
        if rec.is_reparse
            && spacemap::sizes::reparse_rule(rec.reparse_tag, rec.is_dir)
                == spacemap::sizes::ReparseRule::Skip
        {
            continue;
        }
        // Skip NTFS internal metafiles (0..16, including root record 5 which is ".").
        if rec.record_id < NTFS_FIRST_USER_RECORD_ID {
            continue;
        }
        let Some(name) = rec.name else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // Ignore NTFS internal metafiles at the volume root starting with '$'.
        if rec.parent_id == NTFS_ROOT_RECORD_ID && name.starts_with('$') {
            continue;
        }

        let (size_bytes, allocated_bytes) = if rec.is_dir {
            dirs_count += 1;
            (0, 0)
        } else {
            let (sz, alloc) = if rec.has_unnamed_data {
                (
                    rec.size_bytes,
                    rec.allocated_bytes.saturating_add(rec.wof_allocated_bytes),
                )
            } else {
                (
                    rec.fn_size_bytes,
                    rec.fn_allocated_bytes
                        .saturating_add(rec.wof_allocated_bytes),
                )
            };
            files_count += 1;
            total_bytes = total_bytes.saturating_add(sz);
            (sz, alloc)
        };

        summaries.push(MftRecordSummary {
            record_id: rec.record_id,
            parent_id: rec.parent_id,
            name,
            size_bytes,
            allocated_bytes,
            modified_unix: rec.modified_unix,
            is_dir: rec.is_dir,
        });
    }

    (summaries, files_count, dirs_count, total_bytes)
}

#[cfg(test)]
fn finalize_parsed_records(
    base_records: Vec<ParsedRecord>,
    extension_records: Vec<ParsedRecord>,
) -> Vec<MftRecordSummary> {
    finalize_parsed_records_with_stats(base_records, extension_records).0
}

/// Scans an NTFS volume directly by reading its `$MFT` extents via Win32 volume handles
/// and parsing all MFT records in parallel across CPU cores.
///
/// Returns `Err(MftError::AccessDenied)` when the process is not elevated, or
/// `Err(MftError::NotNtfs)` for non-NTFS volumes (FAT32, exFAT, network shares, etc.).
#[cfg(windows)]
pub fn scan_ntfs_volume(
    drive_letter: char,
    progress: &Arc<Mutex<ScanProgress>>,
    cancel: &Arc<AtomicBool>,
) -> Result<MftScanOutput, MftError> {
    scan_ntfs_volume_with_cancel(drive_letter, progress, cancel.as_ref())
}

/// Variant of [`scan_ntfs_volume`] accepting a borrowed `&AtomicBool` cancel flag so callers
/// (like Project Purge) do not need to wrap their cancel signal in an `Arc`.
#[cfg(windows)]
pub(crate) fn scan_ntfs_volume_with_cancel(
    drive_letter: char,
    progress: &Arc<Mutex<ScanProgress>>,
    cancel: &AtomicBool,
) -> Result<MftScanOutput, MftError> {
    use std::ffi::c_void;
    use std::time::Instant;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, GENERIC_READ, HANDLE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_SEQUENTIAL_SCAN,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned volume handle opened by `CreateFileW`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn seek_volume(handle: HANDLE, byte_offset: u64) -> Result<(), MftError> {
        let offset_i64 = i64::try_from(byte_offset)
            .map_err(|_| MftError::Io(format!("volume byte offset overflow: {byte_offset}")))?;
        let mut new_pos = 0i64;
        // SAFETY: `handle` is an open volume handle and `new_pos` is a valid stack out-param.
        unsafe { SetFilePointerEx(handle, offset_i64, Some(&mut new_pos), FILE_BEGIN) }
            .map_err(|e| MftError::Io(format!("SetFilePointerEx({byte_offset}) failed: {e}")))?;
        Ok(())
    }

    fn read_exact_sequential(
        handle: HANDLE,
        byte_offset_hint: u64,
        buf: &mut [u8],
    ) -> Result<usize, MftError> {
        let mut total_read = 0usize;
        while total_read < buf.len() {
            let mut bytes_read = 0u32;
            // SAFETY: `handle` is open for reading and `&mut buf[total_read..]` is a valid writable slice.
            unsafe {
                ReadFile(
                    handle,
                    Some(&mut buf[total_read..]),
                    Some(&mut bytes_read),
                    None,
                )
            }
            .map_err(|e| MftError::Io(format!("ReadFile at {byte_offset_hint} failed: {e}")))?;
            if bytes_read == 0 {
                break;
            }
            total_read += bytes_read as usize;
        }
        Ok(total_read)
    }

    fn seek_and_read_exact(
        handle: HANDLE,
        byte_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, MftError> {
        seek_volume(handle, byte_offset)?;
        read_exact_sequential(handle, byte_offset, buf)
    }

    fn read_from_extents(
        handle: HANDLE,
        extents: &[DataRun],
        bytes_per_cluster: u64,
        vcn_byte_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, MftError> {
        let mut cursor = 0u64;
        for run in extents {
            let run_bytes = run.cluster_count.saturating_mul(bytes_per_cluster);
            if vcn_byte_offset >= cursor && vcn_byte_offset < cursor.saturating_add(run_bytes) {
                let Some(lcn) = run.lcn else {
                    return Ok(0);
                };
                let delta = vcn_byte_offset - cursor;
                let phys_offset = lcn
                    .saturating_mul(bytes_per_cluster)
                    .saturating_add(delta);
                return seek_and_read_exact(handle, phys_offset, buf);
            }
            cursor = cursor.saturating_add(run_bytes);
        }
        Ok(0)
    }

    if !drive_letter.is_ascii_alphabetic() {
        return Err(MftError::NotNtfs);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(MftError::Cancelled);
    }

    let drive = drive_letter.to_ascii_uppercase();
    let started = Instant::now();

    let volume_path = format!(r"\\.\{drive}:");
    let mut wide_path: Vec<u16> = volume_path.encode_utf16().collect();
    wide_path.push(0);

    // SAFETY: `wide_path` is a NUL-terminated UTF-16 volume device path (`\\.\X:`).
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_path.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => HandleGuard(h),
        Err(e) => {
            // SAFETY: `GetLastError` reads the calling thread's last Win32 error code with no side effects.
            let last_err = unsafe { GetLastError() };
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() || last_err == ERROR_ACCESS_DENIED {
                return Err(MftError::AccessDenied);
            }
            return Err(MftError::Io(format!(
                "CreateFileW({volume_path}) failed: {e}"
            )));
        }
        Ok(_) => return Err(MftError::Io(format!("CreateFileW({volume_path}) invalid handle"))),
    };

    let mut vol_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `handle.0` is an open volume handle and `vol_data` is a properly sized `NTFS_VOLUME_DATA_BUFFER` out-buffer.
    let ioctl_res = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some((&mut vol_data as *mut NTFS_VOLUME_DATA_BUFFER).cast::<c_void>()),
            std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    };
    if ioctl_res.is_err() {
        return Err(MftError::NotNtfs);
    }

    let bytes_per_sector = vol_data.BytesPerSector as usize;
    let bytes_per_cluster = u64::from(vol_data.BytesPerCluster);
    let record_size = vol_data.BytesPerFileRecordSegment as usize;
    let mft_valid_data_length = u64::try_from(vol_data.MftValidDataLength).unwrap_or(0);
    let mft_start_lcn = u64::try_from(vol_data.MftStartLcn).unwrap_or(0);

    if bytes_per_sector < 512
        || bytes_per_cluster < bytes_per_sector as u64
        || record_size < 512
        || mft_valid_data_length < record_size as u64
    {
        return Err(MftError::NotNtfs);
    }

    if let Ok(mut guard) = progress.lock() {
        guard.engine = ScanEngineKind::NtfsMft;
        guard.current_path = format!(r"{drive}:\$MFT");
        guard.elapsed_ms = started.elapsed().as_millis() as u64;
    }

    // Read MFT Record 0 directly from `MftStartLcn * BytesPerCluster` to extract ALL
    // fragmented `$MFT` data runs without needing to open `X:\$MFT`.
    let rec0_read_len = record_size.max(bytes_per_sector);
    let mut rec0_buf = vec![0u8; rec0_read_len];
    let rec0_offset = mft_start_lcn.saturating_mul(bytes_per_cluster);
    let rec0_read = seek_and_read_exact(handle.0, rec0_offset, &mut rec0_buf)?;

    let mut mft_extents = if rec0_read >= record_size
        && apply_usa_fixups(&mut rec0_buf[..record_size], bytes_per_sector)
    {
        match extract_mft_vcn_runs_and_ext_ids(&rec0_buf[..record_size]) {
            Ok((mut vcn_runs, ext_ids)) => {
                // If `$MFT` is heavily fragmented and spills runs into extension records via
                // `$ATTRIBUTE_LIST`, resolve those extension records and sort all runs by LowestVcn.
                if !ext_ids.is_empty() && !vcn_runs.is_empty() {
                    let initial_runs: Vec<DataRun> = vcn_runs
                        .iter()
                        .flat_map(|(_, r)| r.iter().copied())
                        .collect();
                    let mut ext_buf = vec![0u8; rec0_read_len];
                    for ext_id in ext_ids {
                        let vcn_off = ext_id.saturating_mul(record_size as u64);
                        if let Ok(n) = read_from_extents(
                            handle.0,
                            &initial_runs,
                            bytes_per_cluster,
                            vcn_off,
                            &mut ext_buf,
                        ) {
                            if n >= record_size
                                && apply_usa_fixups(&mut ext_buf[..record_size], bytes_per_sector)
                            {
                                if let Ok((mut more_runs, _)) =
                                    extract_mft_vcn_runs_and_ext_ids(&ext_buf[..record_size])
                                {
                                    vcn_runs.append(&mut more_runs);
                                }
                            }
                        }
                    }
                    vcn_runs.sort_by_key(|(vcn, _)| *vcn);
                }
                vcn_runs.into_iter().flat_map(|(_, r)| r).collect()
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    // Fallback to a contiguous extent if Record 0 runlist decoding yielded nothing.
    if mft_extents.is_empty() {
        let cluster_count = mft_valid_data_length.div_ceil(bytes_per_cluster);
        mft_extents.push(DataRun {
            lcn: Some(mft_start_lcn),
            cluster_count,
        });
    }

    // Align chunk buffer size to both `bytes_per_sector` and `record_size`, clamped to the
    // volume's MFT length so small volumes do not allocate unnecessary multi-MiB buffers.
    let align = bytes_per_sector.max(record_size);
    let max_needed_chunk = usize::try_from(mft_valid_data_length)
        .unwrap_or(MFT_READ_CHUNK_BYTES)
        .div_ceil(align)
        .saturating_mul(align)
        .max(align);
    let chunk_cap = ((MFT_READ_CHUNK_BYTES / align).max(1) * align).min(max_needed_chunk);
    let mut carry = Vec::<u8>::new();

    let estimated_records = ((mft_valid_data_length / record_size as u64) as usize).min(4_000_000);
    let mut base_records = Vec::<ParsedRecord>::with_capacity(estimated_records / 2);
    let mut extension_records = Vec::<ParsedRecord>::new();

    let mut next_record_id = 0u64;
    let mut files_so_far = 0u64;
    let mut dirs_so_far = 0u64;
    let mut bytes_so_far = 0u64;

    // Double-buffered I/O + CPU pipeline: a scoped reader thread streams 8 MiB aligned chunks
    // sequentially (seeking once per extent) while Rayon parses the previous chunk in-place.
    struct MftChunk {
        buf: Vec<u8>,
        valid_len: usize,
        bytes_processed: u64,
        sparse_reset_record_id: Option<u64>,
    }

    // SAFETY: `handle` stays alive until after `std::thread::scope` joins the reader thread, and
    // only the reader thread accesses the Win32 volume handle during the scope.
    let raw_handle_addr = handle.0 .0 as usize;
    let pipeline_res: Result<(), MftError> = std::thread::scope(|scope| {
        const PIPELINE_BUFFERS: usize = 3;
        let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PIPELINE_BUFFERS);
        let (full_tx, full_rx) =
            std::sync::mpsc::sync_channel::<Result<MftChunk, MftError>>(PIPELINE_BUFFERS - 1);

        for _ in 0..PIPELINE_BUFFERS {
            let _ = free_tx.send(vec![0u8; chunk_cap]);
        }

        let extents_ref = &mft_extents;
        scope.spawn(move || {
            let vol_handle = HANDLE(raw_handle_addr as *mut c_void);
            let mut reader_bytes = 0u64;
            let mut pending_sparse_next_id: Option<u64> = None;

            for extent in extents_ref {
                if reader_bytes >= mft_valid_data_length {
                    break;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = full_tx.send(Err(MftError::Cancelled));
                    return;
                }

                let extent_total = extent.cluster_count.saturating_mul(bytes_per_cluster);
                let remaining_valid = mft_valid_data_length - reader_bytes;
                let extent_to_read = extent_total.min(remaining_valid);
                if extent_to_read == 0 {
                    continue;
                }

                let Some(lcn) = extent.lcn else {
                    // Sparse extent inside `$MFT`: skip without I/O while keeping record IDs aligned.
                    reader_bytes = reader_bytes.saturating_add(extent_to_read);
                    pending_sparse_next_id = Some(reader_bytes / record_size as u64);
                    continue;
                };

                let base_phys = lcn.saturating_mul(bytes_per_cluster);
                // Seek ONCE at the start of the extent; subsequent chunks stream sequentially.
                if let Err(err) = seek_volume(vol_handle, base_phys) {
                    let _ = full_tx.send(Err(err));
                    return;
                }

                let mut extent_offset = 0u64;
                while extent_offset < extent_to_read {
                    if cancel.load(Ordering::Relaxed) {
                        let _ = full_tx.send(Err(MftError::Cancelled));
                        return;
                    }
                    let Ok(mut buf) = free_rx.recv() else {
                        return;
                    };
                    let raw_want = (extent_to_read - extent_offset).min(chunk_cap as u64) as usize;
                    // Raw volume ReadFile requests must be sector-aligned.
                    let aligned_want = raw_want
                        .div_ceil(bytes_per_sector)
                        .saturating_mul(bytes_per_sector)
                        .min(chunk_cap);

                    let phys_hint = base_phys.saturating_add(extent_offset);
                    let actually_read =
                        match read_exact_sequential(vol_handle, phys_hint, &mut buf[..aligned_want])
                        {
                            Ok(n) => n,
                            Err(err) => {
                                let _ = full_tx.send(Err(err));
                                return;
                            }
                        };
                    if actually_read == 0 {
                        break;
                    }

                    let valid_len = actually_read.min(raw_want);
                    extent_offset = extent_offset.saturating_add(valid_len as u64);
                    reader_bytes = reader_bytes.saturating_add(valid_len as u64);

                    let chunk = MftChunk {
                        buf,
                        valid_len,
                        bytes_processed: reader_bytes,
                        sparse_reset_record_id: pending_sparse_next_id.take(),
                    };
                    if full_tx.send(Ok(chunk)).is_err() {
                        return;
                    }
                }
            }
        });

        for item in full_rx {
            if cancel.load(Ordering::Relaxed) {
                return Err(MftError::Cancelled);
            }
            let mut chunk = item?;

            if let Some(new_id) = chunk.sparse_reset_record_id {
                carry.clear();
                next_record_id = new_id;
            }

            let mut slice = &mut chunk.buf[..chunk.valid_len];

            // Stitch any sub-record carryover from a previous extent boundary.
            if !carry.is_empty() {
                let need = record_size.saturating_sub(carry.len());
                if slice.len() >= need {
                    carry.extend_from_slice(&slice[..need]);
                    slice = &mut slice[need..];
                    if let Some(parsed) =
                        parse_raw_mft_record_in_place(&mut carry, next_record_id, bytes_per_sector)
                    {
                        if parsed.base_record_id == 0 {
                            if parsed.is_dir {
                                dirs_so_far += 1;
                            } else {
                                files_so_far += 1;
                                bytes_so_far = bytes_so_far.saturating_add(parsed.size_bytes);
                            }
                            base_records.push(parsed);
                        } else {
                            extension_records.push(parsed);
                        }
                    }
                    next_record_id += 1;
                    carry.clear();
                } else {
                    carry.extend_from_slice(slice);
                    slice = &mut [];
                }
            }

            let full_records = slice.len() / record_size;
            let full_bytes = full_records * record_size;
            let chunk_start_id = next_record_id;

            if full_records > 0 {
                #[derive(Default)]
                struct ParsedBatch {
                    bases: Vec<ParsedRecord>,
                    exts: Vec<ParsedRecord>,
                    files: u64,
                    dirs: u64,
                    bytes: u64,
                }

                // Parse in-place across Rayon workers (zero 1024-byte stack copies), splitting
                // base vs extension records and tallying stats in parallel per worker chunk.
                let batches: Vec<ParsedBatch> = slice[..full_bytes]
                    .par_chunks_exact_mut(record_size)
                    .enumerate()
                    .fold(ParsedBatch::default, |mut acc, (i, raw_rec)| {
                        if let Some(parsed) = parse_raw_mft_record_in_place(
                            raw_rec,
                            chunk_start_id + i as u64,
                            bytes_per_sector,
                        ) {
                            if parsed.base_record_id == 0 {
                                if parsed.is_dir {
                                    acc.dirs += 1;
                                } else {
                                    acc.files += 1;
                                    acc.bytes = acc.bytes.saturating_add(parsed.size_bytes);
                                }
                                acc.bases.push(parsed);
                            } else {
                                acc.exts.push(parsed);
                            }
                        }
                        acc
                    })
                    .collect();

                for mut batch in batches {
                    base_records.append(&mut batch.bases);
                    extension_records.append(&mut batch.exts);
                    files_so_far += batch.files;
                    dirs_so_far += batch.dirs;
                    bytes_so_far = bytes_so_far.saturating_add(batch.bytes);
                }

                next_record_id += full_records as u64;
            }

            if full_bytes < slice.len() {
                carry.extend_from_slice(&slice[full_bytes..]);
            }

            let bytes_processed = chunk.bytes_processed;
            // Recycle buffer immediately so the reader thread stays ahead of CPU parsing.
            let _ = free_tx.send(chunk.buf);

            if let Ok(mut guard) = progress.try_lock() {
                guard.engine = ScanEngineKind::NtfsMft;
                guard.files_scanned = files_so_far;
                guard.dirs_scanned = dirs_so_far;
                guard.bytes_scanned = bytes_so_far;
                guard.elapsed_ms = started.elapsed().as_millis() as u64;
                let pct = ((bytes_processed as f64 / mft_valid_data_length as f64) * 100.0)
                    .clamp(0.0, 100.0);
                guard.current_path = format!(r"{drive}:\$MFT ({pct:.0}%)");
            }
        }

        Ok(())
    });

    if let Err(err) = pipeline_res {
        if matches!(err, MftError::Cancelled) {
            if let Ok(mut guard) = progress.lock() {
                guard.cancelled = true;
                guard.finished = true;
                guard.elapsed_ms = started.elapsed().as_millis() as u64;
            }
        }
        return Err(err);
    }

    if cancel.load(Ordering::Relaxed) {
        if let Ok(mut guard) = progress.lock() {
            guard.cancelled = true;
            guard.finished = true;
            guard.elapsed_ms = started.elapsed().as_millis() as u64;
        }
        return Err(MftError::Cancelled);
    }

    let (records, files_scanned, dirs_scanned, bytes_scanned) =
        finalize_parsed_records_with_stats(base_records, extension_records);
    let duration_ms = started.elapsed().as_millis() as u64;

    if let Ok(mut guard) = progress.lock() {
        guard.engine = ScanEngineKind::NtfsMft;
        guard.files_scanned = files_scanned;
        guard.dirs_scanned = dirs_scanned;
        guard.bytes_scanned = bytes_scanned;
        guard.elapsed_ms = duration_ms;
        guard.current_path = format!(r"{drive}:\$MFT (building tree)");
    }

    Ok(MftScanOutput {
        records,
        duration_ms,
    })
}

/// Non-Windows stub returning [`MftError::NotNtfs`] so the caller falls back cleanly.
#[cfg(not(windows))]
pub fn scan_ntfs_volume(
    _drive_letter: char,
    _progress: &Arc<Mutex<ScanProgress>>,
    _cancel: &Arc<AtomicBool>,
) -> Result<MftScanOutput, MftError> {
    Err(MftError::NotNtfs)
}

#[cfg(not(windows))]
pub(crate) fn scan_ntfs_volume_with_cancel(
    _drive_letter: char,
    _progress: &Arc<Mutex<ScanProgress>>,
    _cancel: &AtomicBool,
) -> Result<MftScanOutput, MftError> {
    Err(MftError::NotNtfs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to construct a synthetic 1024-byte NTFS MFT record with USA fixups applied
    /// exactly as NTFS stores it on disk.
    struct SyntheticRecordBuilder {
        buf: [u8; 1024],
        cursor: usize,
        usn: u16,
    }

    impl SyntheticRecordBuilder {
        fn new(flags: u16, base_record_id: u64, usn: u16) -> Self {
            let mut buf = [0u8; 1024];
            buf[0..4].copy_from_slice(b"FILE");
            // USA offset = 48, USA count = 3 (1 USN + 2 512-byte sectors)
            buf[0x04..0x06].copy_from_slice(&48u16.to_le_bytes());
            buf[0x06..0x08].copy_from_slice(&3u16.to_le_bytes());
            // First attribute offset = 56 (8-byte aligned after USA at 48..54)
            buf[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
            buf[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
            buf[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
            buf[0x20..0x28].copy_from_slice(&base_record_id.to_le_bytes());
            Self {
                buf,
                cursor: 56,
                usn,
            }
        }

        fn push_resident_attr(&mut self, attr_type: u32, name_len_u16: u8, payload: &[u8]) {
            let val_off = 24usize + usize::from(name_len_u16) * 2;
            let raw_len = val_off + payload.len();
            let aligned_len = raw_len.div_ceil(8) * 8;
            let start = self.cursor;
            assert!(start + aligned_len + 4 <= 1024);

            self.buf[start..start + 4].copy_from_slice(&attr_type.to_le_bytes());
            self.buf[start + 4..start + 8].copy_from_slice(&(aligned_len as u32).to_le_bytes());
            self.buf[start + 8] = 0; // resident
            self.buf[start + 9] = name_len_u16;
            self.buf[start + 10..start + 12].copy_from_slice(&24u16.to_le_bytes());
            self.buf[start + 16..start + 20]
                .copy_from_slice(&(payload.len() as u32).to_le_bytes());
            self.buf[start + 20..start + 22].copy_from_slice(&(val_off as u16).to_le_bytes());
            self.buf[start + val_off..start + val_off + payload.len()].copy_from_slice(payload);

            self.cursor += aligned_len;
        }

        fn push_standard_info(&mut self, modified_filetime: u64, file_attributes: u32) {
            let mut payload = [0u8; 48];
            payload[0x08..0x10].copy_from_slice(&modified_filetime.to_le_bytes());
            payload[0x20..0x24].copy_from_slice(&file_attributes.to_le_bytes());
            self.push_resident_attr(ATTR_TYPE_STANDARD_INFORMATION, 0, &payload);
        }

        fn push_file_name(
            &mut self,
            parent_id: u64,
            name: &str,
            namespace: u8,
            file_attributes: u32,
        ) {
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut payload = vec![0u8; 0x42 + units.len() * 2];
            // Include a realistic non-zero sequence number in the upper 16 bits of parent ref.
            let parent_ref = parent_id | (0x0003u64 << 48);
            payload[0x00..0x08].copy_from_slice(&parent_ref.to_le_bytes());
            payload[0x38..0x3C].copy_from_slice(&file_attributes.to_le_bytes());
            payload[0x40] = units.len() as u8;
            payload[0x41] = namespace;
            for (i, u) in units.iter().enumerate() {
                payload[0x42 + i * 2..0x42 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            self.push_resident_attr(ATTR_TYPE_FILE_NAME, 0, &payload);
        }

        fn push_resident_data(&mut self, data: &[u8]) {
            self.push_resident_attr(ATTR_TYPE_DATA, 0, data);
        }

        fn push_non_resident_data(
            &mut self,
            lowest_vcn: u64,
            allocated_size: u64,
            data_size: u64,
            attr_flags: u16,
            compressed_size: Option<u64>,
            runlist: &[u8],
        ) {
            let mapping_off: usize = if compressed_size.is_some() { 72 } else { 64 };
            let raw_len = mapping_off + runlist.len();
            let aligned_len = raw_len.div_ceil(8) * 8;
            let start = self.cursor;
            assert!(start + aligned_len + 4 <= 1024);

            self.buf[start..start + 4].copy_from_slice(&ATTR_TYPE_DATA.to_le_bytes());
            self.buf[start + 4..start + 8].copy_from_slice(&(aligned_len as u32).to_le_bytes());
            self.buf[start + 8] = 1; // non-resident
            self.buf[start + 9] = 0; // unnamed
            self.buf[start + 12..start + 14].copy_from_slice(&attr_flags.to_le_bytes());
            self.buf[start + 16..start + 24].copy_from_slice(&lowest_vcn.to_le_bytes());
            self.buf[start + 32..start + 34].copy_from_slice(&(mapping_off as u16).to_le_bytes());
            self.buf[start + 40..start + 48].copy_from_slice(&allocated_size.to_le_bytes());
            self.buf[start + 48..start + 56].copy_from_slice(&data_size.to_le_bytes());
            self.buf[start + 56..start + 64].copy_from_slice(&data_size.to_le_bytes());
            if let Some(cs) = compressed_size {
                self.buf[start + 64..start + 72].copy_from_slice(&cs.to_le_bytes());
            }
            self.buf[start + mapping_off..start + mapping_off + runlist.len()]
                .copy_from_slice(runlist);

            self.cursor += aligned_len;
        }

        fn push_reparse_point(&mut self, tag: u32) {
            let mut payload = [0u8; 8];
            payload[0..4].copy_from_slice(&tag.to_le_bytes());
            self.push_resident_attr(ATTR_TYPE_REPARSE_POINT, 0, &payload);
        }

        /// A named non-resident `$DATA` stream (such as `WofCompressedData`).
        fn push_named_non_resident_data(
            &mut self,
            name: &str,
            allocated_size: u64,
            data_size: u64,
        ) {
            let units: Vec<u16> = name.encode_utf16().collect();
            let name_off = 64usize;
            let mapping_off = (name_off + units.len() * 2).div_ceil(8) * 8;
            let aligned_len = (mapping_off + 1).div_ceil(8) * 8;
            let start = self.cursor;
            assert!(start + aligned_len + 4 <= 1024);
            self.buf[start..start + 4].copy_from_slice(&ATTR_TYPE_DATA.to_le_bytes());
            self.buf[start + 4..start + 8].copy_from_slice(&(aligned_len as u32).to_le_bytes());
            self.buf[start + 8] = 1;
            self.buf[start + 9] = units.len() as u8;
            self.buf[start + 10..start + 12].copy_from_slice(&(name_off as u16).to_le_bytes());
            self.buf[start + 32..start + 34].copy_from_slice(&(mapping_off as u16).to_le_bytes());
            self.buf[start + 40..start + 48].copy_from_slice(&allocated_size.to_le_bytes());
            self.buf[start + 48..start + 56].copy_from_slice(&data_size.to_le_bytes());
            self.buf[start + 56..start + 64].copy_from_slice(&data_size.to_le_bytes());
            for (i, u) in units.iter().enumerate() {
                let at = start + name_off + i * 2;
                self.buf[at..at + 2].copy_from_slice(&u.to_le_bytes());
            }
            self.cursor += aligned_len;
        }

        fn build(mut self) -> [u8; 1024] {
            // Write end-of-attributes marker
            self.buf[self.cursor..self.cursor + 4].copy_from_slice(&ATTR_TYPE_END.to_le_bytes());
            let bytes_in_use = (self.cursor + 8).min(1024) as u32;
            self.buf[0x18..0x1C].copy_from_slice(&bytes_in_use.to_le_bytes());

            // Encode USA fixups just like NTFS on disk: save sector tails [510..512] and [1022..1024]
            // into USA at offset 48, and stamp `usn` into both sector tails.
            let s0_tail = [self.buf[510], self.buf[511]];
            let s1_tail = [self.buf[1022], self.buf[1023]];
            self.buf[48..50].copy_from_slice(&self.usn.to_le_bytes());
            self.buf[50..52].copy_from_slice(&s0_tail);
            self.buf[52..54].copy_from_slice(&s1_tail);
            self.buf[510..512].copy_from_slice(&self.usn.to_le_bytes());
            self.buf[1022..1024].copy_from_slice(&self.usn.to_le_bytes());
            self.buf
        }
    }

    #[test]
    fn usa_fixup_restores_sector_tails_and_rejects_torn_writes() {
        let mut builder = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0xCAFE);
        // Write recognizable bytes across the 510..512 sector boundary!
        builder.buf[510] = 0xAA;
        builder.buf[511] = 0xBB;
        builder.buf[1022] = 0xCC;
        builder.buf[1023] = 0xDD;
        let mut raw = builder.build();

        // On disk, sector tails hold USN `0xCAFE`
        assert_eq!(&raw[510..512], &0xCAFEu16.to_le_bytes());
        assert_eq!(&raw[1022..1024], &0xCAFEu16.to_le_bytes());

        assert!(apply_usa_fixups(&mut raw, 512));
        assert_eq!(raw[510], 0xAA);
        assert_eq!(raw[511], 0xBB);
        assert_eq!(raw[1022], 0xCC);
        assert_eq!(raw[1023], 0xDD);

        // Corrupt a sector tail to simulate a torn write -> fixup must reject cleanly
        let mut torn = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x1234).build();
        torn[510] = 0xFF;
        assert!(!apply_usa_fixups(&mut torn, 512));
    }

    #[test]
    fn parses_resident_and_non_resident_data_sizes_and_allocated_bytes() {
        let mod_unix = 1_704_067_200u64; // 2024-01-01T00:00:00Z
        let mod_ft = (mod_unix * FILETIME_TICKS_PER_SEC) + FILETIME_UNIX_EPOCH_DIFF_100NS;

        // 1. Resident file (small 42-byte file stored inside MFT)
        let mut res_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0007);
        res_b.push_standard_info(mod_ft, 0x20);
        res_b.push_file_name(NTFS_ROOT_RECORD_ID, "hello.txt", 3, 0x20);
        res_b.push_resident_data(&[b'x'; 42]);
        let res_raw = res_b.build();

        let res_parsed = parse_raw_mft_record(&res_raw, 100, 512).expect("valid resident record");
        assert_eq!(res_parsed.name.as_deref(), Some("hello.txt"));
        assert_eq!(res_parsed.parent_id, NTFS_ROOT_RECORD_ID);
        assert_eq!(res_parsed.size_bytes, 42);
        assert_eq!(res_parsed.allocated_bytes, 42);
        assert_eq!(res_parsed.modified_unix, mod_unix);
        assert!(!res_parsed.is_dir);

        // 2. Non-resident file (large 5 MB logical, 8 MB allocated)
        let mut nr_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0009);
        nr_b.push_standard_info(mod_ft, 0x20);
        nr_b.push_file_name(100, "movie.mkv", 1, 0x20);
        nr_b.push_non_resident_data(0, 8 * 1024 * 1024, 5 * 1024 * 1024, 0, None, &[0x00]);
        let nr_raw = nr_b.build();

        let nr_parsed = parse_raw_mft_record(&nr_raw, 101, 512).expect("valid non-resident");
        assert_eq!(nr_parsed.name.as_deref(), Some("movie.mkv"));
        assert_eq!(nr_parsed.size_bytes, 5 * 1024 * 1024);
        assert_eq!(nr_parsed.allocated_bytes, 8 * 1024 * 1024);

        // 3. Compressed/sparse non-resident file uses `compressed_size` for allocated_bytes
        let mut sp_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x000A);
        sp_b.push_file_name(100, "sparse.vhdx", 1, 0x20);
        sp_b.push_non_resident_data(
            0,
            100 * 1024 * 1024,
            100 * 1024 * 1024,
            ATTR_FLAG_SPARSE,
            Some(4 * 1024 * 1024),
            &[0x00],
        );
        let sp_raw = sp_b.build();

        let sp_parsed = parse_raw_mft_record(&sp_raw, 102, 512).expect("valid sparse");
        assert_eq!(sp_parsed.size_bytes, 100 * 1024 * 1024);
        assert_eq!(sp_parsed.allocated_bytes, 4 * 1024 * 1024);
    }

    #[test]
    fn decodes_single_multi_negative_delta_and_sparse_data_runs() {
        // Run 1: len_size=1, off_size=3 -> 16 clusters at LCN +0x0C0000 (786432)
        // Run 2: len_size=1, off_size=2 -> 8 clusters at delta -256 (0xFF00 -> LCN 786176)
        // Run 3: len_size=1, off_size=0 -> 4 sparse clusters (LCN = None, cursor stays 786176)
        // Run 4: len_size=2, off_size=1 -> 300 clusters at delta +16 (LCN 786192)
        // Terminator: 0x00
        let runlist: [u8; 16] = [
            0x31, 0x10, 0x00, 0x00, 0x0C, // Run 1
            0x21, 0x08, 0x00, 0xFF, // Run 2 (delta = -256)
            0x01, 0x04, // Run 3 (sparse)
            0x12, 0x2C, 0x01, 0x10, // Run 4 (len=300, delta=+16)
            0x00,
        ];

        let runs = decode_data_runs(&runlist).expect("valid runlist");
        assert_eq!(
            runs,
            vec![
                DataRun {
                    lcn: Some(0x0C0000),
                    cluster_count: 16
                },
                DataRun {
                    lcn: Some(0x0C0000 - 256),
                    cluster_count: 8
                },
                DataRun {
                    lcn: None,
                    cluster_count: 4
                },
                DataRun {
                    lcn: Some(0x0C0000 - 256 + 16),
                    cluster_count: 300
                },
            ]
        );

        // Truncated runlist must return Err, never panic
        assert!(decode_data_runs(&[0x31, 0x10, 0x00]).is_err());
    }

    #[test]
    fn file_name_namespace_priority_prefers_win32_over_dos_short_name() {
        let mut b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY, 0, 0x0042);
        // Put DOS 8.3 short name FIRST, Win32 long name SECOND
        b.push_file_name(NTFS_ROOT_RECORD_ID, "PROGRA~1", 2, 0x10);
        b.push_file_name(NTFS_ROOT_RECORD_ID, "Program Files", 1, 0x10);
        let raw = b.build();

        let parsed = parse_raw_mft_record(&raw, 40, 512).expect("valid dir record");
        assert_eq!(parsed.name.as_deref(), Some("Program Files"));
        assert!(parsed.is_dir);

        // Also test reverse order: Win32 first, DOS second -> Win32 still wins
        let mut b2 = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0043);
        b2.push_file_name(40, "Long Document Name.pdf", 1, 0x20);
        b2.push_file_name(40, "LONGDO~1.PDF", 2, 0x20);
        let raw2 = b2.build();

        let parsed2 = parse_raw_mft_record(&raw2, 41, 512).expect("valid file record");
        assert_eq!(parsed2.name.as_deref(), Some("Long Document Name.pdf"));
    }

    #[test]
    fn reparse_records_follow_the_win32_rule_and_wof_streams_count_on_disk() {
        const REPARSE: u32 = FILE_ATTR_REPARSE_POINT_U32;
        let record = |usn: u16, dir: bool, name: &str, tag: u32| {
            let flags = MFT_FLAG_IN_USE | if dir { MFT_FLAG_DIRECTORY } else { 0 };
            let mut b = SyntheticRecordBuilder::new(flags, 0, usn);
            b.push_standard_info(0, REPARSE);
            b.push_file_name(NTFS_ROOT_RECORD_ID, name, 1, REPARSE);
            if !dir {
                b.push_resident_data(&[7; 10]);
            }
            b.push_reparse_point(tag);
            b
        };
        let symlink = record(0x21, false, "link.txt", 0xA000_000C);
        let junction = record(0x22, true, "Junction", 0xA000_0003);
        let cloud_file = record(0x23, false, "online.docx", 0x9000_001A);
        let onedrive = record(0x24, true, "OneDrive", 0x9000_601A);
        // CompactOS: the main stream is empty, the data lives compressed in WofCompressedData.
        let mut wof = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x25);
        wof.push_standard_info(0, REPARSE);
        wof.push_file_name(NTFS_ROOT_RECORD_ID, "notepad.exe", 1, REPARSE);
        wof.push_non_resident_data(0, 0, 360_000, ATTR_FLAG_SPARSE, Some(0), &[0x00]);
        wof.push_named_non_resident_data(WOF_STREAM_NAME, 163_840, 150_000);
        wof.push_reparse_point(0x8000_0017);

        let bases: Vec<ParsedRecord> = [symlink, junction, cloud_file, onedrive, wof]
            .into_iter()
            .enumerate()
            .map(|(i, b)| parse_raw_mft_record(&b.build(), 300 + i as u64, 512).unwrap())
            .collect();
        assert_eq!(bases[0].reparse_tag, 0xA000_000C);
        let finalized = finalize_parsed_records(bases, Vec::new());
        let names: Vec<&str> = finalized.iter().map(|r| &*r.name).collect();
        assert_eq!(names, ["online.docx", "OneDrive", "notepad.exe"]);
        let wof = finalized.iter().find(|r| &*r.name == "notepad.exe").unwrap();
        assert_eq!(wof.size_bytes, 360_000);
        assert_eq!(wof.allocated_bytes, 163_840);
    }

    #[test]
    fn skips_deleted_corrupted_reparse_and_metafile_records() {
        // Deleted record (flags & 1 == 0)
        let mut deleted = SyntheticRecordBuilder::new(0x0000, 0, 0x0011);
        deleted.push_file_name(NTFS_ROOT_RECORD_ID, "gone.tmp", 1, 0x20);
        assert!(parse_raw_mft_record(&deleted.build(), 200, 512).is_none());

        // Corrupted magic ("BAAD")
        let mut bad_magic = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0011).build();
        bad_magic[0..4].copy_from_slice(b"BAAD");
        assert!(parse_raw_mft_record(&bad_magic, 201, 512).is_none());

        // Reparse point + internal metafile filtered out during finalization
        let mut rp = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY, 0, 0x0012);
        rp.push_standard_info(0, FILE_ATTR_REPARSE_POINT_U32);
        rp.push_file_name(NTFS_ROOT_RECORD_ID, "JunctionLink", 1, 0x10);

        let mut meta = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0013);
        meta.push_file_name(NTFS_ROOT_RECORD_ID, "$MFT", 3, 0x06);

        let mut root_dollar = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0014);
        root_dollar.push_file_name(NTFS_ROOT_RECORD_ID, "$LogFileCustom", 1, 0x06);

        let mut keep = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0015);
        keep.push_file_name(NTFS_ROOT_RECORD_ID, "normal.bin", 3, 0x20);
        keep.push_resident_data(&[1, 2, 3, 4]);

        let bases = vec![
            parse_raw_mft_record(&meta.build(), 0, 512).unwrap(),
            parse_raw_mft_record(&rp.build(), 202, 512).unwrap(),
            parse_raw_mft_record(&root_dollar.build(), 203, 512).unwrap(),
            parse_raw_mft_record(&keep.build(), 204, 512).unwrap(),
        ];

        let finalized = finalize_parsed_records(bases, Vec::new());
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].record_id, 204);
        assert_eq!(&*finalized[0].name, "normal.bin");
        assert_eq!(finalized[0].size_bytes, 4);
    }

    #[test]
    fn merges_extension_records_into_base_record() {
        let mod_unix = 1_735_689_600u64; // 2025-01-01T00:00:00Z
        let mod_ft = (mod_unix * FILETIME_TICKS_PER_SEC) + FILETIME_UNIX_EPOCH_DIFF_100NS;

        // Base record 500 has only $STANDARD_INFORMATION and a DOS short name;
        // its long Win32 $FILE_NAME and non-resident $DATA live in extension records 501 & 502!
        let mut base_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0021);
        base_b.push_standard_info(mod_ft, 0x20);
        base_b.push_file_name(NTFS_ROOT_RECORD_ID, "BIGARC~1.ZIP", 2, 0x20);

        let mut ext_name_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 500, 0x0022);
        ext_name_b.push_file_name(NTFS_ROOT_RECORD_ID, "Big Archive Backup.zip", 1, 0x20);

        let mut ext_data_b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 500, 0x0023);
        ext_data_b.push_non_resident_data(0, 64 * 1024 * 1024, 60 * 1024 * 1024, 0, None, &[0x00]);

        let bases = vec![parse_raw_mft_record(&base_b.build(), 500, 512).unwrap()];
        let exts = vec![
            parse_raw_mft_record(&ext_name_b.build(), 501, 512).unwrap(),
            parse_raw_mft_record(&ext_data_b.build(), 502, 512).unwrap(),
        ];

        let finalized = finalize_parsed_records(bases, exts);
        assert_eq!(finalized.len(), 1);
        let item = &finalized[0];
        assert_eq!(item.record_id, 500);
        assert_eq!(item.parent_id, NTFS_ROOT_RECORD_ID);
        assert_eq!(&*item.name, "Big Archive Backup.zip");
        assert_eq!(item.size_bytes, 60 * 1024 * 1024);
        assert_eq!(item.allocated_bytes, 64 * 1024 * 1024);
        assert_eq!(item.modified_unix, mod_unix);
        assert!(!item.is_dir);
    }

    #[test]
    fn converts_windows_filetime_to_unix_seconds_safely() {
        assert_eq!(filetime_to_unix_secs(0), 0);
        assert_eq!(filetime_to_unix_secs(FILETIME_UNIX_EPOCH_DIFF_100NS - 1), 0);
        assert_eq!(filetime_to_unix_secs(FILETIME_UNIX_EPOCH_DIFF_100NS), 0);

        // 2024-01-01T00:00:00Z = 1704067200 Unix seconds = FILETIME 133485408000000000
        assert_eq!(filetime_to_unix_secs(133_485_408_000_000_000), 1_704_067_200);
    }

    #[test]
    fn extracts_mft_record_zero_data_runlist() {
        // Synthetic $MFT Record 0 with a 2-extent fragmented non-resident $DATA runlist
        let runlist: [u8; 10] = [
            0x31, 0x20, 0x00, 0x00, 0x0C, // 32 clusters @ LCN 0x0C0000
            0x21, 0x10, 0x00, 0x04, // 16 clusters @ delta +0x0400 (LCN 0x0C0400)
            0x00,
        ];
        let mut b = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0055);
        b.push_file_name(NTFS_ROOT_RECORD_ID, "$MFT", 3, 0x06);
        b.push_non_resident_data(0, 48 * 4096, 48 * 4096, 0, None, &runlist);
        let mut raw = b.build();

        assert!(apply_usa_fixups(&mut raw, 512));
        let (runs, ext_ids) = extract_mft_data_runs_and_ext_ids(&raw).expect("valid Record 0");
        assert!(ext_ids.is_empty());
        assert_eq!(
            runs,
            vec![
                DataRun {
                    lcn: Some(0x0C0000),
                    cluster_count: 32
                },
                DataRun {
                    lcn: Some(0x0C0400),
                    cluster_count: 16
                },
            ]
        );
    }

    #[test]
    fn handles_malformed_and_zero_length_attributes_without_panicking() {
        let mut raw = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0077).build();
        // Overwrite first attribute length at offset 56..64 with attr_type=0x30, attr_len=0
        raw[56..60].copy_from_slice(&ATTR_TYPE_FILE_NAME.to_le_bytes());
        raw[60..64].copy_from_slice(&0u32.to_le_bytes());
        // Must terminate cleanly instead of looping or panicking
        let parsed = parse_raw_mft_record(&raw, 300, 512).expect("graceful parse");
        assert!(parsed.name.is_none());

        // Truncated buffer shorter than MFT header returns None cleanly
        assert!(parse_raw_mft_record(b"FILE", 301, 512).is_none());
    }

    #[test]
    fn scan_ntfs_volume_rejects_invalid_drive_and_respects_pre_cancel() {
        let progress = Arc::new(Mutex::new(ScanProgress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(
            scan_ntfs_volume('1', &progress, &cancel),
            Err(MftError::NotNtfs)
        );

        cancel.store(true, Ordering::Relaxed);
        let res = scan_ntfs_volume('C', &progress, &cancel);
        #[cfg(windows)]
        assert_eq!(res, Err(MftError::Cancelled));
        #[cfg(not(windows))]
        assert_eq!(res, Err(MftError::NotNtfs));
    }

    #[test]
    fn decodes_unicode_names_and_saturates_wof_allocation_with_exact_single_pass_stats() {
        let mut uni = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE, 0, 0x0088);
        uni.push_file_name(NTFS_ROOT_RECORD_ID, "SHORT~1.DAT", 2, 0x20);
        uni.push_file_name(NTFS_ROOT_RECORD_ID, "日本語_レポート.dat", 1, 0x20);
        uni.push_non_resident_data(0, u64::MAX - 10, 4096, 0, None, &[0x00]);
        uni.push_named_non_resident_data(WOF_STREAM_NAME, 1024, 512);
        let mut raw_uni = uni.build();
        let parsed_uni = parse_raw_mft_record_in_place(&mut raw_uni, 600, 512)
            .expect("valid unicode record");
        assert_eq!(parsed_uni.name.as_deref(), Some("日本語_レポート.dat"));

        let mut dir = SyntheticRecordBuilder::new(MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY, 0, 0x0089);
        dir.push_file_name(NTFS_ROOT_RECORD_ID, "Docs", 3, 0x10);
        let mut raw_dir = dir.build();
        let parsed_dir =
            parse_raw_mft_record_in_place(&mut raw_dir, 601, 512).expect("valid dir record");

        let (summaries, files, dirs, bytes) =
            finalize_parsed_records_with_stats(vec![parsed_uni, parsed_dir], Vec::new());
        assert_eq!(summaries.len(), 2);
        assert_eq!(files, 1);
        assert_eq!(dirs, 1);
        assert_eq!(bytes, 4096);
        assert_eq!(summaries[0].allocated_bytes, u64::MAX);
    }
}
