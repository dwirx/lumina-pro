pub(crate) use super::app_size::folder_bytes;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub enum AppSource {
    DesktopUser,
    Desktop64,
    Desktop32,
    Store,
    ScoopUser,
    ScoopGlobal,
}

impl AppSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::DesktopUser | Self::Desktop64 | Self::Desktop32 => "Desktop",
            Self::Store => "Microsoft Store",
            Self::ScoopUser => "Scoop",
            Self::ScoopGlobal => "Scoop · All users",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum UninstallOutcome {
    Removed,
    RestartRequired,
    Cancelled,
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(windows, derive(serde::Deserialize, serde::Serialize))]
pub struct AppIdentity {
    pub source: AppSource,
    pub key: String,
    pub name: String,
    pub publisher: String,
    pub install_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IconSource {
    File(PathBuf, i32),
    Store(String),
}

#[derive(Clone, Copy, Debug)]
pub enum AppSize {
    Reported(u64),
    Folder(u64),
    Pending,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct InstalledApp {
    pub identity: AppIdentity,
    pub version: String,
    pub size: AppSize,
    pub size_folder: Option<PathBuf>,
    pub uninstall_available: bool,
    pub icon: Option<IconSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LeftoverTarget {
    Folder(PathBuf),
    UserRegistry(String),
}

impl LeftoverTarget {
    pub fn location(&self) -> String {
        match self {
            Self::Folder(path) => path.display().to_string(),
            Self::UserRegistry(path) => format!(r"HKCU\{path}"),
        }
    }

    pub fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Folder(parent), Self::Folder(child)) => {
                let parent = normalize_path(parent);
                let child = normalize_path(child);
                child != parent && child.starts_with(parent)
            }
            _ => false,
        }
    }
}

fn normalize_path(path: &std::path::Path) -> PathBuf {
    PathBuf::from(
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase(),
    )
}

#[derive(Clone, Debug)]
pub struct Leftover {
    pub target: LeftoverTarget,
    pub label: &'static str,
}

impl Leftover {
    pub fn location(&self) -> String {
        self.target.location()
    }
}

#[derive(Clone, Debug)]
pub struct RemovedApp {
    pub identity: AppIdentity,
    pub leftovers: Vec<Leftover>,
}

#[derive(Debug, Default)]
pub struct AppInventory {
    pub installed: Vec<InstalledApp>,
    pub removed: Vec<RemovedApp>,
    pub notices: Vec<String>,
}

#[derive(Debug, Default)]
pub struct CleanupReport {
    pub recycled: usize,
    pub registry_removed: usize,
    pub backup_folder: Option<PathBuf>,
    pub skipped: Vec<String>,
}

#[cfg(windows)]
pub(crate) use platform::scoop_cleanup_roots;
#[cfg(windows)]
pub use platform::{cleanup, refresh, uninstall};

#[cfg(not(windows))]
pub fn refresh() -> AppInventory {
    AppInventory {
        notices: vec!["Installed applications can be managed on Windows.".into()],
        ..Default::default()
    }
}

#[cfg(not(windows))]
pub fn uninstall(_: &AppIdentity) -> Result<(AppInventory, UninstallOutcome), String> {
    Err("Uninstalling applications is available on Windows.".into())
}

#[cfg(not(windows))]
pub fn cleanup(_: &AppIdentity, _: &[LeftoverTarget]) -> Result<CleanupReport, String> {
    Err("Cleaning application leftovers is available on Windows.".into())
}

