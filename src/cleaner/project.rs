use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use super::cache_catalog::{is_plain_dir, is_plain_path, is_reparse};
use super::mft::{MftError, MftRecordSummary, NTFS_ROOT_RECORD_ID};
use super::scanner::{
    cmp_ascii_ignore_case, extract_drive_root_letter, normalize_display_path,
};
use super::{is_analyze_recyclable, move_to_recycle_bin};
use crate::types::{CleanerError, ScanProgress, SkippedItemReason};

const MAX_DIRECTORIES: usize = 250_000;
const MAX_DEPTH: usize = 24;
const SECONDS_PER_DAY: u64 = 86_400;
const GIT_CLI_BATCH_SIZE: usize = 64;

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

/// Scanning engine selected for a Project Purge scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProjectScanEngine {
    /// Elevated direct NTFS `$MFT` read + O(N) in-memory tree/size aggregation.
    NtfsMft,
    /// Multi-threaded Win32 `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`).
    #[default]
    Win32Parallel,
}

impl ProjectScanEngine {
    pub fn label(self) -> &'static str {
        match self {
            Self::NtfsMft => "NTFS MFT",
            Self::Win32Parallel => "Win32 Parallel",
        }
    }
}

/// Detailed performance & git-verification telemetry for a Project Purge scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectScanStats {
    pub engine: ProjectScanEngine,
    pub duration_ms: u64,
    pub dirs_visited: usize,
    pub files_scanned: u64,
    pub git_native_checks: usize,
    pub git_cli_calls: usize,
}

/// Full output returned by [`scan_streaming`] and [`scan_roots_streaming`].
#[derive(Debug, Clone, Default)]
pub struct ProjectScanOutput {
    pub scan: ProjectScan,
    pub roots: Vec<PathBuf>,
    pub stats: ProjectScanStats,
}

/// Enriched progress snapshot emitted during streaming scans.
#[derive(Debug, Clone, Default)]
pub struct ProjectStreamProgress {
    pub progress: ProjectScanProgress,
    pub engine: ProjectScanEngine,
    pub files_scanned: u64,
}

/// Live streaming event emitted by [`scan_streaming`] and [`scan_roots_streaming`].
#[derive(Debug, Clone)]
pub enum ProjectScanStreamEvent {
    Progress(ProjectStreamProgress),
    /// Emitted as soon as a verified & measured artifact is ready for immediate UI display.
    Artifact(ProjectArtifact),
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

/// Detail for an artifact folder that was partially freed (e.g., locked files prevented removing
/// the root folder, while other files inside it were deleted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgePartialItem {
    pub path: PathBuf,
    pub freed_bytes: u64,
    pub deleted_files: u64,
}

/// Detailed execution summary returned by [`purge_with_progress`] / [`purge_multi_root_with_progress`].
#[derive(Debug, Clone, Default)]
pub struct ProjectPurgeResult {
    pub mode: PurgeMode,
    pub freed_bytes: u64,
    pub purged_paths: Vec<PathBuf>,
    pub partially_purged: Vec<PurgePartialItem>,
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
                let name = name.as_bytes();
                let prefix = prefix.as_bytes();
                name.len() > prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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

impl ExtraVerify {
    /// Lower number = stronger / more direct rule match when multiple ecosystems claim the same
    /// folder name in a polyglot project (e.g. `CMakeLists.txt` + `package.json` both matching `build`).
    #[inline]
    fn priority(self) -> u8 {
        match self {
            Self::None => 0,
            Self::PyVenvCfg => 1,
            Self::CMakeCacheOrIgnore => 2,
            Self::GitIgnoredOnly => 3,
        }
    }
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
    // Build & dependency trees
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
    // Windows OS, system, and giant cache trees
    "$Recycle.Bin",
    "$Windows.~BT",
    "$Windows.~WS",
    "System Volume Information",
    "Windows",
    "Windows.old",
    "WinSxS",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "Recovery",
    "Boot",
    "EFI",
    "Config.Msi",
    "MSOCache",
    "PerfLogs",
    "Documents and Settings",
    "AppData",
    "WindowsApps",
    "OneDriveTemp",
    "Package Cache",
];

fn should_skip_descent(name: &str) -> bool {
    if name.starts_with('.') || name.starts_with('$') {
        return true;
    }
    let prefix = b"cmake-build-";
    if name.len() > prefix.len() && name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return true;
    }
    ALWAYS_SKIP_DESCENT
        .iter()
        .any(|skip| name.eq_ignore_ascii_case(skip))
}

/// Returns `true` when `name` matches any exact marker filename in `RULES`
/// (or Unity's `ProjectVersion.txt`).
#[inline]
fn is_marker_exact_ascii(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "requirements.txt",
        "setup.py",
        "Pipfile",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "CMakeLists.txt",
        "pubspec.yaml",
        "composer.json",
        "Package.swift",
        "go.mod",
        "project.godot",
        "mix.exs",
        "stack.yaml",
        "cabal.project",
        "dune-project",
        "ProjectVersion.txt",
    ];
    EXACT.iter().any(|m| name.eq_ignore_ascii_case(m))
}

/// Returns `true` when `name` matches any exact marker filename or marker extension in `RULES`
/// (or Unity's `ProjectVersion.txt`), allowing MFT scanning to discard 99.9% of file names in O(1).
fn is_marker_filename(name: &str) -> bool {
    if is_marker_exact_ascii(name) {
        return true;
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if !stem.is_empty()
            && ["csproj", "fsproj", "vbproj", "sln"]
                .iter()
                .any(|e| ext.eq_ignore_ascii_case(e))
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
#[inline]
fn wide_ends_with_ascii_ignore_case(units: &[u16], suffix: &[u8]) -> bool {
    if units.len() <= suffix.len() {
        return false;
    }
    let tail = &units[units.len() - suffix.len()..];
    tail.iter()
        .zip(suffix)
        .all(|(&u, &b)| u < 0x80 && (u as u8).eq_ignore_ascii_case(&b))
}

/// Zero-allocation UTF-16 equivalent of [`is_marker_filename`] for hot Win32 directory enumeration.
#[cfg(windows)]
#[inline]
fn is_marker_filename_wide(units: &[u16]) -> bool {
    if units.len() < 5 {
        return false;
    }
    if wide_ends_with_ascii_ignore_case(units, b".sln")
        || wide_ends_with_ascii_ignore_case(units, b".csproj")
        || wide_ends_with_ascii_ignore_case(units, b".fsproj")
        || wide_ends_with_ascii_ignore_case(units, b".vbproj")
    {
        return true;
    }
    if units.len() > 19 {
        return false;
    }
    let mut buf = [0u8; 20];
    for (dst, &u) in buf[..units.len()].iter_mut().zip(units) {
        if u >= 0x80 {
            return false;
        }
        *dst = u as u8;
    }
    std::str::from_utf8(&buf[..units.len()]).is_ok_and(is_marker_exact_ascii)
}

/// Validates a specific project/workspace folder (legacy contract: rejects drive roots & profile roots).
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

/// Validates a scan root for Project Purge — allows fixed local drive roots (`C:\`, `D:\`, `E:\`),
/// user profile folders, and any valid workspace folder while blocking Windows OS/system folders.
pub fn validate_scan_root(root: &Path) -> Result<(), CleanerError> {
    let normalized = normalize_display_path(root);
    if !is_plain_dir(&normalized) {
        return Err(CleanerError::InvalidPath(
            "Choose an existing local drive, project, or workspace folder.".into(),
        ));
    }
    #[cfg(windows)]
    {
        if !super::storage_review::on_fixed_drive(&normalized) {
            return Err(CleanerError::InvalidPath(
                "Project Purge requires a fixed local drive.".into(),
            ));
        }
    }

    // Fixed local drive roots (e.g. `C:\`, `D:\`, `E:\`) are safe to scan because OS trees are
    // pruned and every discovered artifact must still pass `is_analyze_recyclable` + manifest + git.
    if extract_drive_root_letter(&normalized).is_some() {
        return Ok(());
    }

    // Allow scanning the user profile root directly (e.g. `C:\Users\<name>`) since `AppData` is pruned.
    if super::targets::env_path("USERPROFILE").is_some_and(|profile| {
        profile
            .to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(normalized.to_string_lossy().trim_end_matches('\\'))
    }) {
        return Ok(());
    }

    // Reject AppData / ProgramData / Windows / Program Files directly.
    for env in ["LOCALAPPDATA", "APPDATA", "PROGRAMDATA"] {
        if super::targets::env_path(env).is_some_and(|path| {
            path.to_string_lossy()
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(normalized.to_string_lossy().trim_end_matches('\\'))
        }) {
            return Err(CleanerError::InvalidPath(
                "Choose a specific project, workspace, or drive folder.".into(),
            ));
        }
    }
    if !is_analyze_recyclable(&normalized) {
        return Err(CleanerError::InvalidPath(
            "Choose an existing local drive, project, or workspace folder.".into(),
        ));
    }
    Ok(())
}

/// Returns `true` when `path` is a wide scan target (fixed drive root, top-level drive directory,
/// or user profile root) where elevated NTFS `$MFT` scanning provides a dramatic speedup.
pub fn is_wide_scan_root(path: &Path) -> bool {
    let norm = normalize_display_path(path);
    if extract_drive_root_letter(&norm).is_some() {
        return true;
    }
    if super::targets::env_path("USERPROFILE").is_some_and(|profile| {
        profile
            .to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(norm.to_string_lossy().trim_end_matches('\\'))
    }) {
        return true;
    }
    // Depth 1 under a drive root (e.g. `D:\Projects`, `E:\Workspaces`).
    let s = norm.to_string_lossy();
    let trimmed = s.trim_end_matches('\\');
    trimmed.len() > 3 && trimmed.matches('\\').count() == 1
}

/// Returns normalized fixed local drive roots (e.g. `C:\`, `D:\`, `E:\`) for Drive Chips.
pub fn discover_fixed_drives() -> Vec<PathBuf> {
    let mut drives: Vec<PathBuf> = super::drives::list_fixed_drive_roots()
        .into_iter()
        .map(|d| normalize_display_path(Path::new(&d)))
        .collect();
    drives.sort_by(|a, b| cmp_ascii_ignore_case(&a.to_string_lossy(), &b.to_string_lossy()));
    drives.dedup();
    drives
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

#[derive(Clone)]
struct DiscoveredCandidate {
    project_root: PathBuf,
    artifact_path: PathBuf,
    rule: Rule,
    /// Pre-aggregated `(bytes, files)` when discovered via NTFS `$MFT` (saves disk sizing walk).
    mft_size: Option<(u64, u64)>,
    /// Pre-observed newest source mtime in `project_root` during discovery.
    discovered_proj_mtime: u64,
    /// Pre-observed artifact directory mtime during discovery.
    discovered_art_mtime: u64,
}

/// Scans `root` for manifest-backed generated build/dependency artifacts.
#[allow(dead_code, reason = "Backward-compatible synchronous scan API used by unit tests")]
pub fn scan(root: &Path, cancel: &AtomicBool) -> Result<ProjectScan, CleanerError> {
    scan_with_progress(root, cancel, |_| {})
}

/// Scans `root` using the hybrid NTFS `$MFT` / Parallel Win32 + native `.git/index` engine,
/// reporting live [`ProjectScanProgress`] snapshots and honoring `cancel`.
#[allow(dead_code, reason = "Backward-compatible single-root progress scan API used by unit tests")]
pub fn scan_with_progress(
    root: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(ProjectScanProgress) + Sync,
) -> Result<ProjectScan, CleanerError> {
    let output = scan_streaming(root, cancel, |event| {
        if let ProjectScanStreamEvent::Progress(stream) = event {
            on_progress(stream.progress);
        }
    })?;
    Ok(output.scan)
}

/// Scans a single `root`, streaming verified & measured [`ProjectArtifact`]s and enriched
/// [`ProjectStreamProgress`] telemetry as soon as each item completes.
pub fn scan_streaming(
    root: &Path,
    cancel: &AtomicBool,
    on_event: impl Fn(ProjectScanStreamEvent) + Sync,
) -> Result<ProjectScanOutput, CleanerError> {
    scan_roots_streaming(&[root.to_path_buf()], cancel, on_event)
}

/// Scans one or more roots in a single deduplicated pass (ideal for "Scan All Workspaces"),
/// using elevated NTFS `$MFT` per-drive when beneficial and falling back seamlessly to
/// parallel Win32 `FindFirstFileExW`, streaming verified artifacts live via `on_event`.
pub fn scan_roots_streaming(
    roots: &[PathBuf],
    cancel: &AtomicBool,
    on_event: impl Fn(ProjectScanStreamEvent) + Sync,
) -> Result<ProjectScanOutput, CleanerError> {
    let started = Instant::now();
    if roots.is_empty() {
        return Err(CleanerError::InvalidPath(
            "Choose at least one existing local drive, project, or workspace folder.".into(),
        ));
    }

    let mut validated: Vec<PathBuf> = Vec::with_capacity(roots.len());
    for root in roots {
        let norm = normalize_display_path(root);
        validate_scan_root(&norm)?;
        validated.push(norm);
    }
    let validated = deduplicate_nested_paths(validated);
    let primary_root = if validated.len() == 1 {
        validated[0].clone()
    } else {
        PathBuf::new()
    };

    // Group validated roots by drive letter so elevated NTFS MFT scans each volume at most once.
    let mut by_drive: HashMap<Option<char>, Vec<PathBuf>> = HashMap::new();
    for root in &validated {
        let drive = extract_any_drive_letter(root);
        by_drive.entry(drive).or_default().push(root.clone());
    }

    let dirs_visited = AtomicUsize::new(0);
    let files_scanned = AtomicU64::new(0);
    let limited = AtomicBool::new(false);
    let mut used_mft = false;
    let mut raw_candidates: Vec<DiscoveredCandidate> = Vec::new();
    let mut matched_projects: HashSet<String> = HashSet::new();

    for (drive_opt, drive_roots) in by_drive {
        if cancel.load(Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }

        let try_mft = drive_opt.is_some()
            && cfg!(windows)
            && super::is_elevated()
            && (drive_roots.len() >= 2 || drive_roots.iter().any(|r| is_wide_scan_root(r)));

        let mut remaining_win32_roots = Vec::new();
        if let (true, Some(drive_letter)) = (try_mft, drive_opt) {
            on_event(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
                progress: ProjectScanProgress {
                    phase: "Reading NTFS $MFT",
                    dirs_visited: dirs_visited.load(Ordering::Relaxed),
                    projects_found: matched_projects.len(),
                    artifacts_found: raw_candidates.len(),
                    artifacts_measured: 0,
                    bytes_found: 0,
                    current_path: format!(r"{drive_letter}:\$MFT"),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                },
                engine: ProjectScanEngine::NtfsMft,
                files_scanned: files_scanned.load(Ordering::Relaxed),
            }));

            let mft_progress = Arc::new(Mutex::new(ScanProgress::default()));
            match super::mft::scan_ntfs_volume_with_cancel(drive_letter, &mft_progress, cancel) {
                Ok(mft_out) => {
                    used_mft = true;
                    let mft_res = discover_from_mft_records(
                        drive_letter,
                        &drive_roots,
                        mft_out.records,
                        cancel,
                    )?;
                    dirs_visited.fetch_add(mft_res.dirs_visited, Ordering::Relaxed);
                    files_scanned.fetch_add(mft_res.files_scanned, Ordering::Relaxed);
                    for c in mft_res.candidates {
                        matched_projects.insert(normalize_key(&c.project_root));
                        raw_candidates.push(c);
                    }
                    // Any root not located in MFT (e.g. symlinked parent) falls back to Win32.
                    remaining_win32_roots.extend(mft_res.unmatched_roots);
                }
                Err(MftError::Cancelled) => return Err(CleanerError::Cancelled),
                Err(MftError::AccessDenied | MftError::NotNtfs | MftError::Io(_)) => {
                    remaining_win32_roots.extend(drive_roots);
                }
            }
        } else {
            remaining_win32_roots.extend(drive_roots);
        }

        if !remaining_win32_roots.is_empty() {
            let win32_candidates = discover_win32_parallel(
                &remaining_win32_roots,
                cancel,
                &dirs_visited,
                &files_scanned,
                &limited,
                started,
                ProjectScanEngine::Win32Parallel,
                &on_event,
            )?;
            for c in win32_candidates {
                matched_projects.insert(normalize_key(&c.project_root));
                raw_candidates.push(c);
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    let engine = if used_mft {
        ProjectScanEngine::NtfsMft
    } else {
        ProjectScanEngine::Win32Parallel
    };
    let total_dirs_visited = dirs_visited.load(Ordering::Relaxed);
    let candidates = deduplicate_nested_candidates(raw_candidates);
    let total_candidates = candidates.len();

    on_event(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
        progress: ProjectScanProgress {
            phase: "Verifying & measuring",
            dirs_visited: total_dirs_visited,
            projects_found: matched_projects.len(),
            artifacts_found: total_candidates,
            artifacts_measured: 0,
            bytes_found: 0,
            current_path: String::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        engine,
        files_scanned: files_scanned.load(Ordering::Relaxed),
    }));

    // Phase 2A: Grouped, native `.git/index` + batched `git.exe` verification.
    let git_stats = GitVerifyCounters::default();
    let verified_candidates = verify_candidates_batched(candidates, cancel, &git_stats)?;

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    let verified_total = verified_candidates.len();
    let now_unix = unix_now();

    // Compute project-level `.git/index`/`.git/HEAD` mtimes once per unique project root in parallel.
    let unique_project_roots: Vec<(String, PathBuf, u64)> = {
        let mut map: HashMap<String, (PathBuf, u64)> = HashMap::new();
        for (c, _) in &verified_candidates {
            let key = normalize_key(&c.project_root);
            map.entry(key)
                .and_modify(|(_, m)| *m = (*m).max(c.discovered_proj_mtime))
                .or_insert_with(|| (c.project_root.clone(), c.discovered_proj_mtime));
        }
        map.into_iter().map(|(k, (p, m))| (k, p, m)).collect()
    };
    let project_mtimes: HashMap<String, u64> = unique_project_roots
        .into_par_iter()
        .map(|(key, root, discovered_mtime)| {
            let effective = project_last_modified_fast(&root, discovered_mtime);
            (key, effective)
        })
        .collect();

    on_event(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
        progress: ProjectScanProgress {
            phase: "Measuring artifacts",
            dirs_visited: total_dirs_visited,
            projects_found: matched_projects.len(),
            artifacts_found: verified_total,
            artifacts_measured: 0,
            bytes_found: 0,
            current_path: String::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        },
        engine,
        files_scanned: files_scanned.load(Ordering::Relaxed),
    }));

    // Phase 2B: Parallel zero-alloc Win32 sizing (or O(1) MFT size) + live streaming emission.
    let measured_count = AtomicUsize::new(0);
    let bytes_so_far = AtomicU64::new(0);

    let mut artifacts: Vec<ProjectArtifact> = verified_candidates
        .into_par_iter()
        .filter_map(|(cand, git_verified)| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let (bytes, files) = if let Some((b, f)) = cand.mft_size {
                (b, f)
            } else {
                let (b, f) = measure_dir_tree_fast(&cand.artifact_path, cancel);
                files_scanned.fetch_add(f, Ordering::Relaxed);
                (b, f)
            };
            if cancel.load(Ordering::Relaxed) {
                return None;
            }

            let proj_key = normalize_key(&cand.project_root);
            let proj_mtime = project_mtimes.get(&proj_key).copied().unwrap_or(0);
            let art_mtime = if cand.discovered_art_mtime > 0 {
                cand.discovered_art_mtime
            } else {
                path_modified_unix(&cand.artifact_path)
            };
            let effective_mtime = if proj_mtime > 0 { proj_mtime } else { art_mtime };
            let stale_days = compute_stale_days(now_unix, effective_mtime);

            let project_name = cand
                .project_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| cand.project_root.to_string_lossy().into_owned());

            let artifact = ProjectArtifact {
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
            };

            let done = measured_count.fetch_add(1, Ordering::Relaxed) + 1;
            let total_b = bytes_so_far.fetch_add(bytes, Ordering::Relaxed) + bytes;
            on_event(ProjectScanStreamEvent::Artifact(artifact.clone()));
            on_event(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
                progress: ProjectScanProgress {
                    phase: "Measuring artifacts",
                    dirs_visited: total_dirs_visited,
                    projects_found: matched_projects.len(),
                    artifacts_found: verified_total,
                    artifacts_measured: done,
                    bytes_found: total_b,
                    current_path: artifact.path.to_string_lossy().into_owned(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                },
                engine,
                files_scanned: files_scanned.load(Ordering::Relaxed),
            }));

            Some(artifact)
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

    let duration_ms = started.elapsed().as_millis() as u64;
    let final_files_scanned = files_scanned.load(Ordering::Relaxed);
    let stats = ProjectScanStats {
        engine,
        duration_ms,
        dirs_visited: total_dirs_visited,
        files_scanned: final_files_scanned,
        git_native_checks: git_stats.native_checks.load(Ordering::Relaxed),
        git_cli_calls: git_stats.cli_calls.load(Ordering::Relaxed),
    };

    Ok(ProjectScanOutput {
        scan: ProjectScan {
            root: primary_root,
            artifacts,
            projects,
            total_bytes,
            total_files,
            dirs_visited: total_dirs_visited,
            duration_ms,
            limited: limited.load(Ordering::Relaxed),
        },
        roots: validated,
        stats,
    })
}

