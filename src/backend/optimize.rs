use std::path::PathBuf;

pub const RETRIM_INTERVAL_DAYS: u64 = 7;
pub const IMAGE_CHECK_INTERVAL_DAYS: u64 = 30;

#[derive(Clone)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub struct StartupEntry {
    pub name: String,
    pub target: PathBuf,
    pub source: String,
    #[cfg(windows)]
    signature: String,
}

#[derive(Clone)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub struct TrimVolume {
    pub letter: String,
    #[cfg(windows)]
    identity: String,
}

pub struct OptimizePreview {
    pub elevated: bool,
    pub backup_directory: Option<PathBuf>,
    pub startup: Vec<StartupEntry>,
    pub startup_error: Option<String>,
    pub trim_volumes: Vec<TrimVolume>,
    pub trim_status: String,
    pub image_due: bool,
    pub image_status: String,
}

#[derive(Clone, Default)]
pub struct OptimizePlan {
    pub restart_shell: bool,
    pub refresh_icons: bool,
    pub flush_dns: bool,
    pub startup: Vec<StartupEntry>,
    pub trim_volumes: Vec<TrimVolume>,
    pub check_image: bool,
}

impl OptimizePlan {
    /// Low-disruption maintenance triggered directly by Quick Optimize.
    pub fn recommended() -> Self {
        Self {
            refresh_icons: true,
            flush_dns: true,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.restart_shell
            && !self.refresh_icons
            && !self.flush_dns
            && self.startup.is_empty()
            && self.trim_volumes.is_empty()
            && !self.check_image
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(windows, derive(serde::Deserialize))]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Outcome {
    Completed,
    Skipped,
    Failed,
}

#[cfg_attr(windows, derive(serde::Deserialize))]
pub struct OperationResult {
    pub label: String,
    pub outcome: Outcome,
    pub detail: String,
}

impl OperationResult {
    fn new(label: impl Into<String>, outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            outcome,
            detail: detail.into(),
        }
    }
}

#[cfg(windows)]
pub use native::{execute, preview};
#[cfg(windows)]
pub(crate) use native::powershell;

#[cfg(not(windows))]
pub fn preview() -> Result<OptimizePreview, String> {
    Err("Optimize requires Windows.".into())
}

#[cfg(not(windows))]
pub fn execute(_: OptimizePlan, _: impl FnMut(&'static str), mut report: impl FnMut(OperationResult)) {
    report(OperationResult::new(
        "Optimize",
        Outcome::Skipped,
        "Optimize requires Windows.",
    ));
}

#[cfg(windows)]
mod native {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs::{self, OpenOptions};
    use std::io::ErrorKind;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde::{de::DeserializeOwned, Deserialize, Serialize};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Threading::{
        CreateMutexW, ReleaseMutex, WaitForSingleObject, CREATE_NO_WINDOW,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_LocalAppData, SHChangeNotify, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
        SHCNE_ASSOCCHANGED, SHCNF_FLUSHNOWAIT, SHCNF_IDLIST,
    };

    use super::{
        OperationResult, OptimizePlan, OptimizePreview, Outcome, StartupEntry, TrimVolume,
        IMAGE_CHECK_INTERVAL_DAYS, RETRIM_INTERVAL_DAYS,
    };

    const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
    const PS_PREFIX: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$json = [Console]::In.ReadToEnd()
if ($json) { $request = $json | ConvertFrom-Json }
"#;

    pub fn preview() -> Result<OptimizePreview, String> {
        let elevated = crate::cleaner::is_elevated();
        let directory = state_directory();
        let backup_directory = directory
            .as_ref()
            .ok()
            .map(|dir| dir.join("Startup Backups"));

        // Run Startup preview and elevated Storage eligibility preview concurrently so two
        // PowerShell invocations overlap instead of doubling preview latency.
        let (startup_res, maintenance) = std::thread::scope(|s| {
            let startup_handle =
                s.spawn(|| powershell::<Vec<StartupEntry>>(&[STARTUP_FUNCTIONS, STARTUP_PREVIEW], None));
            let maintenance = if elevated {
                match directory.and_then(|dir| Ok((load_history(&dir)?, unix_now()?))) {
                    Ok((history, now)) => {
                        let (trim, status) = preview_trim(&history, now);
                        let image_due = due(history.image, now, IMAGE_CHECK_INTERVAL_DAYS);
                        let image_status = if image_due {
                            "Due for an image scan"
                        } else {
                            "Scanned within 30 days"
                        };
                        (trim, status, image_due, image_status.into())
                    }
                    Err(error) => (Vec::new(), error.clone(), false, error),
                }
            } else {
                let required = "Administrator access required for eligibility checks".to_owned();
                (Vec::new(), required.clone(), false, required)
            };
            let startup_res = startup_handle
                .join()
                .unwrap_or_else(|_| Err("Startup preview thread panicked.".into()));
            (startup_res, maintenance)
        });

        let (startup, startup_error) = match startup_res {
            Ok(entries) if backup_directory.is_some() => (entries, None),
            Ok(_) => (
                Vec::new(),
                Some("Local AppData is unavailable for startup backups.".into()),
            ),
            Err(error) => (Vec::new(), Some(error)),
        };
        let (trim_volumes, trim_status, image_due, image_status) = maintenance;
        Ok(OptimizePreview {
            elevated,
            backup_directory,
            startup,
            startup_error,
            trim_volumes,
            trim_status,
            image_due,
            image_status,
        })
    }

    pub fn execute(
        plan: OptimizePlan,
        mut started: impl FnMut(&'static str),
        mut report: impl FnMut(OperationResult),
    ) {
        let _lock = match OptimizeLock::take() {
            Ok(lock) => lock,
            Err(error) => {
                report(OperationResult::new("Optimize", Outcome::Skipped, error));
                return;
            }
        };

        if plan.restart_shell {
            started("Restarting Start and Search");
            match powershell::<Vec<OperationResult>>(&[RESTART_SHELL], None) {
                Ok(results) => results.into_iter().for_each(&mut report),
                Err(error) => report(OperationResult::new(
                    "Restart Start and Search",
                    Outcome::Failed,
                    error,
                )),
            }
        }
        if plan.refresh_icons {
            started("Refreshing Windows icons");
            unsafe {
                SHChangeNotify(
                    SHCNE_ASSOCCHANGED,
                    SHCNF_IDLIST | SHCNF_FLUSHNOWAIT,
                    None,
                    None,
                )
            };
            report(OperationResult::new(
                "Refresh icon cache",
                Outcome::Completed,
                "Sent the icon refresh request to Windows Explorer.",
            ));
        }
        if plan.flush_dns {
            started("Clearing the DNS cache");
            report(operation_result("Refresh DNS cache", flush_dns()));
        }
        if !plan.startup.is_empty() {
            started("Checking selected startup entries");
            match clean_startup(&plan.startup) {
                Ok(results) => results.into_iter().for_each(&mut report),
                Err(error) => report(OperationResult::new(
                    "Broken startup entries",
                    Outcome::Failed,
                    error,
                )),
            }
        }
        if !plan.trim_volumes.is_empty() || plan.check_image {
            started("Checking scheduled maintenance");
            run_maintenance(&plan, &mut started, &mut report);
        }
    }

    fn flush_dns() -> Result<String, String> {
        let system = crate::cleaner::windows_system_directory().map_err(|error| error.to_string())?;
        let output = Command::new(system.join("ipconfig.exe"))
            .arg("/flushdns")
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW.0)
            .output()
            .map_err(|error| format!("Could not start Windows DNS maintenance. {error}"))?;
        if output.status.success() {
            return Ok("Cleared the local Windows DNS cache.".into());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != "Windows IP Configuration")
            .collect::<Vec<_>>()
            .join(" ");
        let mut message = if detail.is_empty() {
            format!("Windows DNS maintenance returned {}.", output.status)
        } else {
            detail.chars().take(400).collect()
        };
        if !crate::cleaner::is_elevated() {
            message.push_str(" Run Optimize as administrator if Windows requires elevation.");
        }
        Err(message)
    }

    fn operation_result(label: &str, result: Result<String, String>) -> OperationResult {
        match result {
            Ok(detail) => OperationResult::new(label, Outcome::Completed, detail),
            Err(detail) => OperationResult::new(label, Outcome::Failed, detail),
        }
    }

    #[derive(Default, Deserialize, Serialize)]
    struct History {
        trim: HashMap<String, u64>,
        image: Option<u64>,
    }

    #[derive(Deserialize)]
    struct StoragePreview {
        volumes: Vec<TrimVolume>,
        scheduled_trim: Option<u64>,
    }

    fn preview_trim(history: &History, now: u64) -> (Vec<TrimVolume>, String) {
        let data = match powershell::<StoragePreview>(&[STORAGE_FUNCTIONS, STORAGE_PREVIEW], None) {
            Ok(data) => data,
            Err(error) => {
                return (
                    Vec::new(),
                    format!("Storage eligibility unavailable. {error}"),
                )
            }
        };
        if data.volumes.is_empty() {
            return (
                Vec::new(),
                "No mounted fixed volume could be verified as an SSD.".into(),
            );
        }
        let due_volumes = data
            .volumes
            .into_iter()
            .filter(|volume| trim_due(volume, history, data.scheduled_trim, now))
            .collect::<Vec<_>>();
        let status = if due_volumes.is_empty() {
            "No verified SSD is due for retrim".to_owned()
        } else {
            let drives = due_volumes
                .iter()
                .map(|volume| volume.letter.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("Due on {drives}")
        };
        (due_volumes, status)
    }

    fn trim_due(volume: &TrimVolume, history: &History, scheduled: Option<u64>, now: u64) -> bool {
        let latest = history.trim.get(&volume.identity).copied().max(scheduled);
        due(latest, now, RETRIM_INTERVAL_DAYS)
    }

    fn due(latest: Option<u64>, now: u64, days: u64) -> bool {
        latest.is_none_or(|last| now.saturating_sub(last) >= days * SECONDS_PER_DAY)
    }

    fn run_maintenance(
        plan: &OptimizePlan,
        started: &mut impl FnMut(&'static str),
        report: &mut impl FnMut(OperationResult),
    ) {
        if !crate::cleaner::is_elevated() {
            report(OperationResult::new(
                "Scheduled maintenance",
                Outcome::Skipped,
                "Administrator access is required.",
            ));
            return;
        }
        let setup = state_directory().and_then(|dir| Ok((load_history(&dir)?, dir, unix_now()?)));
        let (mut history, directory, now) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                report(OperationResult::new(
                    "Scheduled maintenance",
                    Outcome::Skipped,
                    error,
                ));
                return;
            }
        };
        if let Err(error) = save_history(&directory, &history) {
            report(OperationResult::new(
                "Scheduled maintenance",
                Outcome::Skipped,
                error,
            ));
            return;
        }

        if !plan.trim_volumes.is_empty() {
            started("Checking and retrimming eligible SSDs");
            match powershell::<StoragePreview>(&[STORAGE_FUNCTIONS, STORAGE_PREVIEW], None) {
                Ok(data) => {
                    for requested in &plan.trim_volumes {
                        let label = format!("SSD retrim {}", requested.letter);
                        let current = data.volumes.iter().find(|volume| {
                            volume.identity == requested.identity
                                && volume.letter == requested.letter
                        });
                        if current.is_none_or(|volume| {
                            !trim_due(volume, &history, data.scheduled_trim, now)
                        }) {
                            report(OperationResult::new(
                                label,
                                Outcome::Skipped,
                                "The selected SSD changed or retrim is no longer due.",
                            ));
                            continue;
                        }
                        let input = serde_json::json!({
                            "identity": requested.identity,
                            "letter": requested.letter,
                            "interval_seconds": RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY,
                        });
                        let result = powershell::<OperationResult>(
                            &[STORAGE_FUNCTIONS, RETRIM],
                            Some(&input),
                        );
                        match result {
                            Ok(result) => {
                                if result.outcome == Outcome::Completed {
                                    history.trim.insert(
                                        requested.identity.clone(),
                                        unix_now().unwrap_or(now),
                                    );
                                    persist_history(&directory, &history, report);
                                }
                                report(result);
                            }
                            Err(error) => {
                                report(OperationResult::new(label, Outcome::Failed, error))
                            }
                        }
                    }
                }
                Err(error) => report(OperationResult::new("SSD retrim", Outcome::Skipped, error)),
            }
        }
        if plan.check_image {
            if due(history.image, now, IMAGE_CHECK_INTERVAL_DAYS) {
                started("Scanning the Windows image");
                let result = powershell::<String>(&[SCAN_IMAGE], None);
                if result.is_ok() {
                    history.image = Some(unix_now().unwrap_or(now));
                    persist_history(&directory, &history, report);
                }
                report(operation_result("Check Windows image", result));
            } else {
                report(OperationResult::new(
                    "Check Windows image",
                    Outcome::Skipped,
                    "The Windows image was scanned within 30 days.",
                ));
            }
        }
    }

    fn clean_startup(selected: &[StartupEntry]) -> Result<Vec<OperationResult>, String> {
        let backup_directory = state_directory()?.join("Startup Backups");
        check_local_path(&backup_directory)?;
        #[derive(Serialize)]
        struct Request<'a> {
            selected: &'a [StartupEntry],
            backup_directory: PathBuf,
        }
        let request = serde_json::to_value(Request {
            selected,
            backup_directory,
        })
        .map_err(|error| error.to_string())?;
        powershell(&[STARTUP_FUNCTIONS, STARTUP_REMOVE], Some(&request))
    }

    fn state_directory() -> Result<PathBuf, String> {
        let dir = unsafe {
            let wide = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)
                .map_err(|error| {
                    format!("Local AppData is unavailable for Optimize state. {error}")
                })?;
            let path = PathBuf::from(OsString::from_wide(wide.as_wide()));
            CoTaskMemFree(Some(wide.0.cast()));
            path.join("LuminaPro").join("Optimize")
        };
        check_local_path(&dir)?;
        Ok(dir)
    }

