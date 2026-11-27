# Lumina Pro — Controls, Disk & Cleaner, and Status (`win-brightness`)

[![CI](https://github.com/dwirx/lumina-pro/actions/workflows/ci.yml/badge.svg)](https://github.com/dwirx/lumina-pro/actions/workflows/ci.yml)
[![Release](https://github.com/dwirx/lumina-pro/actions/workflows/release.yml/badge.svg)](https://github.com/dwirx/lumina-pro/actions/workflows/release.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6?logo=windows)](https://github.com/dwirx/lumina-pro/releases)
[![Language](https://img.shields.io/badge/built%20with-Rust%202021-orange?logo=rust)](https://www.rust-lang.org/)

A fast, standalone, native **Windows 10/11 desktop & CLI utility written in Rust** that unifies everyday PC tools into a single executable:

1. **Multi-Monitor Screen Brightness Control** — WMI (laptop panels), DDC/CI (external monitors), and safe Software Gamma fallback.
2. **Windows System Volume & Mute Control** — Native Core Audio (`IAudioEndpointVolume`) that automatically tracks your active output device.
3. **CCleaner+ Drive C: Quick Cleaner** — 15 safe & grouped Windows/Browser/App/GPU/Dev cache categories with expandable pre-clean file previews, Dry Run simulation, single-category clean, and 1-click Administrator elevation.
4. **WizTree Pro Disk Space Analyzer** — Direct NTFS `$MFT` Turbo scanner (plus parallel Win32 `FindFirstFileExW` fallback), instant `<1 ms` folder drill-down, drive-wide File View search, File Types breakdown, Interactive Squarified Treemap, safe Move to Recycle Bin, and Open in Explorer.
5. **Live System Status** — CPU, GPU, memory, disk I/O, network traffic, battery, and a searchable process list with a compact tray panel.

> **Ringkasan (Bahasa Indonesia):** Utilitas Windows ringan berbasis Rust (1 file `.exe` portable) untuk mengatur kecerahan banyak layar, volume sistem, pembersihan sampah Drive `C:` ala **CCleaner+**, serta analisis ruang disk super cepat ala **WizTree** lengkap dengan **Direct NTFS `$MFT`**, **Treemap interaktif**, tombol **Open Folder**, dan mode **Administrator 1-klik** — tersedia melalui GUI modern maupun CLI.

---

## Table of Contents

- [Download & Installation](#download--installation)
- [Features Deep Dive](#features-deep-dive)
  - [1. Multi-Monitor Brightness Control](#1-multi-monitor-brightness-control)
  - [2. Windows System Volume (Core Audio)](#2-windows-system-volume-core-audio)
  - [3. CCleaner+ Drive C: Quick Cleaner](#3-ccleaner-drive-c-quick-cleaner)
  - [4. WizTree Pro Disk Analyzer & Treemap](#4-wiztree-pro-disk-analyzer--treemap)
  - [5. Live System Status](#5-live-system-status)
- [Administrator Mode & NTFS MFT Turbo](#administrator-mode--ntfs-mft-turbo)
- [GUI Keyboard Shortcuts](#gui-keyboard-shortcuts)
- [CLI Reference](#cli-reference)
- [Safety & Privacy Guarantees](#safety--privacy-guarantees)
- [Architecture & Project Layout](#architecture--project-layout)
- [Building from Source](#building-from-source)
- [Automated CI & GitHub Releases](#automated-ci--github-releases)
- [Changelog](#changelog)

---

## Download & Installation

### Option 1: Portable Binary (Recommended)

Download the latest release from [**GitHub Releases**](https://github.com/dwirx/lumina-pro/releases):

- `LuminaPro-vX.Y.Z-windows-x86_64.exe` — double-click to run directly (no installer, no runtime dependencies).
- `LuminaPro-vX.Y.Z-windows-x86_64.zip` — portable archive containing `LuminaPro.exe`, `README.md`, and `CHANGELOG.md`.
- `SHA256SUMS.txt` — verify download integrity with PowerShell:

```powershell
Get-FileHash .\LuminaPro-v0.1.0-windows-x86_64.exe -Algorithm SHA256
```

### Option 2: Build from Source

Requires **Rust 1.80+** (`rustc` & `cargo`) on Windows 10/11:

```powershell
git clone https://github.com/dwirx/lumina-pro.git
cd lumina-pro
cargo build --release
.\target\release\win-brightness.exe
```

---

## Features Deep Dive

### 1. Multi-Monitor Brightness Control

Automatically detects every active Windows display and binds the optimal control backend without double-listing:

| Method | Windows API | Target Displays | Notes |
| --- | --- | --- | --- |
| **WMI** | `root\WMI` (`WmiMonitorBrightness` & `WmiMonitorBrightnessMethods`) | Built-in laptop / integrated panels | Hardware backlight control with EDID friendly names. |
| **DDC/CI** | `dxva2` (`GetMonitorBrightness` / `SetMonitorBrightness`) | External monitors (HDMI / DP / USB-C) | Hardware OSD brightness (ensure DDC/CI is enabled in monitor OSD). |
| **Software Gamma** | `gdi32` (`GetDeviceGammaRamp` / `SetDeviceGammaRamp`) | TVs, monitors without DDC/CI, virtual displays | Safe floor (`MIN_GAMMA_SCALE = 0.50`, ~22% physical sRGB luminance at `0%`) compatible with stock Windows `win32k`, exact readback, plus 1-click **Reset Gamma**. |

- **Non-blocking 60 FPS UI**: slider drags are coalesced in a dedicated background `control-worker` thread so DDC/CI or WMI latency never stalls rendering.
- **Quick Brightness Presets**: `Night (20%)`, `Dim (45%)`, `Normal (75%)`, `Full (100%)`.
- **Sync All Monitors**: toggleable master brightness slider across multiple displays.
- **Background OS Sync**: gently syncs every ~2 seconds when idle so laptop `Fn` keys or Windows Quick Settings stay aligned.

---

### 2. Windows System Volume (Core Audio)

- Uses native **Windows Core Audio** (`IMMDeviceEnumerator` -> `GetDefaultAudioEndpoint(eRender, eConsole)` -> `IAudioEndpointVolume` + `IPropertyStore`).
- Dynamically resolves the active default output device on every operation — switching between Speakers, Headphones, and HDMI TV audio works seamlessly with zero stale COM handles.
- Zero-drift nearest-integer scalar conversion (`0..=100%`), Mute/Unmute/Toggle Mute, dynamic vector speaker icon (slash when muted, 1–3 sound waves by level), and anti-pop volume-before-unmute ordering when dragging volume out of mute.

---

### 3. CCleaner+ Drive C: Quick Cleaner

Scans **15 dynamic Windows cleanup categories** in parallel and organizes them into 3 collapsible groups with inline pre-clean inspection:

| Category ID | Group | Default Tier | Admin Hint | What Is Cleaned |
| --- | --- | --- | --- | --- |
| `user-temp` | Windows System | Safe | No | `%TEMP%` and `%LOCALAPPDATA%\Temp` |
| `win-temp` | Windows System | Safe | Yes | `C:\Windows\Temp` |
| `recycle-bin` | Windows System | Safe | No | Windows Recycle Bin (`SHQueryRecycleBinW` / `SHEmptyRecycleBinW`) |
| `win-update-cache` | Windows System | Safe | Yes | `SoftwareDistribution\Download` & Delivery Optimization caches |
| `inet-cache` | Windows System | Safe | No | Windows `INetCache` & Temporary Internet Files |
| `thumb-cache` | Windows System | Safe | No | Explorer `thumbcache_*.db` & `iconcache_*.db` |
| `crash-wer` | Windows System | Safe | Yes | `CrashDumps`, WER reports, `Minidump`, `LiveKernelReports`, `MEMORY.DMP` |
| `win-logs` | Windows System | Safe | Yes | CBS/DISM/WindowsUpdate logs, `Panther`, `Debug`, UWP `TempState` & `AC\INetCache` |
| `win-defender-font-cache` | Windows System | Safe | Yes | Defender scan history cache & Windows `FontCache` |
| `directx-cache` | Windows System | Safe | No | `%LOCALAPPDATA%\D3DSCache` |
| `prefetch` | Windows System | Advanced | Yes | `C:\Windows\Prefetch` (rebuilt by Windows) |
| `browser-cache` | Browsers & Apps | Safe | No | **Caches only** (`Cache`, `Code Cache`, `GPUCache`, `Dawn*`, `Service Worker\CacheStorage`) for Chrome, Edge, Brave, Vivaldi, Opera/GX, Arc & Firefox |
| `app-caches` | Browsers & Apps | Safe | No | Safe caches for Discord (Stable/Canary/PTB), Spotify, Slack, Teams, VS Code, Cursor, Windsurf, Antigravity, Steam, Epic Games, Telegram & Adobe Media Cache |
| `gpu-shader-cache` | GPU & Developer | Safe | No | NVIDIA (`DXCache`, `GLCache`, `NV_Cache`), AMD (`DxCache`, `DxcCache`, `GLCache`), Intel (`ShaderCache`) |
| `dev-caches` | GPU & Developer | Advanced | No | npm, Yarn, pnpm, Bun, pip, uv, Cargo registry cache, NuGet, Go build, Deno & Gradle caches |

**Quick Cleaner GUI capabilities:**
- **Expandable Pre-Clean Preview**: click any category row or `>` to view the top 15 largest files/folders inside that category before cleaning.
- **Per-Item & Single-Category Control**: `Open` (highlight in Explorer) or safely `Recycle` individual previewed files, or click **`Clean This`** to clean just one category.
- **Filter, Hide Empty & Group Toggles**: real-time filter box across categories & preview filenames, `Hide Empty` toggle, `Expand/Collapse Previews`, and per-group `Select` / `Clear`.
- **Dry Run Simulation & Post-Clean Report Card**: test exact deletable/locked counts with **Dry Run**, then review freed bytes, deleted files/folders, skipped count, duration, and updated `C:\` free space in a dismissible report banner.

---

### 4. WizTree Pro Disk Analyzer & Treemap

Built for maximum Windows scanning speed and visual clarity:

- **Clickable 4-Column Drive Strip**: displays all mounted drives (`C:\` first) with color-coded usage bars (`<70%` emerald, `70–85%` amber, `>85%` coral). Click any drive card to immediately analyze it in WizTree, or click **`Open`** to open it in Windows Explorer.
- **Hybrid Dual-Speed Engine**:
  - **NTFS MFT Turbo (`src/cleaner/mft.rs`)**: when running as Administrator on an NTFS volume, opens `\\.\X:`, queries `FSCTL_GET_NTFS_VOLUME_DATA`, decodes `$MFT` record 0's multi-extent `$DATA` runlist, streams aligned multi-megabyte chunks, applies bounds-checked USA sector fixups, and decodes records in parallel with `rayon` (~80k–100k+ files/sec on NVMe SSDs!).
  - **Win32 Parallel (`src/cleaner/scanner.rs`)**: when non-elevated or scanning subfolders/non-NTFS drives, uses `FindFirstFileExW` with `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH` + `rayon` work stealing (reading file sizes & attributes directly from `WIN32_FIND_DATAW` with zero extra `stat()` syscalls).
- **3 Synchronized WizTree Views + Interactive Squarified Treemap**:
  - **Tree View**: breadcrumb bar, `Up` (`Backspace`), folder filter, `<1 ms` drill-down, proportional size bars, `Open`, and safe 2-step `Recycle`.
  - **File View**: instant search across every scanned file on the drive supporting substrings and wildcards (`*.mp4`, `*.iso`, `*.zip`), sorted largest-first, with `Copy`, `Open`, and `Recycle`.
  - **File Types**: ranked extension breakdown color-coded across 10 file categories (`Video`, `Audio`, `Image`, `Archive`, `Executable`, `Document`, `Code`, `Disk Image`, `System`, `Other`). Click any extension to filter File View & highlight matching blocks in the Treemap.
  - **Interactive Squarified Treemap**: Bruls-Huizing-van Wijk layout synced with the current directory and filters — hover for rich tooltips, single-click to select, double-click folders to drill down, right-click for `Open in Explorer` / `Copy Path` / `Move to Recycle Bin`.

---

### 5. Live System Status

- Open **Status** with `Ctrl+3` or `--tab status`. The charts update about once per second and show up to 30 samples. Disk shows read and write rates, and Network shows download and upload rates. Readings depend on the available Windows counters and hardware.
- Search processes by name or PID, click a column to sort, and select a process to see its executable, parent process, and uptime when Windows makes those details available.
- Left-click the Lumina notification-area icon to open the compact panel. Right-click for **Open Status**, **Keep Screen On**, **Clean Screen**, and **Quit**. The runner animates faster as CPU load rises. Minimizing the main window keeps the tray active.
- **Keep Screen On** keeps the display awake while Lumina is running. **Clean Screen** opens a black fullscreen window. Press `Esc` to exit.

## Administrator Mode & NTFS MFT Turbo

Lumina Pro works out of the box without Administrator rights, and offers **1-click UAC elevation** whenever you want maximum cleaning power and MFT Turbo speed:

| Capability | Standard Mode | Administrator Mode |
| --- | --- | --- |
| Brightness (WMI, DDC/CI, Gamma) & Volume | Full | Full |
| User Temp, Browser, App, GPU, Dev Caches, Recycle Bin | Full | Full |
| Protected Windows System Caches (`Windows\Temp`, `SoftwareDistribution`, `CBS`, `Prefetch`, `MEMORY.DMP`, `FontCache`) | Partial (locked items safely skipped) | **Full cleaning unlocked** |
| Disk Analyzer Engine | `Win32 Parallel` (`FindFirstFileExW`) | **`NTFS MFT Turbo` (direct `$MFT` read)** |

Clicking **`Relaunch as Admin`** (in the top status bar, Quick Cleaner banner, or WizTree toolbar) triggers Windows UAC (`ShellExecuteW("runas")`) and automatically passes `--tab cleaner` or `--tab wiztree` so the elevated window reopens directly on your active tab.

---

## GUI Keyboard Shortcuts

| Shortcut | Context | Action |
| --- | --- | --- |
| `Ctrl+1` | Global | Switch to **Controls** tab (Brightness & Volume) |
| `Ctrl+2` | Global | Switch to **Disk & Cleaner** tab |
| `Ctrl+3` | Global | Switch to **Status** tab |
| `Esc` | Compact Status or Clean Screen | Close the compact window or exit fullscreen cleaning mode |
| `R` | Controls or Disk & Cleaner | Refresh displays, audio, or the active disk view |
| `Up` / `Right` | Controls tab | Increase brightness by `+5%` |
| `Down` / `Left` | Controls tab | Decrease brightness by `-5%` |
| `1` / `2` / `3` / `4` | Controls tab | Apply brightness preset (`20%` / `45%` / `75%` / `100%`) |
| `Shift+Up` / `PageUp` | Controls tab | Increase system volume by `+5%` |
| `Shift+Down` / `PageDown` | Controls tab | Decrease system volume by `-5%` |
| `M` | Controls tab | Toggle audio Mute / Unmute |
| `Backspace` | WizTree Analyzer | Navigate up one parent folder |

---

## CLI Reference

Running `win-brightness.exe` with **no arguments** opens the GUI (and automatically detaches the stray console via `FreeConsole` when double-clicked from Explorer). Passing flags runs synchronously in PowerShell / Command Prompt with full stdout/stderr and exit codes.

### Launch GUI on a Specific Tab

```powershell
win-brightness.exe                  # Open GUI (default Controls tab)
win-brightness.exe --tab controls   # Open GUI on Controls tab
win-brightness.exe --tab cleaner    # Open GUI directly on CCleaner+ Quick Cleaner
win-brightness.exe --tab wiztree    # Open GUI directly on WizTree Analyzer
win-brightness.exe --tab status     # Open GUI directly on live System Status
```

### Displays & Brightness

```powershell
win-brightness.exe --list                     # List displays & audio status
win-brightness.exe --status                   # Full status of displays & audio
win-brightness.exe --get                      # Read brightness of all monitors
win-brightness.exe --get --monitor 0          # Read brightness by 0-based index
win-brightness.exe --get --monitor wmi-0      # Read brightness by monitor ID
win-brightness.exe --set 75                   # Set all monitors to 75%
win-brightness.exe --set 40 --monitor 0       # Set monitor 0 to 40%
win-brightness.exe --inc 10                   # Increase brightness by 10%
win-brightness.exe --dec 10 --monitor 1       # Decrease monitor 1 by 10%
win-brightness.exe --reset                    # Reset software gamma ramps to 100%
```

### System Volume & Mute

```powershell
win-brightness.exe --volume-get               # Show volume %, mute state, and active device
win-brightness.exe --volume-set 65            # Set master volume to 65%
win-brightness.exe --volume-inc 5             # Increase volume by 5%
win-brightness.exe --volume-dec 5             # Decrease volume by 5%
win-brightness.exe --mute                     # Mute active output device
win-brightness.exe --unmute                   # Unmute active output device
win-brightness.exe --toggle-mute              # Toggle mute state
win-brightness.exe --set 70 --volume-set 50   # Combine brightness & volume in one call
```

### Drives, CCleaner+ & WizTree Pro

```powershell
# Drives overview
win-brightness.exe --drives

# CCleaner+ Quick Cleaner
win-brightness.exe --clean-scan                         # Grouped reclaimable space scan
win-brightness.exe --clean-details browser-cache        # Preview top 15 largest items in a category
win-brightness.exe --clean-run --dry-run                # Safe simulation (no files deleted)
win-brightness.exe --clean-run                          # Clean Safe categories
win-brightness.exe --clean-run --include-dev            # Clean Safe + Advanced/Developer caches

# WizTree Pro Disk Analysis
win-brightness.exe --analyze                            # Analyze C:\ (NTFS MFT Turbo if Admin)
win-brightness.exe --analyze D:\Projects                # Analyze any drive or subfolder
win-brightness.exe --top-files C:\ --limit 25           # Top 25 largest files on C:\
win-brightness.exe --top-files C:\Users --filter "*.mp4" --limit 20
win-brightness.exe --top-files E:\ --ext iso --limit 10
win-brightness.exe --file-types C:\                     # Extension breakdown by total size

# Open directly in Windows Explorer
win-brightness.exe --open C:\Windows\Temp
win-brightness.exe --open recycle-bin

# Full CLI help
win-brightness.exe --help
```

---

## Safety & Privacy Guarantees

- **Strict Reparse-Point / Junction Safety**: both the scanner and deletion engine skip `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks, NTFS junctions, mount points) — preventing circular directory loops and ensuring cleanup never follows a junction outside a target folder.
- **Protected System Root Rails**: `is_protected_root()` unconditionally refuses to clean or recycle drive roots (`C:\`), `C:\Windows`, `C:\Windows\System32`, `C:\Windows\SysWOW64`, `C:\Users`, `C:\Program Files`, `C:\Program Files (x86)`, `C:\ProgramData`, and user profile roots.
- **Caches-Only Browser & App Rules**: browser and desktop app cleaners strictly target disposable cache/shader/log directories and **never** touch bookmarks, saved passwords, cookies, history, extensions, or user documents.
- **Nested Path Deduplication**: `dedup_nested_paths()` strips overlapping descendant paths before parallel cleanup to eliminate race conditions and double-counting.
- **Two-Step Confirmation & Undoable Recycle**: GUI cleanup requires explicit 2-step confirmation (`Clean Selected` -> `Confirm Clean`), and WizTree/preview file removal moves files to the **Windows Recycle Bin** (`SHFileOperationW` with `FOF_ALLOWUNDO`) rather than permanently erasing them.
- **100% Offline & Local**: zero telemetry, zero network requests, zero background services.

---

## Architecture & Project Layout

```text
src/
├── main.rs                  # Entry point, lazy CLI backends, smart FreeConsole detach
├── types.rs                 # Shared data contracts, FileCategory classifier, format_bytes
├── cli.rs                   # Full clap CLI parser, command handlers & mock-tested suites
├── backend/
│   ├── mod.rs               # BrightnessManager aggregation & display deduplication
│   ├── wmi.rs               # root\WMI COM laptop backlight control (RAII ComGuard)
│   ├── ddcci.rs             # dxva2 physical monitor DDC/CI brightness (RAII guard)
│   ├── gamma.rs             # Safe GDI gamma ramp fallback (0.50 floor, exact readback)
│   └── audio.rs             # Dynamic Windows Core Audio endpoint volume & mute control
├── cleaner/
│   ├── mod.rs               # Public cleaner & disk analyzer facade
│   ├── drives.rs            # Drive enumeration, Explorer launcher, UAC relaunch, Recycle Bin
│   ├── mft.rs               # Direct NTFS $MFT volume reader (IOCTL + USA fixup + rayon)
│   ├── scanner.rs           # Hybrid MFT + Win32 FindFirstFileExW parallel DiskTree engine
│   └── targets.rs           # 15 CCleaner+ categories, top-item sampling & parallel cleaner
└── ui/
    ├── mod.rs               # eframe/wgpu (DX12) viewport & --tab initialization
    ├── theme.rs             # Windows 11 dark-slate palette & vector painter icons/controls
    ├── app.rs               # Main Lumina Pro shell, Controls 2-column dashboard & worker
    ├── cleaner_tab.rs       # Admin bar, 4-drive strip, CCleaner+ grouped expandable cleaner
    ├── wiztree_view.rs      # WizTree Tree View, File View search, File Types & telemetry
    └── treemap.rs           # Interactive Bruls-Huizing-van Wijk Squarified Treemap
```

---

## Building from Source

```powershell
# Run all unit tests (85 tests covering backend, MFT parser, cleaner safety, CLI & UI)
cargo test --all-targets

# Lint with Clippy (zero warnings policy)
cargo clippy --all-targets -- -D warnings

# Build optimized release executable (opt-level = 3, thin LTO, stripped)
cargo build --release
```

---

## Automated CI & GitHub Releases

This repository includes two ready-to-use GitHub Actions workflows in [`.github/workflows/`](.github/workflows):

1. **Continuous Integration ([`ci.yml`](.github/workflows/ci.yml))**:
   - Runs automatically on every push and pull request to `main` on `windows-latest`.
   - Executes `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo build --release --locked`, and uploads `win-brightness.exe` as a build artifact.
2. **Automated Release Builder ([`release.yml`](.github/workflows/release.yml))**:
   - **Tag trigger**: push any `v*` tag to automatically test, lint, build `x86_64-pc-windows-msvc`, package portable `.exe` + `.zip` + `SHA256SUMS.txt`, extract release notes from `CHANGELOG.md`, and publish a GitHub Release:
     ```powershell
     git tag v0.1.0
     git push origin v0.1.0
     ```
   - **Manual trigger**: run **Actions -> Release -> Run workflow** directly from GitHub and enter a tag (e.g. `v0.1.1`).

---

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for the complete version history and detailed release notes.
