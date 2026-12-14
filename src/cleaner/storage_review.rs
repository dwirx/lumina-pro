use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::types::{CleanerError, FileSearchItem, ScanProgress};

pub const RESULT_LIMIT: usize = 200;
const DAY: u64 = 86_400;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    LargeFiles,
    Installers,
    Logs,
}

impl Filter {
    pub const ALL: [Self; 3] = [Self::LargeFiles, Self::Installers, Self::Logs];

    pub fn label(self) -> &'static str {
        match self {
            Self::LargeFiles => "Large files",
            Self::Installers => "Installers",
            Self::Logs => "Logs",
        }
    }

    fn matches(self, name: &str) -> bool {
        let extension = Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match self {
            Self::LargeFiles => true,
            Self::Installers => matches!(
                extension.as_str(),
                "exe" | "msi" | "msp" | "msix" | "appx" | "msixbundle" | "appxbundle"
            ),
            Self::Logs => {
                let name = name.to_ascii_lowercase();
                extension == "log"
                    || name.ends_with(".log.gz")
                    || name.ends_with(".log.zip")
                    || name.rsplit_once(".log.").is_some_and(|(_, counter)| {
                        !counter.is_empty() && counter.bytes().all(|digit| digit.is_ascii_digit())
                    })
            }
        }
    }
}

#[derive(Clone)]
pub struct Scope {
    pub root: PathBuf,
    pub filter: Filter,
    pub min_mb: u64,
    pub days: u64,
}

pub struct Review {
    pub scope: Scope,
    pub files: Vec<Candidate>,
    pub scanned: u64,
    pub bytes: u64,
    pub truncated: bool,
}

pub struct Candidate {
    pub item: FileSearchItem,
    modified: Option<SystemTime>,
}

impl Candidate {
    pub fn selectable(&self) -> bool {
        self.modified.is_some()
    }
}

pub struct ReviewCleanup {
    pub recycled: Vec<PathBuf>,
    pub skipped: Vec<(PathBuf, String)>,
    pub bytes: u64,
}

pub fn scan(
    scope: Scope,
    progress: Arc<Mutex<ScanProgress>>,
    cancel: Arc<AtomicBool>,
) -> Result<Review, CleanerError> {
    if !matches!(drive_type(&scope.root), 2 | 3) || !super::is_plain_path(&scope.root) {
        return Err(CleanerError::InvalidPath(
            "Choose an accessible local folder without redirection".into(),
        ));
    }
    let cutoff = unix_date(SystemTime::now()).saturating_sub(scope.days.saturating_mul(DAY));
    let min_bytes = scope.min_mb.saturating_mul(1024 * 1024);
    let tree = super::scan_disk_tree(&scope.root, progress, Arc::clone(&cancel))?;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }
    let scanned = tree.total_files();
    let bytes = tree.total_bytes();
    let matched = tree.filter_top_files("", None, RESULT_LIMIT + 1, min_bytes, |name, modified| {
        modified != 0 && modified <= cutoff && scope.filter.matches(name)
    });
    drop(tree);
    let truncated = matched.len() > RESULT_LIMIT;
    let sources = locations();
    let mut files = Vec::new();
    for item in matched.into_iter().take(RESULT_LIMIT) {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }
        let modified = if eligible_path(&item.path, &sources) {
            current_modified(&item.path, item.size_bytes)
                .filter(|time| (1..=cutoff).contains(&unix_date(*time)))
                .filter(|time| unix_date(*time) == item.modified_unix)
        } else {
            None
        };
        files.push(Candidate { item, modified });
    }
    Ok(Review {
        scope,
        files,
        scanned,
        bytes,
        truncated,
    })
}

pub fn recycle(files: Vec<(PathBuf, u64, SystemTime)>) -> ReviewCleanup {
    let sources = locations();
    let mut report = ReviewCleanup {
        recycled: Vec::new(),
        skipped: Vec::new(),
        bytes: 0,
    };
    for (path, bytes, modified) in files {
        if !eligible_path(&path, &sources) || current_modified(&path, bytes) != Some(modified) {
            report.skipped.push((
                path,
                "File changed, is protected or is no longer accessible.".into(),
            ));
            continue;
        }
        for (path, outcome) in super::recycle_analyze_items(vec![path]) {
            match outcome {
                Ok(()) => {
                    report.recycled.push(path);
                    report.bytes = report.bytes.saturating_add(bytes);
                }
                Err(error) => report.skipped.push((path, error.to_string())),
            }
        }
    }
    report
}