    fn check_local_path(path: &Path) -> Result<(), String> {
        if !matches!(path.components().next(), Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
        {
            return Err("Optimize state needs a local Windows directory.".into());
        }
        for part in path.ancestors().filter(|part| part.has_root()) {
            match fs::symlink_metadata(part) {
                Ok(attributes)
                    if attributes.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 =>
                {
                    return Err(
                        "The Optimize state path contains a redirected Windows directory.".into(),
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Could not verify the Optimize state path. {error}"))
                }
            }
        }
        Ok(())
    }

    fn unix_now() -> Result<u64, String> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|time| time.as_secs())
            .map_err(|_| "The Windows clock could not be used for due checks.".into())
    }

    fn load_history(dir: &Path) -> Result<History, String> {
        let path = dir.join("maintenance.json");
        check_local_path(&path)?;
        match fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|_| "Maintenance history could not be read.".into()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(History::default()),
            Err(error) => Err(format!("Maintenance history is unavailable. {error}")),
        }
    }

    fn persist_history(dir: &Path, history: &History, report: &mut impl FnMut(OperationResult)) {
        if let Err(error) = save_history(dir, history) {
            report(OperationResult::new(
                "Save maintenance history",
                Outcome::Failed,
                error,
            ));
        }
    }

    fn save_history(dir: &Path, history: &History) -> Result<(), String> {
        let save = || -> anyhow::Result<()> {
            fs::create_dir_all(dir)?;
            check_local_path(dir).map_err(anyhow::Error::msg)?;
            let temp = dir.join(format!(
                "maintenance-{}-{}.pending",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
            ));
            let final_path = dir.join("maintenance.json");
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let write_res = (|| -> anyhow::Result<()> {
                serde_json::to_writer(&mut file, history)?;
                file.sync_all()?;
                drop(file);
                let temp_wide = temp
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>();
                let final_wide = final_path
                    .as_os_str()
                    .encode_wide()
                    .chain([0])
                    .collect::<Vec<_>>();
                unsafe {
                    MoveFileExW(
                        PCWSTR(temp_wide.as_ptr()),
                        PCWSTR(final_wide.as_ptr()),
                        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                    )?;
                }
                Ok(())
            })();
            if write_res.is_err() {
                let _ = fs::remove_file(&temp);
            }
            write_res
        };
        save().map_err(|error| format!("The successful maintenance could not be recorded. {error}"))
    }

    struct OptimizeLock(HANDLE);

    impl OptimizeLock {
        fn take() -> Result<Self, String> {
            let lock = unsafe { CreateMutexW(None, false, w!("Local\\LuminaPro.Optimize")) }
                .map_err(|error| format!("Could not check for another Optimize run. {error}"))?;
            let status = unsafe { WaitForSingleObject(lock, 0) };
            if matches!(status, WAIT_OBJECT_0 | WAIT_ABANDONED) {
                Ok(Self(lock))
            } else {
                unsafe {
                    let _ = CloseHandle(lock);
                }
                Err("Another Optimize run is in progress or its lock is unavailable.".into())
            }
        }
    }

    impl Drop for OptimizeLock {
        fn drop(&mut self) {
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub(crate) fn powershell<T: DeserializeOwned>(
        scripts: &[&str],
        input: Option<&serde_json::Value>,
    ) -> Result<T, String> {
        let shell_directory = crate::cleaner::windows_system_directory()
            .map_err(|error| error.to_string())?
            .join("WindowsPowerShell")
            .join("v1.0");
        let script = format!(
            "{PS_PREFIX}\ntry {{\n{}\n}} catch {{\n[Console]::Error.WriteLine($_.Exception.Message)\nexit 1\n}}",
            scripts.join("\n")
        );
        let bytes = script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut child = Command::new(shell_directory.join("powershell.exe"))
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &STANDARD.encode(bytes),
            ])
            .env("PSModulePath", shell_directory.join("Modules"))
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("Could not start Windows PowerShell. {error}"))?;
        let mut stdin = child
            .stdin
            .take()
            .expect("PowerShell input pipe is configured");
        let sent = input.map_or(Ok(()), |input| serde_json::to_writer(&mut stdin, input));
        drop(stdin);
        let output = child
            .wait_with_output()
            .map_err(|error| format!("Could not receive the Windows result. {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let useful = stderr
                .lines()
                .find(|line| !line.trim().is_empty() && !line.starts_with("#< CLIXML"));
            return Err(match useful.filter(|line| !line.starts_with("<Objs")) {
                Some(line) => line.chars().take(400).collect(),
                None => format!("Windows PowerShell returned {}.", output.status),
            });
        }
        sent.map_err(|error| format!("Could not send the Windows selection. {error}"))?;
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("Windows returned an unreadable result. {error}"))
    }

    const STARTUP_FUNCTIONS: &str = r#"