#[cfg(windows)]
mod platform {
    use std::collections::{HashMap, HashSet};
    use std::env;
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Component, Path, Prefix};
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::time::{SystemTime, UNIX_EPOCH};

    use anyhow::{anyhow, bail, Context, Result};
    use serde::Deserialize;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ELEVATION_REQUIRED, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER as NATIVE_HKCU,
        KEY_READ as NATIVE_KEY_READ, REG_LINK, REG_OPTION_OPEN_LINK, REG_VALUE_TYPE,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW, INFINITE,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_Profile, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData,
        SHGetKnownFolderPath, ShellExecuteExW, KF_FLAG_DEFAULT, SEE_MASK_NOASYNC,
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use winreg::enums::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };
    use winreg::RegKey;

    use super::*;

    const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    const STORE_QUERY: &str = r"
        $ErrorActionPreference = 'Stop'
        [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
        $displayNames = @{}
        $appIds = @{}
        Get-StartApps -ErrorAction SilentlyContinue | ForEach-Object {
            if ($_.AppID -like '*!*') {
                $family = $_.AppID.Split('!')[0]
                if (!$displayNames.ContainsKey($family)) { $displayNames[$family] = $_.Name; $appIds[$family] = $_.AppID }
            }
        }
        $installed = @(Get-AppxPackage -PackageTypeFilter Main,Bundle,Optional | Where-Object {
            !$_.IsFramework -and !$_.IsResourcePackage
        })
        $payloads = @{}
        $installed | Where-Object { !$_.IsBundle } | Sort-Object Version | ForEach-Object {
            $payloads[$_.PackageFamilyName] = $_
        }
        $packages = @($installed | Sort-Object -Property IsBundle,Version -Descending | ForEach-Object {
            $display = $displayNames[$_.PackageFamilyName]
            if (!$display) { $display = $_.Name }
            $payload = $payloads[$_.PackageFamilyName]
            $version = if ($payload) { $payload.Version.ToString() } else { $_.Version.ToString() }
            [pscustomobject]@{
                app_id = $appIds[$_.PackageFamilyName]
                name = $display
                family = $_.PackageFamilyName
                full_name = $_.PackageFullName
                location = $payload.InstallLocation
                payload_name = $payload.PackageFullName
                version = $version
                protected = ($_.NonRemovable -or $_.SignatureKind -eq 'System')
                internal_name = $_.Name
            }
        })
        ConvertTo-Json -InputObject $packages -Compress
    ";

    #[derive(Clone)]
    enum Uninstall {
        Executable {
            file: PathBuf,
            arguments: OsString,
            msi: bool,
        },
        Store(String),
        Scoop {
            script: PathBuf,
            package: String,
            global: bool,
        },
    }

    struct Entry {
        app: InstalledApp,
        uninstaller: Option<Uninstall>,
        visible: bool,
    }

    impl Entry {
        fn ownership_only(identity: AppIdentity) -> Self {
            Self {
                visible: false,
                ..Self::new(identity, String::new(), None, None, None, None)
            }
        }

        fn new(
            identity: AppIdentity,
            version: String,
            uninstaller: Option<Uninstall>,
            icon: Option<IconSource>,
            reported_kib: Option<u64>,
            size_folder: Option<PathBuf>,
        ) -> Self {
            Self {
                app: InstalledApp {
                    identity,
                    version,
                    size: match reported_kib
                        .filter(|&kib| kib > 0)
                        .and_then(|kib| kib.checked_mul(1024))
                    {
                        Some(bytes) => AppSize::Reported(bytes),
                        None if size_folder.is_some() => AppSize::Pending,
                        None => AppSize::Unknown,
                    },
                    size_folder,
                    uninstall_available: uninstaller.is_some(),
                    icon,
                },
                uninstaller,
                visible: true,
            }
        }
    }

    #[derive(Default)]
    struct Inventory {
        entries: Vec<Entry>,
        complete: HashSet<AppSource>,
        notices: Vec<String>,
    }

    struct ScoopRoots {
        user: Option<PathBuf>,
        global: Option<PathBuf>,
    }

    #[derive(Default, Deserialize)]
    struct ScoopConfig {
        root_path: Option<PathBuf>,
        global_path: Option<PathBuf>,
    }

    pub fn refresh() -> AppInventory {
        let roots = scoop_roots();
        let inventory = enumerate(&roots);
        reconcile(inventory, &roots, None)
    }

    pub fn uninstall(
        app: &AppIdentity,
    ) -> std::result::Result<(AppInventory, UninstallOutcome), String> {
        uninstall_app(app).map_err(|error| format!("{error:#}"))
    }

    fn uninstall_app(app: &AppIdentity) -> Result<(AppInventory, UninstallOutcome)> {
        let roots = scoop_roots();
        let inventory = enumerate(&roots);
        let entry = inventory
            .entries
            .iter()
            .find(|entry| entry.app.identity == *app)
            .context("The app entry changed. Refresh Apps and confirm again.")?;
        let command = entry
            .uninstaller
            .as_ref()
            .context("This app does not have a supported uninstaller.")?;
        let code = match apply_uninstall(command) {
            Err(err)
                if err
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|error| {
                        error.code() == windows::Win32::Foundation::ERROR_CANCELLED.to_hresult()
                    }) =>
            {
                return Ok((
                    reconcile(inventory, &roots, None),
                    UninstallOutcome::Cancelled,
                ));
            }
            result => result?,
        };
        let inventory = enumerate(&roots);
        let absent = inventory.complete.contains(&app.source)
            && !inventory
                .entries
                .iter()
                .any(|entry| identity_key(&entry.app.identity) == identity_key(app));
        if absent {
            crate::backend::activity::REMOVED_APPS
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let after = reconcile(inventory, &roots, Some(app));
        let outcome = if matches!(code, 1641 | 3010) {
            UninstallOutcome::RestartRequired
        } else if absent {
            UninstallOutcome::Removed
        } else if code == 1602 {
            UninstallOutcome::Cancelled
        } else {
            UninstallOutcome::Unverified
        };
        Ok((after, outcome))
    }

    fn enumerate(roots: &ScoopRoots) -> Inventory {
        let mut inventory = Inventory::default();
        for source in [
            AppSource::DesktopUser,
            AppSource::Desktop64,
            AppSource::Desktop32,
            AppSource::Store,
            AppSource::ScoopUser,
            AppSource::ScoopGlobal,
        ] {
            let result = match source {
                AppSource::DesktopUser | AppSource::Desktop64 | AppSource::Desktop32 => {
                    desktop_apps(source)
                }
                AppSource::Store => store_apps(),
                AppSource::ScoopUser => {
                    scoop_apps(roots.user.as_deref(), roots.user.as_deref(), false)
                }
                AppSource::ScoopGlobal => {
                    scoop_apps(roots.global.as_deref(), roots.user.as_deref(), true)
                }
            };
            match result {
                Ok(entries) => {
                    inventory.entries.extend(entries);
                    inventory.complete.insert(source);
                }
                Err(error) => inventory.notices.push(format!(
                    "{} inventory unavailable · {error:#}",
                    source.label()
                )),
            }
        }
        inventory
            .entries
            .sort_by_cached_key(|entry| entry.app.identity.name.to_lowercase());
        inventory
    }

    fn desktop_apps(source: AppSource) -> Result<Vec<Entry>> {
        let (hive, flags) = match source {
            AppSource::DesktopUser => (HKEY_CURRENT_USER, KEY_READ),
            AppSource::Desktop64 => (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
            AppSource::Desktop32 => (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
            _ => unreachable!(),
        };
        let root = match RegKey::predef(hive).open_subkey_with_flags(UNINSTALL_KEY, flags) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut entries = Vec::new();
        for key in root.enum_keys() {
            let key = key?;
            let entry = match root.open_subkey_with_flags(&key, flags) {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let name = registry_string(&entry, "DisplayName");
            let visible = !name.is_empty()
                && entry.get_value::<u32, _>("SystemComponent").unwrap_or(0) == 0
                && registry_string(&entry, "ParentKeyName").is_empty();
            let install_dir = path_from_registry(&registry_string(&entry, "InstallLocation"));
            let publisher = registry_string(&entry, "Publisher");
            let identity = AppIdentity {
                source,
                key,
                name,
                publisher,
                install_dir,
            };
            if !visible {
                entries.push(Entry::ownership_only(identity));
                continue;
            }
            let name = &identity.name;
            let install_dir = &identity.install_dir;
            let publisher = &identity.publisher;
            let icon = registered_icon(&registry_string(&entry, "DisplayIcon")).or_else(|| {
                if !valid_component(name) {
                    return None;
                }
                let executable = install_dir.as_ref()?.join(format!("{name}.exe"));
                executable
                    .is_file()
                    .then_some(IconSource::File(executable, 0))
            });
            let command = registry_string(&entry, "UninstallString");
            let is_msi = entry.get_value::<u32, _>("WindowsInstaller").unwrap_or(0) == 1;
            let uninstaller = if entry.get_value::<u32, _>("NoRemove").unwrap_or(0) == 1 {
                None
            } else {
                desktop_uninstaller(&identity.key, &command, is_msi)
            };
            let size_folder = install_dir
                .as_ref()
                .filter(|path| {
                    valid_product_component(name) && allowed_install_dir(path, name, publisher)
                })
                .cloned();
            let reported_kib = entry
                .get_value::<u32, _>("EstimatedSize")
                .ok()
                .map(u64::from)
                .or_else(|| entry.get_value::<u64, _>("EstimatedSize").ok());
            entries.push(Entry::new(
                identity,
                desktop_version(&entry, is_msi),
                uninstaller,
                icon,
                reported_kib,
                size_folder,
            ));
        }
        Ok(entries)
    }

    fn desktop_version(entry: &RegKey, is_msi: bool) -> String {
        let display = registry_string(entry, "DisplayVersion");
        if !display.is_empty() {
            return display;
        }
        if is_msi {
            if let Some(version) = entry.get_value::<u32, _>("Version").ok().filter(|v| *v > 0) {
                return format!(
                    "{}.{}.{}",
                    version >> 24,
                    (version >> 16) & 255,
                    version & 65535
                );
            }
        }
        match (
            entry.get_value::<u32, _>("VersionMajor"),
            entry.get_value::<u32, _>("VersionMinor"),
        ) {
            (Ok(major), Ok(minor)) if major != 0 || minor != 0 => format!("{major}.{minor}"),
            _ => String::new(),
        }
    }

    fn registered_icon(raw: &str) -> Option<IconSource> {
        let (file, index) = raw
            .rsplit_once(',')
            .and_then(|(file, index)| index.trim().parse::<i32>().ok().map(|index| (file, index)))
            .unwrap_or((raw, 0));
        let path = path_from_registry(file)?;
        Some(IconSource::File(path, index))
    }

    #[derive(Deserialize)]
    struct StorePackage {
        payload_name: Option<String>,
        location: Option<String>,
        app_id: Option<String>,
        name: String,
        family: String,
        full_name: String,
        version: String,
        protected: bool,
        internal_name: String,
    }

    fn store_apps() -> Result<Vec<Entry>> {
        let mut ps = hidden_command(&powershell()?);
        let output = ps
            .args(["-NoProfile", "-NonInteractive", "-Command", STORE_QUERY])
            .output()?;
        if !output.status.success() {
            bail!("{}", command_error(&output.stderr));
        }
        let packages: Vec<StorePackage> = serde_json::from_slice(&output.stdout)
            .context("Windows package list could not be read")?;
        let mut seen = HashSet::new();
        Ok(packages
            .into_iter()
            .filter_map(|package| {
                if !valid_package_name(&package.family)
                    || !seen.insert(package.family.to_lowercase())
                {
                    return None;
                }
                let protected = package.protected
                    || package
                        .internal_name
                        .eq_ignore_ascii_case("Microsoft.WindowsStore");
                let size_folder = package
                    .location
                    .as_deref()
                    .and_then(path_from_registry)
                    .filter(|path| {
                        path.file_name().is_some_and(|leaf| {
                            package
                                .payload_name
                                .as_ref()
                                .is_some_and(|name| leaf.eq_ignore_ascii_case(name))
                        })
                    });
                let uninstaller = (!protected && valid_package_name(&package.full_name))
                    .then_some(Uninstall::Store(package.full_name));
                Some(Entry::new(
                    AppIdentity {
                        source: AppSource::Store,
                        key: package.family,
                        name: package.name,
                        publisher: String::new(),
                        install_dir: None,
                    },
                    package.version,
                    uninstaller,
                    package.app_id.map(IconSource::Store),
                    None,
                    size_folder,
                ))
            })
            .collect())
    }

    fn scoop_roots() -> ScoopRoots {
        let home = known_path("USERPROFILE");
        let config_home =
            env_path("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|path| path.join(".config")));
        let config: ScoopConfig = config_home
            .and_then(|path| read_json(&path.join(r"scoop\config.json"), 256 * 1024).ok())
            .unwrap_or_default();
        let user = env_path("SCOOP")
            .or(config.root_path)
            .or_else(|| home.map(|path| path.join("scoop")));
        let global = env_path("SCOOP_GLOBAL")
            .or(config.global_path)
            .or_else(|| known_path("ProgramData").map(|path| path.join("scoop")));
        ScoopRoots {
            user: user.filter(|p| local_path(p)),
            global: global.filter(|p| local_path(p)),
        }
    }

    pub(crate) fn scoop_cleanup_roots() -> [Option<PathBuf>; 2] {
        let roots = scoop_roots();
        [roots.user, roots.global]
    }

    fn scoop_apps(
        root: Option<&Path>,
        user_root: Option<&Path>,
        global: bool,
    ) -> Result<Vec<Entry>> {
        let Some(root) = root else {
            return Ok(Vec::new());
        };
        let Some(dirs) = directory(&root.join("apps"))? else {
            return Ok(Vec::new());
        };
        let script = user_root
            .map(|path| path.join(r"apps\scoop\current\bin\scoop.ps1"))
            .filter(|path| path.is_file());
        let source = if global {
            AppSource::ScoopGlobal
        } else {
            AppSource::ScoopUser
        };
        let mut entries = Vec::new();
        for (index, app) in dirs.enumerate() {
            if index >= 4096 {
                bail!("Scoop app inventory exceeds the supported directory limit");
            }
            let app = app?;
            let Some(package) = app
                .file_name()
                .into_string()
                .ok()
                .filter(|name| valid_scoop_name(name))
            else {
                continue;
            };
            if package.eq_ignore_ascii_case("scoop") {
                continue;
            }
            let path = app.path();
            let metadata = fs::symlink_metadata(&path)?;
            let identity = AppIdentity {
                source,
                key: package.clone(),
                name: package.clone(),
                publisher: String::new(),
                install_dir: Some(path.clone()),
            };
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                entries.push(Entry::ownership_only(identity));
                continue;
            }
            if !metadata.is_dir() {
                continue;
            }
            let Some((active, complete)) = scoop_active_version(&path)? else {
                continue;
            };
            if !complete {
                entries.push(Entry::ownership_only(identity));
                continue;
            }
            let manifest =
                read_json::<serde_json::Value>(&active.join("manifest.json"), 1024 * 1024)
                    .unwrap_or_default();
            let version = manifest["version"].as_str().unwrap_or_default().to_owned();
            let bin = &manifest["bin"];
            let launcher = manifest["shortcuts"][0][0]
                .as_str()
                .or_else(|| bin.as_str())
                .or_else(|| bin[0].as_str())
                .or_else(|| bin[0][0].as_str());
            let icon = launcher.and_then(|name| {
                let path = Path::new(name);
                (path.components().all(|c| matches!(c, Component::Normal(_)))
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
                .then(|| IconSource::File(active.join(path), 0))
            });
            let uninstaller = script.as_ref().map(|script| Uninstall::Scoop {
                script: script.clone(),
                package,
                global,
            });
            // Scoop's current junction normally points to a sibling version directory.
            let size_folder = fs::canonicalize(&active).ok().filter(|active_dir| {
                fs::canonicalize(&path)
                    .ok()
                    .is_some_and(|root| active_dir.parent() == Some(&root))
            });
            entries.push(Entry::new(
                identity,
                version,
                uninstaller,
                icon,
                None,
                size_folder,
            ));
        }
        Ok(entries)
    }

    fn scoop_active_version(app: &Path) -> Result<Option<(PathBuf, bool)>> {
        let current = app.join("current");
        let markers = scoop_marker_count(&current)?;
        if markers == 2 {
            return Ok(Some((current, true)));
        }
        let mut partial = (markers > 0).then_some(current);
        // Scoop can disable its current junction. Retain packages that still have an installed version.
        for (index, child) in fs::read_dir(app)?.enumerate() {
            if index >= 256 {
                bail!("Scoop app version inventory exceeds the supported directory limit");
            }
            let child = child?;
            if child.file_type()?.is_dir() {
                let path = child.path();
                match scoop_marker_count(&path)? {
                    2 => return Ok(Some((path, true))),
                    1 if partial.is_none() => partial = Some(path),
                    _ => {}
                }
            }
        }
        Ok(partial.map(|path| (path, false)))
    }

    fn scoop_marker_count(path: &Path) -> Result<u8> {
        let mut count = 0;
        for marker in ["install.json", "manifest.json"] {
            match fs::metadata(path.join(marker)) {
                Ok(meta) if meta.is_file() => count += 1,
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(count)
    }

    fn desktop_uninstaller(key: &str, command: &str, is_msi: bool) -> Option<Uninstall> {
        let target = parse_executable(command);
        let uses_msi = target.as_ref().is_some_and(|(file, _)| {
            file.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("msiexec.exe"))
        });
        if is_msi || uses_msi {
            if !valid_product_guid(key) {
                return None;
            }
            return Some(Uninstall::Executable {
                file: system_directory().ok()?.join("msiexec.exe"),
                arguments: format!("/x {key} /norestart").into(),
                msi: true,
            });
        }
        let (file, arguments) = target?;
        let name = file.file_name()?.to_string_lossy().to_ascii_lowercase();
        if !local_path(&file)
            || !file.is_file()
            || matches!(
                name.as_str(),
                "cmd.exe"
                    | "powershell.exe"
                    | "pwsh.exe"
                    | "wscript.exe"
                    | "cscript.exe"
                    | "rundll32.exe"
                    | "mshta.exe"
                    | "reg.exe"
                    | "regsvr32.exe"
            )
        {
            return None;
        }
        Some(Uninstall::Executable {
            file,
            arguments,
            msi: false,
        })
    }

    fn parse_executable(command: &str) -> Option<(PathBuf, OsString)> {
        let expanded = expand_env(command);
        let command = expanded.trim();
        let (file, args) = if let Some(quoted) = command.strip_prefix('"') {
            quoted.split_once('"')?
        } else {
            let index = command
                .to_ascii_lowercase()
                .match_indices(".exe")
                .find_map(|(pos, ext)| {
                    let end = pos + ext.len();
                    let rest = &command[end..];
                    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(end)
                })?;
            command.split_at(index)
        };
        let file = PathBuf::from(file);
        if !file.extension()?.eq_ignore_ascii_case("exe") {
            return None;
        }
        Some((file, args.trim_start().into()))
    }

    fn apply_uninstall(command: &Uninstall) -> Result<u32> {
        let (code, msi) = match command {
            Uninstall::Executable {
                file,
                arguments,
                msi,
            } => (launch_wait(file, arguments, false)?, *msi),
            Uninstall::Store(package) => {
                let mut command = hidden_command(&powershell()?);
                let output = command.args([
                    "-NoProfile", "-NonInteractive", "-Command",
                    "$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Remove-AppxPackage -Package $env:LUMINA_APPX_PACKAGE -ErrorAction Stop",
                ]).env("LUMINA_APPX_PACKAGE", package).output()?;
                if !output.status.success() {
                    bail!("{}", command_error(&output.stderr));
                }
                (0, false)
            }
            Uninstall::Scoop {
                script,
                package,
                global,
            } => {
                let mut args = OsString::from("-NoProfile -File \"");
                args.push(script);
                args.push("\" uninstall ");
                args.push(package);
                if *global {
                    args.push(" --global");
                }
                (
                    launch_wait(
                        &powershell()?,
                        &args,
                        *global && !crate::cleaner::is_elevated(),
                    )?,
                    false,
                )
            }
        };
        if code == 0 || (msi && matches!(code, 1602 | 1641 | 3010)) {
            Ok(code)
        } else {
            bail!("The app uninstaller returned exit code {code}.")
        }
    }

    fn launch_wait(file: &Path, arguments: &OsStr, elevate: bool) -> Result<u32> {
        let _apartment = Apartment::new()?;
        let file_wide = wide(file.as_os_str());
        let args_wide = wide(arguments);
        let directory = file.parent().map(|path| wide(path.as_os_str()));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: if elevate { w!("runas") } else { w!("open") },
            lpFile: PCWSTR(file_wide.as_ptr()),
            lpParameters: PCWSTR(args_wide.as_ptr()),
            lpDirectory: directory
                .as_ref()
                .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let launch = unsafe { ShellExecuteExW(&mut info) };
        if !elevate
            && launch
                .as_ref()
                .is_err_and(|error| error.code() == ERROR_ELEVATION_REQUIRED.to_hresult())
        {
            info.lpVerb = w!("runas");
            unsafe { ShellExecuteExW(&mut info) }
                .context("Windows could not start the app uninstaller")?;
        } else {
            launch.context("Windows could not start the app uninstaller")?;
        }
        if info.hProcess.is_invalid() {
            bail!("Windows did not provide an uninstaller process to wait for.");
        }
        let result = unsafe {
            let wait = WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 0;
            let result = if wait == WAIT_OBJECT_0 {
                GetExitCodeProcess(info.hProcess, &mut code).map(|_| code)
            } else {
                Err(windows::core::Error::from_win32())
            };
            let _ = CloseHandle(info.hProcess);
            result
        };
        result.context("Windows could not read the app uninstaller result")
    }

    fn reconcile(
        inventory: Inventory,
        roots: &ScoopRoots,
        reviewed: Option<&AppIdentity>,
    ) -> AppInventory {
        let history = load_history();
        let mut notices = inventory.notices.clone();
        let mut previous = match &history {
            Ok(record) => record.clone(),
            Err(error) => {
                notices.push(format!("App history could not be read · {error:#}"));
                Vec::new()
            }
        };
        if let Some(app) = reviewed {
            previous.retain(|old| identity_key(old) != identity_key(app));
            previous.push(app.clone());
        }
        previous.extend(scoop_orphan_records(roots, &inventory));
        let (mut next, removed) = review_history(&inventory, roots, previous);
        if let Ok(old) = history {
            next.sort_by_cached_key(identity_key);
            if old != next {
                if let Err(error) = save_history(&next) {
                    notices.push(format!("App history could not be saved · {error:#}"));
                }
            }
        }
        AppInventory {
            installed: inventory
                .entries
                .into_iter()
                .filter(|entry| entry.visible)
                .map(|entry| entry.app)
                .collect(),
            removed,
            notices,
        }
    }

    fn review_history(
        inventory: &Inventory,
        roots: &ScoopRoots,
        previous: Vec<AppIdentity>,
    ) -> (Vec<AppIdentity>, Vec<RemovedApp>) {
        let mut known: HashMap<_, _> = inventory
            .entries
            .iter()
            .map(|entry| {
                let app = &entry.app.identity;
                (identity_key(app), app.clone())
            })
            .collect();
        let owners = InstalledOwners::new(inventory, roots);
        let mut removed = Vec::new();
        for app in previous {
            let key = identity_key(&app);
            if known.contains_key(&key) {
                continue;
            }
            if owner_absent(&app, inventory) {
                let leftovers = candidates(&app, roots, &owners);
                if !leftovers.is_empty() {
                    removed.push(RemovedApp {
                        identity: app.clone(),
                        leftovers,
                    });
                }
            }
            // Data can reappear after a restart or a delayed uninstall. Keep the
            // app identity even when today's scan has nothing to review.
            known.insert(key, app);
        }
        removed.sort_by_cached_key(|group| group.identity.name.to_lowercase());
        (known.into_values().collect(), removed)
    }

    fn identity_key(app: &AppIdentity) -> (u8, String) {
        (app.source as u8, app.key.to_lowercase())
    }

    fn source_complete(source: AppSource, inventory: &Inventory) -> bool {
        match source {
            AppSource::DesktopUser | AppSource::Desktop64 | AppSource::Desktop32 => [
                AppSource::DesktopUser,
                AppSource::Desktop64,
                AppSource::Desktop32,
            ]
            .iter()
            .all(|source| inventory.complete.contains(source)),
            _ => inventory.complete.contains(&source),
        }
    }

    fn owner_absent(app: &AppIdentity, inventory: &Inventory) -> bool {
        source_complete(app.source, inventory)
            && !inventory.entries.iter().any(|entry| {
                let installed = &entry.app.identity;
                identity_key(app) == identity_key(installed)
                    || (is_desktop(app.source)
                        && is_desktop(installed.source)
                        && same_product(app, installed))
                    || app
                        .install_dir
                        .as_deref()
                        .zip(installed.install_dir.as_deref())
                        .is_some_and(|(a, b)| normalize_path(a) == normalize_path(b))
            })
    }

    fn is_desktop(source: AppSource) -> bool {
        matches!(
            source,
            AppSource::DesktopUser | AppSource::Desktop64 | AppSource::Desktop32
        )
    }

    fn same_product(first: &AppIdentity, second: &AppIdentity) -> bool {
        let a = app_name(&first.name);
        let b = app_name(&second.name);
        a.eq_ignore_ascii_case(b)
            && (first.publisher.is_empty()
                || second.publisher.is_empty()
                || publisher_name(&first.publisher)
                    .eq_ignore_ascii_case(publisher_name(&second.publisher)))
    }

    fn scoop_orphan_records(roots: &ScoopRoots, inventory: &Inventory) -> Vec<AppIdentity> {
        let mut records = Vec::new();
        for (source, root) in [
            (AppSource::ScoopUser, &roots.user),
            (AppSource::ScoopGlobal, &roots.global),
        ] {
            if !inventory.complete.contains(&source) {
                continue;
            }
            let Some(root) = root else { continue };
            let persist = root.join("persist");
            if !root.join("apps").is_dir() || !safe_folder(&persist) {
                continue;
            }
            let Ok(entries) = fs::read_dir(persist) else {
                continue;
            };
            for entry in entries.take(4096).filter_map(std::result::Result::ok) {
                let Ok(package) = entry.file_name().into_string() else {
                    continue;
                };
                if package.eq_ignore_ascii_case("scoop") || !valid_scoop_name(&package) {
                    continue;
                }
                let candidate = AppIdentity {
                    source,
                    key: package.clone(),
                    name: package,
                    publisher: String::new(),
                    install_dir: None,
                };
                if owner_absent(&candidate, inventory) && safe_folder(&entry.path()) {
                    records.push(candidate);
                }
            }
        }
        records
    }

    struct InstalledOwners {
        folders: HashSet<PathBuf>,
        names: HashSet<String>,
        registry: HashSet<String>,
    }

    impl InstalledOwners {
        fn new(inventory: &Inventory, roots: &ScoopRoots) -> Self {
            let mut owners = Self {
                folders: HashSet::new(),
                names: HashSet::new(),
                registry: HashSet::new(),
            };
            for entry in &inventory.entries {
                let app = &entry.app.identity;
                owners.names.insert(app_name(&app.name).to_lowercase());
                owners.folders.extend(
                    app_folders(app, roots)
                        .into_iter()
                        .map(|(folder, _)| normalize_path(&folder)),
                );
                if let Some(folder) = &app.install_dir {
                    owners.folders.insert(normalize_path(folder));
                }
                if let Some(key) = desktop_registry_path(app) {
                    owners.registry.insert(key.to_lowercase());
                }
            }
            owners
        }

        fn claims_folder(&self, folder: &Path) -> bool {
            let normalized = normalize_path(folder);
            normalized
                .file_name()
                .is_some_and(|leaf| self.names.contains(leaf.to_string_lossy().as_ref()))
                || self
                    .folders
                    .iter()
                    .any(|owned| normalized.starts_with(owned) || owned.starts_with(&normalized))
        }
    }

    fn app_folders(app: &AppIdentity, roots: &ScoopRoots) -> Vec<(PathBuf, &'static str)> {
        let mut folders = Vec::new();
        match app.source {
            AppSource::Store => {
                if valid_package_name(&app.key) && app.key.contains('_') {
                    if let Some(local) = known_path("LOCALAPPDATA") {
                        folders.push((local.join("Packages").join(&app.key), "Store app data"));
                    }
                }
            }
            AppSource::ScoopUser | AppSource::ScoopGlobal => {
                let root = if app.source == AppSource::ScoopGlobal {
                    &roots.global
                } else {
                    &roots.user
                };
                if let Some(root) = root.as_ref().filter(|_| {
                    valid_scoop_name(&app.key) && !app.key.eq_ignore_ascii_case("scoop")
                }) {
                    folders.push((root.join("apps").join(&app.key), "Scoop package folder"));
                    folders.push((root.join("persist").join(&app.key), "Scoop personal data"));
                }
            }
            _ => {
                let name = app_name(&app.name);
                let publisher = publisher_name(&app.publisher);
                if valid_product_component(name) {
                    for variable in ["LOCALAPPDATA", "APPDATA", "ProgramData"] {
                        let Some(base) = known_path(variable) else {
                            continue;
                        };
                        folders.push((base.join(name), "App data"));
                        if valid_product_component(publisher)
                            && !publisher.eq_ignore_ascii_case(name)
                        {
                            folders.push((base.join(publisher).join(name), "App data"));
                        }
                    }
                    if let Some(path) = &app.install_dir {
                        if allowed_install_dir(path, name, publisher) {
                            folders.push((path.clone(), "Former installation folder"));
                        }
                    }
                }
            }
        }
        folders.extend(model_folders(app));
        folders
    }

    fn desktop_registry_path(app: &AppIdentity) -> Option<String> {
        let name = app_name(&app.name);
        let publisher = publisher_name(&app.publisher);
        (is_desktop(app.source)
            && valid_product_component(name)
            && valid_product_component(publisher)
            && !publisher.eq_ignore_ascii_case(name))
        .then(|| format!(r"Software\{publisher}\{name}"))
    }

    fn candidates(
        app: &AppIdentity,
        roots: &ScoopRoots,
        owners: &InstalledOwners,
    ) -> Vec<Leftover> {
        let mut items = Vec::new();
        if let Some(key) = desktop_registry_path(app) {
            if !owners.registry.contains(&key.to_lowercase()) && registry_owned_key(&key) {
                items.push(Leftover {
                    target: LeftoverTarget::UserRegistry(key),
                    label: "User registry settings",
                });
            }
        }
        let mut seen = HashSet::new();
        for (folder, label) in app_folders(app, roots) {
            if safe_folder(&folder)
                && seen.insert(normalize_path(&folder))
                && !owners.claims_folder(&folder)
            {
                items.push(Leftover {
                    target: LeftoverTarget::Folder(folder),
                    label,
                });
            }
        }
        items.sort_by_cached_key(Leftover::location);
        items
    }

    fn app_name(name: &str) -> &str {
        let name = name.trim();
        if let Some((base, suffix)) = name.rsplit_once(" (") {
            if ["x86)", "x64)", "arm64)", "32-bit)", "64-bit)"]
                .iter()
                .any(|arch| suffix.eq_ignore_ascii_case(arch))
            {
                return base.trim_end();
            }
        }
        name
    }

    fn publisher_name(publisher: &str) -> &str {
        let p = publisher.trim().trim_end_matches(',');
        let lowercase = p.to_ascii_lowercase();
        for suffix in [
            " corporation",
            ", inc.",
            " inc.",
            ", ltd.",
            " ltd.",
            " llc",
            " inc",
            " ltd",
        ] {
            if lowercase.ends_with(suffix) {
                return p[..p.len() - suffix.len()].trim_end();
            }
        }
        p
    }

    fn model_folders(app: &AppIdentity) -> Vec<(PathBuf, &'static str)> {
        let name = app_name(&app.name).to_ascii_lowercase();
        let roots: &[(&str, &str)] = match name.as_str() {
            "ollama" => &[("USERPROFILE", r".ollama\models")],
            "lm studio" | "lm-studio" | "lmstudio" => &[
                ("USERPROFILE", r".lmstudio\models"),
                ("USERPROFILE", r".cache\lm-studio\models"),
            ],
            "gpt4all" => &[("LOCALAPPDATA", r"nomic.ai\GPT4All")],
            "jan" | "jan ai" => &[
                ("USERPROFILE", r"jan\models"),
                ("APPDATA", r"Jan\data\models"),
                ("APPDATA", r"Jan\models"),
            ],
            "comfyui" | "comfyui desktop" => &[("APPDATA", r"ComfyUI\models")],
            _ => &[],
        };
        roots
            .iter()
            .filter_map(|(variable, path)| {
                known_path(variable).map(|base| (base.join(path), "AI models and app data"))
            })
            .collect()
    }

    fn allowed_install_dir(path: &Path, app: &str, publisher: &str) -> bool {
        if !local_path(path) {
            return false;
        }
        let path = normalize_path(path);
        [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "LOCALAPPDATA",
        ]
        .into_iter()
        .filter_map(|variable| {
            known_path(variable).map(|root| {
                if variable == "LOCALAPPDATA" {
                    root.join("Programs")
                } else {
                    root
                }
            })
        })
        .any(|root| {
            path == normalize_path(&root.join(app))
                || (valid_product_component(publisher)
                    && path == normalize_path(&root.join(publisher).join(app)))
        })
    }

    fn registry_owned_key(key: &str) -> bool {
        let mut components = key.split('\\');
        let valid = components.next() == Some("Software")
            && components.next().is_some_and(valid_product_component)
            && components.next().is_some_and(valid_product_component)
            && components.next().is_none();
        if !valid {
            return false;
        }
        let mut path = String::new();
        for component in key.split('\\') {
            if !path.is_empty() {
                path.push('\\');
            }
            path.push_str(component);
            if !registry_key_is_regular(&path) {
                return false;
            }
        }
        true
    }

    fn registry_key_is_regular(key: &str) -> bool {
        let key = wide(OsStr::new(key));
        let mut handle = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                NATIVE_HKCU,
                PCWSTR(key.as_ptr()),
                REG_OPTION_OPEN_LINK.0,
                NATIVE_KEY_READ,
                &mut handle,
            )
        };
        if status != ERROR_SUCCESS {
            return false;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut size = 0;
        let status = unsafe {
            let result = RegQueryValueExW(
                handle,
                w!("SymbolicLinkValue"),
                None,
                Some(&mut kind),
                None,
                Some(&mut size),
            );
            let _ = RegCloseKey(handle);
            result
        };
        status == ERROR_FILE_NOT_FOUND || (status == ERROR_SUCCESS && kind != REG_LINK)
    }

    fn verify_registry_tree(root: &str) -> Result<()> {
        if !registry_owned_key(root) {
            bail!("Registry key is unavailable or protected");
        }
        let hive = RegKey::predef(HKEY_CURRENT_USER);
        let mut pending = vec![(root.to_owned(), 0)];
        let mut count = 0;
        while let Some((path, depth)) = pending.pop() {
            let key = hive.open_subkey(&path)?;
            for child in key.enum_keys() {
                count += 1;
                if count > 5_000 || depth > 16 {
                    bail!("Registry key exceeds the safe review limit");
                }
                let path = format!(r"{path}\{}", child?);
                if !registry_key_is_regular(&path) {
                    bail!("Registry key contains a protected link");
                }
                pending.push((path, depth + 1));
            }
        }
        Ok(())
    }

    pub fn cleanup(
        app: &AppIdentity,
        targets: &[LeftoverTarget],
    ) -> std::result::Result<CleanupReport, String> {
        cleanup_app(app, targets).map_err(|error| format!("{error:#}"))
    }

    fn cleanup_app(app: &AppIdentity, targets: &[LeftoverTarget]) -> Result<CleanupReport> {
        let roots = scoop_roots();
        let inventory = enumerate(&roots);
        if !owner_absent(app, &inventory) {
            bail!("The app is installed or its removal could not be verified. Refresh Apps and review the current results.");
        }
        let owners = InstalledOwners::new(&inventory, &roots);
        let candidates: HashSet<_> = candidates(app, &roots, &owners)
            .into_iter()
            .map(|item| item.target)
            .collect();
        let mut report = CleanupReport::default();
        for target in cleanup_plan(targets, &candidates, &mut report.skipped) {
            match target {
                LeftoverTarget::Folder(path) => match recycle_folder(path) {
                    Ok(()) => report.recycled += 1,
                    Err(error) => report
                        .skipped
                        .push(format!("{} · {error:#}", path.display())),
                },
                LeftoverTarget::UserRegistry(key) => {
                    if let Err(error) = backup_and_remove_key(key, &mut report) {
                        report
                            .skipped
                            .push(format!("{} · {error:#}", target.location()));
                    }
                }
            }
        }
        Ok(report)
    }

    fn cleanup_plan<'a>(
        targets: &'a [LeftoverTarget],
        candidates: &HashSet<LeftoverTarget>,
        skipped: &mut Vec<String>,
    ) -> Vec<&'a LeftoverTarget> {
        let selected: HashSet<_> = targets.iter().collect();
        let mut handled = HashSet::new();
        let mut ready = Vec::new();
        for target in targets.iter().filter(|target| handled.insert(*target)) {
            if !candidates.contains(target) {
                skipped.push(format!(
                    "{} · no longer matches the current scan",
                    target.location()
                ));
            } else if candidates
                .iter()
                .any(|child| target.contains(child) && !selected.contains(child))
            {
                skipped.push(format!(
                    "{} · contains a leftover that was not selected",
                    target.location()
                ));
            } else {
                ready.push(target);
            }
        }
        ready
            .iter()
            .copied()
            .filter(|target| !ready.iter().any(|parent| parent.contains(target)))
            .collect()
    }

    fn recycle_folder(path: &Path) -> Result<()> {
        verify_folder_tree(path)?;
        crate::cleaner::move_to_recycle_bin(path)?;
        if path.try_exists()? {
            bail!("Windows did not move the item to the Recycle Bin");
        }
        Ok(())
    }

    fn backup_and_remove_key(key: &str, report: &mut CleanupReport) -> Result<()> {
        verify_registry_tree(key)?;
        let reg = system_directory()?.join("reg.exe");
        let folder = if let Some(folder) = &report.backup_folder {
            folder.clone()
        } else {
            state_directory()?.join("AppBackups").join(unique_name())
        };
        ensure_directory(&folder)?;
        let backup = folder.join(format!("{}.reg", unique_name()));
        let registry_path = format!(r"HKCU\{key}");
        let exported = (|| {
            let result = hidden_command(&reg)
                .arg("export")
                .arg(&registry_path)
                .arg(&backup)
                .output()?;
            if !result.status.success() {
                bail!("{}", command_error(&result.stderr));
            }
            if fs::metadata(&backup)?.len() < 32 {
                bail!("Windows wrote an incomplete backup");
            }
            Ok(())
        })();
        if let Err(error) = exported {
            let _ = fs::remove_file(&backup);
            if report.backup_folder.is_none() {
                let _ = fs::remove_dir(&folder);
            }
            return Err(error).context("Registry backup failed");
        }
        report.backup_folder = Some(folder);
        verify_registry_tree(key)?;
        let delete = hidden_command(&reg)
            .arg("delete")
            .arg(registry_path)
            .arg("/f")
            .output()?;
        if !delete.status.success() {
            bail!("Windows could not remove the registry key");
        }
        report.registry_removed += 1;
        Ok(())
    }

    struct Apartment;

    impl Apartment {
        fn new() -> Result<Self> {
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
            Ok(Self)
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn state_directory() -> Result<PathBuf> {
        known_path("LOCALAPPDATA")
            .map(|base| base.join("LuminaPro"))
            .context("Local app data is unavailable")
    }

    const MAX_HISTORY_BYTES: u64 = 8 * 1024 * 1024;

    fn load_history() -> Result<Vec<AppIdentity>> {
        let path = state_directory()?.join("apps-inventory.json");
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        if !path.parent().is_some_and(safe_folder) || protected(&fs::symlink_metadata(&path)?) {
            bail!("App history is in a protected location");
        }
        read_json(&path, MAX_HISTORY_BYTES)
    }

    fn save_history(records: &[AppIdentity]) -> Result<()> {
        let dir = state_directory()?;
        ensure_directory(&dir)?;
        let temporary = dir.join(format!("apps-{}.tmp", unique_name()));
        let result = (|| {
            let json = serde_json::to_vec(records)?;
            if json.len() as u64 > MAX_HISTORY_BYTES {
                bail!("App history exceeds the supported size");
            }
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&json)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, dir.join("apps-inventory.json"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    fn read_json<T: serde::de::DeserializeOwned>(path: &Path, max: u64) -> Result<T> {
        let mut bytes = Vec::new();
        File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max {
            bail!("File exceeds the supported size");
        }
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        Ok(serde_json::from_slice(bytes)?)
    }

    fn unique_name() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{}-{now}", std::process::id())
    }

    fn ensure_directory(path: &Path) -> Result<()> {
        if !local_path(path) {
            bail!("Unsafe output location");
        }
        for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            if ancestor.parent().is_none() {
                continue;
            }
            match fs::symlink_metadata(ancestor) {
                Ok(meta) if meta.is_dir() && !protected(&meta) => {}
                Ok(_) => bail!("Protected output location"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(ancestor)?,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn verify_folder_tree(path: &Path) -> Result<()> {
        if !safe_folder(path) {
            bail!("Folder or an ancestor is unavailable or protected");
        }
        let mut stack = vec![(path.to_path_buf(), 0)];
        let mut entries = 0;
        while let Some((dir, depth)) = stack.pop() {
            for child in fs::read_dir(dir)? {
                let child = child?;
                entries += 1;
                if entries > 50_000 || depth > 32 {
                    bail!("Folder exceeds the safe review limit");
                }
                let meta = fs::symlink_metadata(child.path())?;
                if protected(&meta) {
                    bail!("Folder contains a protected path or link");
                }
                if meta.is_dir() {
                    stack.push((child.path(), depth + 1));
                }
            }
        }
        Ok(())
    }

    fn safe_folder(path: &Path) -> bool {
        local_path(path)
            && path
                .ancestors()
                .take_while(|path| path.parent().is_some())
                .all(|path| {
                    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !protected(&meta))
                })
    }

    fn protected(meta: &fs::Metadata) -> bool {
        meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_SYSTEM).0 != 0
    }

    fn local_path(path: &Path) -> bool {
        let mut parts = path.components();
        if !matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
            || parts.next() != Some(Component::RootDir)
        {
            return false;
        }
        parts.all(|component| matches!(component, Component::Normal(value) if value.to_str().is_some_and(valid_component)))
    }

    fn valid_component(value: &str) -> bool {
        !value.is_empty()
            && !value.ends_with(['.', ' '])
            && !value.chars().any(|ch| {
                ch.is_control()
                    || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            })
    }

    fn valid_product_component(name: &str) -> bool {
        if name.len() < 3 || !valid_component(name) {
            return false;
        }
        !matches!(
            name.to_ascii_lowercase().as_str(),
            "microsoft"
                | "windows"
                | "windowsapps"
                | "modifiablewindowsapps"
                | "common files"
                | "program files"
                | "program files (x86)"
                | "users"
                | "programdata"
                | "desktop"
                | "downloads"
                | "documents"
                | "appdata"
                | "applications"
                | "packages"
                | "temp"
                | "cache"
                | "config"
                | "data"
                | "logs"
                | "local"
                | "roaming"
                | "settings"
                | "shared"
                | "microsoft corporation"
                | "system"
                | "scoop"
                | "lumina"
                | "luminapro"
                | "programs"
        )
    }

    fn valid_scoop_name(name: &str) -> bool {
        name.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            && !name.ends_with('.')
    }

    fn valid_package_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 256
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            && !name.starts_with(['.', '-'])
            && !name.ends_with('.')
    }

    fn valid_product_guid(value: &str) -> bool {
        let Some(value) = value
            .strip_prefix('{')
            .and_then(|text| text.strip_suffix('}'))
        else {
            return false;
        };
        value.len() == 36
            && value.bytes().enumerate().all(|(i, byte)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
    }

    fn path_from_registry(raw: &str) -> Option<PathBuf> {
        let path = PathBuf::from(expand_env(raw).trim().trim_matches('"'));
        local_path(&path).then_some(path)
    }

    fn registry_string(registry: &RegKey, value: &str) -> String {
        registry
            .get_value::<String, _>(value)
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn expand_env(raw: &str) -> String {
        let mut parts = raw.split('%');
        let mut result = parts.next().unwrap_or_default().to_owned();
        while let Some(variable) = parts.next() {
            if let Some(rest) = parts.next() {
                if let Ok(value) = env::var(variable) {
                    result.push_str(&value);
                } else {
                    result.push('%');
                    result.push_str(variable);
                    result.push('%');
                }
                result.push_str(rest);
            } else {
                result.push('%');
                result.push_str(variable);
            }
        }
        result
    }

    fn env_path(variable: &str) -> Option<PathBuf> {
        env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| local_path(path))
    }

    fn known_path(variable: &str) -> Option<PathBuf> {
        static KNOWN_PATHS: OnceLock<HashMap<&'static str, PathBuf>> = OnceLock::new();
        KNOWN_PATHS
            .get_or_init(|| {
                [
                    ("USERPROFILE", FOLDERID_Profile),
                    ("LOCALAPPDATA", FOLDERID_LocalAppData),
                    ("APPDATA", FOLDERID_RoamingAppData),
                    ("ProgramData", FOLDERID_ProgramData),
                    ("ProgramFiles", FOLDERID_ProgramFiles),
                    ("ProgramFiles(x86)", FOLDERID_ProgramFilesX86),
                    ("ProgramW6432", FOLDERID_ProgramFilesX64),
                ]
                .into_iter()
                .filter_map(|(name, id)| {
                    let pointer =
                        unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, HANDLE::default()) }
                            .ok()?;
                    // The Shell owns the returned buffer until CoTaskMemFree.
                    let path = unsafe { PathBuf::from(OsString::from_wide(pointer.as_wide())) };
                    unsafe { CoTaskMemFree(Some(pointer.0.cast())) };
                    local_path(&path).then_some((name, path))
                })
                .collect()
            })
            .get(variable)
            .cloned()
    }

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn system_directory() -> Result<PathBuf> {
        let mut buffer = vec![0; 32_768];
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
        if length == 0 || length >= buffer.len() {
            bail!("Windows system directory is unavailable");
        }
        Ok(PathBuf::from(OsString::from_wide(&buffer[..length])))
    }

    fn powershell() -> Result<PathBuf> {
        Ok(system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
    }

    fn hidden_command(exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null());
        command
    }

    fn command_error(stderr: &[u8]) -> String {
        let message = String::from_utf8_lossy(stderr);
        if message.trim().is_empty() {
            "The Windows command did not complete successfully.".into()
        } else {
            message.trim().chars().take(600).collect()
        }
    }

    fn directory(path: &Path) -> Result<Option<fs::ReadDir>> {
        match fs::read_dir(path) {
            Ok(entries) => Ok(Some(entries)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(anyhow!("{error}").context(format!("Cannot read {}", path.display())))
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scoop_fixture() -> (PathBuf, ScoopRoots, AppIdentity) {
            let root = env::temp_dir().join(format!("lumina-apps-{}", unique_name()));
            fs::create_dir(&root).unwrap();
            (
                root.clone(),
                ScoopRoots {
                    user: Some(root),
                    global: None,
                },
                AppIdentity {
                    source: AppSource::ScoopUser,
                    key: "example-scoop-app".into(),
                    name: "example-scoop-app".into(),
                    publisher: String::new(),
                    install_dir: None,
                },
            )
        }

        #[test]
        fn removed_app_stays_tracked_when_its_data_appears_later() {
            let (root, roots, app) = scoop_fixture();
            let mut inventory = Inventory::default();
            inventory.complete.insert(AppSource::ScoopUser);
            let (tracked, removed) = review_history(&inventory, &roots, vec![app.clone()]);
            assert_eq!(tracked, vec![app.clone()]);
            assert!(removed.is_empty());

            let data = root.join("persist").join(&app.key);
            fs::create_dir_all(&data).unwrap();
            let (_, removed) = review_history(&inventory, &roots, tracked);
            assert_eq!(removed.len(), 1);
            assert_eq!(
                removed[0].leftovers[0].target,
                LeftoverTarget::Folder(data.clone())
            );
            fs::remove_dir(data).unwrap();
            fs::remove_dir(root.join("persist")).unwrap();
            fs::remove_dir(root).unwrap();
        }

        #[test]
        fn partial_scoop_metadata_protects_persistence_without_listing_a_broken_app() {
            let (root, roots, app) = scoop_fixture();
            let version = root.join("apps").join(&app.key).join("1.0");
            let data = root.join("persist").join(&app.key);
            fs::create_dir_all(&version).unwrap();
            fs::create_dir_all(&data).unwrap();
            let manifest = version.join("manifest.json");
            fs::write(&manifest, "{}").unwrap();

            let inventory = Inventory {
                entries: scoop_apps(Some(&root), Some(&root), false).unwrap(),
                complete: HashSet::from([AppSource::ScoopUser]),
                ..Default::default()
            };
            assert_eq!(inventory.entries.len(), 1);
            assert!(!inventory.entries[0].visible);
            assert!(!owner_absent(&app, &inventory));
            assert!(scoop_orphan_records(&roots, &inventory).is_empty());

            let install = version.join("install.json");
            fs::write(&install, "{}").unwrap();
            let entries = scoop_apps(Some(&root), Some(&root), false).unwrap();
            assert!(entries[0].visible);
            assert_eq!(
                entries[0].app.size_folder,
                Some(fs::canonicalize(&version).unwrap())
            );
            fs::remove_file(install).unwrap();
            fs::remove_file(manifest).unwrap();
            for folder in [
                version,
                root.join("apps").join(&app.key),
                root.join("apps"),
                data,
                root.join("persist"),
                root,
            ] {
                fs::remove_dir(folder).unwrap();
            }
        }

        #[test]
        fn installed_owner_claims_publisher_folder_even_without_an_install_location() {
            let roots = ScoopRoots {
                user: None,
                global: None,
            };
            let app = AppIdentity {
                source: AppSource::Desktop64,
                name: "Example Editor (x64)".into(),
                key: "example-key".into(),
                publisher: "Example Vendor, Inc.".into(),
                install_dir: None,
            };
            let roaming = known_path("APPDATA").expect("Windows roaming data is available");
            let inventory = Inventory {
                entries: vec![Entry::new(app, String::new(), None, None, None, None)],
                ..Default::default()
            };
            let owners = InstalledOwners::new(&inventory, &roots);
            assert!(owners.claims_folder(&roaming.join("Example Vendor")));
            assert!(owners.claims_folder(&roaming.join(r"Example Vendor\Example Editor\Profiles")));
            assert!(!owners.claims_folder(&roaming.join("Different Vendor")));
            assert!(owners
                .registry
                .contains(r"software\example vendor\example editor"));
        }

        #[test]
        fn cleanup_plan_protects_unselected_children_and_merges_selected_folders() {
            let parent = LeftoverTarget::Folder(r"C:\Example\Editor".into());
            let child = LeftoverTarget::Folder(r"c:\example\editor\Models".into());
            let sibling = LeftoverTarget::Folder(r"C:\Example\EditorPlus".into());
            let stale = LeftoverTarget::Folder(r"C:\Example\FormerPath".into());
            let candidates = HashSet::from([parent.clone(), child.clone(), sibling.clone()]);
            let mut skipped = Vec::new();
            let targets = [parent.clone(), sibling.clone(), stale];
            assert_eq!(
                cleanup_plan(&targets, &candidates, &mut skipped),
                vec![&sibling]
            );
            assert_eq!(skipped.len(), 2);
            assert!(skipped[1].contains("FormerPath"));

            let targets = [child.clone(), parent.clone(), parent.clone()];
            skipped.clear();
            assert_eq!(
                cleanup_plan(&targets, &candidates, &mut skipped),
                vec![&parent]
            );
            assert!(skipped.is_empty());
            assert_eq!(
                cleanup_plan(std::slice::from_ref(&child), &candidates, &mut skipped),
                vec![&child]
            );
        }

        #[test]
        fn registered_icon_preserves_commas_and_signed_resource_indices() {
            assert_eq!(
                registered_icon(r#""C:\Program Files\Example, Inc\app.dll", -17"#),
                Some(IconSource::File(
                    r"C:\Program Files\Example, Inc\app.dll".into(),
                    -17
                ))
            );
            assert!(registered_icon(r"\\server\share\app.ico").is_none());
        }

        #[test]
        fn rejects_shared_folders_and_ambiguous_package_names() {
            for name in [
                "WindowsApps",
                "Documents",
                "Common Files",
                "..",
                "App:stream",
            ] {
                assert!(!valid_product_component(name));
            }
            assert!(valid_product_component("Example Studio"));
            assert!(!valid_scoop_name("--global"));
            assert!(!valid_package_name("Example|Remove"));
            assert!(valid_product_guid("{12345678-1234-1234-1234-123456789abc}"));
        }

        #[test]
        #[ignore = "reads the host's installed application inventory"]
        fn enumerate_installed_apps_on_windows() {
            let inventory = enumerate(&scoop_roots());
            assert!(!inventory.entries.is_empty(), "{:?}", inventory.notices);
            let apps: Vec<_> = inventory
                .entries
                .iter()
                .filter(|entry| entry.visible)
                .map(|entry| &entry.app)
                .collect();
            eprintln!(
                "{} versions, {} installer sizes, {} folder candidates",
                apps.iter().filter(|app| !app.version.is_empty()).count(),
                apps.iter()
                    .filter(|app| matches!(app.size, AppSize::Reported(_)))
                    .count(),
                apps.iter()
                    .filter(|app| matches!(app.size, AppSize::Pending))
                    .count()
            );
            eprintln!(
                "Read {} visible app entries from {} complete sources",
                apps.len(),
                inventory.complete.len()
            );
        }
    }
}