// =============================================================================
// Phase 1A: NTFS $MFT Ultra-Fast In-Memory Discovery & Subtree Size Aggregation
// =============================================================================

/// Fast non-cryptographic hasher for internal MFT overflow ID maps.
#[derive(Default)]
struct FastMftHasher(u64);

impl std::hash::Hasher for FastMftHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type FastMftBuildHasher = std::hash::BuildHasherDefault<FastMftHasher>;

/// Hybrid O(1) lookup table for NTFS MFT record IDs: flat `Vec<u32>` for dense IDs `< flat.len()`
/// (turning 1M+ SipHash lookups into single L2/L3 array loads) with a fast hash fallback for
/// sparse/high IDs.
struct DirectIdMap {
    flat: Vec<u32>,
    overflow: HashMap<u64, u32, FastMftBuildHasher>,
}

impl DirectIdMap {
    const MAX_FLAT_LEN: usize = 4_000_000;

    fn with_max_id(max_dir_id: u64) -> Self {
        let flat_len = usize::try_from(max_dir_id.saturating_add(1))
            .unwrap_or(Self::MAX_FLAT_LEN)
            .min(Self::MAX_FLAT_LEN);
        Self {
            flat: vec![u32::MAX; flat_len],
            overflow: HashMap::with_hasher(FastMftBuildHasher::default()),
        }
    }

    #[inline]
    fn insert_if_vacant(&mut self, id: u64, val: u32) -> bool {
        if let Ok(idx) = usize::try_from(id) {
            if idx < self.flat.len() {
                if self.flat[idx] == u32::MAX {
                    self.flat[idx] = val;
                    return true;
                }
                return false;
            }
        }
        match self.overflow.entry(id) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(val);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    }

    #[inline]
    fn get(&self, id: u64) -> Option<u32> {
        if let Ok(idx) = usize::try_from(id) {
            if idx < self.flat.len() {
                let v = self.flat[idx];
                return (v != u32::MAX).then_some(v);
            }
        }
        self.overflow.get(&id).copied()
    }
}

struct MftDirNode {
    parent_idx: u32,
    name: Arc<str>,
    modified_unix: u64,
    max_source_mtime: u64,
    subtree_bytes: u64,
    subtree_files: u64,
    subdirs: Vec<u32>,
    /// Only filenames matching `is_marker_filename` (shared `Arc<str>`, zero extra String RAM).
    marker_files: Vec<Arc<str>>,
}

struct MftDiscoveryResult {
    candidates: Vec<DiscoveredCandidate>,
    unmatched_roots: Vec<PathBuf>,
    dirs_visited: usize,
    files_scanned: u64,
}

fn discover_from_mft_records(
    drive_letter: char,
    target_roots: &[PathBuf],
    records: Vec<MftRecordSummary>,
    cancel: &AtomicBool,
) -> Result<MftDiscoveryResult, CleanerError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    let mut max_dir_id = NTFS_ROOT_RECORD_ID;
    let mut dir_count_hint = 16usize;
    for rec in &records {
        if rec.is_dir {
            dir_count_hint += 1;
            if rec.record_id < DirectIdMap::MAX_FLAT_LEN as u64 && rec.record_id > max_dir_id {
                max_dir_id = rec.record_id;
            }
        }
    }

    let drive_prefix: Arc<str> = Arc::from(format!("{drive_letter}:\\"));
    let mut dirs: Vec<MftDirNode> = Vec::with_capacity(dir_count_hint);
    dirs.push(MftDirNode {
        parent_idx: u32::MAX,
        name: drive_prefix,
        modified_unix: 0,
        max_source_mtime: 0,
        subtree_bytes: 0,
        subtree_files: 0,
        subdirs: Vec::new(),
        marker_files: Vec::new(),
    });

    let mut id_to_dir = DirectIdMap::with_max_id(max_dir_id);
    id_to_dir.insert_if_vacant(NTFS_ROOT_RECORD_ID, 0);
    let mut dir_parent_ids: Vec<u64> = Vec::with_capacity(dir_count_hint);
    dir_parent_ids.push(NTFS_ROOT_RECORD_ID);

    // Pass 1: register all directory records (zero String copies — shares `Arc<str>` from MFT).
    for rec in &records {
        if rec.is_dir && rec.record_id != NTFS_ROOT_RECORD_ID {
            let idx = dirs.len() as u32;
            if id_to_dir.insert_if_vacant(rec.record_id, idx) {
                dirs.push(MftDirNode {
                    parent_idx: u32::MAX,
                    name: Arc::clone(&rec.name),
                    modified_unix: rec.modified_unix,
                    max_source_mtime: 0,
                    subtree_bytes: 0,
                    subtree_files: 0,
                    subdirs: Vec::new(),
                    marker_files: Vec::new(),
                });
                dir_parent_ids.push(rec.parent_id);
            }
        }
    }

    // Pass 2: link children to parents.
    for idx in 1..dirs.len() {
        let parent_id = dir_parent_ids[idx];
        if let Some(parent_idx) = id_to_dir.get(parent_id) {
            if parent_idx as usize != idx {
                dirs[idx].parent_idx = parent_idx;
                dirs[parent_idx as usize].subdirs.push(idx as u32);
            }
        }
    }

    // Pass 3: cycle-free BFS topological order from volume root `0`.
    let mut reachable = vec![false; dirs.len()];
    let mut bfs_order = Vec::with_capacity(dirs.len());
    let mut queue = VecDeque::new();
    reachable[0] = true;
    queue.push_back(0u32);
    while let Some(u) = queue.pop_front() {
        bfs_order.push(u);
        let children = std::mem::take(&mut dirs[u as usize].subdirs);
        let mut clean = Vec::with_capacity(children.len());
        for child in children {
            if !reachable[child as usize] {
                reachable[child as usize] = true;
                clean.push(child);
                queue.push_back(child);
            }
        }
        dirs[u as usize].subdirs = clean;
    }

    // Pass 4: attach direct file stats and retain ONLY marker filenames (zero String allocs).
    let mut total_mft_files = 0u64;
    for rec in records {
        if !rec.is_dir {
            if let Some(parent_idx) = id_to_dir.get(rec.parent_id) {
                if reachable[parent_idx as usize] {
                    total_mft_files += 1;
                    let dir = &mut dirs[parent_idx as usize];
                    dir.subtree_bytes = dir.subtree_bytes.saturating_add(rec.size_bytes);
                    dir.subtree_files = dir.subtree_files.saturating_add(1);
                    if rec.modified_unix > dir.max_source_mtime {
                        dir.max_source_mtime = rec.modified_unix;
                    }
                    if is_marker_filename(&rec.name) {
                        dir.marker_files.push(rec.name);
                    }
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    // Pass 5: O(N) bottom-up subtree size & file count aggregation.
    for &u in bfs_order.iter().rev() {
        let parent = dirs[u as usize].parent_idx;
        if parent != u32::MAX {
            let bytes = dirs[u as usize].subtree_bytes;
            let files = dirs[u as usize].subtree_files;
            dirs[parent as usize].subtree_bytes =
                dirs[parent as usize].subtree_bytes.saturating_add(bytes);
            dirs[parent as usize].subtree_files =
                dirs[parent as usize].subtree_files.saturating_add(files);
        }
    }

    // Pass 6: locate each target root in the MFT directory arena and walk top-down with pruning.
    let mut candidates = Vec::new();
    let mut unmatched_roots = Vec::new();
    let mut visited_count = 0usize;

    for target_root in target_roots {
        let Some(root_idx) = resolve_mft_dir_index(&dirs, drive_letter, target_root) else {
            unmatched_roots.push(target_root.clone());
            continue;
        };

        let mut stack: Vec<(u32, PathBuf, usize)> = vec![(root_idx, target_root.clone(), 0)];
        while let Some((dir_idx, dir_path, depth)) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CleanerError::Cancelled);
            }
            visited_count += 1;
            let node = &dirs[dir_idx as usize];

            let mut matched_child_indices: Vec<u32> = Vec::new();
            if !node.subdirs.is_empty() {
                let has_unity = has_mft_unity_markers(&dirs, node);
                if has_unity || !node.marker_files.is_empty() {
                    // Track `(sub_idx, verify)` pairs so polyglot projects (e.g. `package.json` +
                    // `CMakeLists.txt` both claiming `build`) can evaluate stronger verification
                    // rules without being shadowed by an earlier `GitIgnoredOnly` rule.
                    let mut matched_rules: Vec<(u32, ExtraVerify)> = Vec::new();
                    let proj_mtime = if node.max_source_mtime > 0 {
                        node.max_source_mtime
                    } else {
                        node.modified_unix
                    };
                    for &rule in RULES {
                        if !marker_matches_snapshot(rule.marker, &node.marker_files, has_unity) {
                            continue;
                        }
                        for &sub_idx in &node.subdirs {
                            let sub = &dirs[sub_idx as usize];
                            if !rule.folder.matches(&sub.name) {
                                continue;
                            }
                            if matched_rules.iter().any(|&(idx, v)| {
                                idx == sub_idx && (v == ExtraVerify::None || v == rule.verify)
                            }) {
                                continue;
                            }
                            matched_rules.push((sub_idx, rule.verify));
                            if !matched_child_indices.contains(&sub_idx) {
                                matched_child_indices.push(sub_idx);
                            }
                            let art_path = dir_path.join(&*sub.name);
                            candidates.push(DiscoveredCandidate {
                                project_root: dir_path.clone(),
                                artifact_path: art_path,
                                rule,
                                mft_size: Some((sub.subtree_bytes, sub.subtree_files)),
                                discovered_proj_mtime: proj_mtime,
                                discovered_art_mtime: sub.modified_unix,
                            });
                        }
                    }
                }
            }

            if depth < MAX_DEPTH {
                for &sub_idx in &node.subdirs {
                    if matched_child_indices.contains(&sub_idx) {
                        continue;
                    }
                    let sub = &dirs[sub_idx as usize];
                    if should_skip_descent(&sub.name) {
                        continue;
                    }
                    stack.push((sub_idx, dir_path.join(&*sub.name), depth + 1));
                }
            }
        }
    }

    Ok(MftDiscoveryResult {
        candidates,
        unmatched_roots,
        dirs_visited: visited_count,
        files_scanned: total_mft_files,
    })
}

fn resolve_mft_dir_index(dirs: &[MftDirNode], drive_letter: char, target: &Path) -> Option<u32> {
    let norm = normalize_display_path(target);
    let s = norm.to_string_lossy();
    let trimmed = s.trim_end_matches('\\');
    let expected_prefix = format!("{drive_letter}:");
    if trimmed.eq_ignore_ascii_case(&expected_prefix) {
        return Some(0);
    }
    let rest = if trimmed.len() > 3
        && trimmed.as_bytes()[0].eq_ignore_ascii_case(&(drive_letter as u8))
        && trimmed.as_bytes()[1] == b':'
        && trimmed.as_bytes()[2] == b'\\'
    {
        &trimmed[3..]
    } else {
        return None;
    };

    let mut cur = 0u32;
    for seg in rest.split('\\').filter(|s| !s.is_empty()) {
        let next = dirs[cur as usize]
            .subdirs
            .iter()
            .copied()
            .find(|&child| dirs[child as usize].name.eq_ignore_ascii_case(seg))?;
        cur = next;
    }
    Some(cur)
}

