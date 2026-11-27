# Lumina Pro — Controls, CCleaner+ & WizTree (`win-brightness`)

A fast, lightweight, native Windows system utility written in Rust combining:
1. **Multi-Monitor Screen Brightness Control** (WMI, DDC/CI, Software Gamma)
2. **Windows System Volume & Mute Control** (Core Audio)
3. **CCleaner+ Drive C: Cleaner** (grouped categories, inline file previews before cleaning, one-click Admin elevation, safe Recycle Bin emptying)
4. **WizTree Pro Disk Space Analyzer** (Direct NTFS `$MFT` Turbo scanner + parallel Win32 fallback, Tree View, File View with instant search, File Types breakdown, Interactive Squarified Treemap, and safe Send to Recycle Bin + Open in Explorer)

> Utilitas Windows ringan berbasis Rust untuk kontrol kecerahan layar, volume sistem, pembersihan Drive C: ala CCleaner+, dan analisis ruang disk super cepat ala WizTree (Direct NTFS MFT + Treemap) lewat GUI modern maupun CLI.

---

## Features / Fitur

- **Multi-monitor & multi-backend brightness control**:
  1. **WMI (`root\WMI`)** — Hardware backlight control for built-in laptop/integrated displays (`WmiMonitorBrightness` / `WmiMonitorBrightnessMethods`).
  2. **DDC/CI (`dxva2`)** — Hardware brightness control for external monitors connected via HDMI, DisplayPort, or USB-C (`GetMonitorBrightness` / `SetMonitorBrightness`).
  3. **Software Gamma Fallback (`gdi32` / ColorSystem)** — Automatic fallback via `GetDeviceGammaRamp` / `SetDeviceGammaRamp` when a monitor does not expose WMI or DDC/CI, with a safe minimum luminance floor (~22% physical sRGB luminance at `0%`) so the screen never goes completely black and works cleanly on stock Windows, plus one-click / CLI reset back to 100% linear gamma.
- **Windows System Volume Control (Core Audio)**:
  - Controls the active default Windows audio output device (`IMMDeviceEnumerator` + `IAudioEndpointVolume` + `IPropertyStore`), automatically following output device switches (Speakers, Headphones, HDMI TV, etc.).
  - Supports master volume (`0–100%`), mute/unmute/toggle-mute, and live active device display.
- **CCleaner+ Drive C: Cleaner**:
  - Organizes **15 real Windows junk targets** into **Windows System**, **Browsers & Apps**, and **GPU & Developer** groups: User Temp, Windows Temp, Recycle Bin (`SHQueryRecycleBinW` / `SHEmptyRecycleBinW`), Windows Update & Delivery Optimization cache, Windows Internet/INetCache, Thumbnail/Icon Cache, Crash Dumps/WER/`LiveKernelReports`/`MEMORY.DMP`, Windows & UWP Temp Logs, Defender History & Font Cache, DirectX Shader Cache, Browser Caches only (Chrome, Edge, Brave, Vivaldi, Opera, Arc, Firefox — never touches bookmarks/passwords/cookies/history), Desktop App Caches (Discord, Spotify, Slack, Teams, VS Code, Cursor, Windsurf, Steam, Epic, Telegram, Adobe), GPU Shader Caches, and optional Advanced / Developer caches (npm, Yarn, pnpm, Bun, pip, uv, Cargo, NuGet, Go build, Deno, Gradle, Prefetch).
  - **Expandable Pre-Clean Preview & Single-Category Control**: click any row or `>` to inspect top largest files/subfolders before cleaning, filter categories or hide empty (`0 B`) rows, run **Dry Run** simulations, clean a single category (`Clean This`), or safely move individual previewed junk files to Recycle Bin.
  - **Smart Administrator Mode**: one-click **Relaunch as Admin** preserves your active tab (`--tab cleaner` / `--tab wiztree`), unlocks Direct NTFS MFT Turbo + protected Windows caches, and displays a dismissible post-clean report card with exact freed bytes, skipped counts, and updated Drive C: free space.
- **WizTree Pro Disk Space Analyzer**:
  - **Direct NTFS MFT Turbo Engine**: when elevated on NTFS volumes, reads `$MFT` extents directly via Win32 `FSCTL_GET_NTFS_VOLUME_DATA` + `$DATA` runlist decoding and parses records in parallel with `rayon` for WizTree-class scan speeds; automatically falls back to multi-threaded Win32 `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) when non-elevated or scanning subfolders/non-NTFS drives.
  - **3 WizTree Views + Interactive Squarified Treemap**:
    - **Tree View**: instant (`<1ms`) folder drill-down, breadcrumb navigation, size/allocated columns, and per-row Open / Recycle actions.
    - **File View**: instant search across the entire scanned drive supporting substrings and `*.ext` wildcards, extension filter, and largest-files ranking.
    - **File Types**: extension-by-extension space breakdown color-coded by file category (`Video`, `Audio`, `Image`, `Archive`, `Executable`, `Document`, `Code`, `Disk Image`, `System`, `Other`).
    - **Interactive Squarified Treemap**: click to drill down, hover for details, and click file types to highlight.
  - Safe **Move to Recycle Bin** (`SHFileOperationW` with `FOF_ALLOWUNDO` + strict protected-root rails) and one-click **Open in Explorer**.
- **Smart Windows Console Handling**:
  - Keeps the standard console subsystem so CLI commands work synchronously with full stdout/stderr/pipe/exit-code support in PowerShell and Command Prompt, while automatically detaching its console (`FreeConsole`) when double-clicked directly from Explorer into GUI mode.

---

## Build & Run

Requires Rust (`cargo` / `rustc`) on Windows:

```powershell
# Run GUI (debug)
cargo run

