//! On-demand Windows process inspection and identity-checked process actions.

use std::net::SocketAddr;
use std::path::PathBuf;

use super::status::ProcessStats;

pub type ProcessKey = (u32, Option<u64>);

pub fn key(process: &ProcessStats) -> ProcessKey {
    (process.pid, process.started_at)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Endpoint {
    pub protocol: Protocol,
    pub address: SocketAddr,
}

#[derive(Debug, Default)]
pub struct ProcessDetails {
    pub command: Option<String>,
    pub threads: Option<u32>,
    pub handles: Option<u32>,
    pub io: Option<(u64, u64)>,
    pub endpoints: Option<Vec<Endpoint>>,
    pub endpoints_partial: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopMode {
    Close,
    Force,
}

impl StopMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Close => "Close normally",
            Self::Force => "Force quit",
        }
    }
}

pub struct StopReview {
    pub name: String,
    pub pid: u32,
    pub mode: StopMode,
    image: PathBuf,
    creation: u64,
}

fn protected_name(name: &std::ffi::OsStr) -> bool {
    [
        "system",
        "registry",
        "memory compression",
        "secure system",
        "smss.exe",
        "csrss.exe",
        "wininit.exe",
        "winlogon.exe",
        "services.exe",
        "lsass.exe",
        "lsaiso.exe",
        "dwm.exe",
        "fontdrvhost.exe",
        "svchost.exe",
    ]
    .iter()
    .any(|item| name.eq_ignore_ascii_case(item))
}

pub fn can_stop(process: &ProcessStats) -> bool {
    process.pid > 4
        && process.pid != std::process::id()
        && process.started_at.is_some()
        && !protected_name(std::ffi::OsStr::new(&process.name))
        && process.executable.as_ref().is_some_and(|path| {
            path.is_absolute() && path.file_name().is_some_and(|name| !protected_name(name))
        })
}

#[cfg(windows)]
pub use native::{inspect, prepare_stop, stop};