$runKey = 'Software\Microsoft\Windows\CurrentVersion\Run'
$startupPath = [Environment]::GetFolderPath([Environment+SpecialFolder]::Startup)

function Get-MissingExecutable([string]$path) {
    try {
        if ($path -notmatch '^[A-Za-z]:[\\/]' -or $path -match '[%*?]' -or $path.Substring(2).Contains(':')) { return }
        if ([IO.Path]::GetExtension($path) -notin '.exe', '.com') { return }
        $path = [IO.Path]::GetFullPath($path)
        $root = [IO.Path]::GetPathRoot($path)
        $drive = [IO.DriveInfo]::new($root)
        if (!$drive.IsReady -or $drive.DriveType -ne [IO.DriveType]::Fixed) { return }
        try { [IO.File]::GetAttributes($path) | Out-Null; return }
        catch [IO.FileNotFoundException] { }
        catch [IO.DirectoryNotFoundException] { }
        $parent = [IO.Path]::GetDirectoryName($path)
        while ($parent) {
            try {
                $attributes = [IO.File]::GetAttributes($parent)
                if (($attributes -band [IO.FileAttributes]::ReparsePoint) -or ($attributes -band [IO.FileAttributes]::Offline)) { return }
            }
            catch [IO.FileNotFoundException] { }
            catch [IO.DirectoryNotFoundException] { }
            $parent = [IO.Path]::GetDirectoryName($parent)
        }
        return $path
    } catch { return }
}

