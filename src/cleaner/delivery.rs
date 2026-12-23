use std::sync::atomic::{AtomicBool, Ordering};

use crate::types::CleanerError;

#[derive(Default)]
pub(super) struct CacheReport {
    pub bytes: u64,
    pub files: u64,
    pub skipped: u64,
}

#[cfg(windows)]
pub(super) fn delivery_cache(
    clean: bool,
    cancel: Option<&AtomicBool>,
) -> Result<CacheReport, CleanerError> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(CleanerError::Cancelled);
    }

    let powershell =
        super::drives::windows_system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let action = if clean { "$true" } else { "$false" };
    let script = format!("$clean = {action}\n{}", include_str!("delivery_cache.ps1"));
    let mut child = Command::new(powershell)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &script])
        .spawn()
        .map_err(|error| CleanerError::Io(format!("Delivery Optimization: {error}")))?;

    let stdout_pipe = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::spawn(move || {
        if let Some(pipe) = stdout_pipe {
            let mut buf = Vec::new();
            // Cap stdout at 64 KiB to prevent unbounded memory growth.
            let _ = pipe.take(64 * 1024).read_to_end(&mut buf);
            let _ = tx.send(buf);
        }
    });

    let timeout = if clean {
        Duration::from_secs(45)
    } else {
        Duration::from_secs(10)
    };
    let deadline = Instant::now() + timeout;

    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CleanerError::Cancelled);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CleanerError::Io(
                "Delivery Optimization query timed out. Open Windows Disk Cleanup from the More menu to review it."
                    .into(),
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CleanerError::Io(format!("Delivery Optimization: {error}")));
            }
        }
    };

    let stdout = rx.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
    let parse = || {
        if !status.success() {
            return None;
        }
        let text = std::str::from_utf8(&stdout).ok()?;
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
pub(super) fn delivery_cache(
    _clean: bool,
    _cancel: Option<&AtomicBool>,
) -> Result<CacheReport, CleanerError> {
    Err(CleanerError::Io(
        "Delivery Optimization is available on Windows.".into(),
    ))
}
