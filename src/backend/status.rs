use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub struct StatusSnapshot {
    pub sensors: super::sensors::Sensors,
    pub swap_used: Option<u64>,
    pub cpu_name: String,
    pub cpu_mhz: u64,
    pub display_adapter: String,
    pub network_label: String,
    pub os_name: String,
    pub cpu_count: usize,
    pub uptime_secs: u64,
    pub system_drive: Option<(u64, u64)>,
    pub disk_busy: Option<f32>,
    pub cpu_percent: Option<f32>,
    pub gpu_percent: Option<f32>,
    pub memory_used: Option<u64>,
    pub memory_total: Option<u64>,
    pub disk_read_per_sec: Option<u64>,
    pub disk_write_per_sec: Option<u64>,
    pub network_down_per_sec: Option<u64>,
    pub network_up_per_sec: Option<u64>,
    pub battery: Option<BatteryStatus>,
    pub processes: Vec<ProcessStats>,
}

#[derive(Clone, Copy, Debug)]
pub struct BatteryStatus {
    pub percent: u8,
    pub plugged_in: Option<bool>,
    pub remaining_seconds: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ProcessStats {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub cpu_percent: Option<f32>,
    pub memory_bytes: u64,
    pub executable: Option<PathBuf>,
    /// Seconds since the Unix epoch.
    pub started_at: Option<u64>,
}

#[cfg(windows)]
pub(super) use windows_status::NetworkSample;
#[cfg(windows)]
pub use windows_status::StatusSampler;

#[cfg(not(windows))]
pub struct StatusSampler;

#[cfg(not(windows))]
impl StatusSampler {
    pub fn new() -> Self {
        Self
    }

    pub fn sample_cpu(&mut self) -> Option<f32> {
        None
    }

    pub fn sample(&mut self, _include_processes: bool) -> StatusSnapshot {
        StatusSnapshot::default()
    }
}

#[cfg(windows)]
mod windows_status {
    use std::collections::{HashMap, HashSet};
    use std::mem::size_of;
    use std::ptr::{addr_of, null_mut};
    use std::slice;
    use std::time::Instant;

    use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    use windows::core::{w, GUID, PCWSTR};
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, MIB_IF_ROW2,
        MIB_IF_TABLE2,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
        PdhGetFormattedCounterValue, PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA,
        PDH_FMT, PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
    };
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    use super::{BatteryStatus, ProcessStats, StatusSnapshot};

    pub struct StatusSampler {
        cpu: Option<(PdhQuery, isize)>,
        dashboard: Option<DashboardSampler>,
    }

    impl StatusSampler {
        pub fn new() -> Self {
            Self {
                cpu: None,
                dashboard: None,
            }
        }

        pub fn sample_cpu(&mut self) -> Option<f32> {
            self.dashboard = None;
            self.read_cpu()
        }

        pub fn sample(&mut self, include_processes: bool) -> StatusSnapshot {
            let cpu_percent = self.read_cpu();
            let mut snapshot = self
                .dashboard
                .get_or_insert_with(DashboardSampler::new)
                .sample(include_processes);
            snapshot.cpu_percent = cpu_percent;
            snapshot
        }

        fn read_cpu(&mut self) -> Option<f32> {
            if self.cpu.is_none() {
                let query = PdhQuery::new()?;
                let counter = query
                    .add_counter(w!(r"\Processor Information(_Total)\% Processor Time"))
                    .or_else(|| query.add_counter(w!(r"\Processor(_Total)\% Processor Time")))?;
                self.cpu = Some((query, counter));
            }
            let (query, counter) = self.cpu.as_mut()?;
            if !query.collect() {
                return None;
            }
            counter_value(*counter).map(percent)
        }
    }

    struct DashboardSampler {
        system: System,
        os_name: String,
        display_adapter: String,
        counters: Option<PerformanceCounters>,
        last_network: Option<NetworkSample>,
        process_identities: HashSet<(u32, u64)>,
        process_identities_scratch: HashSet<(u32, u64)>,
    }

    impl DashboardSampler {
        fn new() -> Self {
            Self {
                system: {
                    let mut system = System::new();
                    system.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing().with_frequency());
                    system
                },
                display_adapter: primary_adapter(),
                os_name: System::long_os_version().unwrap_or_default(),
                counters: PerformanceCounters::new(),
                last_network: None,
                process_identities: HashSet::new(),
                process_identities_scratch: HashSet::new(),
            }
        }