function Get-RunEntry($key, [string]$name) {
    if (!$name -or $name -match '[\x00-\x1f]') { return }
    $kind = $key.GetValueKind($name)
    if ($kind -notin [Microsoft.Win32.RegistryValueKind]::String, [Microsoft.Win32.RegistryValueKind]::ExpandString) { return }
    $raw = [string]$key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if (!$raw -or $raw.Length -gt 4096) { return }
    $command = $raw.TrimStart()
    if ($kind -eq [Microsoft.Win32.RegistryValueKind]::ExpandString) { $command = [Environment]::ExpandEnvironmentVariables($command) }
    if ($command -notmatch '^(?:"([^"\r\n]+\.(?:exe|com))"|([^\s"]+\.(?:exe|com)))(?=\s|$)') { return }
    $path = if ($Matches[1]) { $Matches[1] } else { $Matches[2] }
    $target = Get-MissingExecutable $path
    if ($target) { [pscustomobject]@{ name = $name; target = $target; source = 'Registry Run'; signature = ([string][int]$kind + ':' + $raw) } }
}

function Get-StartupShortcut([string]$path, $shell) {
    $file = [IO.FileInfo]::new($path)
    if (!$file.Exists -or $file.Length -gt 65536 -or ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return }
    $target = Get-MissingExecutable ($shell.CreateShortcut($path).TargetPath)
    if (!$target) { return }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $signature = [Convert]::ToBase64String($sha.ComputeHash([IO.File]::ReadAllBytes($path))) }
    finally { $sha.Dispose() }
    [pscustomobject]@{ name = [IO.Path]::GetFileName($path); target = $target; source = 'Startup folder'; signature = $signature }
}