fn has_mft_unity_markers(dirs: &[MftDirNode], node: &MftDirNode) -> bool {
    let has_assets = node
        .subdirs
        .iter()
        .any(|&idx| dirs[idx as usize].name.eq_ignore_ascii_case("Assets"));
    if !has_assets {
        return false;
    }
    node.subdirs.iter().any(|&idx| {
        let sub = &dirs[idx as usize];
        sub.name.eq_ignore_ascii_case("ProjectSettings")
            && sub
                .marker_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case("ProjectVersion.txt"))
    })
}

// =============================================================================
// Phase 1B: Parallel Win32 FileFullDirectoryInfo Work-Stealing Discovery
// =============================================================================

#[cfg(windows)]
struct DirHandleGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for DirHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned handle opened by `CreateFileW`.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

// Reusable 8-byte-aligned 64 KiB per-thread buffer for `GetFileInformationByHandleEx(FileFullDirectoryInfo)`,
// avoiding `FindFirstFileExW(FIND_FIRST_EX_LARGE_FETCH)`'s per-directory 64 KiB heap alloc/free
// contention across thousands of small project & artifact directories.
#[cfg(windows)]
std::thread_local! {
    static TLS_PROJECT_ENUM_BUF: std::cell::RefCell<Vec<u64>> =
        std::cell::RefCell::new(vec![0u64; 8192]);
}

#[cfg(windows)]
#[inline]
fn filetime_ticks_to_unix(ticks: i64) -> u64 {
    u64::try_from(ticks)
        .unwrap_or(0)
        .saturating_sub(super::mft::FILETIME_UNIX_EPOCH_DIFF_100NS)
        / super::mft::FILETIME_TICKS_PER_SEC
}

#[cfg(windows)]
#[inline]
fn is_dot_slice(units: &[u16]) -> bool {
    matches!(units, [c] if *c == b'.' as u16)
        || matches!(units, [c1, c2] if *c1 == b'.' as u16 && *c2 == b'.' as u16)
}

#[cfg(windows)]
#[inline]
fn wide_name_slice(buf: &[u16]) -> &[u16] {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..len]
}

/// Decodes a UTF-16 filename slice to `String` with a zero-intermediate stack fast-path for pure ASCII.
#[cfg(windows)]
#[inline]
fn decode_wide_to_string_fast(units: &[u16]) -> String {
    let mut ascii = [0u8; 260];
    if units.len() <= ascii.len() {
        let mut all_ascii = true;
        for (dst, &u) in ascii[..units.len()].iter_mut().zip(units) {
            if u >= 0x80 {
                all_ascii = false;
                break;
            }
            *dst = u as u8;
        }
        if all_ascii {
            if let Ok(s) = std::str::from_utf8(&ascii[..units.len()]) {
                return s.to_owned();
            }
        }
    }
    String::from_utf16_lossy(units)
}

/// Decodes a directory UTF-16 name slice to `(String, Option<Box<[u16]>>)`, preserving raw UTF-16
/// code units only if unpaired surrogates prevent lossless UTF-8 round-tripping.
#[cfg(windows)]
#[inline]
fn decode_wide_dir_name_fast(units: &[u16]) -> (String, Option<Box<[u16]>>) {
    let mut ascii = [0u8; 260];
    if units.len() <= ascii.len() {
        let mut all_ascii = true;
        for (dst, &u) in ascii[..units.len()].iter_mut().zip(units) {
            if u >= 0x80 {
                all_ascii = false;
                break;
            }
            *dst = u as u8;
        }
        if all_ascii {
            if let Ok(s) = std::str::from_utf8(&ascii[..units.len()]) {
                return (s.to_owned(), None);
            }
        }
    }
    match String::from_utf16(units) {
        Ok(s) => (s, None),
        Err(_) => (String::from_utf16_lossy(units), Some(units.into())),
    }
}

/// Encodes `path` into an extended-length UTF-16 buffer (`\\?\C:\...` or `\\?\UNC\server\share\...`)
/// without trailing NUL, ready for in-place child/NUL appending.
#[cfg(windows)]
fn to_extended_wide_dir_base(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    const SLASH: u16 = b'/' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    let mut it = path
        .as_os_str()
        .encode_wide()
        .map(|u| if u == SLASH { BACKSLASH } else { u });
    let mut head = [0u16; 4];
    let mut head_len = 0usize;
    for slot in &mut head {
        if let Some(u) = it.next() {
            *slot = u;
            head_len += 1;
        } else {
            break;
        }
    }

    let mut wide = Vec::with_capacity(path.as_os_str().len() + 16);
    if head_len == 4 && head == EXT_PREFIX {
        wide.extend_from_slice(&head);
    } else if head_len >= 2 && head[0] == BACKSLASH && head[1] == BACKSLASH {
        wide.extend_from_slice(&UNC_PREFIX);
        wide.extend_from_slice(&head[2..head_len]);
    } else {
        wide.extend_from_slice(&EXT_PREFIX);
        wide.extend_from_slice(&head[..head_len]);
    }
    wide.extend(it);
    wide
}

#[cfg(windows)]
fn wide_dir_to_display_string(wide: &[u16]) -> String {
    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if let Some(rest) = wide.strip_prefix(&UNC_PREFIX) {
        let mut s = String::with_capacity(rest.len() + 2);
        s.push_str(r"\\");
        s.push_str(&String::from_utf16_lossy(rest));
        s
    } else if let Some(rest) = wide.strip_prefix(&EXT_PREFIX) {
        String::from_utf16_lossy(rest)
    } else {
        String::from_utf16_lossy(wide)
    }
}

#[cfg(windows)]
fn wide_dir_to_pathbuf(wide: &[u16]) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    const UNC_PREFIX: [u16; 8] = [
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    if let Some(rest) = wide.strip_prefix(&UNC_PREFIX) {
        let mut out = Vec::with_capacity(rest.len() + 2);
        out.push(b'\\' as u16);
        out.push(b'\\' as u16);
        out.extend_from_slice(rest);
        PathBuf::from(OsString::from_wide(&out))
    } else if let Some(rest) = wide.strip_prefix(&EXT_PREFIX) {
        PathBuf::from(OsString::from_wide(rest))
    } else {
        PathBuf::from(OsString::from_wide(wide))
    }
}

#[cfg(windows)]
fn is_handle_reparse_point(handle: windows::Win32::Foundation::HANDLE) -> bool {
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open Win32 handle and `info` is a stack out-struct.
    if unsafe { GetFileInformationByHandle(handle, &mut info) }.is_ok() {
        (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    } else {
        true
    }
}

struct Win32WalkCtx<'a, F: Fn(ProjectScanStreamEvent) + Sync> {
    cancel: &'a AtomicBool,
    dirs_visited: &'a AtomicUsize,
    files_scanned: &'a AtomicU64,
    limited: &'a AtomicBool,
    projects_found: AtomicUsize,
    artifacts_found: AtomicUsize,
    candidates: Mutex<Vec<DiscoveredCandidate>>,
    started: Instant,
    engine: ProjectScanEngine,
    on_event: &'a F,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal parallel walker helper sharing scan atomics and streaming callback"
)]
fn discover_win32_parallel<F: Fn(ProjectScanStreamEvent) + Sync>(
    roots: &[PathBuf],
    cancel: &AtomicBool,
    dirs_visited: &AtomicUsize,
    files_scanned: &AtomicU64,
    limited: &AtomicBool,
    started: Instant,
    engine: ProjectScanEngine,
    on_event: &F,
) -> Result<Vec<DiscoveredCandidate>, CleanerError> {
    let ctx = Win32WalkCtx {
        cancel,
        dirs_visited,
        files_scanned,
        limited,
        projects_found: AtomicUsize::new(0),
        artifacts_found: AtomicUsize::new(0),
        candidates: Mutex::new(Vec::new()),
        started,
        engine,
        on_event,
    };

    #[cfg(windows)]
    {
        if roots.len() > 1 {
            roots.par_iter().for_each(|root| {
                let mut wide = to_extended_wide_dir_base(root);
                walk_dir_parallel_wide(&mut wide, 0, &ctx);
            });
        } else if let Some(root) = roots.first() {
            let mut wide = to_extended_wide_dir_base(root);
            walk_dir_parallel_wide(&mut wide, 0, &ctx);
        }
    }

    #[cfg(not(windows))]
    {
        if roots.len() > 1 {
            roots.par_iter().for_each(|root| {
                walk_dir_parallel(root, 0, &ctx);
            });
        } else if let Some(root) = roots.first() {
            walk_dir_parallel(root, 0, &ctx);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    Ok(ctx
        .candidates
        .into_inner()
        .unwrap_or_else(|e| e.into_inner()))
}

#[cfg(windows)]
struct DirectDirWide {
    name: String,
    raw_wide: Option<Box<[u16]>>,
    modified_unix: u64,
}

#[cfg(windows)]
#[inline]
fn append_wide_dir_child(wide_dir: &mut Vec<u16>, sub: &DirectDirWide) {
    const BACKSLASH: u16 = b'\\' as u16;
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    if let Some(raw) = &sub.raw_wide {
        wide_dir.extend_from_slice(raw);
    } else if sub.name.is_ascii() {
        wide_dir.extend(sub.name.bytes().map(u16::from));
    } else {
        wide_dir.extend(sub.name.encode_utf16());
    }
}

#[cfg(windows)]
struct DirSnapshotWide {
    direct_files: Vec<String>,
    direct_dirs: Vec<DirectDirWide>,
    file_count: u64,
    max_source_mtime: u64,
}

/// Lists direct non-reparse marker files & subdirectories of `wide_dir` using native Win32
/// `CreateFileW(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)` +
/// `GetFileInformationByHandleEx(FileFullDirectoryInfo)` into a reusable thread-local 64 KiB
/// buffer, allocating zero `String`s for 99.9% of files. Falls back cleanly to `FindFirstFileExW`
/// on exotic filesystems (never on reparse points).
#[cfg(windows)]
fn read_dir_snapshot_wide(
    wide_dir: &mut Vec<u16>,
    cancel: &AtomicBool,
    check_reparse_root: bool,
) -> Option<DirSnapshotWide> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileFullDirectoryInfo, GetFileInformationByHandleEx,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let base_len = wide_dir.len();
    wide_dir.push(0);

    // SAFETY: `wide_dir` is NUL-terminated UTF-16 (`\\?\...`).
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_dir.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => DirHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return None;
        }
    };
    wide_dir.truncate(base_len);

    if check_reparse_root && is_handle_reparse_point(handle.0) {
        return None;
    }

    let mut direct_files = Vec::new();
    let mut direct_dirs = Vec::new();
    let mut file_count = 0u64;
    let mut max_source_mtime = 0u64;
    let mut fallback_needed = false;
    let mut cancelled = false;

    TLS_PROJECT_ENUM_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let buf_bytes = buf.len() * std::mem::size_of::<u64>();
        let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        let mut first_batch = true;
        let mut iter_count = 0u32;

        loop {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                return;
            }

            // SAFETY: `handle.0` is a live directory handle and `buf` is 8-byte aligned with
            // capacity `buf_bytes`.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes as u32,
                )
            };
            if ok.is_err() {
                if first_batch {
                    // SAFETY: plain thread-local error query immediately after failed Win32 call.
                    let err = unsafe { GetLastError() };
                    if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                        fallback_needed = true;
                    }
                }
                break;
            }
            first_batch = false;

            let base_ptr = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
            while offset + struct_size <= buf_bytes {
                if (iter_count & 63) == 0 && cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    return;
                }
                iter_count = iter_count.wrapping_add(1);

                // SAFETY: `offset + size_of::<FILE_FULL_DIR_INFO>() <= buf_bytes`; read unaligned for safety.
                let info = unsafe {
                    std::ptr::read_unaligned(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>())
                };
                let name_byte_len = info.FileNameLength as usize;
                let name_start = offset + name_field_off;
                if name_start.saturating_add(name_byte_len) > buf_bytes {
                    break;
                }
                let u16_len = name_byte_len / 2;
                // SAFETY: `name_start + u16_len * 2 <= buf_bytes` and `FileName` is 2-byte aligned.
                let name_wide = unsafe {
                    std::slice::from_raw_parts(base_ptr.add(name_start).cast::<u16>(), u16_len)
                };

                if !is_dot_slice(name_wide) {
                    let attrs = info.FileAttributes;
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        let mtime = filetime_ticks_to_unix(info.LastWriteTime);
                        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                            let (name, raw_wide) = decode_wide_dir_name_fast(name_wide);
                            direct_dirs.push(DirectDirWide {
                                name,
                                raw_wide,
                                modified_unix: mtime,
                            });
                        } else {
                            file_count += 1;
                            if mtime > max_source_mtime {
                                max_source_mtime = mtime;
                            }
                            if is_marker_filename_wide(name_wide) {
                                direct_files.push(decode_wide_to_string_fast(name_wide));
                            }
                        }
                    }
                }

                let step = info.NextEntryOffset as usize;
                if step == 0 {
                    break;
                }
                offset = match offset.checked_add(step) {
                    Some(next) if next < buf_bytes => next,
                    _ => break,
                };
            }
        }
    });

    if cancelled {
        return None;
    }

    if fallback_needed {
        // Never fall back to `FindFirstFileExW` on a reparse point (junction/symlink safety).
        let is_reparse_dir = is_handle_reparse_point(handle.0);
        drop(handle);
        if is_reparse_dir {
            return None;
        }
        return read_dir_snapshot_find_wide(wide_dir, cancel);
    }

    drop(handle);
    Some(DirSnapshotWide {
        direct_files,
        direct_dirs,
        file_count,
        max_source_mtime,
    })
}

/// Fallback Win32 `FindFirstFileExW` directory snapshot when `FileFullDirectoryInfo` is not
/// supported by a virtual or legacy filesystem.
#[cfg(windows)]
fn read_dir_snapshot_find_wide(
    wide_dir: &mut Vec<u16>,
    cancel: &AtomicBool,
) -> Option<DirSnapshotWide> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    use super::mft::filetime_to_unix_secs;
    use super::scanner::{is_dot_or_dotdot, FindHandleGuard};

    const BACKSLASH: u16 = b'\\' as u16;
    const STAR: u16 = b'*' as u16;

    let base_len = wide_dir.len();
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    wide_dir.push(STAR);
    wide_dir.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(wide_dir.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return None;
        }
    };
    wide_dir.truncate(base_len);

    let mut direct_files = Vec::new();
    let mut direct_dirs = Vec::new();
    let mut file_count = 0u64;
    let mut max_source_mtime = 0u64;
    let mut iter_count = 0u32;

    loop {
        if (iter_count & 63) == 0 && cancel.load(Ordering::Relaxed) {
            return None;
        }
        iter_count = iter_count.wrapping_add(1);
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                let ft = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
                    | (data.ftLastWriteTime.dwLowDateTime as u64);
                let mtime = filetime_to_unix_secs(ft);
                let name_wide = wide_name_slice(&data.cFileName);
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    let (name, raw_wide) = decode_wide_dir_name_fast(name_wide);
                    direct_dirs.push(DirectDirWide {
                        name,
                        raw_wide,
                        modified_unix: mtime,
                    });
                } else {
                    file_count += 1;
                    if mtime > max_source_mtime {
                        max_source_mtime = mtime;
                    }
                    if is_marker_filename_wide(name_wide) {
                        direct_files.push(decode_wide_to_string_fast(name_wide));
                    }
                }
            }
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }

    Some(DirSnapshotWide {
        direct_files,
        direct_dirs,
        file_count,
        max_source_mtime,
    })
}

