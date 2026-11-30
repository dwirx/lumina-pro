//! Windows-owned component store servicing.

use crate::types::{CleanerError, VolumeSpaceChange};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Analyze,
    Cleanup,
}

impl Action {
    #[cfg(windows)]
    fn args(self) -> [&'static str; 5] {
        [
            "/Online",
            "/English",
            "/NoRestart",
            "/Cleanup-Image",
            match self {
                Self::Analyze => "/AnalyzeComponentStore",
                Self::Cleanup => "/StartComponentCleanup",
            },
        ]
    }
}

pub struct Report {
    pub action: Action,
    pub code: i32,
    pub output: String,
    pub system_space: Option<VolumeSpaceChange>,
}

impl Report {
    pub fn succeeded(&self) -> bool {
        self.code == 0 || self.restart_required()
    }

    pub fn restart_required(&self) -> bool {
        self.code == 3010
    }

    pub fn analysis_fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.output
            .lines()
            .filter_map(|line| line.split_once(':'))
            .filter_map(|(name, value)| {
                let label = match name.trim() {
                    "Actual Size of Component Store" => "Actual component store",
                    "Number of Reclaimable Packages" => "Reclaimable packages",
                    "Component Store Cleanup Recommended" => "Cleanup recommended",
                    _ => return None,
                };
                Some((label, value.trim()))
            })
    }
}

#[cfg(windows)]
pub fn run(action: Action) -> Result<Report, CleanerError> {
    use super::drives::{drive_free_bytes, is_elevated, volume_root, windows_system_directory};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    if !is_elevated() {
        return Err(CleanerError::Io(
            "Windows component servicing requires Administrator.".into(),
        ));
    }
    let system = windows_system_directory()?;
    let before = (action == Action::Cleanup)
        .then(|| volume_root(&system))
        .flatten()
        .and_then(|root| drive_free_bytes(&root).map(|before| (root, before)));
    let result = Command::new(system.join("dism.exe"))
        .args(action.args())
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|error| CleanerError::Io(format!("Could not start Windows DISM: {error}")))?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    let output = [&*stdout, &*stderr]
        .into_iter()
        .flat_map(|text| text.split(['\r', '\n']))
        .map(str::trim)
        .filter(|line| {
            !(line.is_empty() || line.starts_with('[') && line.ends_with(']') && line.contains('%'))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let system_space = before.and_then(|(root, before)| {
        let after = drive_free_bytes(&root)?;
        Some(VolumeSpaceChange {
            root,
            before,
            after,
        })
    });
    Ok(Report {
        action,
        code: result.status.code().unwrap_or(-1),
        output,
        system_space,
    })
}

#[cfg(not(windows))]
pub fn run(_: Action) -> Result<Report, CleanerError> {
    Err(CleanerError::Io(
        "Component servicing is available on Windows.".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn servicing_arguments_separate_analysis_from_cleanup() {
        assert_eq!(
            Action::Analyze.args().last(),
            Some(&"/AnalyzeComponentStore")
        );
        assert_eq!(
            Action::Cleanup.args().last(),
            Some(&"/StartComponentCleanup")
        );
        assert!(Action::Cleanup.args().contains(&"/NoRestart"));
        assert!(!Action::Cleanup.args().contains(&"/ResetBase"));
    }

    #[test]
    fn displays_dism_findings_and_distinguishes_restart_from_failure() {
        let mut report = Report {
            action: Action::Analyze,
            code: 0,
            output: "Version: 123\nActual Size of Component Store : 8.06 GB\nNumber of Reclaimable Packages : 4\nComponent Store Cleanup Recommended : Yes".into(),
            system_space: None,
        };
        assert_eq!(
            report.analysis_fields().collect::<Vec<_>>(),
            vec![
                ("Actual component store", "8.06 GB"),
                ("Reclaimable packages", "4"),
                ("Cleanup recommended", "Yes")
            ]
        );
        report.code = 3010;
        assert!(report.succeeded());
        assert!(report.restart_required());
        report.code = 740;
        assert!(!report.succeeded());
    }

    #[test]
    fn observed_free_space_can_decrease_during_cleanup() {
        let mut sample = VolumeSpaceChange {
            root: "C:".into(),
            before: 500,
            after: 400,
        };
        assert_eq!(sample.free_space_change(), "−100 B");
        sample.after = 625;
        assert_eq!(sample.free_space_change(), "+125 B");
        sample.after = 500;
        assert_eq!(sample.free_space_change(), "0 B");
    }
}
