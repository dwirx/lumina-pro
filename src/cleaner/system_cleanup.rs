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

/// Strips DISM inline progress bars (`[=== 45.0% ===]`) and empty lines from stdout/stderr.
fn clean_dism_output(stdout: &str, stderr: &str) -> String {
    [stdout, stderr]
        .into_iter()
        .flat_map(|text| text.split(['\r', '\n']))
        .map(str::trim)
        .filter(|line| {
            !(line.is_empty() || line.starts_with('[') && line.ends_with(']') && line.contains('%'))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(windows)]
fn read_bounded_stream<R: std::io::Read + Send + 'static>(
    reader: Option<R>,
    max_bytes: u64,
) -> std::thread::JoinHandle<Vec<u8>> {
    use std::io::Read;
    std::thread::spawn(move || {
        let Some(reader) = reader else {
            return Vec::new();
        };
        let mut buf = Vec::new();
        let _ = reader.take(max_bytes).read_to_end(&mut buf);
        buf
    })
}

#[cfg(windows)]
pub fn run(action: Action) -> Result<Report, CleanerError> {
    use super::drives::{drive_free_bytes, is_elevated, volume_root, windows_system_directory};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    const MAX_STREAM_BYTES: u64 = 2 * 1024 * 1024;
    let timeout = match action {
        Action::Analyze => Duration::from_secs(10 * 60),
        Action::Cleanup => Duration::from_secs(30 * 60),
    };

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
    let mut child = Command::new(system.join("dism.exe"))
        .args(action.args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .map_err(|error| CleanerError::Io(format!("Could not start Windows DISM: {error}")))?;

    let stdout_handle = read_bounded_stream(child.stdout.take(), MAX_STREAM_BYTES);
    let stderr_handle = read_bounded_stream(child.stderr.take(), MAX_STREAM_BYTES);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(CleanerError::Io(format!(
                    "Windows DISM timed out after {} minutes.",
                    timeout.as_secs() / 60
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(CleanerError::Io(format!(
                    "Failed waiting for Windows DISM: {error}"
                )));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let output = clean_dism_output(&stdout, &stderr);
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
        code: status.code().unwrap_or(-1),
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

    #[test]
    fn clean_dism_output_strips_progress_bars_and_blank_lines() {
        let stdout = "\r\nDeployment Image Servicing and Management tool\r\n[=== 20.0% ===]\r[========== 100.0% ==========]\r\nActual Size of Component Store : 6.12 GB\r\n\r\n";
        let stderr = "  \nWarning: minor note\n";
        assert_eq!(
            clean_dism_output(stdout, stderr),
            "Deployment Image Servicing and Management tool\nActual Size of Component Store : 6.12 GB\nWarning: minor note"
        );
    }
}