#[cfg(windows)]
fn walk_dir_parallel_wide<F: Fn(ProjectScanStreamEvent) + Sync>(
    wide_dir: &mut Vec<u16>,
    depth: usize,
    ctx: &Win32WalkCtx<'_, F>,
) {
    if ctx.cancel.load(Ordering::Relaxed) {
        return;
    }
    let visited = ctx.dirs_visited.fetch_add(1, Ordering::Relaxed) + 1;
    if visited > MAX_DIRECTORIES {
        ctx.limited.store(true, Ordering::Relaxed);
        return;
    }

    let Some(snap) = read_dir_snapshot_wide(wide_dir, ctx.cancel, depth == 0) else {
        return;
    };
    let total_files = if snap.file_count > 0 {
        ctx.files_scanned
            .fetch_add(snap.file_count, Ordering::Relaxed)
            + snap.file_count
    } else {
        ctx.files_scanned.load(Ordering::Relaxed)
    };

    if visited == 1 || visited.is_multiple_of(128) {
        (ctx.on_event)(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
            progress: ProjectScanProgress {
                phase: "Discovering projects",
                dirs_visited: visited,
                projects_found: ctx.projects_found.load(Ordering::Relaxed),
                artifacts_found: ctx.artifacts_found.load(Ordering::Relaxed),
                artifacts_measured: 0,
                bytes_found: 0,
                current_path: wide_dir_to_display_string(wide_dir),
                elapsed_ms: ctx.started.elapsed().as_millis() as u64,
            },
            engine: ctx.engine,
            files_scanned: total_files,
        }));
    }

    let mut matched_dir_indices: Vec<usize> = Vec::new();
    let mut local_candidates: Vec<DiscoveredCandidate> = Vec::new();

    if !snap.direct_dirs.is_empty() {
        let maybe_unity = snap
            .direct_dirs
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case("Assets"))
            && snap
                .direct_dirs
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case("ProjectSettings"));

        let mut dir_path_cache: Option<PathBuf> = None;
        let has_unity = maybe_unity && {
            let dp = dir_path_cache.get_or_insert_with(|| wide_dir_to_pathbuf(wide_dir));
            is_plain_file(&dp.join("ProjectSettings").join("ProjectVersion.txt"))
        };

        if has_unity || !snap.direct_files.is_empty() {
            let mut matched_rules: Vec<(usize, ExtraVerify)> = Vec::new();
            for &rule in RULES {
                if !marker_matches_snapshot(rule.marker, &snap.direct_files, has_unity) {
                    continue;
                }
                for (sub_i, sub) in snap.direct_dirs.iter().enumerate() {
                    if !rule.folder.matches(&sub.name) {
                        continue;
                    }
                    if matched_rules.iter().any(|&(idx, v)| {
                        idx == sub_i && (v == ExtraVerify::None || v == rule.verify)
                    }) {
                        continue;
                    }
                    matched_rules.push((sub_i, rule.verify));
                    if !matched_dir_indices.contains(&sub_i) {
                        matched_dir_indices.push(sub_i);
                    }
                    let dp = dir_path_cache.get_or_insert_with(|| wide_dir_to_pathbuf(wide_dir));
                    local_candidates.push(DiscoveredCandidate {
                        project_root: dp.clone(),
                        artifact_path: dp.join(&sub.name),
                        rule,
                        mft_size: None,
                        discovered_proj_mtime: snap.max_source_mtime,
                        discovered_art_mtime: sub.modified_unix,
                    });
                }
            }
        }
    }

    if !local_candidates.is_empty() {
        ctx.projects_found.fetch_add(1, Ordering::Relaxed);
        ctx.artifacts_found
            .fetch_add(matched_dir_indices.len(), Ordering::Relaxed);
        if let Ok(mut guard) = ctx.candidates.lock() {
            guard.extend(local_candidates);
        }
    }

    let mut children: Vec<DirectDirWide> = Vec::new();
    let mut skipped_by_depth = false;
    for (sub_i, sub) in snap.direct_dirs.into_iter().enumerate() {
        if matched_dir_indices.contains(&sub_i) || should_skip_descent(&sub.name) {
            continue;
        }
        if depth < MAX_DEPTH {
            children.push(sub);
        } else {
            skipped_by_depth = true;
        }
    }
    if skipped_by_depth {
        ctx.limited.store(true, Ordering::Relaxed);
    }

    if children.is_empty() || ctx.cancel.load(Ordering::Relaxed) {
        return;
    }

    // Fan out across Rayon workers near the top of the tree (depth < 4) or on wide directories
    // (>= 8 subdirs). Deep small folders traverse sequentially in-place, reusing `wide_dir` with
    // zero per-subdir path allocations or UTF-8 <-> UTF-16 transcoding.
    let parallelize = (depth < 4 && children.len() > 1) || children.len() >= 8;
    if parallelize {
        let parent_wide: &[u16] = wide_dir.as_slice();
        children.into_par_iter().for_each(|sub| {
            let extra = sub
                .raw_wide
                .as_ref()
                .map_or(sub.name.len(), |r| r.len());
            let mut child_wide = Vec::with_capacity(parent_wide.len() + extra + 8);
            child_wide.extend_from_slice(parent_wide);
            append_wide_dir_child(&mut child_wide, &sub);
            walk_dir_parallel_wide(&mut child_wide, depth + 1, ctx);
        });
    } else {
        let base_len = wide_dir.len();
        for sub in children {
            append_wide_dir_child(wide_dir, &sub);
            walk_dir_parallel_wide(wide_dir, depth + 1, ctx);
            wide_dir.truncate(base_len);
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
        }
    }
}

#[cfg(not(windows))]
struct DirSnapshot {
    direct_files: Vec<String>,
    /// `(name, modified_unix)`
    direct_dirs: Vec<(String, u64)>,
    file_count: u64,
    max_source_mtime: u64,
}

#[cfg(not(windows))]
fn read_dir_snapshot_fast(dir: &Path, cancel: &AtomicBool) -> Option<DirSnapshot> {
    let read_dir = std::fs::read_dir(dir).ok()?;
    let mut direct_files = Vec::new();
    let mut direct_dirs = Vec::new();
    let mut file_count = 0u64;
    let mut max_source_mtime = 0u64;

    for entry in read_dir.flatten() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if is_reparse(&meta) {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        if meta.is_dir() {
            direct_dirs.push((name, mtime));
        } else if meta.is_file() {
            file_count += 1;
            if mtime > max_source_mtime {
                max_source_mtime = mtime;
            }
            if is_marker_filename(&name) {
                direct_files.push(name);
            }
        }
    }

    Some(DirSnapshot {
        direct_files,
        direct_dirs,
        file_count,
        max_source_mtime,
    })
}

#[cfg(not(windows))]
fn walk_dir_parallel<F: Fn(ProjectScanStreamEvent) + Sync>(
    dir: &Path,
    depth: usize,
    ctx: &Win32WalkCtx<'_, F>,
) {
    if ctx.cancel.load(Ordering::Relaxed) {
        return;
    }
    let visited = ctx.dirs_visited.fetch_add(1, Ordering::Relaxed) + 1;
    if visited > MAX_DIRECTORIES {
        ctx.limited.store(true, Ordering::Relaxed);
        return;
    }

    let Some(snap) = read_dir_snapshot_fast(dir, ctx.cancel) else {
        return;
    };
    let total_files = ctx
        .files_scanned
        .fetch_add(snap.file_count, Ordering::Relaxed)
        + snap.file_count;

    if visited == 1 || visited.is_multiple_of(128) {
        (ctx.on_event)(ProjectScanStreamEvent::Progress(ProjectStreamProgress {
            progress: ProjectScanProgress {
                phase: "Discovering projects",
                dirs_visited: visited,
                projects_found: ctx.projects_found.load(Ordering::Relaxed),
                artifacts_found: ctx.artifacts_found.load(Ordering::Relaxed),
                artifacts_measured: 0,
                bytes_found: 0,
                current_path: dir.to_string_lossy().into_owned(),
                elapsed_ms: ctx.started.elapsed().as_millis() as u64,
            },
            engine: ctx.engine,
            files_scanned: total_files,
        }));
    }

    let mut matched_dir_indices: Vec<usize> = Vec::new();
    let mut local_candidates: Vec<DiscoveredCandidate> = Vec::new();

    if !snap.direct_dirs.is_empty() {
        let has_unity = snap
            .direct_dirs
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("Assets"))
            && snap
                .direct_dirs
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("ProjectSettings"))
            && is_plain_file(&dir.join("ProjectSettings").join("ProjectVersion.txt"));

        if has_unity || !snap.direct_files.is_empty() {
            let mut matched_rules: Vec<(usize, ExtraVerify)> = Vec::new();
            for &rule in RULES {
                if !marker_matches_snapshot(rule.marker, &snap.direct_files, has_unity) {
                    continue;
                }
                for (sub_i, (sub_name, sub_mtime)) in snap.direct_dirs.iter().enumerate() {
                    if !rule.folder.matches(sub_name) {
                        continue;
                    }
                    if matched_rules.iter().any(|&(idx, v)| {
                        idx == sub_i && (v == ExtraVerify::None || v == rule.verify)
                    }) {
                        continue;
                    }
                    matched_rules.push((sub_i, rule.verify));
                    if !matched_dir_indices.contains(&sub_i) {
                        matched_dir_indices.push(sub_i);
                    }
                    local_candidates.push(DiscoveredCandidate {
                        project_root: dir.to_path_buf(),
                        artifact_path: dir.join(sub_name),
                        rule,
                        mft_size: None,
                        discovered_proj_mtime: snap.max_source_mtime,
                        discovered_art_mtime: *sub_mtime,
                    });
                }
            }
        }
    }

    if !local_candidates.is_empty() {
        ctx.projects_found.fetch_add(1, Ordering::Relaxed);
        ctx.artifacts_found
            .fetch_add(matched_dir_indices.len(), Ordering::Relaxed);
        if let Ok(mut guard) = ctx.candidates.lock() {
            guard.extend(local_candidates);
        }
    }

    let mut children: Vec<PathBuf> = Vec::new();
    let mut skipped_by_depth = false;
    for (sub_i, (sub_name, _)) in snap.direct_dirs.into_iter().enumerate() {
        if matched_dir_indices.contains(&sub_i) || should_skip_descent(&sub_name) {
            continue;
        }
        if depth < MAX_DEPTH {
            children.push(dir.join(sub_name));
        } else {
            skipped_by_depth = true;
        }
    }
    if skipped_by_depth {
        ctx.limited.store(true, Ordering::Relaxed);
    }

    if children.len() > 1 {
        children.par_iter().for_each(|child| {
            walk_dir_parallel(child, depth + 1, ctx);
        });
    } else if let Some(child) = children.first() {
        walk_dir_parallel(child, depth + 1, ctx);
    }
}

// =============================================================================
// Phase 2B Helper: Zero-Alloc Parallel Win32 FileFullDirectoryInfo Artifact Tree Sizer
// =============================================================================

/// Parallel Win32 `FileFullDirectoryInfo` tree sizer that accumulates `(bytes, files)` without
/// allocating `String` filenames or `PathBuf`s, never crosses reparse points (even if `dir`
/// itself is a junction/symlink), and honors `cancel`.
fn measure_dir_tree_fast(dir: &Path, cancel: &AtomicBool) -> (u64, u64) {
    if cancel.load(Ordering::Relaxed) {
        return (0, 0);
    }

    #[cfg(windows)]
    {
        let mut wide_dir = to_extended_wide_dir_base(dir);
        measure_dir_tree_wide(&mut wide_dir, 0, cancel)
    }

    #[cfg(not(windows))]
    {
        let Ok(root_meta) = std::fs::symlink_metadata(dir) else {
            return (0, 0);
        };
        if is_reparse(&root_meta) || !root_meta.is_dir() {
            return (0, 0);
        }
        measure_dir_tree_heap(dir, cancel)
    }
}

/// Counts a directory tree with an explicit heap stack. Used once a Win32 walk gets deep
/// enough that another recursive call could overflow the scan thread.
fn measure_dir_tree_heap(dir: &Path, cancel: &AtomicBool) -> (u64, u64) {
    let mut stack = vec![dir.to_path_buf()];
    let mut bytes = 0u64;
    let mut files = 0u64;
    while let Some(current) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_reparse(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                files += 1;
            }
        }
    }
    (bytes, files)
}

#[cfg(windows)]
fn path_from_wide(wide: &[u16]) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    PathBuf::from(OsString::from_wide(wide))
}

/// One directory listing via `FileFullDirectoryInfo` (sizes included, no per-file `stat`).
#[cfg(windows)]
fn list_measure_level(
    wide_dir: &mut Vec<u16>,
    cancel: &AtomicBool,
) -> (u64, u64, Vec<Box<[u16]>>, bool) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileFullDirectoryInfo, GetFileInformationByHandleEx,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let base_len = wide_dir.len();
    wide_dir.push(0);
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_dir.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => DirHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (0, 0, Vec::new(), false);
        }
    };
    wide_dir.truncate(base_len);
    if is_handle_reparse_point(handle.0) {
        return (0, 0, Vec::new(), false);
    }

    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut subdirs: Vec<Box<[u16]>> = Vec::new();
    let mut fallback = false;
    TLS_PROJECT_ENUM_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let buf_bytes = buf.len() * std::mem::size_of::<u64>();
        let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        let mut first_batch = true;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes as u32,
                )
            };
            if ok.is_err() {
                if first_batch {
                    let err = unsafe { GetLastError() };
                    if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                        fallback = true;
                    }
                }
                break;
            }
            first_batch = false;
            let base_ptr = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
            while offset + struct_size <= buf_bytes {
                let info = unsafe {
                    std::ptr::read_unaligned(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>())
                };
                let name_byte_len = info.FileNameLength as usize;
                let name_start = offset + name_field_off;
                if name_start.saturating_add(name_byte_len) > buf_bytes {
                    break;
                }
                let name_wide = unsafe {
                    std::slice::from_raw_parts(
                        base_ptr.add(name_start).cast::<u16>(),
                        name_byte_len / 2,
                    )
                };
                if !is_dot_slice(name_wide) {
                    let attrs = info.FileAttributes;
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                            subdirs.push(name_wide.into());
                        } else {
                            bytes = bytes.saturating_add(u64::try_from(info.EndOfFile).unwrap_or(0));
                            files += 1;
                        }
                    }
                }
                let step = info.NextEntryOffset as usize;
                if step == 0 {
                    break;
                }
                offset = match offset.checked_add(step) {
                    Some(next) if next < buf_bytes => next,
                    _ => break,
                };
            }
        }
    });
    (bytes, files, subdirs, fallback)
}

/// Deep artifact trees stay on `FileFullDirectoryInfo`, but the walk is a heap stack.
/// Wide directories fan out once; workers do not recurse, so `node_modules` cannot blow the stack.
#[cfg(windows)]
fn measure_fast_iter(start: &[u16], cancel: &AtomicBool, parallel: bool) -> (u64, u64) {
    const BACKSLASH: u16 = b'\\' as u16;
    let mut stack = vec![start.to_vec()];
    let mut total_b = 0u64;
    let mut total_f = 0u64;
    while let Some(mut dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let (bytes, files, subdirs, fallback) = list_measure_level(&mut dir, cancel);
        if fallback {
            let (b, f) = measure_dir_tree_find_wide(&mut dir, 0, cancel);
            total_b = total_b.saturating_add(b);
            total_f = total_f.saturating_add(f);
            continue;
        }
        total_b = total_b.saturating_add(bytes);
        total_f = total_f.saturating_add(files);
        if subdirs.is_empty() {
            continue;
        }
        let fan_out = parallel && subdirs.len() >= 8;
        if fan_out {
            let parent = dir;
            let (b, f) = subdirs
                .into_par_iter()
                .map(|sub| {
                    let mut child = Vec::with_capacity(parent.len() + sub.len() + 1);
                    child.extend_from_slice(&parent);
                    if child.last() != Some(&BACKSLASH) {
                        child.push(BACKSLASH);
                    }
                    child.extend_from_slice(&sub);
                    measure_fast_iter(&child, cancel, false)
                })
                .reduce(
                    || (0u64, 0u64),
                    |(b1, f1), (b2, f2)| (b1.saturating_add(b2), f1.saturating_add(f2)),
                );
            total_b = total_b.saturating_add(b);
            total_f = total_f.saturating_add(f);
        } else {
            for sub in subdirs {
                let mut child = Vec::with_capacity(dir.len() + sub.len() + 1);
                child.extend_from_slice(&dir);
                if child.last() != Some(&BACKSLASH) {
                    child.push(BACKSLASH);
                }
                child.extend_from_slice(&sub);
                stack.push(child);
            }
        }
    }
    (total_b, total_f)
}

