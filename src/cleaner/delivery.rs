use crate::types::CleanerError;

#[derive(Default)]
pub(super) struct CacheReport {
    pub bytes: u64,
    pub files: u64,
    pub skipped: u64,
}

#[cfg(windows)]
pub(super) fn delivery_cache(clean: bool) -> Result<CacheReport, CleanerError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    let powershell =
        super::drives::windows_system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let action = if clean { "$true" } else { "$false" };
    let script = format!("$clean = {action}\n{}", include_str!("delivery_cache.ps1"));
    let output = Command::new(powershell)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|error| CleanerError::Io(format!("Delivery Optimization: {error}")))?;
    let parse = || {
        if !output.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&output.stdout).ok()?;
        let mut fields = text.lines().last()?.trim().split('|');
        Some(CacheReport {
            bytes: fields.next()?.parse().ok()?,
            files: fields.next()?.parse().ok()?,
            skipped: fields.next()?.parse().ok()?,
        })
    };
    parse().ok_or_else(|| CleanerError::Io("Windows could not access the Delivery Optimization cache. Open Windows Disk Cleanup from the More menu to review it.".into()))
}

#[cfg(not(windows))]
pub(super) fn delivery_cache(_clean: bool) -> Result<CacheReport, CleanerError> {
    Err(CleanerError::Io(
        "Delivery Optimization is available on Windows.".into(),
    ))
}
