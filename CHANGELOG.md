# Changelog

All notable changes to **Lumina Pro (`lumina-pro`)** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0-beta.17] - 2026-12-23

Space explorer (diskray-style), Win32/MFT performance, Run-as-Admin, Clean Scan, Project Purge, and stability work since `v0.2.0-beta.16` (`c048588`).

### Added

- **Space explorer** (Analyze → *Space explorer*, now the default Analyze view), built in the new platform-neutral `crates/spacemap` crate:
  - **Map**: squarified treemap with a soft relief (dimmed van Wijk cushions) rendered once into a texture; eight hues of equal perceived intensity (OKLCH), one per top-level folder; one pixel between files; small files and gathered "N small items" tiles hatched; names and sizes in black or white chosen by background luminance.
  - **Merged headers**: a folder weighing 90 % or more of its parent joins the parent's header (`SteamLibrary › steamapps › common`); each segment is clickable.
  - **Hover**: the branch under the cursor stays sharp while the rest fades; tooltip with path, size and size on disk, share of the scan, change since the last scan and age.
  - **Views**: Map, **Rings** (sunburst, one ring per level, four levels) and **Bands** (one row per level).
  - **Colour**: By folder, **By age** (grey for recent to bright amber past five years; the age is also written in large boxes) and **Change over time** (new / grew / shrank against a saved snapshot, with the total delta). Legend in the map corner.
  - **Displayed size** setting: file size or size on disk, switched instantly.
  - **Tree** on the right, collapsible, following the map, with the parents of the shown folder pinned at the top.
  - **Search / filter**: `steam`, `*.mp4|*.mkv`, `>1GB`, `>2y`, `-tmp` (Ctrl+F); matches stay lit, the rest fades; item count and size shown.
  - **Clean-up ideas**: files of 1 GB and more, nothing changed for 2 years, archives and disk images, previous Windows, Downloads, likely duplicate big files.
  - **Selection**: `M`, Ctrl+click or Shift+click marks items; **Select all** marks the filter or idea matches, 200 at most (diskray's limit), and for duplicates only the extra copies.
  - **Scan snapshots** saved per scanned root under `%LOCALAPPDATA%\LuminaPro\snapshots` so Change over time works across runs: one per day, the last six days.
  - Mouse and keys: double-click opens a folder (zoom) or a file; right-click for Open / Show in folder / Copy path / selection / Recycle Bin; Enter zooms into the selected folder; Backspace or Alt+↑ goes up; Alt+←/→ back/forward; Esc clears the highlight.
- A standalone demo (any OS): `cargo run -p spacemap --release --example explorer -- <folder>`.
- **MCP server** (`lumina-pro --mcp`) so an agent can read status, set brightness and volume, list drives, scan cleanup categories, and open a GUI tab. It does not delete files. See `docs/mcp.md`.

### Changed

- **Integration with Lumina**:
  - Marked items in the Space explorer are Lumina's Analyze selection, mirrored both ways with the tables and the Disk map.
  - Del, the sidebar's *Move to Recycle Bin…* and the context menu open Lumina's usual Recycle Bin review, which keeps its protected-path rules. Recycled items disappear from the map, the tables and the totals without a rescan.
  - Likely duplicates are grouped by size only, without reading files; **Verify duplicates by hash** opens Lumina's File finder (Exact duplicates, full BLAKE3) on the scanned drive and starts it.
  - View, colour, displayed size, tree and open state are stored in Lumina's SQLite preferences (new `space_explorer` column, added without breaking older databases).
  - Snapshots follow Local Storage's *Record scan history* switch and retention setting, and *Clear scan history* deletes them.
  - Theme colours and the byte format (e.g. `1.25 TB`) match the rest of Lumina.
  - The Space explorer tree stores children in one flat array and shares file and folder names with the scan result instead of copying them, which lowers its memory overhead.
- Space explorer's treemap reuses the scan's existing size order and inserts only the combined small-files tile, avoiding extra sorting, allocations, and rectangle copies on layout.
- The Win32 scanners now measure real **size on disk** for NTFS-compressed, sparse and cloud placeholder files (`GetCompressedFileSizeW`) instead of always rounding the size to 4 KB clusters, and count **OneDrive online-only files** (cloud reparse tags) at their file size with nothing on disk. Directory reparse points (junctions, symlinks, mount points) are still never followed.
- The non-Windows scanner paths use allocated blocks from `stat`.
- The repository is now a Cargo workspace (`lumina-pro` + `crates/spacemap`); CI also runs the spacemap tests on Linux and macOS.

### Fixed

- **Quit Lumina Pro** wakes and closes the main window even when it is hidden in the Windows notification area. Closing with **X** still hides to the tray when Run in Background is enabled.
- Storage **Restore defaults** resets only scan history, operation logs, retention, and the start page. Space explorer and background settings stay.
- Project Purge no longer dies while measuring a very deep folder such as nested `node_modules`. The scan reports the panic text instead of "stopped unexpectedly" when something else fails.
- Project Purge measures deep folders with `FileFullDirectoryInfo` on a heap stack instead of one `stat` per file, and still will not overflow the scan thread.
- Project Purge no longer panics when a folder name contains non-ASCII characters. The `cmake-build-` check compared bytes, so a scan of a whole drive such as `F:\` can finish.

- Turbo MFT and the Win32 scanner now apply the same reparse-point rule: junctions, symlinks and other name surrogates are skipped, cloud folders are entered, and OneDrive placeholders, WOF-compressed (Compact OS) and deduplicated files are counted.
- Turbo MFT now adds the allocation of the `WofCompressedData` stream to size on disk, so Compact OS files no longer look smaller on disk than in the Win32 scan.
- The Space explorer sidebar scrolls, so the clean-up ideas, selection and snapshot controls stay reachable in small windows.

### Known limitations

- The Space explorer still builds its own tree from the scan result; only file and folder names are shared, so memory use is lower but not minimal.
- For tiny files stored inside their MFT record, size on disk can differ between the Win32 scan and Turbo MFT.
- ProjFS and other non-cloud reparse folders are skipped.
- Items moved to the Recycle Bin cannot be restored from within Lumina.
- Tested and verified natively on Windows 10/11 x64 (`lumina-pro.exe` & `spacemap` `explorer.exe`).

### Added (Post-integration Polish & Hardening)

- **UI Alignment & Responsiveness**: Virtualized Space Explorer tree panel (`ScrollArea::show_rows`), responsive 1/2-row top bar & collapsing breadcrumbs, theme-aware light/dark `ChromeColors`, emerald Analyze mode switcher with inline focused-item controls, and duplicate workspace label disambiguation (`Dev (D:)` / `Dev (E:)`) in Project Purge.
- **Performance Upgrades**: Upgraded Win32 directory scanning (`scanner.rs`, `targets.rs`, `project.rs`) to `CreateFileW` + `GetFileInformationByHandleEx(FileFullDirectoryInfo)` with reusable TLS buffers, double-buffered overlapped NTFS `$MFT` parsing, parallel Rayon cushion rasterization, zero-alloc `filter::glob_match`, single-pass `ideas::compute`, and background disk-accounting / tree drops.
- **Run-as-Admin & MCP Hardening**: Reliable `ShellExecuteExW` UAC elevation with `--elevated-relaunch` mutex handoff, `close_to_tray` bypass, calm non-error UAC cancel handling, sub-tab preservation (`project-purge`, `system-cleanup`, `analyze:<path>`, etc.), and strict JSON-RPC validation + stdio detachment in `lumina-pro --mcp`.
- **Stability & Safety Fixes**: Fixed `eframe`/`wgpu` startup `nvoglv64.dll` (`0xC0000005`) crash by preferring `Backends::PRIMARY` over simultaneous `PRIMARY | GL`, prevented `TileKind::Rest` accidental parent deletion, eliminated `.msi` double-counting in Clean Scan, tightened `FILE_FULL_DIR_INFO` bounds checks, and enforced strict junction/reparse-point safety across scan and purge.

> Note: the message of commit `a1eef1f` lost the text `$REPARSE_POINT` (the shell expanded it); it should read "Turbo MFT reads the `$REPARSE_POINT` tag".

## [0.2.0-beta.16] - 2026-12-15

### Added

- **Run in Background & System Tray Experience**:
  - Added full **Run in Background** support with synced ON/OFF toggles across the **System Tray right-click menu**, **Brand Menu** dropdown, and **Settings → Background & Startup** (persisted in SQLite `Preferences::{run_in_background, start_minimized}` with backward-compatible schema migration).
  - Added **Start with Windows** (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LuminaPro`, no Admin required) with automatic `--background` argument sync when **Start minimized in system tray** is enabled.
  - Added `--background` (`--minimized`) CLI flag to launch Lumina Pro silently into the system tray while keeping pure CLI commands (`--drives`, `--clean-scan`, `--deep-analyze`, `--get`, etc.) completely independent of the GUI lock.
  - Added a **Single-Instance GUI Guard** (`Local\LuminaPro.SingleInstance.v1`) that restores and focuses the already-running instance via `WM_TRAY_ACTIVATE_MAIN` (preserving `--tab` navigation) with a fallback Win32 main-window restore and non-trapping recovery path.
  - Upgraded the System Tray menu (**Open Lumina Pro** default item, `Clean`, `Status`, `Power Cost`, `Network`, `Run in Background`, `Keep Screen On`, `Clean Screen`, `Quit Lumina Pro`), added one-time native tray balloon notifications on close-to-tray, added global **`Ctrl+Q`** clean exit, and reduced idle hidden-window CPU/GPU usage to near-zero while keeping Power Cost, Network, and Status tray telemetry active.