#[cfg(windows)]
fn measure_dir_tree_wide(wide_dir: &mut Vec<u16>, depth: u32, cancel: &AtomicBool) -> (u64, u64) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileFullDirectoryInfo, GetFileInformationByHandleEx,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    const BACKSLASH: u16 = b'\\' as u16;

    if cancel.load(Ordering::Relaxed) {
        return (0, 0);
    }
    if depth >= 8 {
        return measure_fast_iter(wide_dir, cancel, true);
    }

    let base_len = wide_dir.len();
    wide_dir.push(0);

    // SAFETY: `wide_dir` is NUL-terminated UTF-16 (`\\?\...`).
    let handle = match unsafe {
        CreateFileW(
            PCWSTR(wide_dir.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    } {
        Ok(h) if !h.is_invalid() => DirHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (0, 0);
        }
    };
    wide_dir.truncate(base_len);

    // Guarantee we never traverse into a reparse point even if passed directly as the root.
    if depth == 0 && is_handle_reparse_point(handle.0) {
        return (0, 0);
    }

    let mut direct_bytes = 0u64;
    let mut direct_files = 0u64;
    let mut subdirs: Vec<Box<[u16]>> = Vec::new();
    let mut fallback_needed = false;

    TLS_PROJECT_ENUM_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        let buf_bytes = buf.len() * std::mem::size_of::<u64>();
        let name_field_off = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
        let mut first_batch = true;
        let mut iter_count = 0u32;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return;
            }

            // SAFETY: `handle.0` is an open directory handle and `buf` is 8-byte aligned with
            // capacity `buf_bytes`.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FileFullDirectoryInfo,
                    buf.as_mut_ptr().cast::<c_void>(),
                    buf_bytes as u32,
                )
            };
            if ok.is_err() {
                if first_batch {
                    // SAFETY: plain thread-local error query immediately after failed Win32 call.
                    let err = unsafe { GetLastError() };
                    if err != ERROR_NO_MORE_FILES && err != ERROR_HANDLE_EOF {
                        fallback_needed = true;
                    }
                }
                break;
            }
            first_batch = false;

            let base_ptr = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            let struct_size = std::mem::size_of::<FILE_FULL_DIR_INFO>();
            while offset + struct_size <= buf_bytes {
                if (iter_count & 127) == 0 && cancel.load(Ordering::Relaxed) {
                    return;
                }
                iter_count = iter_count.wrapping_add(1);

                // SAFETY: `offset + size_of::<FILE_FULL_DIR_INFO>() <= buf_bytes`; read unaligned for safety.
                let info = unsafe {
                    std::ptr::read_unaligned(base_ptr.add(offset).cast::<FILE_FULL_DIR_INFO>())
                };
                let name_byte_len = info.FileNameLength as usize;
                let name_start = offset + name_field_off;
                if name_start.saturating_add(name_byte_len) > buf_bytes {
                    break;
                }
                let u16_len = name_byte_len / 2;
                // SAFETY: `name_start + u16_len * 2 <= buf_bytes` and `FileName` is 2-byte aligned.
                let name_wide = unsafe {
                    std::slice::from_raw_parts(base_ptr.add(name_start).cast::<u16>(), u16_len)
                };

                if !is_dot_slice(name_wide) {
                    let attrs = info.FileAttributes;
                    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                            subdirs.push(name_wide.into());
                        } else {
                            let size = u64::try_from(info.EndOfFile).unwrap_or(0);
                            direct_bytes = direct_bytes.saturating_add(size);
                            direct_files += 1;
                        }
                    }
                }

                let step = info.NextEntryOffset as usize;
                if step == 0 {
                    break;
                }
                offset = match offset.checked_add(step) {
                    Some(next) if next < buf_bytes => next,
                    _ => break,
                };
            }
        }
    });

    if fallback_needed {
        let is_reparse_dir = is_handle_reparse_point(handle.0);
        drop(handle);
        if is_reparse_dir {
            return (0, 0);
        }
        return measure_dir_tree_find_wide(wide_dir, depth, cancel);
    }
    drop(handle);

    if cancel.load(Ordering::Relaxed) || subdirs.is_empty() {
        return (direct_bytes, direct_files);
    }

    let next_depth = depth.saturating_add(1);
    let parallelize = (depth < 3 && subdirs.len() > 1) || subdirs.len() >= 8;
    let (sub_bytes, sub_files) = if parallelize {
        let parent_wide: &[u16] = wide_dir.as_slice();
        subdirs
            .into_par_iter()
            .map(|sub_wide| {
                let mut child_wide = Vec::with_capacity(parent_wide.len() + sub_wide.len() + 8);
                child_wide.extend_from_slice(parent_wide);
                if child_wide.last() != Some(&BACKSLASH) {
                    child_wide.push(BACKSLASH);
                }
                child_wide.extend_from_slice(&sub_wide);
                measure_dir_tree_wide(&mut child_wide, next_depth, cancel)
            })
            .reduce(
                || (0u64, 0u64),
                |(b1, f1), (b2, f2)| (b1.saturating_add(b2), f1.saturating_add(f2)),
            )
    } else {
        let mut acc_b = 0u64;
        let mut acc_f = 0u64;
        for sub_wide in subdirs {
            if wide_dir.last() != Some(&BACKSLASH) {
                wide_dir.push(BACKSLASH);
            }
            wide_dir.extend_from_slice(&sub_wide);
            let (sb, sf) = measure_dir_tree_wide(wide_dir, next_depth, cancel);
            wide_dir.truncate(base_len);
            acc_b = acc_b.saturating_add(sb);
            acc_f = acc_f.saturating_add(sf);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
        }
        (acc_b, acc_f)
    };

    (
        direct_bytes.saturating_add(sub_bytes),
        direct_files.saturating_add(sub_files),
    )
}

