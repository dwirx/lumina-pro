use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use super::cache_catalog::{is_plain_dir, is_plain_path, is_reparse};
use super::scanner::{cmp_ascii_ignore_case, normalize_display_path, scan_path_stats_with_samples};
use super::{is_analyze_recyclable, move_to_recycle_bin};
use crate::types::{CleanerError, SkippedItemReason};

const MAX_DIRECTORIES: usize = 60_000;
const MAX_DEPTH: usize = 24;
const SECONDS_PER_DAY: u64 = 86_400;

/// Developer ecosystem / stack detected for a project and its generated artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProjectEcosystem {
    Rust,
    JavaScript,
    Python,
    JavaGradleMaven,
    DotNet,
    CppCMake,
    FlutterDart,
    Php,
    Swift,
    Go,
    GameEngine,
    Other,
}

impl ProjectEcosystem {
    pub const ALL: [Self; 12] = [
        Self::Rust,
        Self::JavaScript,
        Self::Python,
        Self::JavaGradleMaven,
        Self::DotNet,
        Self::CppCMake,
        Self::FlutterDart,
        Self::Php,
        Self::Swift,
        Self::Go,
        Self::GameEngine,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::JavaScript => "JS / TS",
            Self::Python => "Python",
            Self::JavaGradleMaven => "Java / JVM",
            Self::DotNet => ".NET",
            Self::CppCMake => "C / C++",
            Self::FlutterDart => "Flutter / Dart",
            Self::Php => "PHP",
            Self::Swift => "Swift",
            Self::Go => "Go",
            Self::GameEngine => "Unity / Godot",
            Self::Other => "Functional",
        }
    }

    pub fn short_badge(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::JavaScript => "JS/TS",
            Self::Python => "Python",
            Self::JavaGradleMaven => "JVM",
            Self::DotNet => ".NET",
            Self::CppCMake => "C/C++",
            Self::FlutterDart => "Flutter",
            Self::Php => "PHP",
            Self::Swift => "Swift",
            Self::Go => "Go",
            Self::GameEngine => "Game",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for ProjectEcosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Deletion mode for Project Purge operations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PurgeMode {
    /// Safe default: moves verified artifact directories to the Windows Recycle Bin.
    #[default]
    RecycleBin,
    /// Fast parallel handle-based deletion (bypasses Recycle Bin; reparse-point & TOCTOU safe).
    Permanent,
}

impl PurgeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::RecycleBin => "Recycle Bin",
            Self::Permanent => "Permanent Delete",
        }
    }
}

/// A single manifest-backed generated artifact folder discovered inside a workspace.
#[derive(Debug, Clone)]
pub struct ProjectArtifact {
    pub path: PathBuf,
    pub project_root: PathBuf,
    pub project_name: String,
    pub ecosystem: ProjectEcosystem,
    pub kind: &'static str,
    pub bytes: u64,
    pub files: u64,
    pub modified_unix: u64,
    pub stale_days: u64,
    pub git_verified: bool,
}

/// Aggregated view of all generated artifacts belonging to a single project root.
#[derive(Debug, Clone)]
pub struct ProjectGroup {
    pub name: String,
    pub root: PathBuf,
    pub ecosystem: ProjectEcosystem,
    pub total_bytes: u64,
    pub total_files: u64,
    pub last_modified_unix: u64,
    pub stale_days: u64,
    /// Indices into [`ProjectScan::artifacts`], sorted descending by artifact byte size.
    pub artifact_indices: Vec<usize>,
}

/// Complete scan output for a workspace root.
#[derive(Default, Debug, Clone)]
pub struct ProjectScan {
    pub root: PathBuf,
    pub artifacts: Vec<ProjectArtifact>,
    pub projects: Vec<ProjectGroup>,
    pub total_bytes: u64,
    pub total_files: u64,
    pub dirs_visited: usize,
    pub duration_ms: u64,
    pub limited: bool,
}

/// Live progress snapshot emitted during [`scan_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ProjectScanProgress {
    pub phase: &'static str,
    pub dirs_visited: usize,
    pub projects_found: usize,
    pub artifacts_found: usize,
    pub artifacts_measured: usize,
    pub bytes_found: u64,
    pub current_path: String,
    pub elapsed_ms: u64,
}

impl ProjectScanProgress {
    /// Returns `Some(0.0..=1.0)` during the measuring phase and `None` during indeterminate discovery.
    pub fn fraction(&self) -> Option<f32> {
        if self.phase == "Measuring artifacts" && self.artifacts_found > 0 {
            Some((self.artifacts_measured as f32 / self.artifacts_found as f32).clamp(0.0, 1.0))
        } else {
            None
        }
    }
}

/// Live progress snapshot emitted during [`purge_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ProjectPurgeProgress {
    pub completed: usize,
    pub total: usize,
    pub current_path: String,
    pub freed_bytes_so_far: u64,
    pub elapsed_ms: u64,
}

impl ProjectPurgeProgress {
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (self.completed as f32 / self.total as f32).clamp(0.0, 1.0)
    }
}

/// Detail for a single artifact or child item that could not be purged.
#[derive(Debug, Clone)]
pub struct PurgeSkippedItem {
    pub path: PathBuf,
    pub reason: SkippedItemReason,
    pub detail: String,
}

/// Detailed execution summary returned by [`purge_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ProjectPurgeResult {
    pub mode: PurgeMode,
    pub freed_bytes: u64,
    pub purged_paths: Vec<PathBuf>,
    pub deleted_files: u64,
    pub deleted_dirs: u64,
    pub skipped: Vec<PurgeSkippedItem>,
    pub duration_ms: u64,
    pub cancelled: bool,
}

