# Lumina Pro (`lumina-pro`)

[![CI](https://github.com/dwirx/lumina-pro/actions/workflows/ci.yml/badge.svg)](https://github.com/dwirx/lumina-pro/actions/workflows/ci.yml)
[![Release](https://github.com/dwirx/lumina-pro/actions/workflows/release.yml/badge.svg)](https://github.com/dwirx/lumina-pro/actions/workflows/release.yml)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6?logo=windows)](https://github.com/dwirx/lumina-pro/releases)
[![Language](https://img.shields.io/badge/built%20with-Rust%202021-orange?logo=rust)](https://www.rust-lang.org/)

A fast, standalone, native **Windows 10/11 desktop & CLI utility written in Rust** that unifies everyday PC tools into a single executable:

1. **Multi-Monitor Screen Brightness Control** — WMI (laptop panels), DDC/CI (external monitors), and safe Software Gamma fallback.
2. **Windows System Volume & Mute Control** — Native Core Audio (`IAudioEndpointVolume`) that automatically tracks your active output device.
3. **Clean** — Windows, browser, application, graphics, and developer cache cleanup with a catalog of more than 200 supported locations.
4. **Analyze** — System-drive treemap, file search, bulk Recycle Bin moves, and file-use checks through Windows Restart Manager.
5. **Live System Status** — CPU, GPU, memory, disk I/O, network traffic, battery, and a searchable process list with a compact tray panel.
6. **Apps** — Installed apps, their registered uninstallers, and reviewable leftovers.
7. **Optimize** — One-click Windows cache refresh and custom maintenance with a review.
8. **Network Monitor & Speed Test** — Live traffic, 30-day local history, per-app usage, connection details, and internet speed tests.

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
  - [6. Apps](#6-apps)
  - [7. Optimize](#7-optimize)
  - [8. Network Monitor & Speed Test](#8-network-monitor--speed-test)
- [Administrator Mode & NTFS MFT Turbo](#administrator-mode--ntfs-mft-turbo)
- [GUI Keyboard Shortcuts](#gui-keyboard-shortcuts)
- [CLI Reference](#cli-reference)
- [MCP](docs/mcp.md)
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
.\target\release\lumina-pro.exe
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

**Largest recommendation** shows the biggest eligible category as soon as the scan finishes. Expand it to see the other recommendations and their estimated sizes. Auto Clean includes regular, writable `.tmp` files directly under `%LOCALAPPDATA%\Temp` when their last modification is at least seven days old. Lumina checks again on the exclusively opened file before deleting it. Other Temp contents remain available for manual review. The seven-day rule follows [Microsoft’s Disk Cleanup guidance](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/cleanmgr).

**Auto Clean now** scans again and removes rebuildable caches with detected content. Manual selections, offline storage, administrator-only targets and the Recycle Bin are excluded from this mode. For recurring runs, enable **Every 24 hours while Lumina is open**. The first scheduled run is 24 hours after enabling it. Closing Lumina ends the schedule. Use **Dry Run** to preview a manual selection.

Open **Clean** to scan supported locations for the current installation. The catalog covers browser channels and profiles, application caches, and Windows, graphics, and developer caches.

- Check individual categories or use **Select all**. When a search is active, **Select results** changes the matching categories. **Selection** offers optional **Temporary files** and **All available** modes that apply after Analyze. Editing a checkbox switches to **Manual** and carries your choices into the next scan.
- Expand a category to see its largest file samples and browse its target paths. Use **Dry Run** to check cleanup candidates or choose **Clean Selected** and confirm. The cleaner skips files it cannot open exclusively and rejects junctions and reparse points.
- Review offline content, developer caches, and the Recycle Bin before confirming. Windows system Temp, crash dumps, and NVIDIA installer packages require administrator rights.
- **By drive** separates estimated cleanup bytes by volume. Windows-managed caches with an unknown location appear separately. The cleanup report records the observed change in free space on the Windows drive separately from the logical size of removed files.
- **System Cleanup** analyzes the Windows component store (WinSxS) through DISM and displays Windows’ cleanup recommendation. Component cleanup requires Administrator and explicit confirmation. Use **Open Windows Disk Cleanup** to review additional options Windows makes available, such as previous installations.
- **Delivery Optimization Cache** previews completed, unpinned downloads and uses the Windows cleanup cmdlet when Lumina is elevated. **More → Delivery Optimization…** opens Windows Disk Cleanup.
- **Developer Cleanup** filters the checklist to package stores, download caches, IDE indexes and cached extension packages. It includes pnpm, Yarn, Bun, pip, Go, Cargo, rustup, NuGet, Java, Visual Studio, VS Code, Cursor, JetBrains, Google Cloud CLI logs, Hex, Haskell Stack, and Opam.
- **Old Downloaded MSI Installers** checks known updater staging folders for downloads aged at least 30 days. **Older Scoop AI App Versions** checks supported apps with a verified active version. **More → Uninstalled App Leftovers…** opens the app-specific cleanup list.
- **Deep Cleaner 2.0** adds focused rules for AI desktop runtime caches, video editors, graphics, game launchers, messaging apps, Android Studio, and virtualization tools. Game launcher caches cover Steam, Epic, EA app, Origin, Ubisoft Connect, and Battle.net without touching installed games or login state. Communication caches cover Discord, Slack, Signal, Telegram, WhatsApp, and Zoom. Virtualization covers Docker Desktop diagnostics and VMware download, telemetry, and Unity caches; container disks, WSL distros, Hyper-V state, and VM disks are never touched. Old staged installers and large diagnostic logs have age checks. Old staged packages and large diagnostic logs have age checks. The catalog combines these rules with the existing browser, developer, and Windows update categories. **Storage → Managed tools** shows AI sessions, SDKs, emulators, and virtual machines for inspection. Project cleanup remains available through **Project Purge**.

#### Project Purge

Open **Clean → Project Purge**, browse to a project or workspace, and choose **Scan**. Review the detected output folders, their paths and sizes, then select the folders to move to the Recycle Bin. Lumina uses project manifests to identify artifacts from JavaScript, Rust, Java, Python, .NET, Elixir, Haskell, and OCaml projects. Git-tracked files are protected when Git for Windows is available, and generic build folders such as JavaScript `dist` must also be ignored by Git.

### 4. WizTree Pro Disk Analyzer & Treemap

- Select a drive and choose **Map selected drive**. Click a folder tile or sidebar row to browse its contents by size. Use the breadcrumb or **Up** to return to the map, and choose **Largest files** for the biggest files in the scan. Right-click an item for Explorer, path copying, and Recycle Bin actions. Open **Detailed tables** for file-type and extension analysis.

#### Duplicate & Similar File Finder

- Open **Analyze → File finder** after a disk or folder scan. Exact duplicates reuse the current index and compare file size, BLAKE3 samples, then BLAKE3 over the full primary file contents. Windows file IDs collapse hard-link aliases, and files with more than one hard link contribute zero to the reclaim estimate.
- Images use a perceptual hash. Video uses frames and music uses spectral fingerprints sampled from the first 48 seconds. Media results are approximate pairs for review. Video and audio modes require FFmpeg on PATH or the absolute path in `LUMINA_FFMPEG`. Administrator mode uses only the explicit path.
- The same panel lists large files, lists files by modification age, checks empty folders on disk, and finds shortcut files with missing local targets. Results link to Explorer and support path copying. Searches report skipped entries and sampling or display limits.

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

#### Space explorer (diskray-style)

The default Analyze view after a scan. Everything except the drawing lives in [`crates/spacemap`](crates/spacemap) and is unit tested on Windows, Linux and macOS.

| | |
| --- | --- |
| **Map** | Treemap with soft cushion relief drawn once into a texture, eight equal-intensity hues (one per top-level folder), 1 px between files, small files hatched, black or white labels by background. A folder of ≥ 90 % of its parent joins the parent's header (`Program Files (x86) › Steam › steamapps`). Hovering keeps the branch under the cursor sharp and fades the rest. |
| **Rings / Bands** | Sunburst with one ring per level (four levels) or an icicle with one row per level. |
| **Color** | *By folder*, *By age* (grey = recent → bright amber = five years or more, age also written in big boxes) or *Change over time* (new / grew / shrank since a saved scan, total delta in the legend). |
| **Displayed size** | File size or size on disk (NTFS compression, sparse files, OneDrive online-only files), switched instantly from ⚙ or the sidebar. |
| **Tree** | Collapsible, follows the map; the parents of what is shown stay pinned at the top (click to go back up). |
| **Filter** | `steam` (name or a folder above it), `*.mp4\|*.mkv` (globs, `\|` = or), `>1GB` / `<10MB`, `>2y` / `<30d` (`h d w m y`; lowercase `m` = months, `M` = MB), `-tmp` to exclude. Terms are combined with AND. |
| **Clean-up ideas** | Files ≥ 1 GB, nothing changed for 2 years, archives & disk images, previous Windows, Downloads, duplicate big files. Clicking one lights it up and fades the rest. |
| **Snapshots** | Each scan is saved to `%LOCALAPPDATA%\LuminaPro\snapshots\<root>\<time>.snap` (folders + files ≥ 1 MiB): one per day, the last six days, and nothing older than Local Storage's retention. Snapshots follow Local Storage's *Record scan history* switch, and *Clear scan history* deletes them. The default baseline is the newest scan at least a day older. |
| **Selection** | `M`, Ctrl+click or Shift+click marks items (outlined in the map, ✔ in the tree). **Select all** marks the filter or idea matches, 200 at most; for duplicates only the extra copies. The marks are Lumina's Analyze selection, shared with the tables and the Disk map. |
| **Recycle Bin** | Del, the sidebar's *Move to Recycle Bin…* or the context menu opens Lumina's usual review (*Review Recycle Bin move* → *Move to Recycle Bin*). Protected Windows paths are refused, and moved items leave the map, the tables and the totals without a rescan. |
| **Duplicates** | The idea lists *likely* duplicates by size without reading files; **Verify duplicates by hash** opens Lumina's File finder (Exact duplicates, full BLAKE3) on the scanned drive. |
| **Look & settings** | Uses Lumina's theme colours and byte format (e.g. `1.25 TB`). View, colour, displayed size, tree and whether the explorer is open are saved in Lumina's preferences. |

Mouse & keys: click selects, double-click opens a folder (zoom) or a file, right-click for Open / Show in folder / Copy path / selection / Recycle Bin, `M` marks, Del reviews the Recycle Bin move, Enter zooms into the selected folder, Backspace or Alt+↑ goes up, Alt+←/→ back/forward, Ctrl+F search, Esc clears the highlight.

A standalone demo (any OS) scans a folder: `cargo run -p spacemap --release --example explorer -- <folder>`.

### 5. Live System Status

- Health shows CPU and memory headroom. Thermal shows the Windows thermal-zone temperature and a supported GPU sensor. Battery capacity and charge state use hardware readings when available.

- Open **Status** with `Ctrl+3` or `--tab status`. The charts update about once per second and show up to 30 samples. Disk shows read and write rates, and Network shows download and upload rates. Readings depend on the available Windows counters and hardware.
- Open **Status → Charging cost** or start with `--tab charging` to estimate electricity costs in rupiah. Lumina checks AC once per second and samples power every five seconds while running. The panel shows the current session, recent power, and daily and monthly totals. Set your tariff, adapter efficiency, and system load in **Settings**. To calibrate the automatic estimate, enter the average wall watts with the battery idle. Lumina uses that value for the system and adds the Windows battery charge rate adjusted for adapter efficiency. You can also enter separate fixed wall-meter readings or use the standalone calculator.
- For live AC watts, plug the laptop charger into a compatible Shelly Gen2+ power-metering plug and enter its local IPv4 address in **Charging cost → Settings**. Lumina reads outlet 0 through the local status API. If the meter is unavailable, the panel shows the fallback source. The notification-area tooltip and compact tray panel show watts and today's cost. Choose **Charging cost** from the tray menu to open the full panel.
- **PLN household presets** use energy rates from the [ESDM tariff table](https://jdih.esdm.go.id/storage/document/Permen%20ESDM%20Nomor%207%20Tahun%202024.pdf#page=12). The presets label prepaid subsidized rates separately and keep the Rp/kWh fields editable for other billing arrangements. ESDM confirmed no tariff change for non-subsidized customers in [October–December 2026](https://gatrik.esdm.go.id/berita/jaga-daya-beli-dan-daya-saing-industri-menteri-esdm-tarif-listrik-tw-iv-tetap).
- **Charging cost → Data** exports or restores a JSON backup of charging settings, daily history, and the latest AC session. Clear history and the saved session with confirmation, with an option to reset charging settings. Lumina resumes the last open session when Windows still reports AC connected and records usage while running. Drag the dotted grip on the tray panel or floating bar to move it. Lumina remembers both positions in SQLite.
- Search processes by name, PID, or path and click a column to sort. Click a process to inspect its parent chain, command line, I/O, ports, and related processes when Windows makes those details available.
- Right-click a process or use its **⋯** button to pin it for the session, see which process launched it, locate its executable, or copy its name or PID. **Close normally** requests that the process close its open windows. **Force quit** ends the selected process directly. Both actions require confirmation.
- Left-click the Lumina notification-area icon or choose **Tray panel** in Status to open the live monitor. It shows CPU and GPU activity, memory, free space on the Windows drive, network traffic, disk activity, battery, and the five busiest processes. Select a process for details. Session counters track completed maintenance until Lumina exits. Right-click for **Open Status**, **Keep Screen On**, **Clean Screen**, and **Quit**. The runner animates faster as CPU load rises. Minimizing the main window keeps the tray active.
- **Keep Screen On** keeps the display awake while Lumina is running. **Clean Screen** opens a dark fullscreen overlay with a quote and a 90-second countdown. Hold **Hold to Exit** for 1.5 seconds, press `Esc`, or use `Alt+F4` to leave early.

### 6. Apps

- Open **Startup** to filter boot/logon scheduled tasks and third-party services. Review the entry before changing automatic startup. Protected and delayed-start services are view-only. Service changes take effect on a future start.

- The installed list shows each app's version and size. Select an app to see whether the size comes from its installer or a background measurement of its installation folder. Measurements skip linked folders. Missing or incomplete measurements appear as unavailable.
- Review classic Windows installers, current-user Store apps, and Scoop packages. Lumina launches the registered uninstaller after confirmation, waits for its helper processes, and checks whether the app still appears in the inventory before offering leftovers.
- Open **Leftovers** to rescan previously inventoried apps and recognized Scoop persistence folders. Search by app name or leftover path and preview the folder in Explorer before selecting it.
- Leftover detection covers Local, Roaming, LocalLow, ProgramData, Start menu folders, desktop shortcuts, and product-specific data folders for well-known apps. Install folders are inferred from the uninstaller and display icon; shared vendor roots, game libraries, VM stores, and Windows installer caches are never offered. User registry keys under `HKCU\Software` are included only when no installed product claims them.
- Leftover items start unchecked. Selecting a folder includes its contents, and the confirmation lists the selected paths. Lumina checks the inventory again before cleanup. Files and folders go to the Recycle Bin, registry keys are exported before removal, and skipped items are listed with their reasons.

### 7. Optimize

- **Optimize now** refreshes Windows icons and clears the local DNS cache in one click. The result shows each action separately.
- Open **Customize** to preview and select **Restart Start and Search**, **Refresh icons**, or **Flush DNS**. Restart targets the current Windows session.
- Broken startup detection is scoped to supported current-user Run entries and Startup shortcuts with a verified missing local target. Lumina creates a backup before changing them.
- SSD retrim is offered for verified SSD volumes at most once every seven days. The read-only Windows image scan is offered every 30 days. These two operations require an elevated session. The intervals start after Lumina successfully completes each task.

### 8. Network Monitor & Speed Test

- Open **Network** with Ctrl+7 or the network launch option. **Live** charts the last 60 seconds at one-second intervals. Usage history has 1-hour, 6-hour, 24-hour, 7-day, and 30-day views. Dark areas mark periods without samples. Lumina records interface totals while it is running and stores longer-term history in Local AppData.
- Open **Applications** and choose **Start capture** to see Windows TCP and UDP traffic by process. The list shows executable icons, live rates, and traffic totals since capture started. Capture may require administrator rights.
- **Run test** measures HTTPS latency, jitter, download, and upload using the Windows HTTP stack and Windows proxy settings. Select Cloudflare, LibreSpeed Prague, or LibreSpeed London to compare results from a single server. **Auto** retries unavailable measurements with another server and identifies the source of each result. **Server diagnostics** lists failed attempts. The test uses up to 20 MB of test payload.
- **Connection** shows local IPv4 and IPv6, DNS, gateway, link speed, and Windows proxy settings. **Look up IP & ISP** requests the public connection details from IPWho.

### 9. Local Storage

- Open **Storage** with `Ctrl+8` or `--tab storage`. **Scan history** and **Operation logs** are searchable and stored locally in SQLite at `%LOCALAPPDATA%\LuminaPro\local-storage.sqlite3`. Records start when this version of Lumina runs.
- **Preferences** controls the opening tab, recording for each activity type, and retention of 30, 90, or 365 days. Select which records to clear, confirm, and use **Compact SQLite** to recover unused space in the database.
- **Overview** checks supported locations when you open Storage. It shows free space on the Windows drive and sorts detected model, developer, backup, and Downloads folders by measured size. Use **Scan again** to refresh. Folder measurements skip linked paths and may be unavailable when access or scan limits prevent a complete measurement.
- **File scan** checks Downloads, the Windows drive, or a chosen local folder for large files, older installers, and logs. Filter by size and time since modification, then search the results by path or name. Select files individually and confirm the move to the Recycle Bin. The bin still occupies disk space until you empty it.
- **Detected locations** includes supported LM Studio, Ollama, Hugging Face, Jan, GPT4All, PyTorch, Whisper, Apple, and Samsung Smart Switch storage. LM Studio detection reads its configured model path and checks its standard locations. Inspect size in Analyze, select downloaded PyTorch and Whisper files for review, or list and remove models through the local Ollama server. Follow the provider's instructions for other model libraries and device backups.
- **Developer caches** opens Clean with developer categories filtered. Conda cleanup includes downloaded package archives older than 30 days. Maven cleanup includes old failure markers and partial downloads. **App leftovers** opens the tracked-app and Scoop review. Use the Local and Roaming AppData shortcuts to inspect folders from other apps you recognize as uninstalled.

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
| `Ctrl+2` | Global | Open **Clean** |
| `Ctrl+3` | Global | Open **Status** |
| `Ctrl+4` | Global | Open **Apps** |
| `Ctrl+5` | Global | Open **Optimize** |
| `Ctrl+6` | Global | Open **Analyze** |
| `Ctrl+7` | Global | Open **Network** |
| `Ctrl+8` | Global | Open **Storage** |
| `Esc` | Compact Status or Clean Screen | Close the compact window or exit fullscreen cleaning mode |
| `R` | Controls, Clean, Apps, Optimize, Analyze, Network, or Storage | Refresh the active view when a text field is unfocused |
| `Up` / `Right` | Controls tab | Increase brightness by `+5%` |
| `Down` / `Left` | Controls tab | Decrease brightness by `-5%` |
| `1` / `2` / `3` / `4` | Controls tab | Apply brightness preset (`20%` / `45%` / `75%` / `100%`) |
| `Shift+Up` / `PageUp` | Controls tab | Increase system volume by `+5%` |
| `Shift+Down` / `PageDown` | Controls tab | Decrease system volume by `-5%` |
| `M` | Controls tab | Toggle audio Mute / Unmute |
| `Backspace` | WizTree Analyzer | Navigate up one parent folder |

---

## CLI Reference

Running `lumina-pro.exe` with **no arguments** opens the GUI (and automatically detaches the stray console via `FreeConsole` when double-clicked from Explorer). Passing flags runs synchronously in PowerShell / Command Prompt with full stdout/stderr and exit codes.

### Launch GUI on a Specific Tab

```powershell
lumina-pro.exe                  # Open GUI (default Controls tab)
lumina-pro.exe --tab controls   # Open GUI on Controls tab
lumina-pro.exe --tab clean      # Open cache cleanup
lumina-pro.exe --tab apps       # Open installed apps
lumina-pro.exe --tab optimize   # Open maintenance preview
lumina-pro.exe --tab analyze    # Open system drive analysis
lumina-pro.exe --tab status     # Open GUI directly on live System Status
lumina-pro.exe --tab network    # Open Network Monitor
lumina-pro.exe --tab storage    # Open Local Storage
```

### Displays & Brightness

```powershell
lumina-pro.exe --list                     # List displays & audio status
lumina-pro.exe --status                   # Full status of displays & audio
lumina-pro.exe --get                      # Read brightness of all monitors
lumina-pro.exe --get --monitor 0          # Read brightness by 0-based index
lumina-pro.exe --get --monitor wmi-0      # Read brightness by monitor ID
lumina-pro.exe --set 75                   # Set all monitors to 75%
lumina-pro.exe --set 40 --monitor 0       # Set monitor 0 to 40%
lumina-pro.exe --inc 10                   # Increase brightness by 10%
lumina-pro.exe --dec 10 --monitor 1       # Decrease monitor 1 by 10%
lumina-pro.exe --reset                    # Reset software gamma ramps to 100%
```

### System Volume & Mute

```powershell
lumina-pro.exe --volume-get               # Show volume %, mute state, and active device
lumina-pro.exe --volume-set 65            # Set master volume to 65%
lumina-pro.exe --volume-inc 5             # Increase volume by 5%
lumina-pro.exe --volume-dec 5             # Decrease volume by 5%
lumina-pro.exe --mute                     # Mute active output device
lumina-pro.exe --unmute                   # Unmute active output device
lumina-pro.exe --toggle-mute              # Toggle mute state
lumina-pro.exe --set 70 --volume-set 50   # Combine brightness & volume in one call
```

To let an agent drive the same commands, run `lumina-pro.exe --mcp`. See [docs/mcp.md](docs/mcp.md).

### Drives, CCleaner+ & WizTree Pro

```powershell
# Drives overview
lumina-pro.exe --drives

# CCleaner+ Quick Cleaner
lumina-pro.exe --clean-scan                         # Grouped reclaimable space scan
lumina-pro.exe --clean-details browser-cache        # Preview top 15 largest items in a category
lumina-pro.exe --clean-run --dry-run                # Safe simulation (no files deleted)
lumina-pro.exe --clean-run                          # Clean Safe categories
lumina-pro.exe --clean-run --include-dev            # Clean safe and developer caches

# WizTree Pro Disk Analysis
lumina-pro.exe --analyze                            # Analyze C:\ (NTFS MFT Turbo if Admin)
lumina-pro.exe --analyze D:\Projects                # Analyze any drive or subfolder
lumina-pro.exe --top-files C:\ --limit 25           # Top 25 largest files on C:\
lumina-pro.exe --top-files C:\Users --filter "*.mp4" --limit 20
lumina-pro.exe --top-files E:\ --ext iso --limit 10
lumina-pro.exe --file-types C:\                     # Extension breakdown by total size

# Open directly in Windows Explorer
lumina-pro.exe --open C:\Windows\Temp
lumina-pro.exe --open recycle-bin

# Full CLI help
lumina-pro.exe --help
```

---

## Safety & Privacy Guarantees

- **Strict Reparse-Point / Junction Safety**: both the scanner and deletion engine skip `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks, NTFS junctions, mount points) — preventing circular directory loops and ensuring cleanup never follows a junction outside a target folder.
- **Protected System Root Rails**: `is_protected_root()` unconditionally refuses to clean or recycle drive roots (`C:\`), `C:\Windows`, `C:\Windows\System32`, `C:\Windows\SysWOW64`, `C:\Users`, `C:\Program Files`, `C:\Program Files (x86)`, `C:\ProgramData`, and user profile roots.
- **Caches-Only Browser & App Rules**: browser and desktop app cleaners strictly target disposable cache/shader/log directories and **never** touch bookmarks, saved passwords, cookies, history, extensions, or user documents.
- **Nested Path Deduplication**: `dedup_nested_paths()` strips overlapping descendant paths before parallel cleanup to eliminate race conditions and double-counting.
- **Two-Step Confirmation & Undoable Recycle**: GUI cleanup requires explicit 2-step confirmation (`Clean Selected` -> `Confirm Clean`), and WizTree/preview file removal moves files to the **Windows Recycle Bin** (`IFileOperation` with `FOFX_RECYCLEONDELETE`) rather than permanently erasing them.
- **Local traffic history** stores aggregate interface usage on the device. Speed tests and public IP lookups contact external services when requested.

---

## Architecture & Project Layout

```text
src/
├── main.rs                  # Entry point, lazy CLI backends, smart FreeConsole detach
├── mcp.rs                   # stdio MCP server (--mcp) for brightness, volume, and tabs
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
   - Executes `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo build --release --locked`, and uploads `lumina-pro.exe` as a build artifact.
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
