# Changelog

All notable changes to **Lumina Pro (`win-brightness`)** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0-beta.11] - 2026-12-01

### Added

- Charging Cost tracks AC energy and cost in rupiah, including when the battery is idle. It supports PLN household presets, wattmeter calibration, and live readings from compatible Shelly power meters.
- The tray shows watts, the reading source, and today's cost. The tray panel and Floating Bar have drag handles and remember their positions across restarts.
- SQLite preserves tariffs, daily charging history, and the last AC session. The Data tab exports and restores JSON backups and clears charging history after confirmation.
- Local Storage shows scan history and operation logs, plus a storage inventory for AI models, caches, and other disk usage.
- Analyze includes a File Finder for exact duplicates, similar media, large and old files, empty folders, and broken shortcuts.

### Changed

- Expanded cleanup coverage for developer tools, AI applications, and desktop software, and refined storage review and cleanup layouts.
- Charging Cost shows a recent-power chart, session totals, and animated recording indicators.

### Fixed

- Charging totals account for AC transitions and exclude time spent suspended. An invalid backup leaves saved charging data intact.

## [0.2.0-beta.10] - 2026-12-01

### Added

- **Optimize now** refreshes Windows icons and clears the local DNS cache in one click. The panel shows the current step, duration, and individual results, including partial success.

### Changed

- The Optimize dashboard opens directly on Quick Optimize. **Customize** opens the preview and confirmation for Start and Search, startup entries, SSD retrim, and Windows image checks.
- DNS refresh uses Windows’ built-in `ipconfig.exe` and reports errors returned by Windows.

### Fixed

- Quick Optimize preserves custom selections and prevents a second run from starting while an action is in progress.

## [0.2.0-beta.9] - 2026-11-30

### Added

- **System Cleanup** analyzes the Windows component store (WinSxS) through DISM. Review Windows’ recommendations, confirm Administrator cleanup, and see the servicing report and any restart requirement. Disk Cleanup opens on the Windows drive for additional options.
- **Cleanup estimates by drive** distinguish the Windows drive, other drives, and Windows-managed data with an unknown location. Reports show observed free space before and after cleanup alongside the logical size of the removed files.

### Changed

- **Analyze** opens folder contents with one click from the drive treemap or sidebar. Browse by size, review modification dates, and navigate with breadcrumbs or Up. Open the smaller-items group for the entries summarized on the map.
- Folder results and largest files have right-click actions for Explorer, copying paths, and reviewing a move to the Recycle Bin.

### Fixed

- Rescanning retains the open folder when it still exists. An interrupted scan worker now ends with an error message.
- Cleanup previews distinguish unavailable Recycle Bin and Delivery Optimization counts from empty results. Delivery Optimization loads the Windows PowerShell executable and module from the Windows system directory.

## [0.2.0-beta.8] - 2026-11-30

### Added

- **Network Monitor** shows live download and upload rates, usage history from one hour to 30 days, and per-process traffic with application icons. View local IP, gateway, DNS, link speed, and proxy settings. Request a public IP and ISP lookup from the Connection card.
- **Internet speed test** measures HTTPS latency, jitter, download, and upload. Choose Cloudflare, LibreSpeed Prague, or LibreSpeed London. Auto can retry individual measurements on another server and shows which server provided each result.
- **Developer Cleanup** scans package downloads, IDE caches, and selected logs for pnpm, Yarn, Bun, pip, Go, Cargo, rustup, NuGet, Visual Studio, VS Code, Cursor, JetBrains, Google Cloud CLI, Hex, Haskell Stack, and Opam.
- **Project Purge** finds build artifacts from supported project manifests. Review matching folders and move the selected artifacts to the Recycle Bin. Git checks protect tracked files when Git is available.
- **Status process inspector** opens from a process row and shows its parent chain, command line, threads, handles, I/O, and local ports. The context menu can pin a row, copy its name or PID, open its file location, or request a normal close or force quit after confirmation.

### Changed

- Expanded cleanup coverage for browsers, desktop and AI apps, Windows logs and crash dumps, graphics and installer caches, and aged MSI downloads. Delivery Optimization previews completed downloads and uses the Windows cleanup cmdlet when elevated.
- **Apps Leftovers** rescans when opened and supports path search, Explorer previews, and a confirmation showing selected locations. The cleanup report identifies skipped items and opens the registry backup folder when available.

### Fixed

- Speed tests use native Windows HTTP and proxy settings to resolve startup failures caused by launching `curl.exe`.
- Network charts distinguish gaps in monitoring from zero traffic. The application traffic table keeps its headers and rate columns aligned as the list updates.
- Removed apps remain in the inventory history when their leftovers appear later. Cleanup rechecks ownership against installed apps, protects unselected subfolders, and reports partial cleanup separately from complete success.
- Specified stroke width types explicitly so the Windows release build passes the current Rust lint checks.