pub fn removal_target(candidate: &Candidate) -> Option<(PathBuf, u64, SystemTime)> {
    candidate
        .modified
        .map(|time| (candidate.item.path.clone(), candidate.item.size_bytes, time))
}

pub fn unix_date(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn current_modified(path: &Path, bytes: u64) -> Option<SystemTime> {
    if !super::is_plain_path(path) {
        return None;
    }
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if super::is_reparse(&metadata) || !metadata.is_file() || metadata.len() != bytes {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Hidden, system, offline and encrypted files may be managed by Windows or other software.
        if metadata.file_attributes() & (0x2 | 0x4 | 0x1000 | 0x4000) != 0 {
            return None;
        }
    }
    metadata.modified().ok()
}

fn eligible_path(path: &Path, sources: &[Location]) -> bool {
    if !on_fixed_drive(path)
        || !super::is_analyze_recyclable(path)
        || super::file_context(path).is_some()
    {
        return false;
    }
    // Check registered locations first so review respects configured model roots on any volume.
    let normalized = normalize(path);
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    for source in sources {
        if within(&normalized, &normalize(&source.path)) {
            return matches!(
                (source.name, extension.as_str()),
                ("PyTorch", "pth" | "pt") | ("Whisper", "pt")
            );
        }
    }
    !path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        name.starts_with('.')
            || name.eq_ignore_ascii_case("appdata")
            || name.eq_ignore_ascii_case("WindowsApps")
    }) && !matches!(extension.as_str(), "sys" | "dll" | "vhd" | "vhdx" | "avhdx")
}

#[derive(Clone)]
pub struct Location {
    pub name: &'static str,
    pub path: PathBuf,
    pub note: &'static str,
    pub help: Option<&'static str>,
    pub kind: LocationKind,
}

#[derive(Clone, Copy)]
pub enum LocationKind {
    Model,
    Backup,
    Managed,
}

use std::sync::{OnceLock, RwLock};
static PROTECTED: OnceLock<RwLock<Vec<String>>> = OnceLock::new();

pub fn locations() -> Vec<Location> {
    let candidates = location_candidates();
    let roots = protected_locations(&candidates);
    *PROTECTED
        .get_or_init(|| RwLock::new(Vec::new()))
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = roots;
    candidates
        .into_iter()
        .filter(|entry| {
            on_fixed_drive(&entry.path) && super::is_plain_path(&entry.path) && entry.path.is_dir()
        })
        .collect()
}

pub(super) fn protects_from_analyze(path: &Path) -> bool {
    let normalized = normalize(path);
    PROTECTED
        .get_or_init(|| RwLock::new(protected_locations(&location_candidates())))
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|root| within(&normalized, root) || within(root, &normalized))
}

fn protected_locations(candidates: &[Location]) -> Vec<String> {
    let mut roots: Vec<_> = candidates
        .iter()
        .filter(|entry| entry.help.is_some())
        .map(|entry| normalize(&entry.path))
        .collect();
    if let Some(appdata) = local_env("LOCALAPPDATA") {
        roots.push(normalize(&appdata.join("LuminaPro")));
    }
    roots
}

pub(super) fn normalize(path: &Path) -> String {
    let value = path.to_string_lossy().replace('/', "\\");
    value
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_lowercase()
}

pub(super) fn within(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('\\'))
}