/// Fallback Win32 `FindFirstFileExW` tree sizer when `FileFullDirectoryInfo` is unavailable.
#[cfg(windows)]
fn measure_dir_tree_find_wide(
    wide_dir: &mut Vec<u16>,
    depth: u32,
    cancel: &AtomicBool,
) -> (u64, u64) {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        WIN32_FIND_DATAW,
    };

    use super::scanner::{is_dot_or_dotdot, FindHandleGuard};

    const BACKSLASH: u16 = b'\\' as u16;
    const STAR: u16 = b'*' as u16;

    if depth >= 8 {
        return measure_dir_tree_heap(&path_from_wide(wide_dir), cancel);
    }

    let base_len = wide_dir.len();
    if wide_dir.last() != Some(&BACKSLASH) {
        wide_dir.push(BACKSLASH);
    }
    wide_dir.push(STAR);
    wide_dir.push(0);

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW` out-struct.
    let handle = match unsafe {
        FindFirstFileExW(
            PCWSTR(wide_dir.as_ptr()),
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast::<c_void>(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    } {
        Ok(h) if !h.is_invalid() => FindHandleGuard(h),
        _ => {
            wide_dir.truncate(base_len);
            return (0, 0);
        }
    };
    wide_dir.truncate(base_len);

    let mut direct_bytes = 0u64;
    let mut direct_files = 0u64;
    let mut subdirs: Vec<Box<[u16]>> = Vec::new();
    let mut iter_count = 0u32;

    loop {
        iter_count = iter_count.wrapping_add(1);
        if iter_count.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
            return (direct_bytes, direct_files);
        }
        if !is_dot_or_dotdot(&data.cFileName) {
            let attrs = data.dwFileAttributes;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                    subdirs.push(wide_name_slice(&data.cFileName).into());
                } else {
                    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                    direct_bytes = direct_bytes.saturating_add(size);
                    direct_files += 1;
                }
            }
        }
        // SAFETY: `handle.0` is a live `FindFirstFileExW` handle and `data` is a valid out-struct.
        if unsafe { FindNextFileW(handle.0, &mut data) }.is_err() {
            break;
        }
    }
    drop(handle);

    if cancel.load(Ordering::Relaxed) || subdirs.is_empty() {
        return (direct_bytes, direct_files);
    }

    let next_depth = depth.saturating_add(1);
    let parallelize = (depth < 3 && subdirs.len() > 1) || subdirs.len() >= 8;
    let (sub_bytes, sub_files) = if parallelize {
        let parent_wide: &[u16] = wide_dir.as_slice();
        subdirs
            .into_par_iter()
            .map(|sub_wide| {
                let mut child_wide = Vec::with_capacity(parent_wide.len() + sub_wide.len() + 8);
                child_wide.extend_from_slice(parent_wide);
                if child_wide.last() != Some(&BACKSLASH) {
                    child_wide.push(BACKSLASH);
                }
                child_wide.extend_from_slice(&sub_wide);
                measure_dir_tree_find_wide(&mut child_wide, next_depth, cancel)
            })
            .reduce(
                || (0u64, 0u64),
                |(b1, f1), (b2, f2)| (b1.saturating_add(b2), f1.saturating_add(f2)),
            )
    } else {
        let mut acc_b = 0u64;
        let mut acc_f = 0u64;
        for sub_wide in subdirs {
            if wide_dir.last() != Some(&BACKSLASH) {
                wide_dir.push(BACKSLASH);
            }
            wide_dir.extend_from_slice(&sub_wide);
            let (sb, sf) = measure_dir_tree_find_wide(wide_dir, next_depth, cancel);
            wide_dir.truncate(base_len);
            acc_b = acc_b.saturating_add(sb);
            acc_f = acc_f.saturating_add(sf);
            if cancel.load(Ordering::Relaxed) {
                break;
            }
        }
        (acc_b, acc_f)
    };

    (
        direct_bytes.saturating_add(sub_bytes),
        direct_files.saturating_add(sub_files),
    )
}

// =============================================================================
// Phase 2A: Native `.git/index` v2/v3 Parser + Repo-Batched Git Verification
// =============================================================================

#[derive(Default)]
struct GitVerifyCounters {
    native_checks: AtomicUsize,
    cli_calls: AtomicUsize,
}

/// Strictly parses a Git `.git/index` v2 or v3 (SHA-1) file into a sorted list of lowercase
/// forward-slash relative paths.
///
/// **Conservative Safety Rule**: Returns `None` on ANY ambiguity — v4, SHA-256, split-index
/// (`link` extension), sparse-directory index (`sdir`), unknown v3 extended flags, unknown
/// mandatory extensions, bad padding, non-UTF-8 paths, or length/checksum mismatch — forcing
/// the caller to fall back to `git.exe`.
fn parse_git_index_v2_v3(data: &[u8]) -> Option<Vec<String>> {
    // Minimum valid file: 12-byte header + 20-byte trailing SHA-1 checksum.
    if data.len() < 32 || &data[0..4] != b"DIRC" {
        return None;
    }

    let version = u32::from_be_bytes(data[4..8].try_into().ok()?);
    if version != 2 && version != 3 {
        return None;
    }

    let entry_count = u32::from_be_bytes(data[8..12].try_into().ok()?) as usize;
    if entry_count > 5_000_000 {
        return None;
    }
    // Each v2/v3 entry takes at least 64 bytes; reject impossibly high counts early.
    let min_entries_bytes = entry_count.checked_mul(64)?;
    if 12usize.checked_add(min_entries_bytes)?.checked_add(20)? > data.len() {
        return None;
    }

    let mut pos = 12usize;
    let body_limit = data.len() - 20;
    let mut paths = Vec::with_capacity(entry_count);

    for _ in 0..entry_count {
        let entry_start = pos;
        if entry_start.checked_add(62)? > body_limit {
            return None;
        }
        let flags = u16::from_be_bytes(data[entry_start + 60..entry_start + 62].try_into().ok()?);
        let extended = (flags & 0x4000) != 0;
        let name_len_field = usize::from(flags & 0x0FFF);

        let header_len = if extended {
            if version < 3 {
                return None;
            }
            if entry_start.checked_add(64)? > body_limit {
                return None;
            }
            let ext_flags =
                u16::from_be_bytes(data[entry_start + 62..entry_start + 64].try_into().ok()?);
            // Only accept documented v3 extended flags: skip-worktree (0x4000) & intent-to-add (0x2000).
            const KNOWN_V3_EXT_FLAGS: u16 = 0x4000 | 0x2000;
            if (ext_flags & !KNOWN_V3_EXT_FLAGS) != 0 {
                return None;
            }
            64usize
        } else {
            62usize
        };

        let path_start = entry_start + header_len;
        let path_end = if name_len_field < 0x0FFF {
            let end = path_start.checked_add(name_len_field)?;
            if end >= body_limit || data[end] != 0 {
                return None;
            }
            end
        } else {
            let rel_nul = data[path_start..body_limit].iter().position(|&b| b == 0)?;
            path_start + rel_nul
        };

        let path_len = path_end - path_start;
        if path_len == 0 {
            return None;
        }
        let path_str = std::str::from_utf8(&data[path_start..path_end]).ok()?;

        // v2/v3 entry length is padded with 1..=8 NUL bytes to a multiple of 8 bytes.
        let raw_len = header_len.checked_add(path_len)?;
        let padded_len = (raw_len.checked_add(8)?) & !7usize;
        let next_pos = entry_start.checked_add(padded_len)?;
        if next_pos > body_limit {
            return None;
        }
        if data[path_end..next_pos].iter().any(|&b| b != 0) {
            return None;
        }

        // Normalize to lowercase forward-slash for case-insensitive Windows prefix checks.
        let normalized = if path_str.is_ascii()
            && !path_str.bytes().any(|b| b.is_ascii_uppercase() || b == b'\\')
        {
            path_str.to_owned()
        } else if path_str.bytes().any(|b| b == b'\\') {
            path_str.replace('\\', "/").to_lowercase()
        } else {
            path_str.to_lowercase()
        };
        paths.push(normalized);
        pos = next_pos;
    }

    // Walk index extensions up to the 20-byte trailing SHA-1 checksum.
    while pos < body_limit {
        if pos.checked_add(8)? > body_limit {
            return None;
        }
        let sig = &data[pos..pos + 4];
        let ext_len = u32::from_be_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;

        // Split-index (`link`) and sparse-directory (`sdir`) alter how tracked entries are stored.
        if sig == b"link" || sig == b"sdir" {
            return None;
        }
        // Reject unknown mandatory extensions (uppercase first byte not in known safe set).
        if sig[0].is_ascii_uppercase()
            && !matches!(sig, b"TREE" | b"REUC" | b"UNTR" | b"FSMN" | b"EOIE" | b"IEOT")
        {
            return None;
        }

        pos = pos.checked_add(8)?.checked_add(ext_len)?;
        if pos > body_limit {
            return None;
        }
    }

    if pos != body_limit {
        return None;
    }

    paths.sort_unstable();
    paths.dedup();
    Some(paths)
}

/// Attempts to load and parse `<repo>/.git/index` natively. Returns `None` for worktrees,
/// submodules, SHA-256 repos, split indexes, missing index files, or any unrecognized format.
fn try_load_native_git_index(repo: &Path) -> Option<Vec<String>> {
    let git_dir = repo.join(".git");
    if !is_plain_dir(&git_dir) {
        return None;
    }
    // Conservatively bail out on SHA-256 repositories (`objectformat = sha256`).
    let config_path = git_dir.join("config");
    if let Ok(meta) = std::fs::symlink_metadata(&config_path) {
        if meta.is_file() && !is_reparse(&meta) && meta.len() <= 256 * 1024 {
            if let Ok(cfg) = std::fs::read_to_string(&config_path) {
                if cfg.to_ascii_lowercase().contains("sha256") {
                    return None;
                }
            }
        }
    }

    let index_path = git_dir.join("index");
    if !is_plain_file(&index_path) {
        return None;
    }
    let data = std::fs::read(&index_path).ok()?;
    parse_git_index_v2_v3(&data)
}

/// Returns `true` if `sorted_lower_paths` contains an exact match for `rel_lower` or any file
/// nested inside `"{rel_lower}/"`.
fn index_contains_prefix(sorted_lower_paths: &[String], rel_lower: &str) -> bool {
    if rel_lower.is_empty() {
        return true;
    }
    if sorted_lower_paths
        .binary_search_by(|entry| entry.as_str().cmp(rel_lower))
        .is_ok()
    {
        return true;
    }
    let prefix = format!("{rel_lower}/");
    let idx = sorted_lower_paths.partition_point(|entry| entry.as_str() < prefix.as_str());
    sorted_lower_paths
        .get(idx)
        .is_some_and(|entry| entry.starts_with(&prefix))
}

fn relative_git_path(repo: &Path, artifact: &Path) -> Option<String> {
    let repo_norm = normalize_display_path(repo);
    let art_norm = normalize_display_path(artifact);
    let repo_s = repo_norm.to_string_lossy();
    let art_s = art_norm.to_string_lossy();
    let repo_trim = repo_s.trim_end_matches('\\');
    let art_trim = art_s.trim_end_matches('\\');

    if art_trim.len() <= repo_trim.len() + 1 {
        return None;
    }
    if !art_trim
        .get(..repo_trim.len())?
        .eq_ignore_ascii_case(repo_trim)
        || art_trim.as_bytes().get(repo_trim.len()) != Some(&b'\\')
    {
        return None;
    }
    let rel = &art_trim[repo_trim.len() + 1..];
    if rel.is_empty() {
        return None;
    }
    Some(rel.replace('\\', "/"))
}

fn find_git_root_cached(dir: &Path, cache: &mut HashMap<String, Option<PathBuf>>) -> Option<PathBuf> {
    let mut chain: Vec<(String, PathBuf)> = Vec::new();
    let mut found: Option<PathBuf> = None;

    for ancestor in dir.ancestors() {
        let key = normalize_key(ancestor);
        if let Some(cached) = cache.get(&key) {
            found = cached.clone();
            break;
        }
        chain.push((key, ancestor.to_path_buf()));
        if std::fs::symlink_metadata(ancestor.join(".git")).is_ok() {
            found = Some(normalize_display_path(ancestor));
            break;
        }
    }

    for (key, _) in chain {
        cache.insert(key, found.clone());
    }
    found
}

struct PreCheckedCandidate {
    cand: DiscoveredCandidate,
    has_cmake_cache: bool,
}

fn verify_candidates_batched(
    candidates: Vec<DiscoveredCandidate>,
    cancel: &AtomicBool,
    counters: &GitVerifyCounters,
) -> Result<Vec<(DiscoveredCandidate, bool)>, CleanerError> {
    let mut git_root_cache: HashMap<String, Option<PathBuf>> = HashMap::new();
    let mut non_git_verified: Vec<(DiscoveredCandidate, bool)> = Vec::new();
    let mut by_repo: HashMap<String, (PathBuf, Vec<PreCheckedCandidate>)> = HashMap::new();

    for cand in candidates {
        if cancel.load(Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }
        // Live filesystem safety rails (essential for both Win32 and NTFS MFT candidates).
        if !is_plain_dir(&cand.artifact_path)
            || !is_analyze_recyclable(&cand.artifact_path)
            || std::fs::symlink_metadata(cand.artifact_path.join(".git")).is_ok()
        {
            continue;
        }
        let has_cmake_cache = cand.rule.verify == ExtraVerify::CMakeCacheOrIgnore
            && is_plain_file(&cand.artifact_path.join("CMakeCache.txt"));
        if cand.rule.verify == ExtraVerify::PyVenvCfg
            && !is_plain_file(&cand.artifact_path.join("pyvenv.cfg"))
        {
            continue;
        }

        let Some(parent) = cand.artifact_path.parent() else {
            continue;
        };
        let Some(repo) = find_git_root_cached(parent, &mut git_root_cache) else {
            let ok = match cand.rule.verify {
                ExtraVerify::None | ExtraVerify::PyVenvCfg => true,
                ExtraVerify::CMakeCacheOrIgnore => has_cmake_cache,
                ExtraVerify::GitIgnoredOnly => false,
            };
            if ok {
                non_git_verified.push((cand, false));
            }
            continue;
        };

        let repo_key = normalize_key(&repo);
        by_repo
            .entry(repo_key)
            .or_insert_with(|| (repo, Vec::new()))
            .1
            .push(PreCheckedCandidate {
                cand,
                has_cmake_cache,
            });
    }

    let repo_groups: Vec<(PathBuf, Vec<PreCheckedCandidate>)> = by_repo.into_values().collect();
    let mut repo_verified: Vec<(DiscoveredCandidate, bool)> = repo_groups
        .into_par_iter()
        .flat_map(|(repo, group)| verify_repo_group(&repo, group, cancel, counters))
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Err(CleanerError::Cancelled);
    }

    non_git_verified.append(&mut repo_verified);
    Ok(deduplicate_verified_candidates(non_git_verified))
}

/// Deduplicates verified candidates sharing the exact same `artifact_path` (which can occur when
/// a polyglot project matches multiple rules with different `ExtraVerify` modes, e.g. `build/`
/// under both `package.json` and `CMakeLists.txt`), keeping the strongest rule priority.
fn deduplicate_verified_candidates(
    verified: Vec<(DiscoveredCandidate, bool)>,
) -> Vec<(DiscoveredCandidate, bool)> {
    let mut best_by_key: HashMap<String, usize> = HashMap::with_capacity(verified.len());
    let mut out: Vec<(DiscoveredCandidate, bool)> = Vec::with_capacity(verified.len());
    for (cand, git_verified) in verified {
        let key = normalize_key(&cand.artifact_path);
        if let Some(&existing_idx) = best_by_key.get(&key) {
            let existing = &out[existing_idx];
            if cand.rule.verify.priority() < existing.0.rule.verify.priority()
                || (cand.rule.verify.priority() == existing.0.rule.verify.priority()
                    && git_verified
                    && !existing.1)
            {
                out[existing_idx] = (cand, git_verified);
            }
        } else {
            let idx = out.len();
            best_by_key.insert(key, idx);
            out.push((cand, git_verified));
        }
    }
    out
}

fn verify_repo_group(
    repo: &Path,
    group: Vec<PreCheckedCandidate>,
    cancel: &AtomicBool,
    counters: &GitVerifyCounters,
) -> Vec<(DiscoveredCandidate, bool)> {
    if cancel.load(Ordering::Relaxed) || group.is_empty() {
        return Vec::new();
    }
    let git_entry = repo.join(".git");
    if !is_plain_path(&git_entry) || (!is_plain_dir(&git_entry) && !is_plain_file(&git_entry)) {
        return Vec::new();
    }

    // Prepare relative paths for each candidate in this repo.
    let items: Vec<(PreCheckedCandidate, String, String)> = group
        .into_iter()
        .filter_map(|pc| {
            let rel = relative_git_path(repo, &pc.cand.artifact_path)?;
            let rel_lower = rel.to_lowercase();
            Some((pc, rel, rel_lower))
        })
        .collect();
    if items.is_empty() {
        return Vec::new();
    }

    // Verify zero tracked files — prefer native `.git/index` v2/v3 parser (<1 ms, 0 spawns),
    // but only when `.git` is a real directory (`try_load_native_git_index` returns `None` for
    // git worktrees/submodules where `.git` is a file, falling back cleanly to `git.exe`).
    let has_native_index = try_load_native_git_index(repo);
    let untracked_survivors: Vec<(PreCheckedCandidate, String, String)> =
        if let Some(native_index) = has_native_index {
            counters
                .native_checks
                .fetch_add(items.len(), Ordering::Relaxed);
            items
                .into_iter()
                .filter(|(_, _, rel_lower)| !index_contains_prefix(&native_index, rel_lower))
                .collect()
        } else {
            let Some(tracked_paths) = git_batched_ls_files_tracked(repo, &items, counters) else {
                // Git missing or failed -> conservatively reject all candidates in this git repo.
                return Vec::new();
            };
            items
                .into_iter()
                .filter(|(_, _, rel_lower)| !index_contains_prefix(&tracked_paths, rel_lower))
                .collect()
        };

    if cancel.load(Ordering::Relaxed) || untracked_survivors.is_empty() {
        return Vec::new();
    }

    // Partition into immediately-verified vs `needs_git_ignore` (`dist`, `build`, `bin`, `out`, etc.).
    let mut verified = Vec::new();
    let mut need_ignore: Vec<(PreCheckedCandidate, String, String)> = Vec::new();

    for (pc, rel, rel_lower) in untracked_survivors {
        let needs_git_ignore = match pc.cand.rule.verify {
            ExtraVerify::None | ExtraVerify::PyVenvCfg => false,
            ExtraVerify::CMakeCacheOrIgnore => !pc.has_cmake_cache,
            ExtraVerify::GitIgnoredOnly => true,
        };
        if needs_git_ignore {
            need_ignore.push((pc, rel, rel_lower));
        } else {
            verified.push((pc.cand, true));
        }
    }

    if need_ignore.is_empty() || cancel.load(Ordering::Relaxed) {
        return verified;
    }

    // Step 2: ONE batched `git check-ignore -z -- <rel1/> <rel2/> ...` per repo.
    let Some(ignored_set) = git_batched_check_ignore(repo, &need_ignore, counters) else {
        return verified;
    };
    let ignored_survivors: Vec<(PreCheckedCandidate, String, String)> = need_ignore
        .into_iter()
        .filter(|(_, _, rel_lower)| ignored_set.contains(rel_lower))
        .collect();

    if ignored_survivors.is_empty() || cancel.load(Ordering::Relaxed) {
        return verified;
    }

    // Step 3: ONE batched `git ls-files --others --exclude-standard -z -- <rel1> <rel2> ...`
    // to confirm no unignored files (e.g. negated rules like `!dist/keep.js`) sit inside the folder.
    let Some(unignored_paths) = git_batched_ls_files_unignored(repo, &ignored_survivors, counters)
    else {
        return verified;
    };
    for (pc, _, rel_lower) in ignored_survivors {
        if !index_contains_prefix(&unignored_paths, &rel_lower) {
            verified.push((pc.cand, true));
        }
    }

    verified
}

fn git_command(git_path: &Path, repo: &Path) -> std::process::Command {
    let mut command = crate::backend::tools::hidden_program(git_path);
    command
        .current_dir(repo)
        .args(["-c", "core.fsmonitor=false"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn parse_nul_git_paths(stdout: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(raw);
        let norm = s
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase();
        if !norm.is_empty() {
            out.push(norm);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn git_batched_ls_files_tracked(
    repo: &Path,
    items: &[(PreCheckedCandidate, String, String)],
    counters: &GitVerifyCounters,
) -> Option<Vec<String>> {
    let git_path = installed_git()?;
    let mut all_paths = Vec::new();
    for chunk in items.chunks(GIT_CLI_BATCH_SIZE) {
        counters.cli_calls.fetch_add(1, Ordering::Relaxed);
        let mut cmd = git_command(git_path, repo);
        cmd.args(["--literal-pathspecs", "ls-files", "-z", "--"]);
        for (_, rel, _) in chunk {
            cmd.arg(rel);
        }
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        all_paths.extend(parse_nul_git_paths(&output.stdout));
    }
    all_paths.sort_unstable();
    all_paths.dedup();
    Some(all_paths)
}

fn git_batched_check_ignore(
    repo: &Path,
    items: &[(PreCheckedCandidate, String, String)],
    counters: &GitVerifyCounters,
) -> Option<HashSet<String>> {
    use std::io::Write;

    let git_path = installed_git()?;
    if items.is_empty() {
        return Some(HashSet::new());
    }

    // `git check-ignore -z` requires `--stdin`. Chunking by `GIT_CLI_BATCH_SIZE` keeps both
    // stdin and stdout well under the Windows pipe buffer size (zero pipe deadlock risk) while
    // running in a single `git.exe` spawn for almost every repository.
    let mut ignored = HashSet::new();
    for chunk in items.chunks(GIT_CLI_BATCH_SIZE) {
        counters.cli_calls.fetch_add(1, Ordering::Relaxed);
        let mut cmd = git_command(git_path, repo);
        cmd.args(["check-ignore", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = cmd.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let mut payload = Vec::with_capacity(chunk.len() * 32);
            for (_, rel, _) in chunk {
                payload.extend_from_slice(rel.as_bytes());
                payload.push(b'/');
                payload.push(0);
            }
            stdin.write_all(&payload).ok()?;
        }
        let output = child.wait_with_output().ok()?;
        // `git check-ignore` exits 0 if >=1 path is ignored, 1 if 0 paths are ignored, 128 on error.
        if !matches!(output.status.code(), Some(0 | 1)) {
            return None;
        }
        for p in parse_nul_git_paths(&output.stdout) {
            ignored.insert(p);
        }
    }
    Some(ignored)
}

fn git_batched_ls_files_unignored(
    repo: &Path,
    items: &[(PreCheckedCandidate, String, String)],
    counters: &GitVerifyCounters,
) -> Option<Vec<String>> {
    let git_path = installed_git()?;
    let mut all_paths = Vec::new();
    for chunk in items.chunks(GIT_CLI_BATCH_SIZE) {
        counters.cli_calls.fetch_add(1, Ordering::Relaxed);
        let mut cmd = git_command(git_path, repo);
        cmd.args([
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ]);
        for (_, rel, _) in chunk {
            cmd.arg(rel);
        }
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        all_paths.extend(parse_nul_git_paths(&output.stdout));
    }
    all_paths.sort_unstable();
    all_paths.dedup();
    Some(all_paths)
}

// =============================================================================
// Purge Operations (Single-Root & Multi-Root Safe Verification)
// =============================================================================

/// Moves verified project artifact folders to the Windows Recycle Bin (backward-compatible API).
#[allow(dead_code, reason = "Backward-compatible Recycle Bin API used by unit tests")]
pub fn recycle(root: &Path, paths: Vec<PathBuf>) -> Vec<(PathBuf, Result<(), CleanerError>)> {
    let normalized_root = normalize_display_path(root);
    let valid_roots = if validate_scan_root(&normalized_root).is_ok() {
        vec![normalized_root]
    } else {
        Vec::new()
    };
    let norm_paths: Vec<PathBuf> = paths.iter().map(|p| normalize_display_path(p)).collect();
    let never_cancel = AtomicBool::new(false);
    let verified_keys = if valid_roots.is_empty() {
        HashSet::new()
    } else {
        verify_artifacts_under_any_root_batched(&valid_roots, &norm_paths, &never_cancel)
            .unwrap_or_default()
    };
    paths
        .into_iter()
        .zip(norm_paths)
        .map(|(path, norm)| {
            let valid = verified_keys.contains(&normalize_key(&norm));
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

/// Purges verified project artifact folders under a single root via [`PurgeMode::RecycleBin`] or
/// [`PurgeMode::Permanent`].
#[allow(dead_code, reason = "Backward-compatible single-root purge API used by unit tests")]
pub fn purge_with_progress(
    root: &Path,
    paths: Vec<PathBuf>,
    mode: PurgeMode,
    cancel: &AtomicBool,
    on_progress: impl Fn(ProjectPurgeProgress) + Sync,
) -> ProjectPurgeResult {
    purge_multi_root_with_progress(&[root.to_path_buf()], paths, mode, cancel, on_progress)
}

/// Purges verified project artifact folders discovered across one or more roots (e.g., from
/// [`scan_roots_streaming`]) with live [`ProjectPurgeProgress`], cancellation, and rich
/// [`ProjectPurgeResult`] reporting.
pub fn purge_multi_root_with_progress(
    roots: &[PathBuf],
    paths: Vec<PathBuf>,
    mode: PurgeMode,
    cancel: &AtomicBool,
    on_progress: impl Fn(ProjectPurgeProgress) + Sync,
) -> ProjectPurgeResult {
    let started = Instant::now();
    let valid_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| normalize_display_path(r))
        .filter(|r| validate_scan_root(r).is_ok())
        .collect();
    let deduped: Vec<PathBuf> = deduplicate_nested_paths(paths)
        .into_iter()
        .map(|p| normalize_display_path(&p))
        .collect();
    let total = deduped.len();

    let mut result = ProjectPurgeResult {
        mode,
        ..Default::default()
    };

    if deduped.is_empty() {
        result.duration_ms = started.elapsed().as_millis() as u64;
        return result;
    }
    if cancel.load(Ordering::Relaxed) {
        result.cancelled = true;
        result.duration_ms = started.elapsed().as_millis() as u64;
        return result;
    }

    // Batch-verify all candidate paths once (one `.git/index` read & batched git CLI per repo).
    let verified_keys = if valid_roots.is_empty() {
        HashSet::new()
    } else {
        match verify_artifacts_under_any_root_batched(&valid_roots, &deduped, cancel) {
            Ok(keys) => keys,
            Err(CleanerError::Cancelled) => {
                result.cancelled = true;
                result.duration_ms = started.elapsed().as_millis() as u64;
                return result;
            }
            Err(_) => HashSet::new(),
        }
    };

    let mut verified_targets = Vec::with_capacity(deduped.len());
    for norm in deduped {
        if verified_keys.contains(&normalize_key(&norm)) {
            verified_targets.push(norm);
        } else {
            result.skipped.push(PurgeSkippedItem {
                path: norm,
                reason: SkippedItemReason::RuleNotMatched,
                detail: "The artifact changed or could not be verified. Scan again.".into(),
            });
        }
    }

    let initial_completed = result.skipped.len();
    match mode {
        PurgeMode::RecycleBin => {
            // Recycle Bin COM STA shell operations must run sequentially to avoid lock contention.
            for (idx, norm) in verified_targets.into_iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    result.cancelled = true;
                    break;
                }
                let completed_before = initial_completed + idx;
                on_progress(ProjectPurgeProgress {
                    completed: completed_before,
                    total,
                    current_path: norm.to_string_lossy().into_owned(),
                    freed_bytes_so_far: result.freed_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });

                let (bytes, files) = measure_dir_tree_fast(&norm, cancel);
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
                            result.purged_paths.push(norm.clone());
                        }
                        _ => {
                            result.skipped.push(PurgeSkippedItem {
                                path: norm.clone(),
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
                            path: norm.clone(),
                            reason,
                            detail: msg,
                        });
                    }
                }

                on_progress(ProjectPurgeProgress {
                    completed: completed_before + 1,
                    total,
                    current_path: norm.to_string_lossy().into_owned(),
                    freed_bytes_so_far: result.freed_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }
        }
        PurgeMode::Permanent => {
            let completed_atomic = AtomicUsize::new(initial_completed);
            let freed_atomic = AtomicU64::new(0);
            if let Some(first) = verified_targets.first() {
                on_progress(ProjectPurgeProgress {
                    completed: initial_completed,
                    total,
                    current_path: first.to_string_lossy().into_owned(),
                    freed_bytes_so_far: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
            }

            let delete_one = |norm: PathBuf| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let stats = super::targets::delete_directory_tree_permanently(&norm, Some(cancel));
                let done = completed_atomic.fetch_add(1, Ordering::Relaxed) + 1;
                let freed = freed_atomic.fetch_add(stats.freed_bytes, Ordering::Relaxed)
                    + stats.freed_bytes;
                on_progress(ProjectPurgeProgress {
                    completed: done,
                    total,
                    current_path: norm.to_string_lossy().into_owned(),
                    freed_bytes_so_far: freed,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
                Some((norm, stats))
            };

            let outcomes: Vec<(PathBuf, super::targets::PermanentDeleteStats)> =
                if verified_targets.len() > 1 {
                    verified_targets
                        .into_par_iter()
                        .filter_map(delete_one)
                        .collect()
                } else {
                    verified_targets
                        .into_iter()
                        .filter_map(delete_one)
                        .collect()
                };

            for (norm, stats) in outcomes {
                result.freed_bytes = result.freed_bytes.saturating_add(stats.freed_bytes);
                result.deleted_files = result.deleted_files.saturating_add(stats.deleted_files);
                result.deleted_dirs = result.deleted_dirs.saturating_add(stats.deleted_dirs);
                if stats.removed_root {
                    result.purged_paths.push(norm);
                } else if stats.freed_bytes > 0 || stats.deleted_files > 0 {
                    result.partially_purged.push(PurgePartialItem {
                        path: norm,
                        freed_bytes: stats.freed_bytes,
                        deleted_files: stats.deleted_files,
                    });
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
    }

    if cancel.load(Ordering::Relaxed) {
        result.cancelled = true;
    }
    result.duration_ms = started.elapsed().as_millis() as u64;
    result
}

/// Batch-verifies all `norm_artifacts` under `valid_roots` in a single pass (reading each repo's
/// `.git/index` and invoking batched `git` commands at most once per repository).
fn verify_artifacts_under_any_root_batched(
    valid_roots: &[PathBuf],
    norm_artifacts: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<HashSet<String>, CleanerError> {
    if valid_roots.is_empty() || norm_artifacts.is_empty() {
        return Ok(HashSet::new());
    }
    let root_keys: Vec<String> = valid_roots.iter().map(|r| normalize_key(r)).collect();
    let mut candidates = Vec::with_capacity(norm_artifacts.len());

    for norm_artifact in norm_artifacts {
        if cancel.load(Ordering::Relaxed) {
            return Err(CleanerError::Cancelled);
        }
        let art_key = normalize_key(norm_artifact);
        let is_descendant = root_keys.iter().any(|root_key| {
            art_key
                .strip_prefix(root_key.as_str())
                .is_some_and(|tail| tail.starts_with('\\'))
        });
        if !is_descendant || !is_plain_dir(norm_artifact) || !is_analyze_recyclable(norm_artifact) {
            continue;
        }
        let Some(parent) = norm_artifact.parent() else {
            continue;
        };
        let Some(folder_name) = norm_artifact.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let mut seen_verifies: Vec<ExtraVerify> = Vec::new();
        for &rule in RULES {
            if !rule.folder.matches(folder_name) {
                continue;
            }
            if seen_verifies
                .iter()
                .any(|&v| v == ExtraVerify::None || v == rule.verify)
            {
                continue;
            }
            if !marker_exists_on_disk(parent, rule.marker) {
                continue;
            }
            seen_verifies.push(rule.verify);
            candidates.push(DiscoveredCandidate {
                project_root: parent.to_path_buf(),
                artifact_path: norm_artifact.to_path_buf(),
                rule,
                mft_size: None,
                discovered_proj_mtime: 0,
                discovered_art_mtime: 0,
            });
        }
    }

    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    let counters = GitVerifyCounters::default();
    let verified = verify_candidates_batched(candidates, cancel, &counters)?;
    Ok(verified
        .into_iter()
        .map(|(cand, _)| normalize_key(&cand.artifact_path))
        .collect())
}

fn extract_any_drive_letter(path: &Path) -> Option<char> {
    let norm = normalize_display_path(path);
    let s = norm.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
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
    let mut seen: HashSet<(String, ExtraVerify)> = HashSet::with_capacity(candidates.len());
    for c in candidates {
        let key = normalize_key(&c.artifact_path);
        if seen.insert((key.clone(), c.rule.verify)) {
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
        .map(|(_, c)| c.clone())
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

fn marker_matches_snapshot<S: AsRef<str>>(
    marker: MarkerCheck,
    direct_files: &[S],
    has_unity: bool,
) -> bool {
    match marker {
        MarkerCheck::ExactFile(target) => direct_files
            .iter()
            .any(|f| f.as_ref().eq_ignore_ascii_case(target)),
        MarkerCheck::Extension(ext) => direct_files.iter().any(|f| {
            f.as_ref()
                .rsplit_once('.')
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

/// Estimates when a project was last actively touched using O(1) checks on `.git/index` and
/// `.git/HEAD` combined with the newest direct source-file mtime already observed during discovery.
fn project_last_modified_fast(project_root: &Path, discovered_mtime: u64) -> u64 {
    let mut newest = discovered_mtime;
    for git_file in [r".git\index", r".git\HEAD"] {
        newest = newest.max(path_modified_unix(&project_root.join(git_file)));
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
                // SAFETY: `self.0` is true only when `CoInitializeEx` succeeded on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }
    let error = |error: windows::core::Error| CleanerError::Io(format!("Folder picker: {error}"));
    // SAFETY: Initializes COM STA, creates standard `IFileOpenDialog`, frees `GetDisplayName` with `CoTaskMemFree`, and uninitializes COM on drop.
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
        assert_eq!(
            result.artifacts[0].path,
            normalize_display_path(&root.join("node_modules"))
        );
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
            assert_eq!(
                result.artifacts[0].path,
                normalize_display_path(&root.join("dist"))
            );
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
        fs::write(
            cpp.join("CMakeLists.txt"),
            b"cmake_minimum_required(VERSION 3.20)",
        )
        .unwrap();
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
        fs::write(
            unity.join("ProjectSettings").join("ProjectVersion.txt"),
            b"2023.2",
        )
        .unwrap();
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
        assert!(
            !paths.contains(&normalize_display_path(&py.join("venv"))),
            "bogus venv without pyvenv.cfg must be ignored"
        );
        assert!(paths.contains(&normalize_display_path(&cpp.join("cmake-build-debug"))));
        assert!(
            !paths.contains(&normalize_display_path(&cpp.join("build"))),
            "non-git CMake build without CMakeCache.txt must be ignored"
        );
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
        fs::create_dir_all(
            web.join("node_modules")
                .join("nested-pkg")
                .join("node_modules"),
        )
        .unwrap();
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
        fs::write(
            proj_locked.join("node_modules").join("free.js"),
            vec![8u8; 1024],
        )
        .unwrap();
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
        assert!(
            old_proj.stale_days >= 44,
            "expected stale_days >= 44, got {}",
            old_proj.stale_days
        );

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
        assert_eq!(
            purge_res.purged_paths,
            vec![normalize_display_path(&proj_clean.join("target"))]
        );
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
        assert!(validate_scan_root(Path::new(r"C:\Windows")).is_err());
        for root in discover_default_roots() {
            assert!(
                validate_root(&root).is_ok(),
                "invalid default root {}",
                root.display()
            );
        }
        for drive in discover_fixed_drives() {
            assert!(
                validate_scan_root(&drive).is_ok(),
                "fixed drive should be scan-valid: {}",
                drive.display()
            );
            assert!(is_wide_scan_root(&drive));
        }
    }

    fn build_synthetic_index(
        version: u32,
        entries: &[(&str, u16, Option<u16>)],
        extensions: &[(&[u8; 4], &[u8])],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&version.to_be_bytes());
        buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(name, flags, ext_flags) in entries {
            let start = buf.len();
            buf.extend_from_slice(&[0u8; 60]); // stat + 20-byte SHA-1
            let name_len_bits = (name.len().min(0x0FFF)) as u16;
            let combined_flags = (flags & !0x0FFF) | name_len_bits;
            buf.extend_from_slice(&combined_flags.to_be_bytes());
            if let Some(ef) = ext_flags {
                buf.extend_from_slice(&ef.to_be_bytes());
            }
            buf.extend_from_slice(name.as_bytes());
            buf.push(0);
            while !(buf.len() - start).is_multiple_of(8) {
                buf.push(0);
            }
        }
        for &(sig, body) in extensions {
            buf.extend_from_slice(sig);
            buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
            buf.extend_from_slice(body);
        }
        buf.extend_from_slice(&[0xAAu8; 20]); // trailing SHA-1 checksum
        buf
    }

    #[test]
    fn native_git_index_parser_handles_v2_v3_and_rejects_ambiguous_formats() {
        // Valid v2 with TREE extension + mixed-case Windows path
        let v2 = build_synthetic_index(
            2,
            &[("Cargo.toml", 0, None), ("Sub/Target/kept.bin", 0, None)],
            &[(b"TREE", &[1, 2, 3, 4])],
        );
        let parsed = parse_git_index_v2_v3(&v2).expect("valid v2 index");
        assert!(index_contains_prefix(&parsed, "sub/target"));
        assert!(!index_contains_prefix(&parsed, "target"));

        // Valid v3 with skip-worktree extended flag (0x4000)
        let v3 = build_synthetic_index(3, &[("src/main.rs", 0x4000, Some(0x4000))], &[]);
        let parsed_v3 = parse_git_index_v2_v3(&v3).expect("valid v3 index");
        assert!(index_contains_prefix(&parsed_v3, "src"));

        // Must conservatively reject:
        // 1. Version 4
        let v4 = build_synthetic_index(4, &[("a.txt", 0, None)], &[]);
        assert!(parse_git_index_v2_v3(&v4).is_none());
        // 2. Split-index (`link` extension)
        let split = build_synthetic_index(2, &[("a.txt", 0, None)], &[(b"link", &[0; 20])]);
        assert!(parse_git_index_v2_v3(&split).is_none());
        // 3. Sparse directory index (`sdir` extension)
        let sparse = build_synthetic_index(2, &[("a.txt", 0, None)], &[(b"sdir", &[])]);
        assert!(parse_git_index_v2_v3(&sparse).is_none());
        // 4. Unknown v3 extended flag bit
        let bad_ext_flag = build_synthetic_index(3, &[("a.txt", 0x4000, Some(0x0001))], &[]);
        assert!(parse_git_index_v2_v3(&bad_ext_flag).is_none());
        // 5. Unknown mandatory extension (uppercase)
        let bad_mand_ext = build_synthetic_index(2, &[("a.txt", 0, None)], &[(b"XXXX", &[1, 2])]);
        assert!(parse_git_index_v2_v3(&bad_mand_ext).is_none());
        // 6. Truncated buffer / corrupt magic
        assert!(parse_git_index_v2_v3(&v2[..v2.len() - 5]).is_none());
        let mut bad_magic = v2;
        bad_magic[0] = b'X';
        assert!(parse_git_index_v2_v3(&bad_magic).is_none());
    }

    #[test]
    fn native_git_index_and_batched_ignore_match_real_git_repo() {
        let Some(git) = installed_git() else {
            return;
        };
        let root = make_temp_workspace("git_native");
        let run_git = |args: &[&str]| {
            let status = crate::backend::tools::hidden_program(git)
                .current_dir(&root)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };

        fs::create_dir_all(root.join("pkg-a").join("target")).unwrap();
        fs::create_dir_all(root.join("pkg-b").join("target")).unwrap();
        fs::create_dir_all(root.join("web").join("dist")).unwrap();
        fs::create_dir_all(root.join("web").join("build")).unwrap();
        fs::create_dir_all(root.join("web").join("out")).unwrap();

        fs::write(root.join("pkg-a").join("Cargo.toml"), b"[package]\nname=\"a\"").unwrap();
        fs::write(root.join("pkg-a").join("target").join("untracked.o"), vec![1u8; 512]).unwrap();

        fs::write(root.join("pkg-b").join("Cargo.toml"), b"[package]\nname=\"b\"").unwrap();
        fs::write(root.join("pkg-b").join("target").join("tracked.o"), vec![2u8; 512]).unwrap();

        fs::write(root.join("web").join("package.json"), b"{}").unwrap();
        fs::write(root.join("web").join("dist").join("app.js"), vec![3u8; 1024]).unwrap();
        fs::write(root.join("web").join("build").join("manual.js"), vec![4u8; 1024]).unwrap();
        fs::write(root.join("web").join("out").join("keep.js"), vec![5u8; 1024]).unwrap();
        // Ignore `web/dist/` cleanly; ignore `web/out/` EXCEPT `!web/out/keep.js` -> `out` must NOT be purged!
        fs::write(
            root.join(".gitignore"),
            b"web/dist/\nweb/out/*\n!web/out/keep.js\n",
        )
        .unwrap();

        run_git(&["init", "--quiet"]);
        run_git(&["add", "--force", "pkg-a/Cargo.toml", "pkg-b/target/tracked.o"]);

        // Native `.git/index` parser must succeed on real Git repo!
        let parsed = try_load_native_git_index(&root).expect("real git index should parse natively");
        assert!(index_contains_prefix(&parsed, "pkg-b/target"));
        assert!(!index_contains_prefix(&parsed, "pkg-a/target"));

        let cancel = AtomicBool::new(false);
        let out = scan_streaming(&root, &cancel, |_| {}).unwrap();
        let paths: HashSet<PathBuf> = out.scan.artifacts.iter().map(|a| a.path.clone()).collect();
        assert!(paths.contains(&normalize_display_path(&root.join("pkg-a").join("target"))));
        assert!(!paths.contains(&normalize_display_path(&root.join("pkg-b").join("target"))));
        assert!(paths.contains(&normalize_display_path(&root.join("web").join("dist"))));
        assert!(!paths.contains(&normalize_display_path(&root.join("web").join("build"))));
        assert!(!paths.contains(&normalize_display_path(&root.join("web").join("out"))));
        assert!(out.stats.git_native_checks >= 4);
        // Batched check-ignore + ls-files --others = at most 2 CLI calls total for all 3 ignore candidates!
        assert!(out.stats.git_cli_calls <= 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parallel_win32_sizer_skips_junctions_and_measures_exact_bytes() {
        let root = make_temp_workspace("sizer");
        let external = make_temp_workspace("sizer_ext");
        fs::write(external.join("huge.bin"), vec![9u8; 50_000]).unwrap();

        fs::create_dir_all(root.join("a").join("nested")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("root.txt"), vec![1u8; 100]).unwrap();
        fs::write(root.join("a").join("one.bin"), vec![2u8; 250]).unwrap();
        fs::write(root.join("a").join("nested").join("two.bin"), vec![3u8; 750]).unwrap();
        fs::write(root.join("b").join("three.bin"), vec![4u8; 400]).unwrap();
        let junc = root.join("b").join("ext_junc");
        make_junction(&junc, &external);

        let cancel = AtomicBool::new(false);
        let (bytes, files) = measure_dir_tree_fast(&root, &cancel);
        assert_eq!(bytes, 100 + 250 + 750 + 400);
        assert_eq!(files, 4);

        let _ = fs::remove_dir(&junc);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn mft_in_memory_discovery_finds_projects_prunes_os_and_aggregates_exact_sizes() {
        let rec = |id, parent, name: &str, size, is_dir| MftRecordSummary {
            record_id: id,
            parent_id: parent,
            name: Arc::from(name),
            size_bytes: size,
            allocated_bytes: size,
            modified_unix: 1_700_000_000,
            is_dir,
        };

        let records = vec![
            // E:\Windows\target (must be pruned!)
            rec(100, NTFS_ROOT_RECORD_ID, "Windows", 0, true),
            rec(101, 100, "Cargo.toml", 10, false),
            rec(102, 100, "target", 0, true),
            rec(103, 102, "sys.dll", 9999, false),
            // E:\Projects\my-rust\Cargo.toml + target\debug\app.exe
            rec(200, NTFS_ROOT_RECORD_ID, "Projects", 0, true),
            rec(201, 200, "my-rust", 0, true),
            rec(202, 201, "Cargo.toml", 42, false),
            rec(203, 201, "target", 0, true),
            rec(204, 203, "debug", 0, true),
            rec(205, 204, "app.exe", 12_345, false),
            rec(206, 204, "app.pdb", 5_432, false),
            // E:\Projects\web\package.json + node_modules\nested\node_modules\x.js (no double count!)
            rec(300, 200, "web", 0, true),
            rec(301, 300, "package.json", 20, false),
            rec(302, 300, "node_modules", 0, true),
            rec(303, 302, "nested", 0, true),
            rec(304, 303, "package.json", 20, false),
            rec(305, 303, "node_modules", 0, true),
            rec(306, 305, "x.js", 4_000, false),
        ];

        let cancel = AtomicBool::new(false);
        let res =
            discover_from_mft_records('E', &[PathBuf::from(r"E:\")], records, &cancel).unwrap();
        assert!(res.unmatched_roots.is_empty());
        assert_eq!(res.candidates.len(), 2);

        let rust_cand = res
            .candidates
            .iter()
            .find(|c| c.artifact_path == Path::new(r"E:\Projects\my-rust\target"))
            .expect("rust target found");
        assert_eq!(rust_cand.mft_size, Some((12_345 + 5_432, 2)));

        let web_cand = res
            .candidates
            .iter()
            .find(|c| c.artifact_path == Path::new(r"E:\Projects\web\node_modules"))
            .expect("web node_modules found");
        assert_eq!(web_cand.mft_size, Some((4_000 + 20, 2)));
    }

    #[test]
    fn multi_root_streaming_deduplicates_emits_live_artifacts_and_purges_across_roots() {
        let root_a = make_temp_workspace("multi_a");
        let root_b = make_temp_workspace("multi_b");

        let rust_a = root_a.join("crate-a");
        fs::create_dir_all(rust_a.join("target")).unwrap();
        fs::write(rust_a.join("Cargo.toml"), b"[package]\nname=\"a\"").unwrap();
        fs::write(rust_a.join("target").join("a.bin"), vec![1u8; 2048]).unwrap();

        let node_b = root_b.join("app-b");
        fs::create_dir_all(node_b.join("node_modules")).unwrap();
        fs::write(node_b.join("package.json"), b"{}").unwrap();
        fs::write(node_b.join("node_modules").join("b.js"), vec![2u8; 4096]).unwrap();

        let cancel = AtomicBool::new(false);
        let streamed_paths: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let progress_events = AtomicUsize::new(0);

        // Pass `root_a`, overlapping child `rust_a`, and `root_b` -> must deduplicate cleanly!
        let output = scan_roots_streaming(
            &[root_a.clone(), rust_a.clone(), root_b.clone()],
            &cancel,
            |ev| match ev {
                ProjectScanStreamEvent::Progress(p) => {
                    assert!(!p.engine.label().is_empty());
                    let _ = p.files_scanned;
                    progress_events.fetch_add(1, Ordering::Relaxed);
                }
                ProjectScanStreamEvent::Artifact(art) => {
                    streamed_paths.lock().unwrap().push(art.path);
                }
            },
        )
        .unwrap();

        assert_eq!(output.roots.len(), 2, "overlapping child root should dedup");
        assert_eq!(output.scan.artifacts.len(), 2);
        assert_eq!(output.scan.total_bytes, 2048 + 4096);
        assert!(output.stats.dirs_visited >= 2);
        assert!(output.stats.files_scanned >= 4);
        assert!(progress_events.load(Ordering::Relaxed) >= 2);

        let streamed = streamed_paths.into_inner().unwrap();
        assert_eq!(streamed.len(), 2);
        let streamed_set: HashSet<PathBuf> = streamed.into_iter().collect();
        assert!(streamed_set.contains(&normalize_display_path(&rust_a.join("target"))));
        assert!(streamed_set.contains(&normalize_display_path(&node_b.join("node_modules"))));

        // Purge artifacts from BOTH roots using `purge_multi_root_with_progress`.
        let purge = purge_multi_root_with_progress(
            &output.roots,
            vec![rust_a.join("target"), node_b.join("node_modules")],
            PurgeMode::Permanent,
            &cancel,
            |_| {},
        );
        assert!(!purge.cancelled);
        assert_eq!(purge.purged_paths.len(), 2);
        assert!(purge.partially_purged.is_empty());
        assert_eq!(purge.freed_bytes, 2048 + 4096);
        assert!(purge.skipped.is_empty());

        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    #[test]
    fn multi_ecosystem_overlapping_folder_name_prefers_verifiable_rule() {
        // Polyglot repo with BOTH `package.json` (`build` = GitIgnoredOnly) and `CMakeLists.txt`
        // (`build` = CMakeCacheOrIgnore). Outside a git repo, `package.json`'s rule cannot verify
        // `build`, so `CMakeLists.txt` with `build/CMakeCache.txt` MUST still succeed (Win32 & MFT).
        let root = make_temp_workspace("polyglot_build");
        let app = root.join("hybrid-app");
        fs::create_dir_all(app.join("build")).unwrap();
        fs::write(app.join("package.json"), b"{}").unwrap();
        fs::write(app.join("CMakeLists.txt"), b"cmake_minimum_required(VERSION 3.20)").unwrap();
        fs::write(app.join("build").join("CMakeCache.txt"), b"# cache").unwrap();
        fs::write(app.join("build").join("app.obj"), vec![5u8; 4096]).unwrap();

        let cancel = AtomicBool::new(false);
        let scanned = scan(&root, &cancel).unwrap();
        assert_eq!(scanned.artifacts.len(), 1);
        assert_eq!(
            scanned.artifacts[0].path,
            normalize_display_path(&app.join("build"))
        );
        assert_eq!(scanned.artifacts[0].ecosystem, ProjectEcosystem::CppCMake);
        assert_eq!(scanned.artifacts[0].bytes, 4096 + 7);

        // Verify MFT in-memory discovery produces the same overlapping-rule candidates and
        // preserves source-file mtime rather than letting directory mtime clobber stale age.
        let old_src_mtime = 1_650_000_000u64;
        let fresh_dir_mtime = 1_750_000_000u64;
        let rec = |id, parent, name: &str, size, mtime, is_dir| MftRecordSummary {
            record_id: id,
            parent_id: parent,
            name: Arc::from(name),
            size_bytes: size,
            allocated_bytes: size,
            modified_unix: mtime,
            is_dir,
        };
        let records = vec![
            rec(10, NTFS_ROOT_RECORD_ID, "hybrid-app", 0, fresh_dir_mtime, true),
            rec(11, 10, "package.json", 2, old_src_mtime, false),
            rec(12, 10, "CMakeLists.txt", 36, old_src_mtime, false),
            rec(13, 10, "build", 0, fresh_dir_mtime, true),
            rec(14, 13, "CMakeCache.txt", 7, old_src_mtime, false),
            rec(15, 13, "app.obj", 4096, old_src_mtime, false),
        ];
        let mft_res =
            discover_from_mft_records('E', &[PathBuf::from(r"E:\")], records, &cancel).unwrap();
        assert!(
            mft_res
                .candidates
                .iter()
                .any(|c| c.rule.ecosystem == ProjectEcosystem::CppCMake
                    && c.rule.verify == ExtraVerify::CMakeCacheOrIgnore),
            "MFT must not let package.json GitIgnoredOnly shadow CMakeLists.txt CMakeCacheOrIgnore"
        );
        for c in &mft_res.candidates {
            assert_eq!(
                c.discovered_proj_mtime, old_src_mtime,
                "MFT project mtime should prefer source file mtime over newer directory mtime"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn measure_dir_tree_fast_skips_direct_junction_and_nested_junction() {
        let root = make_temp_workspace("junc_direct");
        let external = make_temp_workspace("junc_direct_ext");
        fs::write(external.join("secret.bin"), vec![9u8; 65_536]).unwrap();

        let direct_link = root.join("link_root");
        make_junction(&direct_link, &external);

        let cancel = AtomicBool::new(false);
        // Passing a junction directly as the root must return (0, 0) and never traverse `external`.
        assert_eq!(measure_dir_tree_fast(&direct_link, &cancel), (0, 0));

        // Scanning a directory containing a junction named `target` next to `Cargo.toml` must skip it.
        let proj = root.join("rust-junc");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Cargo.toml"), b"[package]\nname=\"j\"").unwrap();
        let target_link = proj.join("target");
        make_junction(&target_link, &external);

        let scanned = scan(&root, &cancel).unwrap();
        assert!(
            scanned.artifacts.is_empty(),
            "junction artifact directory must never be returned as a purgeable candidate"
        );

        let _ = fs::remove_dir(&direct_link);
        let _ = fs::remove_dir(&target_link);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&external);
    }

    #[test]
    fn permanent_purge_reports_partially_purged_and_deletes_multiple_artifacts_in_parallel() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let root = make_temp_workspace("partial_par");
        let mut to_purge = Vec::new();
        for idx in 0..4 {
            let proj = root.join(format!("crate-{idx}"));
            fs::create_dir_all(proj.join("target")).unwrap();
            fs::write(proj.join("Cargo.toml"), b"[package]\nname=\"c\"").unwrap();
            fs::write(proj.join("target").join("out.bin"), vec![1u8; 1024]).unwrap();
            to_purge.push(proj.join("target"));
        }

        // One artifact with a locked file so it is partially purged (deletes free.js, keeps busy.bin).
        let locked_proj = root.join("partial-node");
        fs::create_dir_all(locked_proj.join("node_modules")).unwrap();
        fs::write(locked_proj.join("package.json"), b"{}").unwrap();
        let busy = locked_proj.join("node_modules").join("busy.bin");
        fs::write(&busy, vec![2u8; 256]).unwrap();
        fs::write(
            locked_proj.join("node_modules").join("free.js"),
            vec![3u8; 2048],
        )
        .unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(&busy)
            .unwrap();
        to_purge.push(locked_proj.join("node_modules"));

        let cancel = AtomicBool::new(false);
        let res = purge_with_progress(&root, to_purge, PurgeMode::Permanent, &cancel, |_| {});
        assert!(!res.cancelled);
        assert_eq!(res.purged_paths.len(), 4);
        assert_eq!(res.partially_purged.len(), 1);
        assert_eq!(
            res.partially_purged[0],
            PurgePartialItem {
                path: normalize_display_path(&locked_proj.join("node_modules")),
                freed_bytes: 2048,
                deleted_files: 1,
            }
        );
        assert_eq!(res.freed_bytes, 4 * 1024 + 2048);

        drop(lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_repo_group_supports_git_worktree_dot_git_file() {
        let Some(git) = installed_git() else {
            return;
        };
        let root = make_temp_workspace("git_worktree");
        let main_repo = root.join("main");
        let worktree = root.join("wt");
        fs::create_dir_all(&main_repo).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let status = crate::backend::tools::hidden_program(git)
                .current_dir(cwd)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };

        run_git(&main_repo, &["init", "--quiet"]);
        run_git(&main_repo, &["config", "user.email", "test@example.com"]);
        run_git(&main_repo, &["config", "user.name", "Tester"]);
        fs::write(main_repo.join("Cargo.toml"), b"[package]\nname=\"wt\"").unwrap();
        fs::write(main_repo.join(".gitignore"), b"/dist/\n").unwrap();
        run_git(&main_repo, &["add", "Cargo.toml", ".gitignore"]);
        run_git(&main_repo, &["commit", "-m", "init", "--quiet"]);
        run_git(
            &main_repo,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );

        // Worktree `.git` is a plain file (`gitdir: ...`), not a directory!
        assert!(is_plain_file(&worktree.join(".git")));
        fs::create_dir_all(worktree.join("target")).unwrap();
        fs::write(worktree.join("target").join("app.bin"), vec![1u8; 512]).unwrap();

        let cancel = AtomicBool::new(false);
        let out = scan(&worktree, &cancel).unwrap();
        assert_eq!(out.artifacts.len(), 1);
        assert!(
            out.artifacts[0].git_verified,
            "worktree `.git` file repo should fall back to git CLI and verify artifacts"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn is_marker_filename_wide_matches_exact_and_extensions_zero_alloc() {
        let cases = [
            ("Cargo.toml", true),
            ("CARGO.TOML", true),
            ("package.json", true),
            ("settings.gradle.kts", true),
            ("ProjectVersion.txt", true),
            ("App.csproj", true),
            ("MyLib.FSPROJ", true),
            ("Solution.sln", true),
            ("アプリ.csproj", true),
            (".csproj", false),
            (".sln", false),
            ("a.rs", false),
            ("README.md", false),
            ("not_a_marker_file_at_all.txt", false),
            ("go.mod", true),
            ("mix.exs", true),
        ];
        for (name, expected) in cases {
            let wide: Vec<u16> = name.encode_utf16().collect();
            assert_eq!(
                is_marker_filename(name),
                expected,
                "is_marker_filename mismatch for {name:?}"
            );
            assert_eq!(
                is_marker_filename_wide(&wide),
                expected,
                "is_marker_filename_wide mismatch for {name:?}"
            );
        }
    }

    #[test]
    fn deep_directory_is_measured_without_blowing_the_stack() {
        let root = make_temp_workspace("deep-measure");
        let mut dir = root.clone();
        for i in 0..48 {
            dir.push(format!("d{i}"));
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("leaf.bin"), [1u8; 10]).unwrap();
        let side = root.join("d0").join("side.bin");
        fs::write(&side, [2u8; 25]).unwrap();
        let cancel = AtomicBool::new(false);
        let measured = root.clone();
        let joined = std::thread::Builder::new()
            .stack_size(96 * 1024)
            .spawn(move || measure_dir_tree_fast(&measured, &cancel))
            .unwrap()
            .join();
        assert!(joined.is_ok(), "measure panicked: {joined:?}");
        assert_eq!(joined.unwrap(), (35, 2));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unicode_names_do_not_panic_when_matching_cmake_prefix() {
        // 11 ASCII bytes, then U+00E4 (2 bytes). Index 12 sits inside that character.
        let name = "12345678901\u{00e4}X";
        assert!(name.len() > 12);
        assert!(!name.is_char_boundary(12));
        assert!(!should_skip_descent(name));
        assert!(should_skip_descent("cmake-build-debug"));
        assert!(FolderMatch::Prefix("cmake-build-").matches("CMake-Build-RelWithDebInfo"));
        assert!(!FolderMatch::Prefix("cmake-build-").matches(name));
    }
}