#[derive(Clone, Copy)]
enum FolderMatch {
    Exact(&'static str),
    Prefix(&'static str),
}

impl FolderMatch {
    fn matches(self, name: &str) -> bool {
        match self {
            Self::Exact(expected) => name.eq_ignore_ascii_case(expected),
            Self::Prefix(prefix) => {
                name.len() > prefix.len()
                    && name[..prefix.len()].eq_ignore_ascii_case(prefix)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MarkerCheck {
    ExactFile(&'static str),
    Extension(&'static str),
    UnityProject,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExtraVerify {
    /// Always-generated folder (still checks zero git-tracked files if inside a git repo).
    None,
    /// Python virtual environment: must contain a plain `pyvenv.cfg` file inside it.
    PyVenvCfg,
    /// CMake build directory: must contain `CMakeCache.txt` inside it OR be git-ignored.
    CMakeCacheOrIgnore,
    /// Generic output folder (`dist`, `build`, `bin`, `out`): requires explicit git-ignore verification.
    GitIgnoredOnly,
}

#[derive(Clone, Copy)]
struct Rule {
    ecosystem: ProjectEcosystem,
    marker: MarkerCheck,
    folder: FolderMatch,
    kind: &'static str,
    verify: ExtraVerify,
}

const RULES: &[Rule] = &[
    // --- Rust ---
    Rule {
        ecosystem: ProjectEcosystem::Rust,
        marker: MarkerCheck::ExactFile("Cargo.toml"),
        folder: FolderMatch::Exact("target"),
        kind: "Cargo build",
        verify: ExtraVerify::None,
    },
    // --- JavaScript / TypeScript / Node ---
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("node_modules"),
        kind: "Node dependencies",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".next"),
        kind: "Next.js build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".nuxt"),
        kind: "Nuxt build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".svelte-kit"),
        kind: "SvelteKit build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".astro"),
        kind: "Astro cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".turbo"),
        kind: "Turborepo cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".vite"),
        kind: "Vite cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".parcel-cache"),
        kind: "Parcel cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".angular"),
        kind: "Angular cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact(".expo"),
        kind: "Expo cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("coverage"),
        kind: "JS test coverage",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("dist"),
        kind: "JavaScript build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("build"),
        kind: "JavaScript build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("out"),
        kind: "JavaScript export",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaScript,
        marker: MarkerCheck::ExactFile("package.json"),
        folder: FolderMatch::Exact("storybook-static"),
        kind: "Storybook build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    // --- Python ---
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact("venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("requirements.txt"),
        folder: FolderMatch::Exact(".venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("requirements.txt"),
        folder: FolderMatch::Exact("venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("setup.py"),
        folder: FolderMatch::Exact(".venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("setup.py"),
        folder: FolderMatch::Exact("venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("Pipfile"),
        folder: FolderMatch::Exact(".venv"),
        kind: "Python virtualenv",
        verify: ExtraVerify::PyVenvCfg,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".pytest_cache"),
        kind: "pytest cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".mypy_cache"),
        kind: "mypy cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".ruff_cache"),
        kind: "Ruff cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".tox"),
        kind: "tox environments",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".nox"),
        kind: "nox environments",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact(".hypothesis"),
        kind: "Hypothesis cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact("htmlcov"),
        kind: "Python coverage",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact("__pycache__"),
        kind: "Python bytecode",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("requirements.txt"),
        folder: FolderMatch::Exact("__pycache__"),
        kind: "Python bytecode",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("setup.py"),
        folder: FolderMatch::Exact("__pycache__"),
        kind: "Python bytecode",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact("build"),
        kind: "Python build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::Python,
        marker: MarkerCheck::ExactFile("pyproject.toml"),
        folder: FolderMatch::Exact("dist"),
        kind: "Python dist",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    // --- Java / Kotlin / Gradle / Maven ---
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("pom.xml"),
        folder: FolderMatch::Exact("target"),
        kind: "Maven build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("build.gradle"),
        folder: FolderMatch::Exact(".gradle"),
        kind: "Gradle cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("build.gradle.kts"),
        folder: FolderMatch::Exact(".gradle"),
        kind: "Gradle cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("settings.gradle"),
        folder: FolderMatch::Exact(".gradle"),
        kind: "Gradle cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("settings.gradle.kts"),
        folder: FolderMatch::Exact(".gradle"),
        kind: "Gradle cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("build.gradle"),
        folder: FolderMatch::Exact("build"),
        kind: "Gradle build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::JavaGradleMaven,
        marker: MarkerCheck::ExactFile("build.gradle.kts"),
        folder: FolderMatch::Exact("build"),
        kind: "Gradle build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    // --- .NET ---
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("csproj"),
        folder: FolderMatch::Exact("obj"),
        kind: ".NET intermediates",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("fsproj"),
        folder: FolderMatch::Exact("obj"),
        kind: ".NET intermediates",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("vbproj"),
        folder: FolderMatch::Exact("obj"),
        kind: ".NET intermediates",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("csproj"),
        folder: FolderMatch::Exact("bin"),
        kind: ".NET build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("fsproj"),
        folder: FolderMatch::Exact("bin"),
        kind: ".NET build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("vbproj"),
        folder: FolderMatch::Exact("bin"),
        kind: ".NET build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::DotNet,
        marker: MarkerCheck::Extension("sln"),
        folder: FolderMatch::Exact("TestResults"),
        kind: ".NET test results",
        verify: ExtraVerify::None,
    },
    // --- C / C++ / CMake ---
    Rule {
        ecosystem: ProjectEcosystem::CppCMake,
        marker: MarkerCheck::ExactFile("CMakeLists.txt"),
        folder: FolderMatch::Prefix("cmake-build-"),
        kind: "CMake build",
        verify: ExtraVerify::CMakeCacheOrIgnore,
    },
    Rule {
        ecosystem: ProjectEcosystem::CppCMake,
        marker: MarkerCheck::ExactFile("CMakeLists.txt"),
        folder: FolderMatch::Exact("build"),
        kind: "CMake build",
        verify: ExtraVerify::CMakeCacheOrIgnore,
    },
    Rule {
        ecosystem: ProjectEcosystem::CppCMake,
        marker: MarkerCheck::ExactFile("CMakeLists.txt"),
        folder: FolderMatch::Exact("out"),
        kind: "CMake build",
        verify: ExtraVerify::CMakeCacheOrIgnore,
    },
    // --- Flutter / Dart ---
    Rule {
        ecosystem: ProjectEcosystem::FlutterDart,
        marker: MarkerCheck::ExactFile("pubspec.yaml"),
        folder: FolderMatch::Exact(".dart_tool"),
        kind: "Dart / Flutter cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::FlutterDart,
        marker: MarkerCheck::ExactFile("pubspec.yaml"),
        folder: FolderMatch::Exact("build"),
        kind: "Flutter build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    // --- PHP / Composer ---
    Rule {
        ecosystem: ProjectEcosystem::Php,
        marker: MarkerCheck::ExactFile("composer.json"),
        folder: FolderMatch::Exact("vendor"),
        kind: "Composer dependencies",
        verify: ExtraVerify::None,
    },
    // --- Swift ---
    Rule {
        ecosystem: ProjectEcosystem::Swift,
        marker: MarkerCheck::ExactFile("Package.swift"),
        folder: FolderMatch::Exact(".build"),
        kind: "SwiftPM build",
        verify: ExtraVerify::None,
    },
    // --- Go ---
    Rule {
        ecosystem: ProjectEcosystem::Go,
        marker: MarkerCheck::ExactFile("go.mod"),
        folder: FolderMatch::Exact("bin"),
        kind: "Go build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    Rule {
        ecosystem: ProjectEcosystem::Go,
        marker: MarkerCheck::ExactFile("go.mod"),
        folder: FolderMatch::Exact("dist"),
        kind: "Go release build",
        verify: ExtraVerify::GitIgnoredOnly,
    },
    // --- Game Engines (Unity / Godot) ---
    Rule {
        ecosystem: ProjectEcosystem::GameEngine,
        marker: MarkerCheck::UnityProject,
        folder: FolderMatch::Exact("Library"),
        kind: "Unity asset cache",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::GameEngine,
        marker: MarkerCheck::UnityProject,
        folder: FolderMatch::Exact("Temp"),
        kind: "Unity temp files",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::GameEngine,
        marker: MarkerCheck::UnityProject,
        folder: FolderMatch::Exact("Obj"),
        kind: "Unity intermediates",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::GameEngine,
        marker: MarkerCheck::UnityProject,
        folder: FolderMatch::Exact("Logs"),
        kind: "Unity logs",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::GameEngine,
        marker: MarkerCheck::ExactFile("project.godot"),
        folder: FolderMatch::Exact(".godot"),
        kind: "Godot import cache",
        verify: ExtraVerify::None,
    },
    // --- Elixir / Haskell / OCaml ---
    Rule {
        ecosystem: ProjectEcosystem::Other,
        marker: MarkerCheck::ExactFile("mix.exs"),
        folder: FolderMatch::Exact("_build"),
        kind: "Elixir build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Other,
        marker: MarkerCheck::ExactFile("mix.exs"),
        folder: FolderMatch::Exact("deps"),
        kind: "Elixir dependencies",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Other,
        marker: MarkerCheck::ExactFile("stack.yaml"),
        folder: FolderMatch::Exact(".stack-work"),
        kind: "Haskell Stack build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Other,
        marker: MarkerCheck::ExactFile("cabal.project"),
        folder: FolderMatch::Exact("dist-newstyle"),
        kind: "Haskell Cabal build",
        verify: ExtraVerify::None,
    },
    Rule {
        ecosystem: ProjectEcosystem::Other,
        marker: MarkerCheck::ExactFile("dune-project"),
        folder: FolderMatch::Exact("_build"),
        kind: "OCaml Dune build",
        verify: ExtraVerify::None,
    },
];

/// Directory names we never descend into during project discovery (huge speed & safety win).
const ALWAYS_SKIP_DESCENT: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "_build",
    "dist-newstyle",
    "bin",
    "obj",
    "__pycache__",
    "venv",
    "vendor",
    "Library",
    "TestResults",
    "coverage",
    "htmlcov",
    "storybook-static",
    "Pods",
    "DerivedData",
];

fn should_skip_descent(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    if name.len() > "cmake-build-".len()
        && name[.."cmake-build-".len()].eq_ignore_ascii_case("cmake-build-")
    {
        return true;
    }
    ALWAYS_SKIP_DESCENT
        .iter()
        .any(|skip| name.eq_ignore_ascii_case(skip))
}

pub fn validate_root(root: &Path) -> Result<(), CleanerError> {
    let normalized = normalize_display_path(root);
    if !is_analyze_recyclable(&normalized) || !is_plain_dir(&normalized) {
        return Err(CleanerError::InvalidPath(
            "Choose an existing local project or workspace folder.".into(),
        ));
    }
    for env in ["USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMDATA"] {
        if super::targets::env_path(env).is_some_and(|path| {
            path.to_string_lossy()
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(normalized.to_string_lossy().trim_end_matches('\\'))
        }) {
            return Err(CleanerError::InvalidPath(
                "Choose a specific project or workspace folder.".into(),
            ));
        }
    }
    #[cfg(windows)]
    {
        if !super::storage_review::on_fixed_drive(&normalized) {
            return Err(CleanerError::InvalidPath(
                "Project Purge requires a fixed local drive.".into(),
            ));
        }
    }
    Ok(())
}

/// Discovers common existing developer workspace folders on local fixed drives (fast, <5 ms).
pub fn discover_default_roots() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(home) = super::targets::env_path("USERPROFILE") {
        for rel in [
            r"source\repos",
            "Projects",
            "Dev",
            "Code",
            "Workspaces",
            "workspace",
            "repos",
            "src",
            "GitHub",
            r"Documents\GitHub",
            r"Documents\Projects",
        ] {
            candidates.push(home.join(rel));
        }
    }
    for drive in super::drives::list_fixed_drive_roots() {
        let root = PathBuf::from(drive);
        for rel in ["Projects", "Dev", "Code", "Workspaces", "workspace", "repos", "src"] {
            candidates.push(root.join(rel));
        }
    }

    let mut seen = HashSet::new();
    let mut valid = Vec::new();
    for path in candidates {
        let norm = normalize_display_path(&path);
        let key = norm
            .to_string_lossy()
            .trim_end_matches('\\')
            .to_ascii_lowercase();
        if seen.insert(key) && validate_root(&norm).is_ok() {
            valid.push(norm);
        }
    }
    valid
}

struct DiscoveredCandidate {
    project_root: PathBuf,
    artifact_path: PathBuf,
    rule: Rule,
}

/// Scans `root` for manifest-backed generated build/dependency artifacts.
#[allow(dead_code)]
pub fn scan(root: &Path, cancel: &AtomicBool) -> Result<ProjectScan, CleanerError> {
    scan_with_progress(root, cancel, |_| {})
}

/// Scans `root` in two fast phases (single-pass tree discovery + parallel `rayon` git verification
/// & sizing), reporting live [`ProjectScanProgress`] snapshots and honoring `cancel`.
pub fn scan_with_progress(
    root: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(ProjectScanProgress) + Sync,
) -> Result<ProjectScan, CleanerError> {
    let started = Instant::now();
    let normalized_root = normalize_display_path(root);
    validate_root(&normalized_root)?;

    let mut pending: Vec<(PathBuf, usize)> = vec![(normalized_root.clone(), 0)];
    let mut visited = 0usize;
    let mut limited = false;
    let mut raw_candidates: Vec<DiscoveredCandidate> = Vec::new();
    let mut matched_projects: HashSet<String> = HashSet::new();

    // Phase 1: Single-pass directory walk (reads each dir ONCE, never descends into artifacts).
    while let Some((dir, depth)) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }
        if visited >= MAX_DIRECTORIES {
            limited = true;
            break;
        }
        visited += 1;

        if visited == 1 || visited.is_multiple_of(64) {
            on_progress(ProjectScanProgress {
                phase: "Discovering projects",
                dirs_visited: visited,
                projects_found: matched_projects.len(),
                artifacts_found: raw_candidates.len(),
                artifacts_measured: 0,
                bytes_found: 0,
                current_path: dir.to_string_lossy().into_owned(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }

        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };

        let mut direct_files: Vec<String> = Vec::new();
        let mut direct_dirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir.flatten() {
            let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            #[cfg(windows)]
            let (is_dir, is_file, is_rp) = {
                use std::os::windows::fs::MetadataExt;
                use windows::Win32::Storage::FileSystem::{
                    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
                };
                match entry.metadata() {
                    Ok(meta) => {
                        let attrs = meta.file_attributes();
                        (
                            (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0,
                            (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0,
                            (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0,
                        )
                    }
                    Err(_) => continue,
                }
            };
            #[cfg(not(windows))]
            let (is_dir, is_file, is_rp) = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => (meta.is_dir(), meta.is_file(), is_reparse(&meta)),
                Err(_) => continue,
            };

            if is_rp {
                continue;
            }
            if is_dir {
                direct_dirs.push((name_str, entry.path()));
            } else if is_file {
                direct_files.push(name_str);
            }
        }

        // Check manifest rules in-memory using the single read_dir snapshot.
        let mut matched_dir_keys: HashSet<String> = HashSet::new();
        if !direct_dirs.is_empty() {
            let has_unity = direct_dirs
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("Assets"))
                && direct_dirs
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("ProjectSettings"))
                && is_plain_file(&dir.join("ProjectSettings").join("ProjectVersion.txt"));

            for &rule in RULES {
                if !marker_matches_snapshot(rule.marker, &direct_files, has_unity) {
                    continue;
                }
                for (sub_name, sub_path) in &direct_dirs {
                    if !rule.folder.matches(sub_name) {
                        continue;
                    }
                    let lower_name = sub_name.to_ascii_lowercase();
                    if !matched_dir_keys.insert(lower_name) {
                        continue;
                    }
                    let proj_key = normalize_key(&dir);
                    matched_projects.insert(proj_key);
                    raw_candidates.push(DiscoveredCandidate {
                        project_root: dir.clone(),
                        artifact_path: sub_path.clone(),
                        rule,
                    });
                }
            }
        }

        // Recurse only into non-artifact, non-hidden child directories.
        let mut child_count = 0usize;
        for (sub_name, sub_path) in direct_dirs {
            if matched_dir_keys.contains(&sub_name.to_ascii_lowercase())
                || should_skip_descent(&sub_name)
            {
                continue;
            }
            if depth < MAX_DEPTH {
                pending.push((sub_path, depth + 1));
            } else {
                child_count += 1;
            }
        }
        if depth >= MAX_DEPTH && child_count > 0 {
            limited = true;
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    // Deduplicate nested candidate paths so monorepos never double-count.
    let candidates = deduplicate_nested_candidates(raw_candidates);
    let total_candidates = candidates.len();

    on_progress(ProjectScanProgress {
        phase: "Measuring artifacts",
        dirs_visited: visited,
        projects_found: matched_projects.len(),
        artifacts_found: total_candidates,
        artifacts_measured: 0,
        bytes_found: 0,
        current_path: String::new(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    });

    // Compute project-level last-modified timestamps once per unique project root in parallel.
    let now_unix = unix_now();
    let unique_project_roots: Vec<PathBuf> = {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for c in &candidates {
            let key = normalize_key(&c.project_root);
            if seen.insert(key) {
                out.push(c.project_root.clone());
            }
        }
        out
    };
    let project_mtimes: HashMap<String, u64> = unique_project_roots
        .par_iter()
        .map(|root| (normalize_key(root), project_last_modified_unix(root)))
        .collect();

    // Phase 2: Parallel git/manifest safety verification & Win32 artifact sizing.
    let measured_count = AtomicUsize::new(0);
    let bytes_so_far = AtomicU64::new(0);

    let mut artifacts: Vec<ProjectArtifact> = candidates
        .into_par_iter()
        .filter_map(|cand| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let git_verified = allowed_detailed(&cand.artifact_path, cand.rule)?;
            let (bytes, files, _) =
                scan_path_stats_with_samples(&cand.artifact_path, 0, Some(cancel));
            if cancel.load(Ordering::Relaxed) {
                return None;
            }

            let done = measured_count.fetch_add(1, Ordering::Relaxed) + 1;
            let total_b = bytes_so_far.fetch_add(bytes, Ordering::Relaxed) + bytes;
            on_progress(ProjectScanProgress {
                phase: "Measuring artifacts",
                dirs_visited: visited,
                projects_found: matched_projects.len(),
                artifacts_found: total_candidates,
                artifacts_measured: done,
                bytes_found: total_b,
                current_path: cand.artifact_path.to_string_lossy().into_owned(),
                elapsed_ms: started.elapsed().as_millis() as u64,
            });

            let proj_key = normalize_key(&cand.project_root);
            let proj_mtime = project_mtimes.get(&proj_key).copied().unwrap_or(0);
            let art_mtime = path_modified_unix(&cand.artifact_path);
            let effective_mtime = if proj_mtime > 0 { proj_mtime } else { art_mtime };
            let stale_days = compute_stale_days(now_unix, effective_mtime);

            let project_name = cand
                .project_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| cand.project_root.to_string_lossy().into_owned());

            Some(ProjectArtifact {
                path: normalize_display_path(&cand.artifact_path),
                project_root: normalize_display_path(&cand.project_root),
                project_name,
                ecosystem: cand.rule.ecosystem,
                kind: cand.rule.kind,
                bytes,
                files,
                modified_unix: effective_mtime,
                stale_days,
                git_verified,
            })
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    // Sort artifacts descending by size, then case-insensitive path.
    artifacts.sort_unstable_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.path.to_string_lossy(), &b.path.to_string_lossy()))
    });

    // Build ProjectGroups referencing exact indices in the sorted `artifacts` slice.
    let mut group_map: HashMap<String, usize> = HashMap::new();
    let mut projects: Vec<ProjectGroup> = Vec::new();
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;

    for (idx, art) in artifacts.iter().enumerate() {
        total_bytes = total_bytes.saturating_add(art.bytes);
        total_files = total_files.saturating_add(art.files);

        let key = normalize_key(&art.project_root);
        if let Some(&group_idx) = group_map.get(&key) {
            let group = &mut projects[group_idx];
            group.total_bytes = group.total_bytes.saturating_add(art.bytes);
            group.total_files = group.total_files.saturating_add(art.files);
            if art.modified_unix > group.last_modified_unix {
                group.last_modified_unix = art.modified_unix;
                group.stale_days = compute_stale_days(now_unix, group.last_modified_unix);
            }
            group.artifact_indices.push(idx);
        } else {
            let group_idx = projects.len();
            group_map.insert(key, group_idx);
            projects.push(ProjectGroup {
                name: art.project_name.clone(),
                root: art.project_root.clone(),
                ecosystem: art.ecosystem,
                total_bytes: art.bytes,
                total_files: art.files,
                last_modified_unix: art.modified_unix,
                stale_days: art.stale_days,
                artifact_indices: vec![idx],
            });
        }
    }

    projects.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
    });

    Ok(ProjectScan {
        root: normalized_root,
        artifacts,
        projects,
        total_bytes,
        total_files,
        dirs_visited: visited,
        duration_ms: started.elapsed().as_millis() as u64,
        limited,
    })
}

/// Moves verified project artifact folders to the Windows Recycle Bin (backward-compatible API).
#[allow(dead_code)]
pub fn recycle(root: &Path, paths: Vec<PathBuf>) -> Vec<(PathBuf, Result<(), CleanerError>)> {
    let normalized_root = normalize_display_path(root);
    let valid_root = validate_root(&normalized_root).is_ok();
    paths
        .into_iter()
        .map(|path| {
            let norm = normalize_display_path(&path);
            let valid = valid_root && verify_artifact_under_root(&normalized_root, &norm);
            let result = if valid {
                move_to_recycle_bin(&norm).and_then(|()| match std::fs::symlink_metadata(&norm) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(CleanerError::Io(
                        "Windows did not confirm that the folder moved.".into(),
                    )),
                })
            } else {
                Err(CleanerError::InvalidPath(
                    "The artifact changed or could not be verified. Scan again.".into(),
                ))
            };
            (path, result)
        })
        .collect()
}

/// Purges verified project artifact folders via either [`PurgeMode::RecycleBin`] or
/// [`PurgeMode::Permanent`] with live [`ProjectPurgeProgress`], cancellation, and rich
/// [`ProjectPurgeResult`] reporting (freed bytes, deleted counts, and typed skip reasons).
pub fn purge_with_progress(
    root: &Path,
    paths: Vec<PathBuf>,
    mode: PurgeMode,
    cancel: &AtomicBool,
    on_progress: impl Fn(ProjectPurgeProgress) + Sync,
) -> ProjectPurgeResult {
    let started = Instant::now();
    let normalized_root = normalize_display_path(root);
    let valid_root = validate_root(&normalized_root).is_ok();
    let deduped = deduplicate_nested_paths(paths);
    let total = deduped.len();

    let mut result = ProjectPurgeResult {
        mode,
        ..Default::default()
    };

    for (idx, path) in deduped.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            break;
        }
        let norm = normalize_display_path(&path);
        on_progress(ProjectPurgeProgress {
            completed: idx,
            total,
            current_path: norm.to_string_lossy().into_owned(),
            freed_bytes_so_far: result.freed_bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });

        if !valid_root || !verify_artifact_under_root(&normalized_root, &norm) {
            result.skipped.push(PurgeSkippedItem {
                path: norm,
                reason: SkippedItemReason::RuleNotMatched,
                detail: "The artifact changed or could not be verified. Scan again.".into(),
            });
            continue;
        }

        match mode {
            PurgeMode::RecycleBin => {
                let (bytes, files, _) = scan_path_stats_with_samples(&norm, 0, Some(cancel));
                if cancel.load(Ordering::Relaxed) {
                    result.cancelled = true;
                    break;
                }
                match move_to_recycle_bin(&norm) {
                    Ok(()) => match std::fs::symlink_metadata(&norm) {
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            result.freed_bytes = result.freed_bytes.saturating_add(bytes);
                            result.deleted_files = result.deleted_files.saturating_add(files);
                            result.deleted_dirs = result.deleted_dirs.saturating_add(1);
                            result.purged_paths.push(norm);
                        }
                        _ => {
                            result.skipped.push(PurgeSkippedItem {
                                path: norm,
                                reason: SkippedItemReason::InUseLocked,
                                detail: "Windows did not confirm that the folder moved to the Recycle Bin."
                                    .into(),
                            });
                        }
                    },
                    Err(CleanerError::Cancelled) => {
                        result.cancelled = true;
                        break;
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let reason = if msg.to_ascii_lowercase().contains("reparse") {
                            SkippedItemReason::ReparsePoint
                        } else if msg.to_ascii_lowercase().contains("protected") {
                            SkippedItemReason::ProtectedPath
                        } else {
                            SkippedItemReason::InUseLocked
                        };
                        result.skipped.push(PurgeSkippedItem {
                            path: norm,
                            reason,
                            detail: msg,
                        });
                    }
                }
            }
            PurgeMode::Permanent => {
                let stats = super::targets::delete_directory_tree_permanently(&norm, Some(cancel));
                result.freed_bytes = result.freed_bytes.saturating_add(stats.freed_bytes);
                result.deleted_files = result.deleted_files.saturating_add(stats.deleted_files);
                result.deleted_dirs = result.deleted_dirs.saturating_add(stats.deleted_dirs);
                if stats.removed_root {
                    result.purged_paths.push(norm);
                }
                for item in stats.skipped_items {
                    result.skipped.push(PurgeSkippedItem {
                        path: item.path,
                        reason: item.reason,
                        detail: item.detail,
                    });
                }
            }
        }

        on_progress(ProjectPurgeProgress {
            completed: idx + 1,
            total,
            current_path: path.to_string_lossy().into_owned(),
            freed_bytes_so_far: result.freed_bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    if cancel.load(Ordering::Relaxed) {
        result.cancelled = true;
    }
    result.duration_ms = started.elapsed().as_millis() as u64;
    result
}

fn verify_artifact_under_root(normalized_root: &Path, norm_artifact: &Path) -> bool {
    let root_key = normalize_key(normalized_root);
    let art_key = normalize_key(norm_artifact);
    let is_descendant = art_key
        .strip_prefix(&root_key)
        .is_some_and(|tail| tail.starts_with('\\'));
    if !is_descendant || !is_plain_dir(norm_artifact) {
        return false;
    }
    let Some(parent) = norm_artifact.parent() else {
        return false;
    };
    let Some(folder_name) = norm_artifact.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    RULES.iter().any(|&rule| {
        rule.folder.matches(folder_name)
            && marker_exists_on_disk(parent, rule.marker)
            && allowed_detailed(norm_artifact, rule).is_some()
    })
}

fn normalize_key(path: &Path) -> String {
    normalize_display_path(path)
        .to_string_lossy()
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn deduplicate_nested_candidates(
    candidates: Vec<DiscoveredCandidate>,
) -> Vec<DiscoveredCandidate> {
    let mut unique: Vec<(String, DiscoveredCandidate)> = Vec::with_capacity(candidates.len());
    let mut seen = HashSet::with_capacity(candidates.len());
    for c in candidates {
        let key = normalize_key(&c.artifact_path);
        if seen.insert(key.clone()) {
            unique.push((key, c));
        }
    }
    let all_keys: HashSet<&str> = unique.iter().map(|(k, _)| k.as_str()).collect();
    unique
        .iter()
        .filter(|(key, _)| {
            !key.rmatch_indices('\\')
                .any(|(end, _)| all_keys.contains(&key[..end]))
        })
        .map(|(_, c)| DiscoveredCandidate {
            project_root: c.project_root.clone(),
            artifact_path: c.artifact_path.clone(),
            rule: c.rule,
        })
        .collect()
}

fn deduplicate_nested_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique: Vec<(String, PathBuf)> = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for p in paths {
        let key = normalize_key(&p);
        if seen.insert(key.clone()) {
            unique.push((key, p));
        }
    }
    let all_keys: HashSet<&str> = unique.iter().map(|(k, _)| k.as_str()).collect();
    unique
        .iter()
        .filter(|(key, _)| {
            !key.rmatch_indices('\\')
                .any(|(end, _)| all_keys.contains(&key[..end]))
        })
        .map(|(_, p)| p.clone())
        .collect()
}

fn marker_matches_snapshot(marker: MarkerCheck, direct_files: &[String], has_unity: bool) -> bool {
    match marker {
        MarkerCheck::ExactFile(target) => {
            direct_files.iter().any(|f| f.eq_ignore_ascii_case(target))
        }
        MarkerCheck::Extension(ext) => direct_files.iter().any(|f| {
            f.rsplit_once('.')
                .is_some_and(|(stem, suffix)| !stem.is_empty() && suffix.eq_ignore_ascii_case(ext))
        }),
        MarkerCheck::UnityProject => has_unity,
    }
}

fn marker_exists_on_disk(project: &Path, marker: MarkerCheck) -> bool {
    match marker {
        MarkerCheck::ExactFile(name) => is_plain_file(&project.join(name)),
        MarkerCheck::Extension(ext) => std::fs::read_dir(project).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                    && is_plain_file(&entry.path())
            })
        }),
        MarkerCheck::UnityProject => {
            is_plain_dir(&project.join("Assets"))
                && is_plain_file(&project.join("ProjectSettings").join("ProjectVersion.txt"))
        }
    }
}

fn is_plain_file(path: &Path) -> bool {
    is_plain_path(path)
        && std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !is_reparse(&meta))
}