function Test-StartupFolder {
    if ($startupPath -notmatch '^[A-Za-z]:[\\/]' -or ![IO.Directory]::Exists($startupPath)) { return $false }
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($startupPath))
    if (!$drive.IsReady -or $drive.DriveType -ne [IO.DriveType]::Fixed) { return $false }
    $parent = $startupPath
    while ($parent) {
        if ([IO.File]::GetAttributes($parent) -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Offline)) { return $false }
        $parent = [IO.Path]::GetDirectoryName($parent)
    }
    return $true
}
"#;

    const STARTUP_PREVIEW: &str = r#"
$entries = [Collections.Generic.List[object]]::new()
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($runKey)
if ($key) {
    try {
        foreach ($name in $key.GetValueNames()) {
            $entry = Get-RunEntry $key $name
            if ($entry) { $entries.Add($entry) }
        }
    } finally { $key.Dispose() }
}
if (Test-StartupFolder) {
    $shell = New-Object -ComObject WScript.Shell
    foreach ($path in [IO.Directory]::EnumerateFiles($startupPath, '*.lnk')) {
        try {
            $entry = Get-StartupShortcut $path $shell
            if ($entry) { $entries.Add($entry) }
        } catch { }
    }
}
ConvertTo-Json -InputObject ($entries.ToArray()) -Compress
"#;

    const STARTUP_REMOVE: &str = r#"