# Build optimized release binary
cargo build --release

# Run release GUI (or jump directly to Quick Cleaner / WizTree tab)
.\target\release\win-brightness.exe
.\target\release\win-brightness.exe --tab cleaner
.\target\release\win-brightness.exe --tab wiztree
```

---

## CLI Usage / Penggunaan CLI

Running with **no arguments** opens the GUI. Passing flags runs in CLI mode:

### Status & Brightness

```powershell
# List all detected monitors and active audio status
win-brightness --list
win-brightness --status

# Get current brightness (all monitors, or a specific monitor by ID or index)
win-brightness --get
win-brightness --get --monitor 0
win-brightness --get --monitor ddc-0

# Set brightness (0..=100) for all monitors or a single monitor
win-brightness --set 75
win-brightness --set 40 --monitor 0
win-brightness --set 60 --monitor wmi-0

# Increase or decrease brightness by 1..=100 percentage points
win-brightness --inc 10
win-brightness --dec 10 --monitor 1

# Reset software gamma ramps back to 100% identity
win-brightness --reset
```

### System Volume & Mute

```powershell
# Get current master volume, mute state, and active output device
win-brightness --volume-get

# Set master volume (0..=100)
win-brightness --volume-set 65

# Increase or decrease master volume by 1..=100 percentage points
win-brightness --volume-inc 5
win-brightness --volume-dec 5

# Mute, unmute, or toggle mute
win-brightness --mute
win-brightness --unmute
win-brightness --toggle-mute

# Combine volume + mute or brightness + volume in one command
win-brightness --volume-set 50 --unmute
win-brightness --set 70 --volume-set 40
```

### Drives, CCleaner+ & WizTree Pro CLI

```powershell
# List all mounted Windows drives with used/free/total space and usage bar
win-brightness --drives

# Scan all Drive C: cleanup categories grouped by section (Windows System, Browsers & Apps, GPU & Developer)
win-brightness --clean-scan

# Inspect largest files/subfolders inside a specific cleanup category
win-brightness --clean-details user-temp
win-brightness --clean-details browser-cache

# Preview Safe cleanup without deleting any files (dry run)
win-brightness --clean-run --dry-run

# Run cleanup on Safe categories (add --include-dev to include Advanced / Developer caches)
win-brightness --clean-run
win-brightness --clean-run --include-dev --dry-run

# WizTree Disk Analyzer: top folders + top file extensions + engine & speed (defaults to C:\)
win-brightness --analyze
win-brightness --analyze C:\Users

# WizTree File View: find largest files with optional wildcard/substring & extension filters
win-brightness --top-files
win-brightness --top-files C:\Users --filter "*.mp4" --limit 20
win-brightness --top-files E:\ --ext iso --limit 10

# WizTree File Types: breakdown of disk usage by extension (defaults to C:\)
win-brightness --file-types
win-brightness --file-types C:\Windows

# Open any folder, file, or Recycle Bin directly in Windows Explorer
win-brightness --open C:\Windows\Temp
win-brightness --open recycle-bin

# Show full CLI help
win-brightness --help
```

---

## Architecture Overview

| Subsystem | API / Engine | Notes |
| --- | --- | --- |
| Brightness (Internal) | **WMI** (`root\WMI`) | Direct laptop backlight control (`WmiMonitorBrightness`). |
| Brightness (External) | **DDC/CI** (`dxva2`) | Hardware OSD brightness. Ensure **DDC/CI** is enabled in your monitor's OSD menu. |
| Brightness (Fallback) | **Software Gamma** (`gdi32` / ColorSystem) | Safe GDI gamma ramp with a visible minimum floor (~22% physical luminance at `0%`). |
| System Volume | **Core Audio** (`IMMDeviceEnumerator` / `IAudioEndpointVolume`) | Dynamically tracks the current default console render device. |
| Direct NTFS MFT Turbo | **Win32 IOCTL** (`FSCTL_GET_NTFS_VOLUME_DATA` + `$MFT` runlist + `rayon`) | Ultra-fast direct MFT record reader when elevated on NTFS roots; falls back seamlessly to Win32 Parallel. |
| Win32 Parallel Scanner & Cleaner | **`FindFirstFileExW`** (`FindExInfoBasic` + `LARGE_FETCH`) + `rayon` + `SHQueryRecycleBinW` / `SHEmptyRecycleBinW` / `SHFileOperationW` | Skips reparse points/junctions to prevent cycles, handles locked files gracefully, and builds an instant drill-down `DiskTree`. |

---

## Running Tests

```powershell
cargo test
```
