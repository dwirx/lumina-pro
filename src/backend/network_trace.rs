use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS};
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, OpenTraceW, ProcessTrace, StartTraceW, TcpIpGuid, UdpIpGuid,
    CONTROLTRACE_HANDLE, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_FLAG_NETWORK_TCPIP,
    EVENT_TRACE_LOGFILEW, EVENT_TRACE_LOGFILEW_0, EVENT_TRACE_LOGFILEW_1, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, PROCESSTRACE_HANDLE,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, WNODE_FLAG_TRACED_GUID,
};

use super::Traffic;

#[derive(Default)]
struct TraceData {
    traffic: Mutex<HashMap<u32, Traffic>>,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct ProcessRow {
    pub name: String,
    pub pid: u32,
    pub executable: Option<PathBuf>,
    pub rate: Traffic,
    pub captured: Traffic,
}

pub struct ProcessTraffic {
    handle: CONTROLTRACE_HANDLE,
    consumer: PROCESSTRACE_HANDLE,
    data: Arc<TraceData>,
    worker: Option<thread::JoinHandle<()>>,
    processes: System,
    rows: HashMap<(u32, u64), ProcessRow>,
    scratch_traffic: HashMap<u32, Traffic>,
    last_poll: Instant,
    poll_count: u64,
}

#[repr(C)]
struct Properties {
    trace: EVENT_TRACE_PROPERTIES,
    name: [u16; 128],
}

impl Properties {
    fn new() -> Self {
        let mut properties = Self {
            trace: EVENT_TRACE_PROPERTIES::default(),
            name: [0; 128],
        };
        properties.trace.Wnode.BufferSize = size_of::<Self>() as u32;
        properties.trace.LoggerNameOffset = offset_of!(Self, name) as u32;
        properties
    }
}

impl ProcessTraffic {
    pub fn start() -> Result<Self, String> {
        let mut properties = Properties::new();
        // SAFETY: `CoCreateGuid` has no preconditions and returns a fresh GUID value.
        let guid = unsafe { CoCreateGuid() }.map_err(|error| error.to_string())?;
        let mut name: Vec<u16> = format!("Lumina Network {guid:?}")
            .encode_utf16()
            .chain([0])
            .collect();
        properties.trace.Wnode.Guid = guid;
        properties.trace.Wnode.ClientContext = 1;
        properties.trace.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        properties.trace.LogFileMode = EVENT_TRACE_SYSTEM_LOGGER_MODE | EVENT_TRACE_REAL_TIME_MODE;
        properties.trace.FlushTimer = 1;
        properties.trace.EnableFlags = EVENT_TRACE_FLAG_NETWORK_TCPIP;

        let mut handle = CONTROLTRACE_HANDLE { Value: 0 };
        // SAFETY: `name` is NUL-terminated UTF-16 and `properties.trace.Wnode.BufferSize` matches `Properties`.
        let status =
            unsafe { StartTraceW(&mut handle, PCWSTR(name.as_ptr()), &mut properties.trace) };
        if status == ERROR_ACCESS_DENIED {
            return Err(
                "Windows denied ETW capture. Run Lumina as Administrator for per-app usage.".into(),
            );
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "Windows could not start per-app capture (error {}).",
                status.0
            ));
        }