function Write-VerifiedBackup([string]$path, [byte[]]$bytes) {
    $stream = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $stream.Write($bytes, 0, $bytes.Length); $stream.Flush($true) }
    finally { $stream.Dispose() }
    if ([Convert]::ToBase64String([IO.File]::ReadAllBytes($path)) -cne [Convert]::ToBase64String($bytes)) { throw 'The startup backup could not be verified.' }
}

function New-RunBackup($entry) {
    $type, $raw = $entry.signature.Split(':', 2)
    $value = [Text.Encoding]::Unicode.GetBytes($raw + [char]0)
    $hex = [BitConverter]::ToString($value).ToLowerInvariant().Replace('-', ',')
    $hex = $hex -replace '((?:[0-9a-f]{2},){24})(?=[0-9a-f])', ('$1\' + "`r`n  ")
    $name = $entry.name.Replace('\', '\\').Replace('"', '\"')
    $content = "Windows Registry Editor Version 5.00`r`n`r`n[HKEY_CURRENT_USER\$runKey]`r`n" + '"' + $name + '"=hex(' + $type + '):' + $hex + "`r`n`r`n"
    return [Text.Encoding]::Unicode.GetPreamble() + [Text.Encoding]::Unicode.GetBytes($content)
}

$null = [IO.Directory]::CreateDirectory($request.backup_directory)
$results = [Collections.Generic.List[object]]::new()
foreach ($selected in $request.selected) {
    $label = 'Startup: ' + $selected.name
    $outcome = 'Skipped'
    $detail = 'The startup entry changed or its executable became available.'
    $key = $null
    $backup = $null
    try {
        $stamp = [guid]::NewGuid().ToString('N')
        if ($selected.source -eq 'Registry Run') {
            $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($runKey, $true)
            if ($key -and $key.GetValueNames() -contains $selected.name) {
                $entry = Get-RunEntry $key $selected.name
                if ($entry -and $entry.signature -ceq $selected.signature -and $entry.target -ceq $selected.target) {
                    $backup = [IO.Path]::Combine($request.backup_directory, $stamp + '.reg')
                    Write-VerifiedBackup $backup (New-RunBackup $entry)
                    $latest = Get-RunEntry $key $selected.name
                    if ($latest -and $latest.signature -ceq $selected.signature -and $latest.target -ceq $selected.target) {
                        $key.DeleteValue($selected.name, $true)
                        $outcome = 'Completed'
                    }
                }
            }
        } elseif ($selected.source -eq 'Startup folder' -and (Test-StartupFolder)) {
            if ($selected.name -cne [IO.Path]::GetFileName($selected.name) -or [IO.Path]::GetExtension($selected.name) -ne '.lnk') { throw 'Unexpected startup shortcut name.' }
            $path = [IO.Path]::Combine($startupPath, $selected.name)
            $shell = New-Object -ComObject WScript.Shell
            $entry = Get-StartupShortcut $path $shell
            if ($entry -and $entry.signature -ceq $selected.signature -and $entry.target -ceq $selected.target) {
                $backup = [IO.Path]::Combine($request.backup_directory, $stamp + '-' + $selected.name)
                $bytes = [IO.File]::ReadAllBytes($path)
                $sha = [Security.Cryptography.SHA256]::Create()
                try { $same = [Convert]::ToBase64String($sha.ComputeHash($bytes)) -ceq $selected.signature }
                finally { $sha.Dispose() }
                if ($same) {
                    Write-VerifiedBackup $backup $bytes
                    $latest = Get-StartupShortcut $path $shell
                    if ($latest -and $latest.signature -ceq $selected.signature -and $latest.target -ceq $selected.target) {
                        [IO.File]::Delete($path)
                        $outcome = 'Completed'
                    }
                }
            }
        }
        if ($outcome -eq 'Completed') { $detail = 'Removed after verifying backup at ' + $backup }
    } catch {
        $outcome = 'Failed'
        $detail = $_.Exception.Message
        if ($backup -and [IO.File]::Exists($backup)) { $detail += ' Backup path: ' + $backup }
    } finally {
        if ($key) { $key.Dispose() }
    }
    $results.Add([pscustomobject]@{ label = $label; outcome = $outcome; detail = $detail })
}
ConvertTo-Json -InputObject ($results.ToArray()) -Compress
"#;

    const RESTART_SHELL: &str = r#"
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$systemApps = [IO.Path]::Combine([Environment]::GetFolderPath([Environment+SpecialFolder]::Windows), 'SystemApps') + '\'
$results = [Collections.Generic.List[object]]::new()
foreach ($group in @(
    @{ label = 'Restart Start menu'; names = @('StartMenuExperienceHost.exe') },
    @{ label = 'Restart Search'; names = @('SearchHost.exe', 'SearchApp.exe', 'SearchUI.exe') }
)) {
    $details = [Collections.Generic.List[string]]::new()
    $outcome = 'Skipped'
    if ($session -gt 0 -and [IO.Path]::IsPathRooted($systemApps)) {
        $query = ($group.names | ForEach-Object { "Name = '$_'" }) -join ' OR '
        try {
            $instances = @(Get-CimInstance -ClassName Win32_Process -Filter "SessionId = $session AND ($query)")
            foreach ($instance in $instances) {
                try {
                    $owner = Invoke-CimMethod -InputObject $instance -MethodName GetOwnerSid
                    if ($owner.ReturnValue -ne 0 -or $owner.Sid -ne $sid) { continue }
                    $process = Get-Process -Id $instance.ProcessId
                    try {
                        $null = $process.Handle
                        if ($process.SessionId -ne $session -or [Math]::Abs(($process.StartTime.ToUniversalTime() - $instance.CreationDate.ToUniversalTime()).TotalSeconds) -gt 0.5) { continue }
                        if (!$process.Path -or !$process.Path.StartsWith($systemApps, [StringComparison]::OrdinalIgnoreCase) -or [IO.Path]::GetFileName($process.Path) -notin $group.names) { continue }
                        $process.Kill()
                        if (!$process.WaitForExit(4000)) { throw 'Windows did not report that the process exited.' }
                    } finally { $process.Dispose() }
                    $details.Add($instance.Name + ' ended. Windows starts it again as needed.')
                    if ($outcome -ne 'Failed') { $outcome = 'Completed' }
                } catch {
                    $outcome = 'Failed'
                    $details.Add($_.Exception.Message)
                }
            }
        } catch {
            $outcome = 'Failed'
            $details.Add($_.Exception.Message)
        }
    }
    if (!$details.Count) { $details.Add('No matching Windows host was running under this user in the current session.') }
    $results.Add([pscustomobject]@{ label = $group.label; outcome = $outcome; detail = ($details -join ' ') })
}
ConvertTo-Json -InputObject ($results.ToArray()) -Compress
"#;

    const STORAGE_FUNCTIONS: &str = r#"
function Get-FixedSsdVolumes {
    $physical = @(Get-PhysicalDisk)
    foreach ($disk in @(Get-Disk)) {
        if (!$disk.UniqueId -or $disk.IsOffline -or $disk.IsReadOnly -or $disk.BusType -notin 'NVMe', 'SATA', 'SAS', 'ATA', 'RAID') { continue }
        $id = $disk.UniqueId.Trim()
        $physicalMatch = @($physical | Where-Object { $_.UniqueId -and $_.UniqueId.Trim() -eq $id })
        if ($physicalMatch.Count -ne 1 -or $physicalMatch[0].MediaType -ne 'SSD') { continue }
        foreach ($partition in @(Get-Partition -DiskNumber $disk.Number)) {
            if ([string]$partition.DriveLetter -notmatch '^[A-Z]$') { continue }
            $volume = Get-Volume -Partition $partition
            if ($volume.DriveType -ne 'Fixed' -or $volume.HealthStatus -ne 'Healthy' -or $volume.FileSystem -notin 'NTFS', 'ReFS' -or !$volume.UniqueId) { continue }
            [pscustomobject]@{ letter = ([string]$partition.DriveLetter + ':'); identity = ($id + '|' + $volume.UniqueId); volume = $volume }
        }
    }
}

function Get-RecentWindowsOptimization {
    try {
        $task = Get-ScheduledTask -TaskPath '\Microsoft\Windows\Defrag\' -TaskName 'ScheduledDefrag'
        if ($task.State -eq 'Running') { return [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
        $info = Get-ScheduledTaskInfo -TaskPath '\Microsoft\Windows\Defrag\' -TaskName 'ScheduledDefrag'
        if ($info.LastTaskResult -eq 0 -and $info.LastRunTime.Year -ge 2000) {
            return ([DateTimeOffset]$info.LastRunTime).ToUnixTimeSeconds()
        }
    } catch { }
}
"#;

    const STORAGE_PREVIEW: &str = r#"
$volumes = @(Get-FixedSsdVolumes | Select-Object letter, identity)
ConvertTo-Json -InputObject @{ volumes = $volumes; scheduled_trim = Get-RecentWindowsOptimization } -Compress
"#;

    const RETRIM: &str = r#"
$label = 'SSD retrim ' + $request.letter
$result = @{ label = $label; outcome = 'Skipped'; detail = 'The selected volume could no longer be verified as a fixed SSD.' }
$volumes = @(Get-FixedSsdVolumes | Where-Object { $_.identity -ceq $request.identity -and $_.letter -ceq $request.letter })
if ($volumes.Count -eq 1) {
    $last = Get-RecentWindowsOptimization
    if ($null -ne $last -and ([DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - $last) -lt $request.interval_seconds) {
        $result.detail = 'Windows maintenance started or completed recently. Retrim is no longer due.'
        ConvertTo-Json -InputObject $result -Compress
        return
    }
    Optimize-Volume -InputObject $volumes[0].volume -ReTrim -ErrorAction Stop | Out-Null
    $result.outcome = 'Completed'
    $result.detail = 'Windows completed the retrim.'
}
ConvertTo-Json -InputObject $result -Compress
"#;

    const SCAN_IMAGE: &str = r#"
$result = Repair-WindowsImage -Online -ScanHealth -ErrorAction Stop
if ($null -eq $result.ImageHealthState) { throw 'Windows did not return an image health state.' }
ConvertTo-Json -InputObject ('Windows image health: ' + $result.ImageHealthState) -Compress
"#;

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn maintenance_is_due_at_the_interval_and_after_first_launch() {
            let interval = IMAGE_CHECK_INTERVAL_DAYS * SECONDS_PER_DAY;
            let last = 1000;
            assert!(due(None, last, IMAGE_CHECK_INTERVAL_DAYS));
            assert!(!due(Some(last), last - 1, IMAGE_CHECK_INTERVAL_DAYS));
            assert!(!due(
                Some(last),
                last + interval - 1,
                IMAGE_CHECK_INTERVAL_DAYS
            ));
            assert!(due(Some(last), last + interval, IMAGE_CHECK_INTERVAL_DAYS));
        }

        #[test]
        fn a_recent_windows_run_skips_retrim_at_execution() {
            let fixture = r#"
function Get-FixedSsdVolumes { [pscustomobject]@{identity='fixture';letter='T:';volume='fixture'} }
function Get-RecentWindowsOptimization { [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() }
function Optimize-Volume { throw 'Unexpected retrim' }
"#;
            let input = serde_json::json!({"identity":"fixture", "letter":"T:", "interval_seconds":RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY});
            let result: OperationResult = powershell(&[fixture, RETRIM], Some(&input)).unwrap();
            assert!(result.outcome == Outcome::Skipped);
            assert!(result.detail.contains("no longer due"));
        }

        #[test]
        fn retrim_respects_the_more_recent_windows_or_app_run() {
            let volume = TrimVolume {
                letter: "C:".into(),
                identity: "disk:volume".into(),
            };
            let mut history = History::default();
            let now = RETRIM_INTERVAL_DAYS * SECONDS_PER_DAY * 2;
            assert!(trim_due(&volume, &history, None, now));
            assert!(!trim_due(&volume, &history, Some(now - 1), now));
            history.trim.insert(volume.identity.clone(), now - 1);
            assert!(!trim_due(&volume, &history, Some(10), now));
        }
    }
}