- **Deep Analysis & Zero-Miss Clean Details**:
  - Added cancelable **Category Item Drill-Down** (`inspect_category_items`, up to 2,000 items) across Clean categories and CLI (`--clean-details`, enhanced `--clean-scan`).
  - Added read-only **Deep Advisory Space Hogs** (`hiberfil.sys`, `pagefile.sys`, `Windows.old`, WSL2/Docker `.vhdx` including custom-drive distros with `\\?\` normalization, Android AVD, and ML model stores) plus transparent **Disk Space Accounting** and CLI `--deep-analyze [PATH]`.
  - Expanded cache catalog coverage across GPU, WebView2, Electron, developer, and AI/ML caches (`dev-ml-caches` safely tiered `Moderate`).

### Changed

- **Instant Cold Startup & Frame-Loop Smoothness**:
  - Deferred display and audio hardware probing (`ui::run_gui_deferred` + `ControlWorker::spawn_deferred`) off the main startup path for **~1.5–2.5s faster** perceived GUI startup, displaying a crisp `"Detecting displays & audio…"` state instead of flashing empty displays.
  - Replaced legacy directory scans with parallel Win32 `FindFirstFileExW` across cleaner, storage inventory, app sizing, and AI tool cleanup.
  - Added zero-allocation WizTree search/filtering, `OnceLock` caching for `is_elevated()` and protected roots, single-pass `<= 192 KiB` TOCTOU fast path + parallel `rayon` Phase 2 BLAKE3 verification in Duplicate Finder, cached top-5 Compact Tray Panel process selection (`select_nth_unstable_by(5)`), and zero-alloc `AppsTab` query filtering.
  - Hardened all SQLite connections (`local_storage` & `charging`) with `busy_timeout = 3000ms`, `PRAGMA journal_mode = WAL`, and `synchronous = NORMAL`.

### Fixed

- **Win32 Reopen Deadlock & `--background` Startup Visibility**:
  - Fixed a live Frame-1 deadlock where `wgpu`'s hidden background `wgpu Device Class` dummy window (`style = 0x04C00000`, no message loop) passed an imprecise `WS_OVERLAPPEDWINDOW` bitmask check and deadlocked same-process `GetWindowTextLengthW`. Now uses `EnumThreadWindows(main_tid)`, exact all-bits `WS_OVERLAPPEDWINDOW`, kernel-only `GetClassNameW` filtering, and 50ms `SendMessageTimeoutW(WM_GETTEXT, SMTO_ABORTIFHUNG | SMTO_BLOCK)`.
  - Fixed `eframe 0.29`'s post-Frame-1 auto-show overriding `--background` startup hide, and added self-healing visibility recovery + async Win32 foreground restoration (`ShowWindowAsync`, `AttachThreadInput`, z-order nudge, `WM_NULL` wake).
- **Reliability, Timeout & Safety Hardening**:
  - Fixed Compact Tray Panel strict-weak-ordering `NaN` panic risk with finite total-order sorting (`compare_top_process`).
  - Fixed Shelly Wall Meter UI flickering on single dropped Wi-Fi polls so the 8-second staleness window bridges transient drops smoothly.
  - Hardened WinHTTP timeouts (`>= 1ms` clamp preventing infinite `0ms` timeouts + bounded local DNS resolve), WMI EDID `SAFEARRAY` bounds (`i64` checked length capped at 4,096), bounded 3s `nvidia-smi.exe` timeout, bounded 2 MiB pipes + timeout kill/reap for `dism.exe`, and UTF-8 BOM stripping on PowerShell JSON output.
  - Completed full `rust-best-practices` & `ohmyrust` audit compliance across the entire codebase (0 production `unwrap()`/`expect()`/`unreachable!`, every `unsafe` block documented with `// SAFETY:`, every lint attribute justified with `reason`).

## [0.2.0-beta.15] - 2026-12-07

### Added

- **Accurate Laptop Power Cost & Wall Power Model**:
  - Added full **`PowerBreakdown`** modeling (`battery_charge_watts`, `system_load_watts`, `adapter_loss_watts`, `wall_watts`, `battery_discharge_watts`, and `PowerSourceKind`: `SmartMeter`, `Manual`, `MeterCalibrated`, `AutoCalibrated`, `Estimated`, `OnBattery`) so AC electricity usage is accurately measured both while charging and when plugged in at 80% charge-limit or 100% full.
  - Added live **System Load Telemetry** (`SystemLoad` via `Monitor::update_system_load`) combining real GPU board power (`Sensors::gpu_watts` parsed in the existing `nvidia-smi` / LibreHardwareMonitor passes with zero extra subprocesses), CPU/GPU utilization, and screen brightness without spawning extra polling loops.
  - Added passive **DC Auto-Calibration** (`AutoCalibration` EMA): while running on battery, Lumina reads live WinRT battery discharge watts (`Reading::discharge_watts` + `minutes_to_empty()`) and learns a bounded, load-normalized idle baseline specific to your laptop (persisted in SQLite with toggle and reset controls).
  - Added **Adapter Efficiency Presets** (`Standard 85%`, `High-Power 87%`, `USB-C GaN 88%`) alongside 1-click **PLN Household Tariff Presets**, plus rich period aggregates (**Today**, **7 Days**, **This Month**, **Est. / Month**, **All-Time**, **Daily Average**, **Live Cost/hr**, and **CO₂ estimate**).
- **Deep Status, Tray & Floating Bar Integration**:
  - Added a glanceable **Power Cost** live strip on the **Status** dashboard (AC/DC indicator, accuracy badge, Wall W / DC draw, `Rp/hr`, Today `Rp (kWh)`, `Est. Rp/mo`, and quick navigation to details).
  - Added compact `PWR` / `BAT` wattage readouts to the **Floating Bar**, upgraded the **Tray Panel** tile with source badge, hourly cost, and monthly projection, and enriched the Windows system tray tooltip with live `PowerBreakdown` metrics.
  - Upgraded the **Power Cost** panel with a stacked visual **Power Breakdown bar** (`Charging` + `System` + `Adapter Loss` = `Wall W`), a responsive 4-card period summary grid, 1-click PLN/efficiency chips, DC auto-calibration controls, and an All-Time summary banner in Data & Backup.

### Changed

- **Zero-Allocation Frame Caching**: Exposed `ChargingPanel::cached_snapshot()` backed by `Monitor::revision()` across Status, Tray Panel, Floating Bar, and Power Cost panels, and forwarded `SystemLoad` only when values change so UI frames skip redundant mutex locks and clones.

### Fixed

- **Zero DC Double-Counting & Sleep Safety**: Running on battery (`PowerSourceKind::OnBattery`) strictly reports `0.0 W` grid wall power and `Rp 0/hr` so electricity already counted while charging is never double-counted, while displaying real battery discharge draw and runtime. Hardened `Sample::since` and `Store::record` against >15s sleep/hibernate jumps and non-finite/negative watts, and preserved full backward compatibility with legacy SQLite databases and JSON charging backups.

## [0.2.0-beta.14] - 2026-12-06

### Added

- **Ultra-Fast Project Purge Scanner**:
  - Added a hybrid **NTFS `$MFT` + Parallel Win32 `FindFirstFileExW`** scanning engine: elevated NTFS wide/drive/multi-workspace scans read directly from `$MFT` with a cycle-safe O(N) directory arena and bottom-up subtree sizing, seamlessly falling back to work-stealing `rayon` + `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` discovery and zero-filename-allocation parallel tree sizing while pruning OS/system/cache trees and enforcing full reparse-point, manifest, and git safety.
  - Added a strict native Rust `.git/index` v2/v3 parser (`DIRC` header, 20-byte SHA-1 layout, v3 extended flags, extension/worktree/SHA-256 validation) for `<1ms` zero-subprocess tracked-file checks, with conservative fallback to repo-batched `git ls-files -z` and chunked `git check-ignore -z --stdin` + unignored verification.
  - Added **live streaming results** (`scan_streaming` / `scan_roots_streaming`), one-click **Scan All Workspaces**, fixed local drive chips (`C:\`, `D:\`, …), multi-root verified purging, scan engine & speed telemetry (`NTFS MFT` / `Win32 Parallel`, duration, dirs/files scanned, throughput), and an inline Admin MFT tip when running non-elevated on wide scans.
- **Native Optimize Engine & Diagnostics Dashboard**:
  - Added a live **System Diagnostics** strip (`optimize::diagnose()`) showing physical memory usage, uptime with pending-reboot detection, active Windows power plan, and privilege status.
  - Added safe current-user **Idle RAM Trim** (`K32EmptyWorkingSet`, reporting reclaimed bytes while skipping critical/system/other-session processes), elevated **ARP Neighbor Cache Flush** (`netsh`), Quick Optimize presets, live step progress (`StepProgress`) with elapsed timer and cancellation, and a detailed copyable Results Report.
- **Interactive Charts & Sortable Network Table**:
  - Upgraded **Status**, **Charging**, and **Network** charts with smooth nice-step ceilings, horizontal gridlines, gradient area fills, live endpoint dots, rounded-top grouped history bars, interactive hover crosshairs with rich exact-value tooltips, inline 30s live Download/Upload sparklines, and Speed Test metric bars.
  - Added clickable 5-column sorting with vector sort indicators to the virtualized per-app Network Process Table.

### Changed

- **Zero-PowerShell Optimize Backend**: Replaced PowerShell spawns in Optimize with native Win32/registry/COM implementations for startup preview and removal (with `blake3`-verified backups and UTF-16LE `.reg` exports), `dnsapi.dll` `DnsFlushResolverCache` (with `ipconfig` fallback), and native Start menu / Search shell restarts (`ProcessIdToSessionId` + `EqualSid` + `SystemApps` verification).
- **UI & Backend Frame Performance**: Added atomic `NetworkMonitor::generation()` and `charging::Monitor::revision()` change counters + cached `ChartModel` / `CachedAppView` / process-list caches so hover and idle frames skip mutex locks, snapshot clones, and per-frame string allocations; switched `ProcessTraffic::sample()` to incremental PID refreshes; reused `gpu_usage()` PDH buffers with headroom (halving steady-state syscalls); and removed redundant tray animation locks, UTF-16 re-encoding, and 0ms/static-toast wakeup loops.

### Fixed

- **Graph Accuracy & Stability**: Fixed Network live-chart timer-jitter 0-gaps (fixed-deadline 1s ticker + nearest-second binning + `u128` bin indexing), Status GPU chart dropouts (`PDH_MORE_DATA` buffer retries), fake 100x Status Network rate spikes on rapid tab/mode switches (`[0.05s, 15.0s]` window guard + baseline preservation), and NaN/Inf/negative watt or zero-division edge cases across Charging, Status, and Network charts.
- **Tab & Dialog Responsiveness**: Preserved Status history across quick tab switches, added immediate UI repaints on Charging backup dialog completion, and added poison-safe mutex recovery in the status tray.

## [0.2.0-beta.13] - 2026-12-05

### Added

- **One-Click Clean All (GUI & CLI)**: Run a fast, safe single-click cleanup across recommended `Safe` categories with live scan/clean progress, cancellation, opt-in `Moderate` and `Recycle Bin` controls, safety tier badges (`Safe`, `Moderate`, `Caution`), expandable per-target details, and a detailed post-clean report showing freed bytes, deleted counts, and typed skipped/locked item reasons. Added `--clean-all` (with `--include-dev`/`--include-moderate`, `--include-recycle-bin`, and `--dry-run`) to the CLI.
- **Upgraded Project Purge**: Expanded manifest-backed artifact detection across 12 developer ecosystems (Rust, JS/TS, Python with `pyvenv.cfg` check, Java/Gradle/Maven, .NET, C/C++/CMake with `CMakeCache.txt` or git-ignore verification, Flutter/Dart, PHP, Swift, Go, Unity/Godot, and Elixir/Haskell/OCaml) with smart default workspace root discovery, monorepo grouping without double-counting, Recycle Bin (default) and confirmed permanent delete modes, live progress/cancel, and a redesigned aligned UI with ecosystem/stale-age filters and expandable per-artifact breakdown.
- Clean adds a Game Launcher Caches category for Steam, Epic Games Launcher, EA app, Origin, Ubisoft Connect and Battle.net browser, content and download caches. Installed games and login state are never touched.
- Communication App Caches now covers Telegram dumps, temp folders and webview caches, WhatsApp desktop web caches and Zoom data logs alongside Discord, Slack and Signal.
- A new Virtualization Logs & Download Caches category clears Docker Desktop diagnostics and VMware download, telemetry and Unity caches. Container disks (.vhdx), WSL distros and Hyper-V state are excluded.
- Developer cleanup adds the Java deployment cache and old JVM crash reports, the NuGet plugin cache and the Visual Studio Roslyn cache.
- Android Studio cleanup adds the SDK metadata cache, the Gradle build cache, IDE logs and winget diagnostic logs.
- Old staged installers now include .exe and .msi downloads, and NVIDIA Installer2 extracted packages can be cleared while keeping the folder.
- Apps leftover detection now covers LocalLow app data, Start menu folders, desktop shortcuts, product-specific folders for popular apps, vendor registry keys, and install folders inferred from DisplayIcon or UninstallString. Shared vendor roots, game libraries, VM stores, and Windows installer caches are excluded.
- App uninstall now tracks helper processes with a job object, waits briefly for delayed removals, and accepts the standard MSI exit codes for cancelled, already-removed, and reboot-required results before verifying the inventory.

### Changed

- **Major Performance Optimizations**:
  - Replaced periodic PowerShell sensor polling, `Get-NetIPConfiguration`, and `curl.exe` update checks with native Rust WinRT, WMI COM, Win32 `GetAdaptersAddresses`, and WinHTTP.
  - Parallelized GUI startup display/audio initialization, AI tool scanning, System Doctor checks, Apps Store + registry enumeration, Optimize previews, and cleaner category discovery/inner cleanup; skipped redundant DDC/CI I2C probes on WMI panels and cached EDID names by display topology.
  - Enabled SQLite WAL mode with deferred startup pruning and indexed empty-search queries; added O(log N) binary search in Network Monitor history, reusable GPU/process/ETW buffers, leaf-first zero-alloc Win32 path/reparse checks, and UI frame-loop caching + virtualized `show_rows` tables across Clean, WizTree, Status, Apps, Storage, and Project Purge.
- Registry leftovers are detected in both `HKCU\Software\<product>` and `HKCU\Software\<publisher>\<product>` forms. Keys claimed by another installed app are skipped and every key is exported before deletion.
- Leftover cleanup can now recycle individual shortcut files alongside folders. The summary reports items instead of folders.
- The executable is now `lumina-pro.exe` (previously `win-brightness.exe`). CLI flags and behavior are unchanged.

### Fixed

- GUI mode no longer fails to start external tools with "The request is not supported (os error 50)". Detaching the startup console left the process standard handles pointing at the destroyed console, so every later process launch (opening Explorer or the Recycle Bin, Windows Disk Cleanup) failed. Standard handles are now re-pointed at the NUL device after detaching, and Explorer/Disk Cleanup launches no longer inherit them.
- Hardened cleaner deletion safety and edge cases: preserved `TargetRule` across case-insensitive deduplication, locked ancestors with `FILE_READ_ATTRIBUTES` without `FILE_SHARE_DELETE`, separated `NotFound` from locked/denied/reparse skip reasons, sorted fragmented `$MFT` runs by `LowestVcn`, and made Delivery Optimization probes cancellable and timeout-bounded.
- Fixed backend and UI bugs including skipping `PermissionDenied` uninstall registry subkeys instead of failing Desktop app inventory, guarding zero-window division in network history and zero-total drive bars, cleaning up failed Optimize temp files, handling disconnected worker channels and poison-safe locks, and bounding UI slice indexing.

## [0.2.0-beta.12] - 2026-12-01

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