#[cfg(not(windows))]
pub fn inspect(_: &ProcessStats) -> Result<ProcessDetails, String> {
    Err("Process inspection is available on Windows.".into())
}
#[cfg(not(windows))]
pub fn prepare_stop(_: &ProcessStats, _: StopMode) -> Result<StopReview, String> {
    Err("Process actions are available on Windows.".into())
}
#[cfg(not(windows))]
pub fn stop(_: StopReview) -> Result<String, String> {
    Err("Process actions are available on Windows.".into())
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::ffi::{c_void, OsStr, OsString};
    use std::mem::size_of;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, BOOL, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_SUPPORTED, ERROR_SUCCESS, FILETIME,
        HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
    };
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
        UDP_TABLE_OWNER_PID,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetProcessHandleCount, GetProcessIoCounters, GetProcessTimes, IsProcessCritical,
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        IO_COUNTERS, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    const TICKS_PER_SECOND: u64 = 10_000_000;
    const UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;

    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an exclusively owned Win32 kernel handle closed once on drop.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn open(pid: u32, additional: PROCESS_ACCESS_RIGHTS) -> Result<Owned, String> {
        // SAFETY: `OpenProcess` safely validates `pid` and returns an owned handle wrapped in `Owned`.
        unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | additional,
                false,
                pid,
            )
        }
        .map(Owned)
        .map_err(|error| format!("Windows could not open PID {pid}: {error}"))
    }

    fn creation(handle: &Owned) -> Result<u64, String> {
        let (mut start, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: `handle.0` is a live process handle and all four `FILETIME` out-pointers are valid.
        unsafe { GetProcessTimes(handle.0, &mut start, &mut exit, &mut kernel, &mut user) }
            .map_err(|error| error.to_string())?;
        Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
    }

    fn unix_seconds(raw: u64) -> Option<u64> {
        (raw / TICKS_PER_SECOND).checked_sub(UNIX_EPOCH_SECONDS)
    }

    fn image(handle: &Owned) -> Result<PathBuf, String> {
        let mut stack_buf = [0u16; 512];
        let mut length = stack_buf.len() as u32;
        // SAFETY: `handle.0` is a live process handle and `stack_buf` has writable capacity `length`.
        let first = unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(stack_buf.as_mut_ptr()),
                &mut length,
            )
        };
        match first {
            Ok(()) => {
                return Ok(PathBuf::from(OsString::from_wide(
                    &stack_buf[..length as usize],
                )));
            }
            Err(err) if err.code() == windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) => {}
            Err(err) => return Err(err.to_string()),
        }

        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        // SAFETY: `handle.0` is a live process handle and `buffer` has writable capacity `length`.
        unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        }
        .map_err(|error| error.to_string())?;
        Ok(PathBuf::from(OsString::from_wide(
            &buffer[..length as usize],
        )))
    }

    fn same_image(left: &Path, right: &Path) -> bool {
        left.as_os_str().eq_ignore_ascii_case(right.as_os_str())
    }

    fn verify_active(handle: &Owned) -> Result<(), String> {
        // SAFETY: `handle.0` is a live process handle opened with `PROCESS_SYNCHRONIZE`.
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_TIMEOUT => Ok(()),
            WAIT_OBJECT_0 => Err("The process has already exited.".into()),
            _ => Err("Windows could not verify that the process is running.".into()),
        }
    }

    fn verify_sample(handle: &Owned, process: &ProcessStats) -> Result<u64, String> {
        verify_active(handle)?;
        let raw = creation(handle)?;
        if process.started_at.is_none() || unix_seconds(raw) != process.started_at {
            return Err("The process identity could not be verified. Select it again from the current list.".into());
        }
        if let Some(expected) = &process.executable {
            if !same_image(&image(handle)?, expected) {
                return Err(
                    "The executable for this PID changed. Select the process again.".into(),
                );
            }
        }
        Ok(raw)
    }

    pub fn inspect(process: &ProcessStats) -> Result<ProcessDetails, String> {
        let handle = open(process.pid, PROCESS_ACCESS_RIGHTS(0))?;
        verify_sample(&handle, process)?;
        let mut handles = 0;
        let mut io = IO_COUNTERS::default();
        // SAFETY: `handle.0` is a live process handle and `handles` is a valid out-pointer.
        let handles = unsafe { GetProcessHandleCount(handle.0, &mut handles) }
            .ok()
            .map(|()| handles);
        // SAFETY: `handle.0` is a live process handle and `io` is a valid out-pointer.
        let io = unsafe { GetProcessIoCounters(handle.0, &mut io) }
            .ok()
            .map(|()| (io.ReadTransferCount, io.WriteTransferCount));
        let (endpoints, endpoints_partial) = endpoints(process.pid);
        let details = ProcessDetails {
            command: command(process.pid),
            threads: thread_count(process.pid),
            handles,
            io,
            endpoints,
            endpoints_partial,
        };
        // A process handle retains the original object while PID-based tools run.
        verify_active(&handle)?;
        Ok(details)
    }

    fn thread_count(pid: u32) -> Option<u32> {
        // SAFETY: `CreateToolhelp32Snapshot` returns an owned snapshot handle wrapped immediately in `Owned`.
        let snapshot = Owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: `snapshot.0` is a live process snapshot and `entry.dwSize` matches `PROCESSENTRY32W`.
        unsafe { Process32FirstW(snapshot.0, &mut entry) }.ok()?;
        loop {
            if entry.th32ProcessID == pid {
                return Some(entry.cntThreads);
            }
            // SAFETY: `snapshot.0` and `entry` remain valid for subsequent iteration.
            unsafe { Process32NextW(snapshot.0, &mut entry) }.ok()?;
        }
    }

    fn command(pid: u32) -> Option<String> {
        let mut system = System::new();
        let pid = Pid::from_u32(pid);
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
        );
        let args = system.process(pid)?.cmd();
        (!args.is_empty()).then(|| {
            args.iter()
                .map(|arg| quote_argument(arg))
                .collect::<Vec<_>>()
                .join(" ")
        })
    }

    fn quote_argument(arg: &OsStr) -> String {
        let value = arg.to_string_lossy();
        if !value.is_empty() && !value.contains([' ', '\t', '"']) {
            return value.into_owned();
        }
        let mut result = String::from("\"");
        let mut slashes = 0;
        for ch in value.chars() {
            if ch == '\\' {
                slashes += 1;
                continue;
            }
            let copies = if ch == '"' { slashes * 2 + 1 } else { slashes };
            result.extend(std::iter::repeat_n('\\', copies));
            result.push(ch);
            slashes = 0;
        }
        result.extend(std::iter::repeat_n('\\', slashes * 2));
        result.push('"');
        result
    }

    fn stop_rights(mode: StopMode) -> PROCESS_ACCESS_RIGHTS {
        if mode == StopMode::Force {
            PROCESS_TERMINATE
        } else {
            PROCESS_ACCESS_RIGHTS(0)
        }
    }

    fn verify_safe_target(handle: &Owned, pid: u32, executable: &Path) -> Result<(), String> {
        if pid <= 4
            || pid == std::process::id()
            || executable.file_name().is_none_or(protected_name)
        {
            return Err("This process is protected from actions in Lumina.".into());
        }
        let mut critical = BOOL(0);
        // SAFETY: `handle.0` is a live process handle and `critical` is a valid out-pointer.
        unsafe { IsProcessCritical(handle.0, &mut critical) }
            .map_err(|error| format!("Could not verify Windows process protection: {error}"))?;
        if critical.as_bool() {
            return Err("Windows marked this process as critical.".into());
        }
        Ok(())
    }

    pub fn prepare_stop(process: &ProcessStats, mode: StopMode) -> Result<StopReview, String> {
        if !can_stop(process) {
            return Err("This process is protected or its identity is unavailable.".into());
        }
        let handle = open(process.pid, stop_rights(mode))?;
        let creation = verify_sample(&handle, process)?;
        let image = image(&handle)?;
        verify_safe_target(&handle, process.pid, &image)?;
        if mode == StopMode::Close && visible_windows(process.pid)?.is_empty() {
            return Err("No visible application window was found for this process.".into());
        }
        Ok(StopReview {
            name: process.name.clone(),
            pid: process.pid,
            mode,
            image,
            creation,
        })
    }

    pub fn stop(review: StopReview) -> Result<String, String> {
        let handle = open(review.pid, stop_rights(review.mode))?;
        verify_active(&handle)?;
        let image = image(&handle)?;
        if creation(&handle)? != review.creation || !same_image(&image, &review.image) {
            return Err("The original process has exited or the PID was reused.".into());
        }
        verify_safe_target(&handle, review.pid, &image)?;
        match review.mode {
            StopMode::Close => request_close(&handle, review.pid),
            StopMode::Force => {
                // SAFETY: `handle.0` was opened with `PROCESS_TERMINATE` after identity and critical-process verification.
                unsafe { TerminateProcess(handle.0, 1) }
                    .map_err(|error| format!("Force quit failed: {error}"))?;
                // SAFETY: `handle.0` is a live process handle opened with `PROCESS_SYNCHRONIZE`.
                match unsafe { WaitForSingleObject(handle.0, 2000) } {
                    WAIT_OBJECT_0 => Ok(format!("Process {} exited.", review.pid)),
                    _ => Ok(format!(
                        "Force quit requested for PID {}. Windows has yet to report exit.",
                        review.pid
                    )),
                }
            }
        }
    }

    fn visible_windows(pid: u32) -> Result<Vec<HWND>, String> {
        struct Targets {
            pid: u32,
            windows: Vec<HWND>,
        }
        unsafe extern "system" fn collect(hwnd: HWND, context: LPARAM) -> BOOL {
            // SAFETY: `context.0` is the `&mut Targets` pointer passed synchronously to `EnumWindows`.
            let targets = unsafe { &mut *(context.0 as *mut Targets) };
            let mut pid = 0;
            // SAFETY: `hwnd` is a top-level window handle supplied by `EnumWindows` and `pid` is valid.
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            // SAFETY: `hwnd` is supplied by `EnumWindows`.
            if pid == targets.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
                targets.windows.push(hwnd);
            }
            BOOL(1)
        }

        let mut targets = Targets {
            pid,
            windows: Vec::new(),
        };
        // SAFETY: `targets` outlives the synchronous `EnumWindows` callback `collect`.
        unsafe {
            EnumWindows(
                Some(collect),
                LPARAM((&mut targets as *mut Targets) as isize),
            )
        }
        .map_err(|error| error.to_string())?;
        Ok(targets.windows)
    }

    fn request_close(handle: &Owned, pid: u32) -> Result<String, String> {
        let windows = visible_windows(pid)?;
        if windows.is_empty() {
            return Err("No visible application window was found for this process.".into());
        }
        let mut sent = 0;
        let mut failed = 0;
        for hwnd in windows {
            if verify_active(handle).is_err() {
                return Ok(format!("Process {pid} exited."));
            }
            let mut owner = 0;
            // SAFETY: `owner` is a valid out-pointer; Windows validates `hwnd` safely if destroyed.
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
            if owner != pid {
                continue;
            }
            // SAFETY: `hwnd` was verified to belong to `pid` and `WM_CLOSE` takes zero pointer payloads.
            match unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) } {
                Ok(()) => sent += 1,
                Err(_) => failed += 1,
            }
        }
        if sent == 0 {
            Err("Windows did not accept a close request for this process.".into())
        } else if failed > 0 {
            Ok(format!("Close requested for {sent} window(s) of PID {pid}. Windows blocked {failed} other request(s)."))
        } else {
            Ok(format!("Close requested for PID {pid}."))
        }
    }

    fn endpoints(pid: u32) -> (Option<Vec<Endpoint>>, bool) {
        // The SDK values passed to the IP Helper APIs are AF_INET and AF_INET6.
        const AF_INET: u32 = 2;
        const AF_INET6: u32 = 23;
        let port = |value: u32| u16::from_be(value as u16);
        let v4 = |address: u32, word| {
            SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(address.to_ne_bytes()),
                port(word),
            ))
        };
        let v6 = |address: [u8; 16], word, scope| {
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(address),
                port(word),
                0,
                u32::from_be(scope),
            ))
        };
        // SAFETY: Each paired C row type matches the exact address family and table class requested.
        let tables = unsafe {
            [
                owner_table::<MIB_TCPROW_OWNER_PID>(|buf, size| {
                    GetExtendedTcpTable(buf, size, false, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0)
                })
                .map(|rows| {
                    select(rows, pid, Protocol::Tcp, |r| {
                        (r.dwOwningPid, v4(r.dwLocalAddr, r.dwLocalPort))
                    })
                }),
                owner_table::<MIB_TCP6ROW_OWNER_PID>(|buf, size| {
                    GetExtendedTcpTable(buf, size, false, AF_INET6, TCP_TABLE_OWNER_PID_LISTENER, 0)
                })
                .map(|rows| {
                    select(rows, pid, Protocol::Tcp, |r| {
                        (
                            r.dwOwningPid,
                            v6(r.ucLocalAddr, r.dwLocalPort, r.dwLocalScopeId),
                        )
                    })
                }),
                owner_table::<MIB_UDPROW_OWNER_PID>(|buf, size| {
                    GetExtendedUdpTable(buf, size, false, AF_INET, UDP_TABLE_OWNER_PID, 0)
                })
                .map(|rows| {
                    select(rows, pid, Protocol::Udp, |r| {
                        (r.dwOwningPid, v4(r.dwLocalAddr, r.dwLocalPort))
                    })
                }),
                owner_table::<MIB_UDP6ROW_OWNER_PID>(|buf, size| {
                    GetExtendedUdpTable(buf, size, false, AF_INET6, UDP_TABLE_OWNER_PID, 0)
                })
                .map(|rows| {
                    select(rows, pid, Protocol::Udp, |r| {
                        (
                            r.dwOwningPid,
                            v6(r.ucLocalAddr, r.dwLocalPort, r.dwLocalScopeId),
                        )
                    })
                }),
            ]
        };
        let available = tables.iter().filter(|table| table.is_some()).count();
        if available == 0 {
            return (None, false);
        }
        let mut result: Vec<_> = tables.into_iter().flatten().flatten().collect();
        result.sort_unstable();
        result.dedup();
        (Some(result), available < 4)
    }

    fn select<Row>(
        rows: Vec<Row>,
        pid: u32,
        protocol: Protocol,
        unpack: impl Fn(Row) -> (u32, SocketAddr),
    ) -> Vec<Endpoint> {
        rows.into_iter()
            .filter_map(|row| {
                let (owner, address) = unpack(row);
                (owner == pid && address.port() != 0).then_some(Endpoint { protocol, address })
            })
            .collect()
    }

    // SAFETY: Caller must supply the plain `Copy` C row type matching the IP Helper table returned by `query`.
    unsafe fn owner_table<Row: Copy>(
        query: impl Fn(Option<*mut c_void>, &mut u32) -> u32,
    ) -> Option<Vec<Row>> {
        let mut required = 0;
        match query(None, &mut required) {
            code if code == ERROR_NOT_SUPPORTED.0 => return Some(Vec::new()),
            code if code == ERROR_SUCCESS.0 && required == 0 => return Some(Vec::new()),
            code if code == ERROR_INSUFFICIENT_BUFFER.0 => {}
            _ => return None,
        }
        for _ in 0..3 {
            if !(4..=16 * 1024 * 1024).contains(&required) {
                return None;
            }
            let mut buffer = vec![0u32; (required as usize).div_ceil(4)];
            let status = query(Some(buffer.as_mut_ptr().cast()), &mut required);
            if status == ERROR_INSUFFICIENT_BUFFER.0 {
                continue;
            }
            if status != ERROR_SUCCESS.0 {
                return None;
            }
            let count = buffer[0] as usize;
            if required < 4
                || count > (required as usize - 4) / size_of::<Row>()
                || 4 + count * size_of::<Row>() > buffer.len() * 4
            {
                return None;
            }
            let start = buffer.as_ptr().wrapping_add(1).cast::<Row>();
            return Some(
                (0..count)
                    .map(|index| {
                        // SAFETY: Verified `4 + count * size_of::<Row>() <= buffer.len() * 4` above,
                        // and `read_unaligned` handles any alignment differences safely.
                        unsafe { start.add(index).read_unaligned() }
                    })
                    .collect(),
            );
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::net::{TcpListener, UdpSocket};

        fn process_sample(pid: u32) -> ProcessStats {
            let mut system = System::new();
            let sys_pid = Pid::from_u32(pid);
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[sys_pid]),
                true,
                ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
            );
            let process = system
                .process(sys_pid)
                .expect("process must be in the snapshot");
            ProcessStats {
                pid,
                parent_pid: process.parent().map(Pid::as_u32),
                name: process.name().to_string_lossy().into_owned(),
                cpu_percent: None,
                memory_bytes: 0,
                executable: process.exe().map(Path::to_owned),
                started_at: Some(process.start_time()),
            }
        }

        #[test]
        fn reads_native_details_and_owns_loopback_endpoints() {
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut sample = process_sample(std::process::id());
            let details = inspect(&sample).expect("current process must be inspectable");
            assert!(details.command.is_some());
            assert!(details.threads.is_some_and(|threads| threads > 0));
            assert!(details.handles.is_some_and(|handles| handles > 0));
            assert!(details.io.is_some());
            let endpoints = details
                .endpoints
                .expect("endpoint tables must be available");
            assert!(endpoints.contains(&Endpoint {
                protocol: Protocol::Tcp,
                address: tcp.local_addr().unwrap(),
            }));
            assert!(endpoints.contains(&Endpoint {
                protocol: Protocol::Udp,
                address: udp.local_addr().unwrap(),
            }));
            assert!(prepare_stop(&sample, StopMode::Force).is_err());
            sample.started_at = sample.started_at.map(|start| start - 1);
            assert!(inspect(&sample).is_err());
        }

        #[test]
        fn force_quit_checks_review_identity_before_acting() {
            use std::os::windows::process::CommandExt;
            use std::process::{Child, Command, Stdio};
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;

            struct ChildGuard(Child);

            impl Drop for ChildGuard {
                fn drop(&mut self) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }

            let command = std::env::var_os("ComSpec").expect("Windows command interpreter");
            let mut child = ChildGuard(
                Command::new(command)
                    .args(["/D", "/Q"])
                    .creation_flags(CREATE_NO_WINDOW.0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("create disposable process"),
            );
            let sample = process_sample(child.0.id());
            assert!(prepare_stop(&sample, StopMode::Close).is_err());
            let mut stale = prepare_stop(&sample, StopMode::Force).expect("review disposable PID");
            stale.creation -= 1;
            assert!(stop(stale).is_err());
            assert!(child.0.try_wait().unwrap().is_none());
            let review = prepare_stop(&sample, StopMode::Force).unwrap();
            stop(review).expect("force quit the disposable process");
            assert_eq!(child.0.try_wait().unwrap().unwrap().code(), Some(1));
        }
    }
}