fn location_candidates() -> Vec<Location> {
    use LocationKind::{Backup, Managed, Model};
    let home = local_env("USERPROFILE");
    let roaming = local_env("APPDATA");
    let local = local_env("LOCALAPPDATA");
    let caches = [
        local_env("XDG_CACHE_HOME"),
        home.as_ref().map(|root| root.join(".cache")),
    ];
    let hf_home = local_env("HF_HOME");
    let mut found = Vec::new();
    let mut add = |name, roots: Vec<Option<PathBuf>>, note, help, kind| {
        for path in roots
            .into_iter()
            .flatten()
            .filter(|path| path.parent().is_some() && super::is_local_absolute(path))
        {
            found.push(Location {
                name,
                path,
                note,
                help,
                kind,
            });
        }
    };
    let hub_homes = hf_home.iter().cloned().chain(
        caches
            .iter()
            .flatten()
            .map(|cache| cache.join("huggingface")),
    );
    let mut hub = vec![
        local_env("HF_HUB_CACHE"),
        local_env("HUGGINGFACE_HUB_CACHE"),
    ];
    hub.extend(hub_homes.clone().map(|root| Some(root.join("hub"))));
    let mut xet = vec![local_env("HF_XET_CACHE")];
    xet.extend(hub_homes.map(|root| Some(root.join("xet"))));
    add(
        "Hugging Face",
        hub,
        "Use Hugging Face cache management to remove model revisions and their shared blobs.",
        Some("https://huggingface.co/docs/huggingface_hub/en/guides/manage-cache"),
        Model,
    );
    add(
        "Hugging Face Xet",
        xet,
        "Review this shared cache and its upload staging data using the Hugging Face guide.",
        Some("https://huggingface.co/docs/huggingface_hub/en/guides/manage-cache#chunk-based-caching-xet"),
        Model,
    );
    add(
        "Ollama",
        vec![
            local_env("OLLAMA_MODELS"),
            home.as_ref().map(|root| root.join(r".ollama\models")),
        ],
        "Use Ollama to remove the model by name. Its layers may be shared with other models.",
        Some("https://docs.ollama.com/cli"),
        Model,
    );
    add(
        "LM Studio",
        vec![
            home.as_ref().and_then(|home| {
                configured_folder(&home.join(r".lmstudio\settings.json"), "downloadsFolder")
            }),
            home.as_ref().map(|home| home.join(r".lmstudio\models")),
            home.as_ref()
                .map(|home| home.join(r".cache\lm-studio\models")),
        ],
        "Open My Models in LM Studio to review this model library.",
        Some("https://lmstudio.ai/docs/app/basics/download-model"),
        Model,
    );
    let jan_data = roaming.as_ref().map(|root| root.join(r"Jan\data"));
    let jan_custom = roaming
        .as_ref()
        .and_then(|root| configured_folder(&root.join(r"Jan\settings.json"), "data_folder"));
    add(
        "Jan",
        jan_data
            .iter()
            .chain(&jan_custom)
            .flat_map(|root| {
                [
                    Some(root.join("models")),
                    Some(root.join(r"llamacpp\models")),
                ]
            })
            .collect(),
        "Open Jan to manage the models in this data folder.",
        Some("https://github.com/janhq/jan/blob/main/docs/src/pages/docs/desktop/data-folder.mdx"),
        Model,
    );
    add(
        "GPT4All",
        vec![local.as_ref().map(|root| root.join(r"nomic.ai\GPT4All"))],
        "Manage downloads in GPT4All. This location can also contain application data.",
        Some("https://docs.gpt4all.io/gpt4all_desktop/settings.html"),
        Model,
    );
    add(
        "PyTorch",
        local_env("TORCH_HOME")
            .into_iter()
            .chain(caches.iter().flatten().map(|cache| cache.join("torch")))
            .map(|root| Some(root.join(r"hub\checkpoints")))
            .collect(),
        "Review downloaded checkpoint files. PyTorch can download selected checkpoints again.",
        None,
        Model,
    );
    add(
        "Whisper",
        caches
            .iter()
            .map(|cache| cache.as_ref().map(|root| root.join("whisper")))
            .collect(),
        "Review downloaded model files. Whisper can download selected models again.",
        None,
        Model,
    );
    add(
        "iPhone / iPad backups",
        vec![
            home.as_ref()
                .map(|root| root.join(r"Apple\MobileSync\Backup")),
            roaming
                .as_ref()
                .map(|root| root.join(r"Apple Computer\MobileSync\Backup")),
        ],
        "Use Manage Backups in Apple Devices or iTunes to delete a whole backup.",
        Some("https://support.apple.com/en-gb/108809"),
        Backup,
    );
    let documents = {
        #[cfg(windows)]
        {
            use windows::Win32::UI::Shell::FOLDERID_Documents;
            windows_folder(&FOLDERID_Documents)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
    .or_else(|| home.as_ref().map(|root| root.join("Documents")));
    add(
        "Samsung Smart Switch backups",
        vec![
            documents
                .as_ref()
                .map(|root| root.join(r"Samsung\SmartSwitch")),
            roaming
                .as_ref()
                .map(|root| root.join(r"Samsung\SmartSwitchPCtoPC")),
        ],
        "Identify complete backups before removing old copies using the Samsung instructions.",
        Some("https://www.samsung.com/us/support/answer/ANS10002780/"),
        Backup,
    );
    for (name, roots, note, help) in [
        ("Docker Desktop", vec![local.as_ref().map(|root| root.join(r"Docker\wsl"))],
            "Docker manages images, build cache, and volumes inside its virtual disk.",
            "https://docs.docker.com/desktop/settings-and-maintenance/settings/"),
        ("Hyper-V", vec![local_env("PUBLIC").map(|root| root.join(r"Documents\Hyper-V\Virtual Hard Disks")),
            local_env("ProgramData").map(|root| root.join(r"Microsoft\Windows\Hyper-V"))],
            "Use Hyper-V Manager to inspect virtual machines and checkpoints.",
            "https://learn.microsoft.com/en-us/windows-server/virtualization/hyper-v/"),
        ("VMware virtual machines", vec![documents.as_ref().map(|root| root.join("Virtual Machines"))],
            "Use VMware Workstation to manage the virtual machines and snapshots in this folder.",
            "https://techdocs.broadcom.com/us/en/vmware-cis/desktop-hypervisors/workstation-pro.html"),
        ("Android SDK", vec![local_env("ANDROID_HOME"), local_env("ANDROID_SDK_ROOT"), local.as_ref().map(|root| root.join(r"Android\Sdk"))],
            "Use Android Studio SDK Manager to remove SDK packages you no longer use.",
            "https://developer.android.com/tools/variables"),
        ("Android emulators", vec![local_env("ANDROID_AVD_HOME"), home.as_ref().map(|root| root.join(r".android\avd"))],
            "Use Android Studio Device Manager to manage virtual devices.",
            "https://developer.android.com/tools/variables"),
        ("Codex CLI data", vec![local_env("CODEX_HOME"), home.as_ref().map(|root| root.join(".codex"))],
            "This location may contain preferences, sessions, and local state.",
            "https://developers.openai.com/codex/config-advanced"),
        ("Claude Code data", vec![local_env("CLAUDE_CONFIG_DIR"), home.as_ref().map(|root| root.join(".claude"))],
            "This location may contain settings, project data, and conversation history.",
            "https://code.claude.com/docs/en/settings"),
        ("Gemini CLI data", vec![local_env("GEMINI_CLI_HOME").map(|root| root.join(".gemini")), home.as_ref().map(|root| root.join(".gemini"))],
            "This location may contain settings, conversations, and checkpoints.",
            "https://geminicli.com/docs/reference/configuration/"),
    ] {
        add(name, roots, note, Some(help), Managed);
    }
    add(
        "WSL distributions",
        wsl_roots(),
        "Use WSL tools to manage distributions and their virtual disks.",
        Some("https://learn.microsoft.com/en-us/windows/wsl/disk-space"),
        Managed,
    );
    found
}

#[cfg(windows)]
fn configured_folder(json: &Path, field: &str) -> Option<PathBuf> {
    use std::io::Read;
    if !on_fixed_drive(json) || !super::is_plain_path(json) {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(json)
        .ok()?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > 1024 * 1024 {
        return None;
    }
    let config: serde_json::Value =
        serde_json::from_slice(data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data)).ok()?;
    let path = PathBuf::from(config.get(field)?.as_str()?);
    (super::is_local_absolute(&path) && path.parent().is_some()).then_some(path)
}

#[cfg(not(windows))]
fn configured_folder(_: &Path, _: &str) -> Option<PathBuf> {
    None
}

/// Normalizes a WSL `BasePath` registry value, stripping any `\\?\` extended-length prefix
/// commonly written by Windows Lxss before checking fixed-drive/reparse rules or displaying it.
fn normalize_wsl_base_path(raw: &str) -> PathBuf {
    super::scanner::normalize_display_path(&PathBuf::from(raw.trim()))
}

#[cfg(windows)]
pub(super) fn wsl_distro_roots() -> Vec<PathBuf> {
    let Ok(distros) = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Lxss")
    else {
        return Vec::new();
    };
    distros
        .enum_keys()
        .filter_map(Result::ok)
        .take(128)
        .filter_map(|key| distros.open_subkey(key).ok())
        .filter_map(|key| {
            key.get_value::<String, _>("BasePath")
                .ok()
                .map(|raw| normalize_wsl_base_path(&raw))
        })
        .filter(|path| {
            on_fixed_drive(path) && super::is_plain_path(path) && path.join("ext4.vhdx").is_file()
        })
        .collect()
}

#[cfg(not(windows))]
pub(super) fn wsl_distro_roots() -> Vec<PathBuf> {
    Vec::new()
}

fn wsl_roots() -> Vec<Option<PathBuf>> {
    wsl_distro_roots().into_iter().map(Some).collect()
}

pub fn downloads() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::FOLDERID_Downloads;
        if let Some(path) = windows_folder(&FOLDERID_Downloads) {
            return Some(path);
        }
    }
    local_env("USERPROFILE").map(|root| root.join("Downloads"))
}