        fn sample(&mut self, include_processes: bool) -> StatusSnapshot {
            let mut snapshot = StatusSnapshot {
                cpu_name: self
                    .system
                    .cpus()
                    .first()
                    .map(|cpu| cpu.brand().to_owned())
                    .unwrap_or_default(),
                sensors: crate::backend::sensors::latest(),
                cpu_count: self.system.cpus().len(),
                cpu_mhz: self.system.cpus().first().map_or(0, |cpu| cpu.frequency()),
                display_adapter: self.display_adapter.clone(),
                os_name: self.os_name.clone(),
                uptime_secs: System::uptime(),
                system_drive: system_drive_space(),
                ..Default::default()
            };
            if let Some(counters) = &mut self.counters {
                counters.update(&mut snapshot);
            }

            self.system
                .refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram().with_swap());
            snapshot.swap_used = Some(self.system.used_swap());
            let total = self.system.total_memory();
            if total != 0 {
                snapshot.memory_total = Some(total);
                snapshot.memory_used = Some(self.system.used_memory());
            }

            let network = NetworkSample::read();
            snapshot.network_label = network
                .as_ref()
                .map(|network| network.label.clone())
                .unwrap_or_default();
            let keep_previous = match (&network, &self.last_network) {
                (Some(current), Some(previous)) => {
                    let elapsed = current
                        .time
                        .saturating_duration_since(previous.time)
                        .as_secs_f64();
                    if elapsed < NetworkSample::MIN_RATE_WINDOW_SECS {
                        // Preserve the previous baseline across rapid tab/mode switches so the
                        // next normal tick produces a clean rate without a fake 100x spike.
                        true
                    } else {
                        if let Some((down, up)) = current.rates_since(previous) {
                            snapshot.network_down_per_sec = Some(down);
                            snapshot.network_up_per_sec = Some(up);
                        }
                        false
                    }
                }
                _ => false,
            };
            if !keep_previous {
                self.last_network = network;
            }
            snapshot.battery = battery_status();