        let data = Arc::new(TraceData::default());
        let mut trace = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_mut_ptr()),
            Anonymous1: EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME,
            },
            Anonymous2: EVENT_TRACE_LOGFILEW_1 {
                EventRecordCallback: Some(network_event),
            },
            Context: Arc::as_ptr(&data).cast_mut().cast(),
            ..Default::default()
        };
        // SAFETY: `trace` points to NUL-terminated `name` and `data` remains alive until `worker` joins.
        let consumer = unsafe { OpenTraceW(&mut trace) };
        if consumer.Value == u64::MAX {
            // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
            let error = unsafe { windows::Win32::Foundation::GetLastError() };
            stop_session(handle);
            return Err(format!(
                "Windows could not open per-app capture (error {}).",
                error.0
            ));
        }

        let context = Arc::clone(&data);
        let worker = thread::Builder::new()
            .name("network-etw".into())
            .spawn(move || {
                // SAFETY: `consumer` is an open ETW handle and `context` keeps `TraceData` alive during processing.
                let _ = unsafe { ProcessTrace(&[consumer], None, None) };
                context.closed.store(true, Ordering::Release);
            })
            .map_err(|error| {
                stop_session(handle);
                // SAFETY: `consumer` was opened by `OpenTraceW` and is closed once on spawn failure.
                let _ = unsafe { CloseTrace(consumer) };
                error.to_string()
            })?;
        Ok(Self {
            handle,
            consumer,
            data,
            worker: Some(worker),
            processes: System::new(),
            rows: HashMap::new(),
            scratch_traffic: HashMap::new(),
            last_poll: Instant::now(),
            poll_count: 0,
        })
    }

    pub fn stopped(&self) -> bool {
        self.data.closed.load(Ordering::Acquire)
    }

    pub fn sample(&mut self) -> Option<Vec<ProcessRow>> {
        let elapsed = self.last_poll.elapsed().as_secs_f64();
        if !elapsed.is_finite() || elapsed < 1.0 {
            return None;
        }
        self.last_poll = Instant::now();
        self.scratch_traffic.clear();
        {
            let mut data = self.data.traffic.lock().ok()?;
            std::mem::swap(&mut *data, &mut self.scratch_traffic);
        }
        // Refresh only newly seen PIDs on regular ticks, and re-verify all active networking PIDs
        // every 10 polls to detect PID reuse without burning UI-thread CPU every second.
        self.poll_count = self.poll_count.wrapping_add(1);
        let full_refresh = self.poll_count % 10 == 1;
        let pids: Vec<_> = self
            .scratch_traffic
            .keys()
            .map(|pid| Pid::from_u32(*pid))
            .filter(|pid| full_refresh || self.processes.process(*pid).is_none())
            .collect();
        if !pids.is_empty() {
            self.processes.refresh_processes_specifics(
                ProcessesToUpdate::Some(&pids),
                full_refresh,
                ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
            );
        }
        for row in self.rows.values_mut() {
            row.rate = Traffic::default();
        }
        for (&pid, &captured) in &self.scratch_traffic {
            let process = self.processes.process(Pid::from_u32(pid));
            let start = process.map_or(0, |process| process.start_time());
            let row = self.rows.entry((pid, start)).or_insert_with(|| ProcessRow {
                name: process
                    .map(|process| process.name().to_string_lossy().into_owned())
                    .unwrap_or_else(|| {
                        if pid == 0 {
                            "System".into()
                        } else {
                            "Unknown process".into()
                        }
                    }),
                pid,
                executable: None,
                rate: Traffic::default(),
                captured: Traffic::default(),
            });
            if row.executable.is_none() {
                row.executable = process.and_then(|process| process.exe()).map(PathBuf::from);
            }
            row.captured.add(captured);
            row.rate = Traffic {
                down: (captured.down as f64 / elapsed) as u64,
                up: (captured.up as f64 / elapsed) as u64,
            };
        }
        let mut rows: Vec<_> = self.rows.values().cloned().collect();
        rows.sort_unstable_by(|a, b| {
            b.rate
                .total()
                .cmp(&a.rate.total())
                .then_with(|| b.captured.total().cmp(&a.captured.total()))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        if self.rows.len() > 4096 {
            self.rows.retain(|_, row| row.rate.total() != 0);
        }
        Some(rows)
    }
}

impl Drop for ProcessTraffic {
    fn drop(&mut self) {
        stop_session(self.handle);
        // SAFETY: `self.consumer` was opened by `OpenTraceW` and is closed once before joining `worker`.
        let _ = unsafe { CloseTrace(self.consumer) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn stop_session(handle: CONTROLTRACE_HANDLE) {
    let mut properties = Properties::new();
    // SAFETY: `handle` is an active ETW session handle and `properties` has a valid `BufferSize`.
    let _ = unsafe {
        ControlTraceW(
            handle,
            PCWSTR::null(),
            &mut properties.trace,
            EVENT_TRACE_CONTROL_STOP,
        )
    };
}

// SAFETY: Invoked by ETW on `ProcessTrace` with a valid `EVENT_RECORD` pointer and our `TraceData` context.
unsafe extern "system" fn network_event(record: *mut EVENT_RECORD) {
    // SAFETY: `record` is checked for null via `as_ref` and remains valid for the duration of the callback.
    let Some(record) = (unsafe { record.as_ref() }) else {
        return;
    };
    let header = &record.EventHeader;
    if (header.ProviderId != TcpIpGuid && header.ProviderId != UdpIpGuid)
        || header.EventDescriptor.Version < 2
        || record.UserDataLength < 8
        || record.UserData.is_null()
    {
        return;
    }
    let upload = match header.EventDescriptor.Opcode {
        10 | 26 => true,
        11 | 27 => false,
        _ => return,
    };
    // For classic v2 network events, the payload's PID is the originating process.
    // The event header can identify a worker thread on a different process.
    // SAFETY: Checked `UserDataLength >= 8` and `!UserData.is_null()` above.
    let payload = unsafe { std::slice::from_raw_parts(record.UserData.cast::<u8>(), 8) };
    let pid = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let bytes = u64::from(u32::from_le_bytes([
        payload[4], payload[5], payload[6], payload[7],
    ]));
    // SAFETY: `UserContext` was set to `Arc::as_ptr(&data)` which outlives `ProcessTrace`.
    let Some(data) = (unsafe { record.UserContext.cast::<TraceData>().as_ref() }) else {
        return;
    };
    if let Ok(mut traffic) = data.traffic.lock() {
        let entry = traffic.entry(pid).or_default();
        if upload {
            entry.up = entry.up.saturating_add(bytes);
        } else {
            entry.down = entry.down.saturating_add(bytes);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_events_use_payload_pid_and_direction() {
        let data = TraceData::default();
        let mut payload = [0u8; 8];
        payload[..4].copy_from_slice(&42u32.to_le_bytes());
        payload[4..].copy_from_slice(&1024u32.to_le_bytes());
        let mut event = EVENT_RECORD {
            UserData: payload.as_mut_ptr().cast(),
            UserDataLength: payload.len() as u16,
            UserContext: std::ptr::from_ref(&data).cast_mut().cast(),
            ..Default::default()
        };
        event.EventHeader.ProcessId = 998;
        event.EventHeader.EventDescriptor.Version = 2;
        event.EventHeader.ProviderId = TcpIpGuid;
        event.EventHeader.EventDescriptor.Opcode = 10;
        // SAFETY: `event` points to live stack `payload` (8 bytes) and `data` for the test callback.
        unsafe {
            network_event(&mut event);
        }
        event.EventHeader.ProviderId = UdpIpGuid;
        event.EventHeader.EventDescriptor.Opcode = 27;
        // SAFETY: Same live stack `event` and `data` as above.
        unsafe {
            network_event(&mut event);
        }
        event.EventHeader.EventDescriptor.Opcode = 17;
        // SAFETY: Same live stack `event` and `data` as above.
        unsafe {
            network_event(&mut event);
        }
        let totals = data.traffic.lock().unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[&42].down, 1024);
        assert_eq!(totals[&42].up, 1024);
    }
}