## [0.2.0-beta.7] - 2026-11-30

The Windows release workflow stopped at Clippy. These changes shipped in beta.8.

## [0.2.0-beta.6] - 2026-11-30

### Added

- Select cleanup categories directly from a Windows-style checklist. Use Select all, select a group, or use Select results while searching. Bulk selection skips empty categories and categories that require elevation.
- The Selection menu offers optional Temporary files and All available modes for future scans.

### Changed

- Categories start unchecked in Manual mode. Manual selections carry into the next scan, and the Safe, Safe+Temp, and Deep presets were retired.
- Temporary-file categories appear first under Windows System. Checkboxes align on the left, and file counts and sizes align on the right.
- The Clean header uses two compact rows for scan status, search, and selection controls. Auto Clean, scheduling, administrator access, and scan details are in More. Dry Run and Clean Selected stay together below the list.

## [0.2.0-beta.5] - 2026-11-30

### Added

- Browse every cleanup target location and open it in Explorer or copy its path. Search categories, target paths, and the largest scanned file samples.
- The selection summary shows estimated size, file count, and selected categories outside the current filter.

### Changed

- Aligned category rows and grouped Dry Run and Clean Selected in one action bar. Cleaning the selection requires confirmation.
- Safe, Safe+Temp, and Deep apply automatically after Analyze. Editing a checkbox, group, or Quick Select preset switches to Manual and preserves your choices on the next scan.
- Show actual C: free space and group totals separately from the cleanup estimate, which can include targets on other drives.

### Fixed

- Empty categories can no longer be added via bulk selection.
- Fixed Clippy errors in AI Tool Cleanup that blocked the previous Windows release workflow.

## [0.2.0-beta.4] - 2026-11-30

### Added

- **Interactive Brand Icon Menu**: Click the Lumina Pro icon in the top-left header to open a quick-access utility menu with 11 working tools:
  - **Settings**: Configure Windows startup registration (`HKCU\...\Run`), background display/audio sync, Keep Screen On, Hide Desktop Icons, Floating Status Bar, and Administrator elevation.
  - **Keep Screen On** & **Clean Screen**: Quick toggles directly from the brand menu with live active status badges.
  - **Desktop Icons Hidden / Hide Desktop Icons**: Instant native Windows desktop icon visibility toggle (`SHELLDLL_DefView`) with live state indicator.
  - **Network & Speed Test**: Displays active Windows network adapter details (IPv4, Gateway, DNS, Link Speed, Public IP, ISP) and runs a real Ping/Jitter, Download, and Upload speed test.
  - **Floating Status Bar**: Draggable, always-on-top compact status bar showing live CPU, RAM, and Network ↓/↑ telemetry.
  - **AI Tool Cleanup**: Scans and safely cleans temporary caches, GPU/Dawn shaders, logs, and broken partial model downloads for Cursor, Windsurf, Antigravity/Gemini, Claude Desktop & Code, VS Code & Copilot, Trae, ChatGPT Desktop, LM Studio, Ollama, Zed & Continue, Pip/UV, and optional Model Caches (Hugging Face, PyTorch, Whisper) with expandable per-folder breakdown, Top 8 largest files, Dry Run simulation, Quick Select chips, and 1-Click Clean.
  - **Run Doctor**: 8-point Windows system health diagnostics (Drive C: free space, memory pressure, display drivers, audio output, network & DNS, `%TEMP%` bloat, pending Windows reboot, and admin privilege status) with a 0–100 health score and quick-action jumps.
  - **Check for Updates**, **What's New**, and **About Lumina Pro**: Live GitHub Releases version check, formatted changelog viewer, and system summary modal.
- **Deep Drive C: Cleanup & Auto-Select Modes**:
  - Added **Auto-Select** presets (`Safe`, `Safe+Temp`, `Deep`, `Manual`) that automatically select matching categories after every scan.
  - Added **Quick Select** chips (`Temp`, `Browsers`, `Apps`, `GPU & Dev`, `Recycle Bin`, `Logs & Dumps`) with live sizes and a **1-Click Clean** action button in the toolbar.
  - Added **Updater, Driver & Telemetry Leftovers** (`C:\AMD`, EdgeUpdate, Google Update, WinGet, Squirrel, Windows Defender scan history, Search Temp, ETL logs) and expanded developer & desktop caches (JetBrains IDEs, `.npm\_cacache`, `.cargo\registry\src`, `.gradle\wrapper\dists`, Playwright, Puppeteer, CapCut, Zoom, OBS, OneDrive/DriveFS logs, RDP cache, Claude, LM Studio, Trae).

