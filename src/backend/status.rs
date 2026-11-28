use std::path::PathBuf;

#[derive(Clone, Debug, Default)]
pub struct StatusSnapshot {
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
        counters: Option<PerformanceCounters>,
        last_network: Option<NetworkSample>,
        process_identities: HashSet<(u32, u64)>,
    }

    impl DashboardSampler {
        fn new() -> Self {
            Self {
                system: System::new(),
                counters: PerformanceCounters::new(),
                last_network: None,
                process_identities: HashSet::new(),
            }
        }

        fn sample(&mut self, include_processes: bool) -> StatusSnapshot {
            let mut snapshot = StatusSnapshot::default();
            if let Some(counters) = &mut self.counters {
                counters.update(&mut snapshot);
            }

            self.system
                .refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
            let total = self.system.total_memory();
            if total != 0 {
                snapshot.memory_total = Some(total);
                snapshot.memory_used = Some(self.system.used_memory());
            }

            let network = NetworkSample::read();
            if let (Some(current), Some(previous)) = (&network, &self.last_network) {
                let (down, up) = current.rates_since(previous);
                snapshot.network_down_per_sec = Some(down);
                snapshot.network_up_per_sec = Some(up);
            }
            self.last_network = network;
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
            let mut identities = HashSet::with_capacity(self.system.processes().len());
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
                        identities.insert(identity);
                        (self.process_identities.contains(&identity) && cpu.is_finite())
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
            self.process_identities = identities;
            processes
        }
    }

    struct PerformanceCounters {
        query: PdhQuery,
        gpu: Option<isize>,
        disk_read: Option<isize>,
        disk_write: Option<isize>,
        gpu_buffer: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
    }

    impl PerformanceCounters {
        fn new() -> Option<Self> {
            let query = PdhQuery::new()?;
            Some(Self {
                gpu: query.add_counter(w!(r"\GPU Engine(*)\Utilization Percentage")),
                disk_read: query.add_counter(w!(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec")),
                disk_write: query.add_counter(w!(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec")),
                query,
                gpu_buffer: Vec::new(),
            })
        }

        fn update(&mut self, snapshot: &mut StatusSnapshot) {
            if !self.query.collect() {
                return;
            }

            snapshot.gpu_percent = self.gpu.and_then(|counter| self.gpu_usage(counter));
            snapshot.disk_read_per_sec = self.disk_read.and_then(counter_value).map(bytes);
            snapshot.disk_write_per_sec = self.disk_write.and_then(counter_value).map(bytes);
        }

        fn gpu_usage(&mut self, counter: isize) -> Option<f32> {
            let mut buffer_bytes = 0;
            let mut item_count = 0;
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &mut buffer_bytes,
                    &mut item_count,
                    None,
                )
            };
            if status != PDH_MORE_DATA || buffer_bytes == 0 {
                return None;
            }

            let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            // PDH returns item structs and their names in the same aligned buffer.
            self.gpu_buffer.resize_with(
                (buffer_bytes as usize).div_ceil(item_size),
                PDH_FMT_COUNTERVALUE_ITEM_W::default,
            );
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &mut buffer_bytes,
                    &mut item_count,
                    Some(self.gpu_buffer.as_mut_ptr()),
                )
            };
            if status != 0 {
                return None;
            }

            let mut engines = HashMap::new();
            for item in self.gpu_buffer.get(..item_count as usize)? {
                let Some(value) = valid_counter_value(item.FmtValue) else {
                    continue;
                };
                if !item.szName.is_null() {
                    // PDH writes terminated names into the caller's buffer.
                    if let Ok(instance) = unsafe { item.szName.to_string() } {
                        let instance = instance.split('#').next().unwrap_or(&instance);
                        if let Some((_, engine)) = instance.split_once("_luid_") {
                            *engines.entry(engine.to_owned()).or_insert(0.0) += value;
                        }
                    }
                }
            }

            // Report the busiest GPU engine across all adapters, summing each engine's
            // process utilization. This matches the approach used by Task Manager.
            engines.into_values().reduce(f64::max).map(percent)
        }
    }

    struct PdhQuery {
        handle: isize,
        has_baseline: bool,
    }

    impl PdhQuery {
        fn new() -> Option<Self> {
            let mut handle = 0;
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
            (unsafe { PdhAddEnglishCounterW(self.handle, path, 0, &mut counter) } == 0)
                .then_some(counter)
        }

        fn collect(&mut self) -> bool {
            let succeeded = unsafe { PdhCollectQueryData(self.handle) } == 0;
            let had_baseline = std::mem::replace(&mut self.has_baseline, succeeded);
            succeeded && had_baseline
        }
    }

    impl Drop for PdhQuery {
        fn drop(&mut self) {
            unsafe { PdhCloseQuery(self.handle) };
        }
    }

    fn counter_value(counter: isize) -> Option<f64> {
        // The windows crate omits PDH_FMT_NOCAP100 from Pdh.h.
        const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
        let format = PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100);
        let mut value = PDH_FMT_COUNTERVALUE::default();
        if unsafe { PdhGetFormattedCounterValue(counter, format, None, &mut value) } != 0 {
            return None;
        }
        valid_counter_value(value)
    }

    fn valid_counter_value(value: PDH_FMT_COUNTERVALUE) -> Option<f64> {
        if !matches!(value.CStatus, PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA) {
            return None;
        }
        // Both callers requested PDH_FMT_DOUBLE.
        let number = unsafe { value.Anonymous.doubleValue };
        (number.is_finite() && number >= 0.0).then_some(number)
    }

    fn percent(value: f64) -> f32 {
        value.clamp(0.0, 100.0) as f32
    }

    fn bytes(value: f64) -> u64 {
        value.round() as u64
    }

    struct NetworkSample {
        time: Instant,
        octets: HashMap<GUID, (u64, u64)>,
    }

    impl NetworkSample {
        fn read() -> Option<Self> {
            const HARDWARE_INTERFACE: u8 = 1;
            const FILTER_INTERFACE: u8 = 1 << 1;
            const ENDPOINT_INTERFACE: u8 = 1 << 7;

            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            if unsafe { GetIfTable2(&mut table) } != ERROR_SUCCESS || table.is_null() {
                return None;
            }
            let time = Instant::now();
            // GetIfTable2 allocates NumEntries rows behind the single-element Table field.
            let rows: &[MIB_IF_ROW2] = unsafe {
                slice::from_raw_parts(
                    addr_of!((*table).Table).cast(),
                    (*table).NumEntries as usize,
                )
            };
            let mut hardware = HashMap::new();
            let mut virtual_adapters = HashMap::new();
            for row in rows {
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                if row.OperStatus != IfOperStatusUp
                    || row.Type == IF_TYPE_SOFTWARE_LOOPBACK
                    || flags & (FILTER_INTERFACE | ENDPOINT_INTERFACE) != 0
                {
                    continue;
                }
                let octets = (row.InOctets, row.OutOctets);
                if flags & HARDWARE_INTERFACE != 0 {
                    hardware.insert(row.InterfaceGuid, octets);
                } else if row.Type != IF_TYPE_TUNNEL {
                    virtual_adapters.insert(row.InterfaceGuid, octets);
                }
            }
            unsafe { FreeMibTable(table.cast()) };
            // Prefer physical links so traffic traversing a VPN or vSwitch is counted once.
            let octets = if hardware.is_empty() {
                virtual_adapters
            } else {
                hardware
            };
            Some(Self { time, octets })
        }

        fn rates_since(&self, previous: &Self) -> (u64, u64) {
            let mut received = 0u64;
            let mut sent = 0u64;
            for (interface, &(current_in, current_out)) in &self.octets {
                if let Some(&(previous_in, previous_out)) = previous.octets.get(interface) {
                    received = received.saturating_add(current_in.saturating_sub(previous_in));
                    sent = sent.saturating_add(current_out.saturating_sub(previous_out));
                }
            }
            let seconds = self.time.duration_since(previous.time).as_secs_f64();
            if seconds == 0.0 {
                return (0, 0);
            }
            (
                bytes(received as f64 / seconds),
                bytes(sent as f64 / seconds),
            )
        }
    }

    fn battery_status() -> Option<BatteryStatus> {
        let mut power = SYSTEM_POWER_STATUS::default();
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
}