            if include_processes {
                snapshot.processes = self.sample_processes();
            } else {
                self.process_identities.clear();
            }
            snapshot
        }

        fn sample_processes(&mut self) -> Vec<ProcessStats> {
            let refresh_kind = ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .with_exe(UpdateKind::OnlyIfNotSet);
            self.system
                .refresh_processes_specifics(ProcessesToUpdate::All, true, refresh_kind);

            let logical_cpus = self.system.cpus().len().max(1) as f32;
            self.process_identities_scratch.clear();
            let prev = &self.process_identities;
            let next = &mut self.process_identities_scratch;
            let processes = self
                .system
                .processes()
                .values()
                .filter(|process| process.pid().as_u32() != 0)
                .map(|process| {
                    let pid = process.pid().as_u32();
                    let start = process.start_time();
                    let started_at = (start != 0).then_some(start);
                    let cpu = process.cpu_usage() / logical_cpus;
                    let cpu_percent = started_at.and_then(|start| {
                        let identity = (pid, start);
                        next.insert(identity);
                        (prev.contains(&identity) && cpu.is_finite())
                            .then_some(cpu.clamp(0.0, 100.0))
                    });

                    ProcessStats {
                        pid,
                        parent_pid: process.parent().map(|pid| pid.as_u32()),
                        name: process.name().to_string_lossy().into_owned(),
                        cpu_percent,
                        memory_bytes: process.memory(),
                        executable: process.exe().map(|path| path.to_path_buf()),
                        started_at,
                    }
                })
                .collect();
            std::mem::swap(
                &mut self.process_identities,
                &mut self.process_identities_scratch,
            );
            processes
        }
    }

    fn primary_adapter() -> String {
        use windows::Win32::Graphics::Gdi::{
            EnumDisplayDevicesW, DISPLAY_DEVICEW, DISPLAY_DEVICE_PRIMARY_DEVICE,
        };
        for index in 0..64 {
            let mut device = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            // SAFETY: `device.cb` is initialized to `size_of::<DISPLAY_DEVICEW>()`.
            if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0) }.as_bool() {
                break;
            }
            if device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0 {
                let end = device
                    .DeviceString
                    .iter()
                    .position(|v| *v == 0)
                    .unwrap_or(device.DeviceString.len());
                return String::from_utf16_lossy(&device.DeviceString[..end]);
            }
        }
        String::new()
    }

    fn system_drive_space() -> Option<(u64, u64)> {
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let windows = std::env::var_os("SystemRoot")?;
        let path: Vec<_> = windows.encode_wide().chain([0]).collect();
        let (mut free, mut total) = (0, 0);
        // SAFETY: `path` is NUL-terminated UTF-16 and `free`/`total` are valid writable out-pointers.
        unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(path.as_ptr()),
                Some(&mut free),
                Some(&mut total),
                None,
            )
        }
        .ok()?;
        (total > 0).then_some((free.min(total), total))
    }

    struct PerformanceCounters {
        query: PdhQuery,
        gpu: Option<isize>,
        disk_idle: Option<isize>,
        disk_read: Option<isize>,
        disk_write: Option<isize>,
        gpu_buffer: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
        gpu_engines: HashMap<String, f64>,
        gpu_name_buf: String,
    }

    impl PerformanceCounters {
        fn new() -> Option<Self> {
            let query = PdhQuery::new()?;
            Some(Self {
                gpu: query.add_counter(w!(r"\GPU Engine(*)\Utilization Percentage")),
                disk_idle: query.add_counter(w!(r"\PhysicalDisk(_Total)\% Idle Time")),
                disk_read: query.add_counter(w!(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec")),
                disk_write: query.add_counter(w!(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec")),
                query,
                gpu_buffer: Vec::new(),
                gpu_engines: HashMap::new(),
                gpu_name_buf: String::with_capacity(128),
            })
        }

        fn update(&mut self, snapshot: &mut StatusSnapshot) {
            if !self.query.collect() {
                return;
            }

            snapshot.gpu_percent = self.gpu.and_then(|counter| self.gpu_usage(counter));
            snapshot.disk_busy = self
                .disk_idle
                .and_then(counter_value)
                .map(|idle| percent(100.0 - idle));
            snapshot.disk_read_per_sec = self.disk_read.and_then(counter_value).map(bytes);
            snapshot.disk_write_per_sec = self.disk_write.and_then(counter_value).map(bytes);
        }

        fn gpu_usage(&mut self, counter: isize) -> Option<f32> {
            let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let mut buffer_bytes = (self.gpu_buffer.len() * item_size) as u32;
            let mut item_count = 0;
            let mut succeeded = false;
            for _ in 0..3 {
                let buf_ptr = if self.gpu_buffer.is_empty() {
                    None
                } else {
                    Some(self.gpu_buffer.as_mut_ptr())
                };
                // SAFETY: `counter` is a live PDH counter and `buf_ptr` (when `Some`) has capacity `buffer_bytes`.
                let status = unsafe {
                    PdhGetFormattedCounterArrayW(
                        counter,
                        PDH_FMT_DOUBLE,
                        &mut buffer_bytes,
                        &mut item_count,
                        buf_ptr,
                    )
                };
                if status == 0 {
                    succeeded = true;
                    break;
                }
                if status != PDH_MORE_DATA || buffer_bytes == 0 {
                    return None;
                }
                // PDH returns item structs and their names in the same aligned buffer.
                // Reserve small extra headroom so newly spawned GPU engines rarely require retries.
                let needed_items = (buffer_bytes as usize).div_ceil(item_size) + 8;
                self.gpu_buffer
                    .resize_with(needed_items, PDH_FMT_COUNTERVALUE_ITEM_W::default);
                buffer_bytes = (self.gpu_buffer.len() * item_size) as u32;
            }
            if !succeeded {
                return None;
            }

            self.gpu_engines.clear();
            for item in self.gpu_buffer.get(..item_count as usize)? {
                let Some(value) = valid_counter_value(item.FmtValue) else {
                    continue;
                };
                if !item.szName.is_null() {
                    self.gpu_name_buf.clear();
                    // SAFETY: PDH writes NUL-terminated UTF-16 names inside `self.gpu_buffer`
                    // which stays alive and unmodified while iterating.
                    let wide = unsafe { item.szName.as_wide() };
                    self.gpu_name_buf
                        .extend(std::char::decode_utf16(wide.iter().copied()).map(|r| {
                            r.unwrap_or(char::REPLACEMENT_CHARACTER)
                        }));
                    let instance = self
                        .gpu_name_buf
                        .split('#')
                        .next()
                        .unwrap_or(&self.gpu_name_buf);
                    if let Some((_, engine)) = instance.split_once("_luid_") {
                        if let Some(slot) = self.gpu_engines.get_mut(engine) {
                            *slot += value;
                        } else {
                            self.gpu_engines.insert(engine.to_owned(), value);
                        }
                    }
                }
            }

            // Report the busiest GPU engine across all adapters, summing each engine's
            // process utilization. This matches the approach used by Task Manager.
            self.gpu_engines.values().copied().reduce(f64::max).map(percent)
        }
    }

    struct PdhQuery {
        handle: isize,
        has_baseline: bool,
    }

    impl PdhQuery {
        fn new() -> Option<Self> {
            let mut handle = 0;
            // SAFETY: `handle` is a valid out-pointer for `PdhOpenQueryW` with real-time null source.
            if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut handle) } != 0 {
                return None;
            }
            Some(Self {
                handle,
                has_baseline: false,
            })
        }

        fn add_counter(&self, path: PCWSTR) -> Option<isize> {
            let mut counter = 0;
            // SAFETY: `self.handle` is an open PDH query and `path` is a static NUL-terminated UTF-16 literal.
            (unsafe { PdhAddEnglishCounterW(self.handle, path, 0, &mut counter) } == 0)
                .then_some(counter)
        }

        fn collect(&mut self) -> bool {
            // SAFETY: `self.handle` is an open PDH query handle.
            let succeeded = unsafe { PdhCollectQueryData(self.handle) } == 0;
            let had_baseline = std::mem::replace(&mut self.has_baseline, succeeded);
            succeeded && had_baseline
        }
    }

    impl Drop for PdhQuery {
        fn drop(&mut self) {
            // SAFETY: `self.handle` is owned by `PdhQuery` and closed once on drop.
            unsafe { PdhCloseQuery(self.handle) };
        }
    }

    fn counter_value(counter: isize) -> Option<f64> {
        // The windows crate omits PDH_FMT_NOCAP100 from Pdh.h.
        const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
        let format = PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100);
        let mut value = PDH_FMT_COUNTERVALUE::default();
        // SAFETY: `counter` belongs to a live query and `value` is a valid out-pointer.
        if unsafe { PdhGetFormattedCounterValue(counter, format, None, &mut value) } != 0 {
            return None;
        }
        valid_counter_value(value)
    }

    fn valid_counter_value(value: PDH_FMT_COUNTERVALUE) -> Option<f64> {
        if !matches!(value.CStatus, PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA) {
            return None;
        }
        // SAFETY: Both callers requested `PDH_FMT_DOUBLE`, so the `doubleValue` union arm is active.
        let number = unsafe { value.Anonymous.doubleValue };
        (number.is_finite() && number >= 0.0).then_some(number)
    }

    fn percent(value: f64) -> f32 {
        value.clamp(0.0, 100.0) as f32
    }

    fn bytes(value: f64) -> u64 {
        if !value.is_finite() || value <= 0.0 {
            return 0;
        }
        value.round() as u64
    }

    pub(crate) struct NetworkSample {
        pub(crate) label: String,
        time: Instant,
        octets: HashMap<GUID, (u64, u64)>,
    }

    impl NetworkSample {
        pub(crate) fn read() -> Option<Self> {
            const HARDWARE_INTERFACE: u8 = 1;
            const FILTER_INTERFACE: u8 = 1 << 1;
            const ENDPOINT_INTERFACE: u8 = 1 << 7;

            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            // SAFETY: `table` receives a MIB table allocated by `GetIfTable2` and freed via `FreeMibTable`.
            if unsafe { GetIfTable2(&mut table) } != ERROR_SUCCESS || table.is_null() {
                return None;
            }
            let time = Instant::now();
            // SAFETY: `GetIfTable2` succeeded and guarantees `NumEntries` contiguous `MIB_IF_ROW2` elements.
            let rows: &[MIB_IF_ROW2] = unsafe {
                slice::from_raw_parts(
                    addr_of!((*table).Table).cast(),
                    (*table).NumEntries as usize,
                )
            };
            let mut hardware: Vec<(GUID, (u64, u64), String)> = Vec::new();
            let mut virtual_adapters: Vec<(GUID, (u64, u64), String)> = Vec::new();
            for row in rows {
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                if row.OperStatus != IfOperStatusUp
                    || row.Type == IF_TYPE_SOFTWARE_LOOPBACK
                    || flags & (FILTER_INTERFACE | ENDPOINT_INTERFACE) != 0
                {
                    continue;
                }
                let is_hw = flags & HARDWARE_INTERFACE != 0;
                if !is_hw && (!hardware.is_empty() || row.Type == IF_TYPE_TUNNEL) {
                    continue;
                }
                let end = row
                    .Alias
                    .iter()
                    .position(|v| *v == 0)
                    .unwrap_or(row.Alias.len());
                let alias = String::from_utf16_lossy(&row.Alias[..end]);
                let octets = (row.InOctets, row.OutOctets);
                if is_hw {
                    hardware.push((row.InterfaceGuid, octets, alias));
                } else {
                    virtual_adapters.push((row.InterfaceGuid, octets, alias));
                }
            }
            // SAFETY: `table` was allocated by `GetIfTable2` and `rows` borrow has ended.
            unsafe { FreeMibTable(table.cast()) };
            // Prefer physical links so traffic traversing a VPN or vSwitch is counted once.
            let chosen = if hardware.is_empty() {
                virtual_adapters
            } else {
                hardware
            };
            let mut octets = HashMap::with_capacity(chosen.len());
            let mut names = Vec::with_capacity(chosen.len());
            for (guid, counts, alias) in chosen {
                if octets.insert(guid, counts).is_none() {
                    names.push(alias);
                }
            }
            names.sort_unstable();
            Some(Self {
                time,
                octets,
                label: names.join(" + "),
            })
        }

        const MIN_RATE_WINDOW_SECS: f64 = 0.05;
        const MAX_RATE_WINDOW_SECS: f64 = 15.0;

        pub(crate) fn bytes_since(&self, previous: &Self) -> Option<(u64, u64, f64)> {
            let mut received = 0u64;
            let mut sent = 0u64;
            let mut matched = false;
            for (interface, &(current_in, current_out)) in &self.octets {
                if let Some(&(previous_in, previous_out)) = previous.octets.get(interface) {
                    matched = true;
                    received = received.saturating_add(current_in.saturating_sub(previous_in));
                    sent = sent.saturating_add(current_out.saturating_sub(previous_out));
                }
            }
            let seconds = self.time.saturating_duration_since(previous.time).as_secs_f64();
            (matched && seconds.is_finite() && seconds > 0.0).then_some((received, sent, seconds))
        }

        fn rates_since(&self, previous: &Self) -> Option<(u64, u64)> {
            let (received, sent, seconds) = self.bytes_since(previous)?;
            if !(Self::MIN_RATE_WINDOW_SECS..=Self::MAX_RATE_WINDOW_SECS).contains(&seconds) {
                return None;
            }
            Some((
                bytes(received as f64 / seconds),
                bytes(sent as f64 / seconds),
            ))
        }
    }

    fn battery_status() -> Option<BatteryStatus> {
        let mut power = SYSTEM_POWER_STATUS::default();
        // SAFETY: `power` is a valid zero-initialized `SYSTEM_POWER_STATUS` out-pointer.
        unsafe { GetSystemPowerStatus(&mut power) }.ok()?;
        if power.BatteryFlag & 128 != 0 || power.BatteryLifePercent > 100 {
            return None;
        }
        let plugged_in = match power.ACLineStatus {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        };
        Some(BatteryStatus {
            percent: power.BatteryLifePercent,
            plugged_in,
            remaining_seconds: (plugged_in == Some(false) && power.BatteryLifeTime != u32::MAX)
                .then_some(power.BatteryLifeTime),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Duration;

        fn sample_at(time: Instant, in_octets: u64, out_octets: u64) -> NetworkSample {
            let mut octets = HashMap::new();
            octets.insert(GUID::from_u128(1), (in_octets, out_octets));
            NetworkSample {
                label: "Ethernet".into(),
                time,
                octets,
            }
        }

        #[test]
        fn rates_since_rejects_tiny_and_stale_windows_to_prevent_chart_spikes() {
            let t0 = Instant::now();
            let prev = sample_at(t0, 1_000, 500);

            // Normal 1-second window computes exact byte/sec rates.
            let normal = sample_at(t0 + Duration::from_secs(1), 11_000, 2_500);
            assert_eq!(normal.rates_since(&prev), Some((10_000, 2_000)));

            // Tiny 10ms window (e.g. rapid mode switch) is rejected instead of 100x spiking.
            let tiny = sample_at(t0 + Duration::from_millis(10), 11_000, 2_500);
            assert_eq!(tiny.rates_since(&prev), None);

            // Stale 30s post-sleep window is rejected.
            let stale = sample_at(t0 + Duration::from_secs(30), 301_000, 60_500);
            assert_eq!(stale.rates_since(&prev), None);
        }
    }
}