### Changed

- **Clean Workspace UI Polish**: Added a 3-segment Drive `C:` storage gauge bar (Used / Selected Reclaimable / Free) with projected free-space impact, per-group size totals, proportional size bars and percentage shares on every category card, scanned folder lists with `Open` buttons, and expanded inline previews up to the Top 25 largest files.

## [0.2.0-beta.3] - 2026-11-29

### Added

- **Auto Clean** scans for recommended caches and cleans them in one action. Enable the optional 24-hour schedule to repeat cleanup while Lumina stays open.
- **Clean recommendations** highlight the largest eligible category and show the size and file count for each recommendation. Regular, writable `.tmp` files directly in the user's local Temp folder qualify after seven days without modification. Lumina rechecks file eligibility under an exclusive handle before removal.

### Changed

- The Optimize landing page now uses the same navigation, footer, colors, and button styles as the other tabs.
- Cleanup previews distinguish estimated reclaimable space from bytes freed by a completed cleanup.

### Fixed

- Apps keeps uninstall results tied to the confirmed app when the selection changes. The confirmation shows app details, and the result distinguishes cancellation, pending restart, and unverified removal.
- Refresh shortcuts wait for the uninstall confirmation to close.

## [0.2.0-beta.2] - 2026-11-29

- Monitor live system activity and inspect processes from Status or the compact Windows tray panel.
- Review installed app sizes and versions, and manage startup tasks and services.
- Explore disk usage with the drive chooser, folder map, and largest-files view.
- Preview Mercury Optimize maintenance and recheck SSD retrim eligibility before execution.
- Open the timed Clean Screen overlay from the tray and hold the exit button to leave early.

## [0.1.0] - 2026-11-28

### Added

#### Multi-Monitor Screen Brightness Control
- **WMI Backend (`src/backend/wmi.rs`)**: Native `root\WMI` COM implementation (`WmiMonitorBrightness` & `WmiMonitorBrightnessMethods::WmiSetBrightness`) with EDID friendly name lookup and RAII `ComGuard`.
- **DDC/CI Backend (`src/backend/ddcci.rs`)**: Win32 `dxva2` physical monitor enumeration & brightness control with RAII `PhysicalMonitorsGuard` (`DestroyPhysicalMonitors`) and automatic normalization (`0..=100%`).
- **Software Gamma Fallback (`src/backend/gamma.rs`)**: GDI `GetDeviceGammaRamp` / `SetDeviceGammaRamp` fallback for displays without WMI or DDC/CI, using a stock-Windows-compatible minimum floor (`MIN_GAMMA_SCALE = 0.50`, ~22% physical sRGB luminance at `0%`) and exact readback without drift.
- **Controls Dashboard (`src/ui/app.rs`, `src/ui/theme.rs`)**: Windows 11 dark-slate `eframe`/`egui` (`wgpu` DX12) GUI with non-blocking coalesced worker thread, quick brightness presets (`Night 20%`, `Dim 45%`, `Normal 75%`, `Full 100%`), toggleable `Sync All Monitors`, `Reset Gamma`, keyboard shortcuts, and gentle 2-second external OS sync.

#### Windows System Volume & Mute Control
- **Core Audio Backend (`src/backend/audio.rs`)**: Dynamic `IMMDeviceEnumerator` -> `IAudioEndpointVolume` + `IPropertyStore` integration tracking active output device switches (Speakers, Headphones, HDMI TV) with zero-drift `0..=100%` scalar rounding and graceful `NoDevice` handling.
- **System Volume UI & CLI**: Cyan-accented System Volume card with dynamic painter-drawn speaker waves/mute slash, anti-pop volume-before-unmute ordering, and CLI flags (`--volume-get`, `--volume-set`, `--volume-inc`, `--volume-dec`, `--mute`, `--unmute`, `--toggle-mute`, `--status`).

#### CCleaner+ Drive C: Quick Cleaner
- **15 Grouped Cleanup Categories (`src/cleaner/targets.rs`)**:
  - *Windows System*: User Temp, Windows Temp, Recycle Bin (`SHQueryRecycleBinW` / `SHEmptyRecycleBinW`), Windows Update & Delivery Optimization Cache, Windows Internet & WebView Cache (`INetCache`), Thumbnail & Icon Cache, Crash Dumps / WER / `LiveKernelReports` / `MEMORY.DMP`, Windows & UWP Temp Logs, Defender History & Font Cache, DirectX Shader Cache, and Windows Prefetch (Advanced).
  - *Browsers & Apps*: Disposable web & Service Worker caches only for Chrome, Edge, Brave, Vivaldi, Opera/GX, Arc & Firefox; safe caches for Discord (Stable/Canary/PTB), Spotify, Slack, Teams, VS Code, Cursor, Windsurf, Antigravity, Steam, Epic Games, Telegram & Adobe Media Cache.
  - *GPU & Developer*: NVIDIA/AMD/Intel shader caches, plus optional Developer & Package Manager caches (npm, Yarn, pnpm, Bun, pip, uv, Cargo registry, NuGet, Go build, Deno, Gradle).