pub(super) fn local_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| super::is_local_absolute(path))
}

pub(super) fn on_fixed_drive(path: &Path) -> bool {
    drive_type(path) == 3
}

fn drive_type(path: &Path) -> u32 {
    if !super::is_local_absolute(path) {
        return 0;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;

        let letter = match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(ch) | Prefix::VerbatimDisk(ch) => ch.to_ascii_uppercase(),
                _ => return 0,
            },
            _ => return 0,
        };
        let wide = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: `wide` is a NUL-terminated UTF-16 drive root string (`X:\`).
        unsafe { GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr())) }
    }
    #[cfg(not(windows))]
    3
}

#[cfg(windows)]
fn windows_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    // SAFETY: `id` is a valid KNOWNFOLDERID GUID and the returned COM task memory string is freed with `CoTaskMemFree`.
    unsafe {
        let wide = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(wide.as_wide()));
        CoTaskMemFree(Some(wide.0.cast()));
        Some(path)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn review_filters_size_age_and_extension_together() {
        let stamp = SystemTime::now();
        let root = std::env::temp_dir().join(format!(
            "lumina-disk-review-{}-{}",
            std::process::id(),
            stamp.duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let old = stamp - std::time::Duration::from_secs(100 * DAY);
        for (name, time, bytes) in [
            ("old.MSI", old, 2 * 1024 * 1024),
            ("recent.exe", stamp, 2 * 1024 * 1024),
            ("tiny.exe", old, 2),
            ("old.log", old, 2 * 1024 * 1024),
        ] {
            let file = std::fs::File::create(root.join(name)).unwrap();
            file.set_len(bytes).unwrap();
            file.set_modified(time).unwrap();
        }
        let review = scan(
            Scope {
                root: root.clone(),
                filter: Filter::Installers,
                min_mb: 1,
                days: 90,
            },
            Arc::new(Mutex::new(ScanProgress::default())),
            Arc::new(AtomicBool::new(false)),
        );
        std::fs::remove_dir_all(root).unwrap();
        let review = review.unwrap();
        assert_eq!(review.scanned, 4);
        assert_eq!(review.files.len(), 1);
        assert_eq!(review.files[0].item.name, "old.MSI");
    }

    #[test]
    fn normalize_wsl_base_path_strips_verbatim_prefix_and_trailing_slash() {
        assert_eq!(
            normalize_wsl_base_path(r"\\?\C:\Users\Alice\AppData\Local\WSL\Ubuntu\"),
            PathBuf::from(r"C:\Users\Alice\AppData\Local\WSL\Ubuntu")
        );
        assert_eq!(
            normalize_wsl_base_path(r"d:/WSL/Debian/"),
            PathBuf::from(r"D:\WSL\Debian")
        );
    }
}