/// Validates safety rails for a candidate artifact folder.
/// Returns `Some(git_verified)` if safe to purge, or `None` if blocked.
fn allowed_detailed(path: &Path, rule: Rule) -> Option<bool> {
    // Never touch non-directories, reparse points, Windows-managed trees, or nested git repos.
    if !is_plain_dir(path)
        || !is_analyze_recyclable(path)
        || path.join(".git").exists()
    {
        return None;
    }

    // Ecosystem-specific structural guards before touching git.
    let has_cmake_cache = rule.verify == ExtraVerify::CMakeCacheOrIgnore
        && is_plain_file(&path.join("CMakeCache.txt"));
    if rule.verify == ExtraVerify::PyVenvCfg && !is_plain_file(&path.join("pyvenv.cfg")) {
        return None;
    }

    let parent = path.parent()?;
    let Some(repo) = parent.ancestors().find(|dir| dir.join(".git").exists()) else {
        // Outside a git repository: allow rules that don't strictly require git-ignore,
        // and allow CMake build dirs verified by `CMakeCache.txt`.
        let ok = match rule.verify {
            ExtraVerify::None | ExtraVerify::PyVenvCfg => true,
            ExtraVerify::CMakeCacheOrIgnore => has_cmake_cache,
            ExtraVerify::GitIgnoredOnly => false,
        };
        return ok.then_some(false);
    };

    if !is_plain_path(&repo.join(".git")) {
        return None;
    }
    let name = path.file_name()?;
    let git_path = installed_git()?;

    let git = || {
        let mut command = crate::backend::tools::hidden_program(git_path);
        command
            .current_dir(parent)
            .args(["-c", "core.fsmonitor=false"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    };

    // 1. NEVER allow any directory containing git-tracked files.
    let tracked = git()
        .args(["--literal-pathspecs", "ls-files", "-z", "--"])
        .arg(name)
        .output();
    if !tracked.is_ok_and(|result| result.status.success() && result.stdout.is_empty()) {
        return None;
    }

    // 2. If structurally verified (or always-generated), zero tracked files is sufficient.
    let needs_git_ignore = match rule.verify {
        ExtraVerify::None | ExtraVerify::PyVenvCfg => false,
        ExtraVerify::CMakeCacheOrIgnore => !has_cmake_cache,
        ExtraVerify::GitIgnoredOnly => true,
    };
    if !needs_git_ignore {
        return Some(true);
    }

    // 3. For generic output folders (`dist`, `build`, `bin`, `out`), verify git ignores the folder
    //    and no unignored files exist inside it.
    let name_str = name.to_string_lossy();
    let ignored = git()
        .args(["check-ignore", "-q", "--"])
        .arg(format!("{name_str}/"))
        .status()
        .is_ok_and(|status| status.success());
    if !ignored {
        return None;
    }
    let unignored_others = git()
        .args([
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .arg(name)
        .output()
        .is_ok_and(|result| result.status.success() && result.stdout.is_empty());
    unignored_others.then_some(true)
}

fn installed_git() -> Option<&'static Path> {
    static GIT_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    GIT_PATH
        .get_or_init(|| {
            [
                super::targets::env_path("ProgramFiles").map(|base| base.join("Git")),
                super::targets::env_path("ProgramFiles(x86)").map(|base| base.join("Git")),
                super::targets::env_path("LOCALAPPDATA").map(|base| base.join(r"Programs\Git")),
            ]
            .into_iter()
            .flatten()
            .map(|root| root.join(r"cmd\git.exe"))
            .find(|path| is_plain_file(path))
        })
        .as_deref()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn compute_stale_days(now_unix: u64, modified_unix: u64) -> u64 {
    if modified_unix == 0 || now_unix <= modified_unix {
        return 0;
    }
    (now_unix - modified_unix) / SECONDS_PER_DAY
}

fn path_modified_unix(path: &Path) -> u64 {
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Estimates when a project was last actively touched using O(1) metadata checks on
/// `.git/index`, `.git/HEAD`, and direct non-artifact source/manifest entries (falling back to
/// `project_root` mtime only if no non-artifact children are readable).
fn project_last_modified_unix(project_root: &Path) -> u64 {
    let mut newest = 0u64;
    for git_file in [r".git\index", r".git\HEAD"] {
        newest = newest.max(path_modified_unix(&project_root.join(git_file)));
    }
    if let Ok(entries) = std::fs::read_dir(project_root) {
        for entry in entries.flatten().take(64) {
            let name = entry.file_name();
            if let Some(s) = name.to_str() {
                if should_skip_descent(s) {
                    continue;
                }
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                        newest = newest.max(dur.as_secs());
                    }
                }
            }
        }
    }
    if newest == 0 {
        path_modified_unix(project_root)
    } else {
        newest
    }
}

pub fn pick_folder() -> Result<Option<PathBuf>, CleanerError> {
    pick_folder_with_owner(0)
}

#[cfg(windows)]
pub(crate) fn pick_folder_with_owner(owner: isize) -> Result<Option<PathBuf>, CleanerError> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
        SIGDN_FILESYSPATH,
    };

    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let error = |error: windows::core::Error| CleanerError::Io(format!("Folder picker: {error}"));
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        init.ok().map_err(error)?;
        let _apartment = Apartment(init.is_ok());
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        dialog
            .SetOptions(
                dialog.GetOptions().map_err(error)?
                    | FOS_PICKFOLDERS
                    | FOS_FORCEFILESYSTEM
                    | FOS_PATHMUSTEXIST,
            )
            .map_err(error)?;
        if let Err(failure) = dialog.Show(HWND(owner as _)) {
            return if failure.code().0 as u32 == 0x800704c7 {
                Ok(None)
            } else {
                Err(error(failure))
            };
        }
        let name = dialog
            .GetResult()
            .map_err(error)?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(error)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}

#[cfg(not(windows))]
pub(crate) fn pick_folder_with_owner(_owner: isize) -> Result<Option<PathBuf>, CleanerError> {
    Err(CleanerError::Io(
        "The folder picker is available on Windows.".into(),
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn make_temp_workspace(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lumina-project-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn make_junction(link: &Path, destination: &Path) {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(destination)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success());
    }

    #[test]
    fn only_manifest_backed_and_untracked_outputs_are_candidates() {
        let root = make_temp_workspace("manifest");
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::create_dir_all(root.join("manual").join("target")).unwrap();
        fs::write(root.join("package.json"), b"{}").unwrap();
        fs::write(
            root.join("node_modules").join("dependency.js"),
            b"generated",
        )
        .unwrap();
        fs::write(root.join("dist").join("bundle.js"), b"generated").unwrap();
        fs::write(root.join("build").join("source.js"), b"project").unwrap();
        fs::write(root.join(".gitignore"), b"/dist/\n").unwrap();
        let cancel = AtomicBool::new(false);

        let result = scan(&root, &cancel).unwrap();
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].path, normalize_display_path(&root.join("node_modules")));
        assert_eq!(result.artifacts[0].ecosystem, ProjectEcosystem::JavaScript);
        if let Some(git) = installed_git() {
            let git = || {
                let mut command = crate::backend::tools::hidden_program(git);
                command
                    .current_dir(&root)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                command
            };
            assert!(git().args(["init", "--quiet"]).status().unwrap().success());
            assert!(git()
                .args(["add", "--force", "node_modules/dependency.js"])
                .status()
                .unwrap()
                .success());
            let result = scan(&root, &cancel).unwrap();
            assert_eq!(result.artifacts.len(), 1);
            assert_eq!(result.artifacts[0].path, normalize_display_path(&root.join("dist")));
            assert!(result.artifacts[0].git_verified);
            let skipped = recycle(&root, vec![root.join("node_modules")]);
            assert!(skipped[0].1.is_err());
            assert!(root.join("node_modules").join("dependency.js").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_multi_ecosystem_artifacts_and_rejects_unverified_folders() {
        let root = make_temp_workspace("ecosystems");

        // 1. Rust
        let rust = root.join("rust-app");
        fs::create_dir_all(rust.join("target")).unwrap();
        fs::write(rust.join("Cargo.toml"), b"[package]\nname = \"x\"").unwrap();
        fs::write(rust.join("target").join("app.exe"), vec![0u8; 2048]).unwrap();

        // 2. Python: valid .venv (has pyvenv.cfg) vs bogus venv (NO pyvenv.cfg -> must ignore!)
        let py = root.join("py-app");
        fs::create_dir_all(py.join(".venv")).unwrap();
        fs::create_dir_all(py.join("venv")).unwrap();
        fs::write(py.join("pyproject.toml"), b"[project]").unwrap();
        fs::write(py.join(".venv").join("pyvenv.cfg"), b"home = C:\\Python").unwrap();
        fs::write(py.join("venv").join("not_a_venv.txt"), b"keep me").unwrap();

        // 3. CMake: cmake-build-debug (with CMakeCache.txt) vs unverified build (no CMakeCache.txt)
        let cpp = root.join("cpp-app");
        fs::create_dir_all(cpp.join("cmake-build-debug")).unwrap();
        fs::create_dir_all(cpp.join("build")).unwrap();
        fs::write(cpp.join("CMakeLists.txt"), b"cmake_minimum_required(VERSION 3.20)").unwrap();
        fs::write(cpp.join("cmake-build-debug").join("CMakeCache.txt"), b"# cache").unwrap();
        fs::write(cpp.join("build").join("manual.cpp"), b"// hand-written").unwrap();

        // 4. Flutter + PHP + Swift + Unity + Godot + .NET (.fsproj)
        let flutter = root.join("flutter-app");
        fs::create_dir_all(flutter.join(".dart_tool")).unwrap();
        fs::write(flutter.join("pubspec.yaml"), b"name: demo").unwrap();
        fs::write(flutter.join(".dart_tool").join("package_config.json"), b"{}").unwrap();

        let php = root.join("php-app");
        fs::create_dir_all(php.join("vendor")).unwrap();
        fs::write(php.join("composer.json"), b"{}").unwrap();
        fs::write(php.join("vendor").join("autoload.php"), b"<?php").unwrap();

        let swift = root.join("swift-app");
        fs::create_dir_all(swift.join(".build")).unwrap();
        fs::write(swift.join("Package.swift"), b"// swift").unwrap();
        fs::write(swift.join(".build").join("debug.o"), vec![1u8; 512]).unwrap();

        let unity = root.join("unity-game");
        fs::create_dir_all(unity.join("Assets")).unwrap();
        fs::create_dir_all(unity.join("ProjectSettings")).unwrap();
        fs::create_dir_all(unity.join("Library")).unwrap();
        fs::write(unity.join("ProjectSettings").join("ProjectVersion.txt"), b"2023.2").unwrap();
        fs::write(unity.join("Library").join("artifact.bin"), vec![2u8; 4096]).unwrap();

        let godot = root.join("godot-game");
        fs::create_dir_all(godot.join(".godot")).unwrap();
        fs::write(godot.join("project.godot"), b"[application]").unwrap();
        fs::write(godot.join(".godot").join("imported.ctex"), vec![3u8; 1024]).unwrap();

        let fsharp = root.join("fsharp-app");
        fs::create_dir_all(fsharp.join("obj")).unwrap();
        fs::write(fsharp.join("App.fsproj"), b"<Project />").unwrap();
        fs::write(fsharp.join("obj").join("cache.dll"), vec![4u8; 256]).unwrap();

        let cancel = AtomicBool::new(false);
        let scan = scan(&root, &cancel).unwrap();

        let paths: HashSet<PathBuf> = scan.artifacts.iter().map(|a| a.path.clone()).collect();
        assert!(paths.contains(&normalize_display_path(&rust.join("target"))));
        assert!(paths.contains(&normalize_display_path(&py.join(".venv"))));
        assert!(!paths.contains(&normalize_display_path(&py.join("venv"))), "bogus venv without pyvenv.cfg must be ignored");
        assert!(paths.contains(&normalize_display_path(&cpp.join("cmake-build-debug"))));
        assert!(!paths.contains(&normalize_display_path(&cpp.join("build"))), "non-git CMake build without CMakeCache.txt must be ignored");
        assert!(paths.contains(&normalize_display_path(&flutter.join(".dart_tool"))));
        assert!(paths.contains(&normalize_display_path(&php.join("vendor"))));
        assert!(paths.contains(&normalize_display_path(&swift.join(".build"))));
        assert!(paths.contains(&normalize_display_path(&unity.join("Library"))));
        assert!(paths.contains(&normalize_display_path(&godot.join(".godot"))));
        assert!(paths.contains(&normalize_display_path(&fsharp.join("obj"))));
        assert_eq!(scan.projects.len(), 9);
        assert!(scan.total_bytes >= 2048 + 512 + 4096 + 1024 + 256);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn groups_monorepo_artifacts_without_descending_or_double_counting() {
        let root = make_temp_workspace("monorepo");
        let web = root.join("web-app");
        fs::create_dir_all(web.join("node_modules").join("nested-pkg").join("node_modules")).unwrap();
        fs::create_dir_all(web.join(".next")).unwrap();
        fs::create_dir_all(web.join(".turbo")).unwrap();
        fs::write(web.join("package.json"), b"{}").unwrap();
        fs::write(
            web.join("node_modules").join("nested-pkg").join("package.json"),
            b"{}",
        )
        .unwrap();
        fs::write(
            web.join("node_modules")
                .join("nested-pkg")
                .join("node_modules")
                .join("inner.js"),
            vec![1u8; 3000],
        )
        .unwrap();
        fs::write(web.join(".next").join("chunk.js"), vec![2u8; 1000]).unwrap();
        fs::write(web.join(".turbo").join("cache.bin"), vec![3u8; 500]).unwrap();

        let cancel = AtomicBool::new(false);
        let result = scan(&root, &cancel).unwrap();

        // Must find exactly 3 artifacts under `web-app` (never descending into node_modules/nested-pkg!).
        assert_eq!(result.artifacts.len(), 3);
        assert_eq!(result.projects.len(), 1);
        assert_eq!(result.projects[0].name, "web-app");
        assert_eq!(result.projects[0].artifact_indices.len(), 3);
        assert_eq!(result.projects[0].total_bytes, result.total_bytes);
        // Nested inner.js (3000) is counted once inside top-level node_modules, never double-counted.
        assert_eq!(result.total_bytes, 3000 + 2 + 1000 + 500);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permanent_purge_handles_locked_files_junctions_and_stale_days() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let root = make_temp_workspace("purge_perm");
        let external = make_temp_workspace("purge_external");
        fs::write(external.join("precious.txt"), b"must survive").unwrap();

        let proj_clean = root.join("old-rust");
        fs::create_dir_all(proj_clean.join("target")).unwrap();
        let manifest = fs::File::create(proj_clean.join("Cargo.toml")).unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(45 * SECONDS_PER_DAY);
        manifest.set_modified(old_time).unwrap();
        let bin = fs::File::create(proj_clean.join("target").join("build.bin")).unwrap();
        bin.set_len(4096).unwrap();
        bin.set_modified(old_time).unwrap();
        drop(manifest);
        drop(bin);

        let proj_locked = root.join("locked-node");
        fs::create_dir_all(proj_locked.join("node_modules")).unwrap();
        fs::write(proj_locked.join("package.json"), b"{}").unwrap();
        let locked_file = proj_locked.join("node_modules").join("busy.node");
        fs::write(&locked_file, vec![7u8; 512]).unwrap();
        fs::write(proj_locked.join("node_modules").join("free.js"), vec![8u8; 1024]).unwrap();
        let junc = proj_locked.join("node_modules").join("ext_link");
        make_junction(&junc, &external);

        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(&locked_file)
            .unwrap();

        let cancel = AtomicBool::new(false);
        let progress_hits = AtomicUsize::new(0);
        let scanned = scan_with_progress(&root, &cancel, |_| {
            progress_hits.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        assert!(progress_hits.load(Ordering::Relaxed) >= 2);
        assert_eq!(scanned.artifacts.len(), 2);
        let old_proj = scanned
            .projects
            .iter()
            .find(|p| p.name == "old-rust")
            .unwrap();
        assert!(old_proj.stale_days >= 44, "expected stale_days >= 44, got {}", old_proj.stale_days);

        let purge_res = purge_with_progress(
            &root,
            vec![proj_clean.join("target"), proj_locked.join("node_modules")],
            PurgeMode::Permanent,
            &cancel,
            |_| {},
        );
        assert!(!purge_res.cancelled);
        assert_eq!(purge_res.mode, PurgeMode::Permanent);
        assert!(!proj_clean.join("target").exists());
        assert_eq!(purge_res.purged_paths, vec![normalize_display_path(&proj_clean.join("target"))]);
        assert_eq!(purge_res.freed_bytes, 4096 + 1024);
        assert!(purge_res
            .skipped
            .iter()
            .any(|s| s.reason == SkippedItemReason::InUseLocked));
        assert!(purge_res
            .skipped
            .iter()
            .any(|s| s.reason == SkippedItemReason::ReparsePoint));
        assert!(external.join("precious.txt").exists());

        drop(lock);
        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn validate_root_rejects_protected_paths_and_default_roots_are_valid() {
        assert!(validate_root(Path::new(r"C:\")).is_err());
        assert!(validate_root(Path::new(r"C:\Windows")).is_err());
        assert!(validate_root(Path::new(r"C:\__missing_lumina_project_root__")).is_err());
        for root in discover_default_roots() {
            assert!(validate_root(&root).is_ok(), "invalid default root {}", root.display());
        }
    }
}