- **Interactive CCleaner+ UI (`src/ui/cleaner_tab.rs`)**: Expandable inline top-15 file previews per category, real-time category/file filter, `Hide Empty` toggle, `Expand/Collapse Previews`, per-group `Select`/`Clear`, single-category `Clean This` (2-step confirm), per-file `Open` & `Recycle`, `Dry Run` simulation button, and dismissible post-clean report card showing freed bytes, skipped items, duration, and updated `C:\` free space.
- **1-Click Administrator Elevation (`src/cleaner/drives.rs`, `--tab`)**: Tab-preserving UAC relaunch (`ShellExecuteW("runas")`) with `--tab <controls|cleaner|wiztree>`, distinct `Admin` vs `Needs Admin` badges, and inline non-Admin elevation prompt.

#### WizTree Pro Disk Analyzer & Interactive Treemap
- **Direct NTFS `$MFT` Turbo Engine (`src/cleaner/mft.rs`)**: Reads raw `$MFT` extents directly via `FSCTL_GET_NTFS_VOLUME_DATA` + record 0 `$DATA` runlist decoding with bounds-checked USA sector fixups and parallel `rayon` record parsing (~80k–100k+ files/sec on NVMe NTFS volumes when elevated).
- **Win32 Parallel Fallback (`src/cleaner/scanner.rs`)**: Multi-threaded `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) scanner building a compact in-memory `DiskTree` for `<1 ms` folder drill-down.
- **WizTree Multi-View UI (`src/ui/wiztree_view.rs`, `src/ui/treemap.rs`)**:
  - Clickable 4-column Drive Strip (`C:\` first) with color-coded usage bars and `Open` buttons.
  - **Tree View** (breadcrumbs, `Up`/`Backspace`, folder filter, proportional bars, `Open`, safe 2-step `Recycle`).
  - **File View** (instant drive-wide search with substring & `*.ext` wildcard support, `Copy`, `Open`, `Recycle`).
  - **File Types** (color-coded extension breakdown linked to File View & Treemap highlighting).
  - **Squarified Treemap** (Bruls-Huizing-van Wijk layout, hover tooltips, double-click folder drill-down, right-click actions).
- **WizTree & Cleaner CLI**: `--drives`, `--clean-scan`, `--clean-details <id>`, `--clean-run [--include-dev] [--dry-run]`, `--analyze [PATH]`, `--top-files [PATH] [--filter] [--ext] [--limit]`, `--file-types [PATH]`, `--open <PATH>`.

#### CI/CD & Release Automation
- **GitHub Actions CI (`.github/workflows/ci.yml`)**: Automated Windows x64 `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`, `cargo build --release --locked`, and CI artifact upload.
- **GitHub Actions Release (`.github/workflows/release.yml`)**: Tag-triggered (`v*`) and manual-dispatch Windows x64 release builder packaging portable `.exe`, portable `.zip`, `SHA256SUMS.txt`, and changelog-backed GitHub Releases.

### Fixed
- Fixed Windows `win32k` rejecting `SetDeviceGammaRamp` values below 41% by calibrating `MIN_GAMMA_SCALE = 0.50` and normalizing gamma readback for zero-drift `0..=100%` accuracy.
- Switched `eframe` renderer from `glow` (WGL) to `wgpu` (native DX12/DXGI) for clean DWM composition and window-capture compatibility.
- Fixed missing-glyph Unicode arrows in footer hints by using strictly ASCII-safe labels and painter-drawn vector icons.
- Fixed `Ctrl+1` / `Ctrl+2` Windows modifier detection and multi-drive card grid alignment (`horizontal_top`).
- Fixed parallel deletion overlap races via `dedup_nested_paths()` and accurately counted `ERROR_ACCESS_DENIED` directories as skipped items so Admin tips appear reliably.
- Fixed post-clean result visibility by displaying a dedicated report card and keeping post-clean background rescans silent so freed-space notifications are not overwritten.

### Security & Safety
- Strictly skips `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks/junctions) in scanning, cleanup, and Recycle Bin operations.
- Enforces `is_protected_root()` rails blocking drive roots, `C:\Windows`, `C:\Users`, `C:\Program Files`, and profile roots from deletion or recycling.
- Uses `SHFileOperationW` with `FOF_ALLOWUNDO` for reversible Recycle Bin removal in WizTree and preview drawers.
