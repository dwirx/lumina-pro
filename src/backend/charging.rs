use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use windows::Devices::Power::Battery;
use windows::System::Power::BatteryStatus;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

#[path = "charging_meter.rs"]
mod smart_meter;
use smart_meter::{LocalMeter, MeterReading};
#[path = "charging_backup.rs"]
mod backup;
pub use backup::DataAction;

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
pub const CONNECTION_INTERVAL: Duration = Duration::from_secs(1);
pub const EXAMPLE_RATE: f64 = 1_444.70;
pub const EXAMPLE_SYSTEM_WATTS: f64 = 15.0;
pub const PLN_PRESETS: [(&str, f64); 5] = [
    ("450 VA · subsidized prepaid", 415.0),
    ("900 VA · subsidized prepaid", 605.0),
    ("900 VA · nonsubsidized", 1_352.0),
    ("1,300 / 2,200 VA", EXAMPLE_RATE),
    ("3,500 VA and above", 1_699.53),
];
pub const PLN_TARIFF_SOURCE: &str =
    "https://jdih.esdm.go.id/storage/document/Permen%20ESDM%20Nomor%207%20Tahun%202024.pdf#page=12";
pub const PLN_TARIFF_ANNOUNCEMENT: &str = "https://gatrik.esdm.go.id/berita/jaga-daya-beli-dan-daya-saing-industri-menteri-esdm-tarif-listrik-tw-iv-tetap";
pub const EFFICIENCY_PRESETS: [(&str, f64); 3] = [
    ("Standard AC brick (85%)", 85.0),
    ("High-power / gaming adapter (87%)", 87.0),
    ("USB-C GaN adapter (88%)", 88.0),
];
/// Average Indonesian grid emission factor (kg CO2e per kWh, ESDM / PLN baseline).
pub const ID_GRID_CO2_KG_PER_KWH: f64 = 0.78;
const MAX_SAMPLE_GAP: u64 = 15;
const LIVE_SAMPLE_LIMIT: usize = 24;
const AUTO_CALIBRATION_MIN_WATTS: f64 = 3.0;
const AUTO_CALIBRATION_MAX_WATTS: f64 = 120.0;

fn default_true() -> bool {
    true
}

pub fn co2_kg(kwh: f64) -> f64 {
    if !kwh.is_finite() || kwh <= 0.0 {
        return 0.0;
    }
    kwh * ID_GRID_CO2_KG_PER_KWH
}

#[link(name = "kernel32")]
extern "system" {
    fn QueryUnbiasedInterruptTimePrecise(unbiased_time: *mut u64);
}

fn awake_time() -> Duration {
    // Windows 10+ reports elapsed working time in 100 ns ticks, excluding suspend.
    let mut ticks = 0;
    // SAFETY: `ticks` is a valid aligned writable `u64` out-pointer for kernel32.
    unsafe { QueryUnbiasedInterruptTimePrecise(&mut ticks) };
    Duration::from_nanos(ticks.saturating_mul(100))
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub enabled: bool,
    pub away: bool,
    pub home_rate: f64,
    pub away_rate: f64,
    pub use_meter: bool,
    pub meter_watts: f64,
    pub idle_meter_watts: f64,
    pub efficiency: f64,
    pub system_watts: f64,
    pub meter_address: Option<Ipv4Addr>,
    #[serde(default = "default_true")]
    pub auto_calibrate: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            away: false,
            home_rate: EXAMPLE_RATE,
            away_rate: 0.0,
            use_meter: false,
            meter_watts: 30.0,
            idle_meter_watts: 0.0,
            efficiency: 90.0,
            system_watts: EXAMPLE_SYSTEM_WATTS,
            meter_address: None,
            auto_calibrate: true,
        }
    }
}

impl Settings {
    pub fn rate(self) -> f64 {
        if self.away {
            self.away_rate
        } else {
            self.home_rate
        }
    }

    fn valid(self) -> bool {
        (0.0..=100_000.0).contains(&self.home_rate)
            && (0.0..=100_000.0).contains(&self.away_rate)
            && (0.1..=1_000.0).contains(&self.meter_watts)
            && (0.0..=1_000.0).contains(&self.idle_meter_watts)
            && (10.0..=100.0).contains(&self.efficiency)
            && (0.0..=500.0).contains(&self.system_watts)
            && self
                .meter_address
                .is_none_or(|address| address.is_private())
    }

    pub fn estimated_system_watts(self) -> f64 {
        // Older settings used zero to record only the battery's input.
        if self.system_watts == 0.0 {
            EXAMPLE_SYSTEM_WATTS
        } else {
            self.system_watts
        }
    }

    #[allow(dead_code, reason = "Backward-compatible static wall power helper exercised by unit tests")]
    pub fn wall_power(self, battery: Reading) -> Option<WallPower> {
        if battery.plugged_in != Some(true) {
            return None;
        }
        if let Some(watts) = self
            .manual_wall_watts(battery.charging)
            .filter(|w| w.is_finite() && *w >= 0.0)
        {
            return Some(WallPower {
                watts,
                system_watts: None,
                source: WallSource::Manual,
            });
        }
        let efficiency_pct = if self.efficiency.is_finite() {
            self.efficiency.clamp(10.0, 100.0)
        } else {
            90.0
        };
        let efficiency = efficiency_pct / 100.0;
        let (system_watts, source) =
            if self.idle_meter_watts.is_finite() && self.idle_meter_watts > 0.0 {
                (self.idle_meter_watts, WallSource::Calibrated)
            } else {
                let est = self.estimated_system_watts();
                let est = if est.is_finite() && est >= 0.0 {
                    est
                } else {
                    EXAMPLE_SYSTEM_WATTS
                };
                (est / efficiency, WallSource::Estimated)
            };
        let battery_watts = battery
            .charge_watts
            .filter(|w| battery.charging && w.is_finite() && *w >= 0.0)
            .unwrap_or(0.0);
        let watts = system_watts + battery_watts / efficiency;
        (watts.is_finite() && watts >= 0.0).then_some(WallPower {
            watts,
            system_watts: Some(system_watts),
            source,
        })
    }

    fn manual_wall_watts(self, charging: bool) -> Option<f64> {
        if !self.use_meter {
            return None;
        }
        if charging {
            return Some(self.meter_watts);
        }
        (self.idle_meter_watts > 0.0).then_some(self.idle_meter_watts)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WallSource {
    LiveMeter,
    Manual,
    Calibrated,
    Estimated,
}

impl WallSource {
    #[allow(dead_code, reason = "Backward-compatible display label kept alongside PowerSourceKind::label")]
    pub fn label(self) -> &'static str {
        match self {
            Self::LiveMeter => "Live wall meter",
            Self::Manual => "Entered meter reading",
            Self::Calibrated => "Calibrated estimate",
            Self::Estimated => "Configured estimate",
        }
    }
}

#[derive(Clone, Copy)]
pub struct WallPower {
    pub watts: f64,
    #[allow(dead_code, reason = "Backward-compatible WallPower field kept alongside PowerBreakdown")]
    pub system_watts: Option<f64>,
    pub source: WallSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSourceKind {
    SmartMeter,
    Manual,
    MeterCalibrated,
    AutoCalibrated,
    Estimated,
    OnBattery,
}

impl PowerSourceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::SmartMeter => "Smart Meter",
            Self::Manual => "Manual Meter",
            Self::MeterCalibrated => "Meter Calibrated",
            Self::AutoCalibrated => "Auto-Calibrated",
            Self::Estimated => "Estimated",
            Self::OnBattery => "On Battery",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PowerBreakdown {
    pub battery_charge_watts: f64,
    pub system_load_watts: f64,
    pub adapter_loss_watts: f64,
    pub wall_watts: f64,
    pub battery_discharge_watts: f64,
    pub source: PowerSourceKind,
}

impl PowerBreakdown {
    pub fn hourly_cost(&self, rate: f64) -> f64 {
        energy_cost(self.wall_watts, 3600.0, rate).1
    }
}

/// Live system load snapshot fed from Status/UI telemetry without spawning extra pollers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SystemLoad {
    pub cpu_percent: Option<f32>,
    pub gpu_percent: Option<f32>,
    pub gpu_power_watts: Option<f64>,
    pub brightness_percent: Option<u8>,
}

/// Passively learned laptop idle baseline from real DC battery discharge readings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AutoCalibration {
    pub idle_watts: Option<f64>,
    pub samples: u32,
}

impl AutoCalibration {
    /// Updates the idle DC wattage EMA from a real battery discharge reading, normalizing out
    /// live CPU/GPU/screen load so browsing or coding on battery stays well-calibrated.
    pub(crate) fn observe_dc(&mut self, discharge_watts: f64, load: SystemLoad) -> bool {
        if !discharge_watts.is_finite() || !(2.0..=180.0).contains(&discharge_watts) {
            return false;
        }
        let cpu_frac = load
            .cpu_percent
            .filter(|v| v.is_finite())
            .map(|v| f64::from(v.clamp(0.0, 100.0)) / 100.0)
            .unwrap_or(0.0);
        let gpu_frac = load
            .gpu_percent
            .filter(|v| v.is_finite())
            .map(|v| f64::from(v.clamp(0.0, 100.0)) / 100.0)
            .unwrap_or(0.0);
        let (net_watts, load_factor) = match load
            .gpu_power_watts
            .filter(|w| w.is_finite() && (0.5..=200.0).contains(w))
        {
            Some(gpu_w) if gpu_w < discharge_watts - 2.0 => {
                (discharge_watts - gpu_w, 1.0 + cpu_frac * 1.15)
            }
            _ => (discharge_watts, 1.0 + cpu_frac * 1.15 + gpu_frac * 0.75),
        };
        let screen_delta = load
            .brightness_percent
            .map(|b| (f64::from(b.min(100)) / 100.0 - 0.5) * 3.0)
            .unwrap_or(0.0);
        let inferred_idle = (net_watts / load_factor - screen_delta)
            .clamp(AUTO_CALIBRATION_MIN_WATTS, AUTO_CALIBRATION_MAX_WATTS);
        let next_samples = self.samples.saturating_add(1);
        let alpha = if next_samples <= 3 {
            1.0 / f64::from(next_samples)
        } else {
            0.15
        };
        let updated = match self.idle_watts {
            Some(prev) if prev.is_finite() => prev + alpha * (inferred_idle - prev),
            _ => inferred_idle,
        }
        .clamp(AUTO_CALIBRATION_MIN_WATTS, AUTO_CALIBRATION_MAX_WATTS);
        self.idle_watts = Some(updated);
        self.samples = next_samples;
        true
    }
}

fn dynamic_load_delta(base_dc_watts: f64, load: SystemLoad) -> f64 {
    let cpu_frac = load
        .cpu_percent
        .filter(|v| v.is_finite())
        .map(|v| f64::from(v.clamp(0.0, 100.0)) / 100.0)
        .unwrap_or(0.0);
    let cpu_headroom = (base_dc_watts * 1.35).clamp(12.0, 45.0);
    let cpu_extra = cpu_frac * cpu_headroom;
    let gpu_extra = match load
        .gpu_power_watts
        .filter(|w| w.is_finite() && (0.5..=400.0).contains(w))
    {
        Some(gpu_w) => gpu_w,
        None => {
            let gpu_frac = load
                .gpu_percent
                .filter(|v| v.is_finite())
                .map(|v| f64::from(v.clamp(0.0, 100.0)) / 100.0)
                .unwrap_or(0.0);
            gpu_frac * (base_dc_watts * 0.90).clamp(8.0, 35.0)
        }
    };
    let screen_delta = load
        .brightness_percent
        .map(|b| (f64::from(b.min(100)) / 100.0 - 0.5) * 3.0)
        .unwrap_or(0.0);
    cpu_extra + gpu_extra + screen_delta
}

#[derive(Clone, Copy, Default)]
pub struct Reading {
    pub present: Option<bool>,
    pub plugged_in: Option<bool>,
    pub charging: bool,
    pub percent: Option<u8>,
    pub charge_watts: Option<f64>,
    pub discharge_watts: Option<f64>,
    pub full_wh: Option<f64>,
    pub design_wh: Option<f64>,
    remaining_wh: Option<f64>,
}

impl Reading {
    pub fn minutes_to_full(self) -> Option<f64> {
        if !self.charging {
            return None;
        }
        let remaining = self.full_wh? - self.remaining_wh?;
        let minutes = remaining * 60.0 / self.charge_watts?;
        (0.0..=24.0 * 60.0).contains(&minutes).then_some(minutes)
    }

    pub fn minutes_to_empty(self) -> Option<f64> {
        if self.plugged_in == Some(true) || self.charging {
            return None;
        }
        let remaining = self.remaining_wh?;
        let discharge = self
            .discharge_watts
            .filter(|w| w.is_finite() && *w > 0.1)?;
        let minutes = remaining * 60.0 / discharge;
        (0.0..=72.0 * 60.0).contains(&minutes).then_some(minutes)
    }
}

pub fn energy_cost(watts: f64, seconds: f64, rate: f64) -> (f64, f64) {
    if !watts.is_finite()
        || !seconds.is_finite()
        || !rate.is_finite()
        || watts < 0.0
        || seconds < 0.0
        || rate < 0.0
    {
        return (0.0, 0.0);
    }
    let kwh = watts * seconds / 3_600_000.0;
    (kwh, kwh * rate)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub home_kwh: f64,
    pub away_kwh: f64,
    pub rupiah: f64,
    pub seconds: u64,
    pub idle_seconds: u64,
    pub peak_watts: f64,
}

impl Totals {
    pub fn kwh(self) -> f64 {
        self.home_kwh + self.away_kwh
    }

    fn add(&mut self, day: Self) {
        self.home_kwh += day.home_kwh;
        self.away_kwh += day.away_kwh;
        self.rupiah += day.rupiah;
        self.seconds += day.seconds;
        self.idle_seconds += day.idle_seconds;
        self.peak_watts = self.peak_watts.max(day.peak_watts);
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub ready: bool,
    pub storage_available: bool,
    pub error: Option<String>,
    pub settings: Settings,
    pub battery: Reading,
    pub today: Totals,
    pub week: Totals,
    pub month: Totals,
    pub all_time: Totals,
    pub history: Vec<(String, Totals)>,
    pub session: Totals,
    pub live_watts: VecDeque<f64>,
    pub positions: PanelPositions,
    pub system_load: SystemLoad,
    pub auto_calibration: AutoCalibration,
    pub live_cost_per_hour: f64,
    pub daily_average_kwh: f64,
    pub daily_average_cost: f64,
    pub projected_monthly_kwh: f64,
    pub projected_monthly_cost: f64,
    pub today_co2_kg: f64,
    pub month_co2_kg: f64,
    meter: Option<MeterReading>,
}

#[derive(Clone, Copy, Default)]
pub struct PanelPositions {
    pub tray: Option<[f32; 2]>,
    pub floating: Option<[f32; 2]>,
}

#[derive(Clone, Copy)]
pub enum PanelWindow {
    Tray,
    Floating,
}

impl PanelWindow {
    fn name(self) -> &'static str {
        match self {
            Self::Tray => "tray",
            Self::Floating => "floating",
        }
    }
}

impl Snapshot {
    fn adapter_efficiency(&self) -> f64 {
        let pct = if self.settings.efficiency.is_finite() {
            self.settings.efficiency.clamp(10.0, 100.0)
        } else {
            90.0
        };
        pct / 100.0
    }

    fn effective_base_dc_watts(&self) -> (f64, PowerSourceKind) {
        let efficiency = self.adapter_efficiency();
        if self.settings.idle_meter_watts.is_finite() && self.settings.idle_meter_watts > 0.0 {
            return (
                (self.settings.idle_meter_watts * efficiency).max(2.0),
                PowerSourceKind::MeterCalibrated,
            );
        }
        if self.settings.auto_calibrate && self.auto_calibration.samples > 0 {
            if let Some(idle_w) = self.auto_calibration.idle_watts.filter(|w| {
                w.is_finite() && (AUTO_CALIBRATION_MIN_WATTS..=AUTO_CALIBRATION_MAX_WATTS).contains(w)
            }) {
                return (idle_w, PowerSourceKind::AutoCalibrated);
            }
        }
        let est = self.settings.estimated_system_watts();
        let est = if est.is_finite() && est >= 0.0 {
            est
        } else {
            EXAMPLE_SYSTEM_WATTS
        };
        (est.max(2.0), PowerSourceKind::Estimated)
    }

    /// Full power breakdown for UI cards, stacked breakdown bars, and AC billing.
    /// On battery (DC), `wall_watts` is strictly `0.0` so electricity already counted while
    /// charging is never double-counted, while `battery_discharge_watts` reports live draw.
    pub fn power_breakdown(&self) -> Option<PowerBreakdown> {
        let efficiency = self.adapter_efficiency();
        if self.battery.plugged_in == Some(false) {
            let discharge = self
                .battery
                .discharge_watts
                .filter(|w| w.is_finite() && *w >= 0.0)
                .unwrap_or(0.0);
            let system_load_watts = if discharge > 0.0 {
                discharge
            } else {
                let (base, _) = self.effective_base_dc_watts();
                (base + dynamic_load_delta(base, self.system_load)).clamp(2.0, 350.0)
            };
            return Some(PowerBreakdown {
                battery_charge_watts: 0.0,
                system_load_watts,
                adapter_loss_watts: 0.0,
                wall_watts: 0.0,
                battery_discharge_watts: discharge,
                source: PowerSourceKind::OnBattery,
            });
        }
        if self.battery.plugged_in != Some(true) {
            return None;
        }
        let charge_watts = self
            .battery
            .charge_watts
            .filter(|w| self.battery.charging && w.is_finite() && *w >= 0.0)
            .unwrap_or(0.0);
        if let Some(reading) = self.meter.filter(|reading| {
            Some(reading.address) == self.settings.meter_address
                && reading.watts.is_finite()
                && reading.watts >= 0.0
        }) {
            let wall_watts = reading.watts;
            let adapter_loss_watts = (wall_watts * (1.0 - efficiency)).max(0.0);
            let system_load_watts = (wall_watts - adapter_loss_watts - charge_watts).max(0.0);
            return Some(PowerBreakdown {
                battery_charge_watts: charge_watts,
                system_load_watts,
                adapter_loss_watts,
                wall_watts,
                battery_discharge_watts: 0.0,
                source: PowerSourceKind::SmartMeter,
            });
        }
        if let Some(wall_watts) = self
            .settings
            .manual_wall_watts(self.battery.charging)
            .filter(|w| w.is_finite() && *w >= 0.0)
        {
            let adapter_loss_watts = (wall_watts * (1.0 - efficiency)).max(0.0);
            let system_load_watts = (wall_watts - adapter_loss_watts - charge_watts).max(0.0);
            return Some(PowerBreakdown {
                battery_charge_watts: charge_watts,
                system_load_watts,
                adapter_loss_watts,
                wall_watts,
                battery_discharge_watts: 0.0,
                source: PowerSourceKind::Manual,
            });
        }
        let (base_dc, source) = self.effective_base_dc_watts();
        let system_load_watts = (base_dc + dynamic_load_delta(base_dc, self.system_load))
            .clamp(2.0, 350.0);
        let dc_total = system_load_watts + charge_watts;
        let wall_watts = dc_total / efficiency;
        let adapter_loss_watts = (wall_watts - dc_total).max(0.0);
        (wall_watts.is_finite() && wall_watts >= 0.0).then_some(PowerBreakdown {
            battery_charge_watts: charge_watts,
            system_load_watts,
            adapter_loss_watts,
            wall_watts,
            battery_discharge_watts: 0.0,
            source,
        })
    }

    pub fn wall_power(&self) -> Option<WallPower> {
        let breakdown = self.power_breakdown()?;
        if breakdown.source == PowerSourceKind::OnBattery {
            return None;
        }
        let efficiency = self.adapter_efficiency();
        let (system_watts, source) = match breakdown.source {
            PowerSourceKind::SmartMeter => (None, WallSource::LiveMeter),
            PowerSourceKind::Manual => (None, WallSource::Manual),
            PowerSourceKind::MeterCalibrated | PowerSourceKind::AutoCalibrated => (
                Some(breakdown.system_load_watts / efficiency),
                WallSource::Calibrated,
            ),
            PowerSourceKind::Estimated => (
                Some(breakdown.system_load_watts / efficiency),
                WallSource::Estimated,
            ),
            PowerSourceKind::OnBattery => return None,
        };
        Some(WallPower {
            watts: breakdown.wall_watts,
            system_watts,
            source,
        })
    }
}

pub type SnapshotSink = Box<dyn Fn(&Snapshot) + Send>;

enum Command {
    Save(Settings),
    Position(PanelWindow, [f32; 2]),
    Data(DataAction, mpsc::Sender<Result<String, String>>),
    ResetAutoCalibration,
    Shutdown,
}

pub struct Monitor {
    settings_tx: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<Snapshot>>,
    system_load: Arc<Mutex<SystemLoad>>,
    revision: Arc<AtomicU64>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Monitor {
    pub fn new(path: Option<PathBuf>, sink: Option<SnapshotSink>) -> Self {
        let (settings_tx, settings_rx) = mpsc::channel();
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let system_load = Arc::new(Mutex::new(SystemLoad::default()));
        let revision = Arc::new(AtomicU64::new(0));
        let shared = Arc::clone(&snapshot);
        let shared_load = Arc::clone(&system_load);
        let shared_rev = Arc::clone(&revision);
        let worker = match std::thread::Builder::new()
            .name("lumina-charging".into())
            .spawn(move || {
                monitor(
                    path,
                    &shared,
                    &shared_load,
                    &shared_rev,
                    &settings_rx,
                    sink.as_deref(),
                )
            }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                *snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Snapshot {
                    ready: true,
                    error: Some(error.to_string()),
                    ..Snapshot::default()
                };
                revision.fetch_add(1, Ordering::Release);
                None
            }
        };
        Self {
            settings_tx,
            snapshot,
            system_load,
            revision,
            worker,
        }
    }

    /// Monotonically increasing revision bumped whenever the charging snapshot changes.
    /// UI panels can compare this before calling `snapshot()` to avoid redundant mutex locks
    /// and `Snapshot` clones on unchanged frames.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Feeds latest live CPU/GPU/brightness telemetry into the power model without blocking.
    pub fn update_system_load(&self, load: SystemLoad) {
        *self.system_load.lock().unwrap_or_else(|e| e.into_inner()) = load;
    }

    /// Resets the passively learned DC auto-calibration baseline.
    pub fn reset_auto_calibration(&self) -> bool {
        self.settings_tx.send(Command::ResetAutoCalibration).is_ok()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn save(&self, settings: Settings) -> bool {
        self.settings_tx.send(Command::Save(settings)).is_ok()
    }

    pub fn save_position(&self, panel: PanelWindow, position: [f32; 2]) -> bool {
        self.settings_tx
            .send(Command::Position(panel, position))
            .is_ok()
    }

    pub fn data(&self, action: DataAction) -> mpsc::Receiver<Result<String, String>> {
        let (reply, receiver) = mpsc::channel();
        let _ = self.settings_tx.send(Command::Data(action, reply));
        receiver
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.settings_tx.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct WinRt;

impl WinRt {
    fn initialize() -> Option<Self> {
        // SAFETY: The monitor owns this dedicated thread and pairs initialization with `Drop`.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .ok()
            .map(|()| Self)
    }
}

impl Drop for WinRt {
    fn drop(&mut self) {
        // SAFETY: `WinRt` is only constructed after a successful `RoInitialize` on this thread
        // and all thread-local WinRT objects are dropped before `self`.
        unsafe { RoUninitialize() };
    }
}

fn system_power() -> Option<SYSTEM_POWER_STATUS> {
    let mut power = SYSTEM_POWER_STATUS::default();
    // SAFETY: `power` is a valid zero-initialized `SYSTEM_POWER_STATUS` out-pointer.
    unsafe { GetSystemPowerStatus(&mut power) }
        .ok()
        .map(|()| power)
}

fn ac_connected(power: Option<SYSTEM_POWER_STATUS>) -> Option<bool> {
    match power?.ACLineStatus {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn battery_reading(source: Option<&Battery>, power: Option<SYSTEM_POWER_STATUS>) -> Reading {
    let mut reading = Reading {
        plugged_in: ac_connected(power),
        ..Reading::default()
    };
    if let Some(power) = power {
        if power.BatteryFlag != u8::MAX {
            reading.present = Some(power.BatteryFlag & 128 == 0);
            reading.charging = reading.present == Some(true)
                && reading.plugged_in == Some(true)
                && power.BatteryFlag & 8 != 0;
        }
        reading.percent = (power.BatteryLifePercent <= 100 && reading.present != Some(false))
            .then_some(power.BatteryLifePercent);
    }

    if let Some(report) = source.and_then(|battery| battery.GetReport().ok()) {
        if let Ok(status) = report.Status() {
            if status == BatteryStatus::Charging && reading.plugged_in != Some(false) {
                reading.present = Some(true);
                reading.plugged_in = Some(true);
                reading.charging = true;
            } else if status == BatteryStatus::Discharging || status == BatteryStatus::Idle {
                reading.present = Some(true);
                reading.charging = false;
            }
        }
        let raw_rate = report
            .ChargeRateInMilliwatts()
            .and_then(|v| v.Value())
            .ok();
        reading.charge_watts = raw_rate
            .filter(|v| (1..=1_000_000).contains(v))
            .map(|v| f64::from(v) / 1000.0);
        reading.discharge_watts = raw_rate
            .filter(|v| (-1_000_000..=-1).contains(v))
            .map(|v| f64::from(-v) / 1000.0);
        let capacity_wh = |value: windows::core::Result<i32>| {
            value
                .ok()
                .filter(|v| (1..=2_000_000).contains(v))
                .map(|v| f64::from(v) / 1000.0)
        };
        reading.full_wh = capacity_wh(
            report
                .FullChargeCapacityInMilliwattHours()
                .and_then(|v| v.Value()),
        );
        reading.design_wh = capacity_wh(
            report
                .DesignCapacityInMilliwattHours()
                .and_then(|v| v.Value()),
        );
        reading.remaining_wh = report
            .RemainingCapacityInMilliwattHours()
            .and_then(|v| v.Value())
            .ok()
            .filter(|v| (0..=2_000_000).contains(v))
            .map(|v| f64::from(v) / 1000.0);
        if reading.percent.is_none() && reading.present == Some(true) {
            reading.percent = reading
                .remaining_wh
                .zip(reading.full_wh)
                .map(|(remaining, full)| (100.0 * remaining / full).round().min(100.0) as u8);
        }
    }
    reading
}

#[derive(Clone, Copy)]
struct Sample {
    time: Duration,
    utc: i64,
    watts: f64,
    charging: bool,
    settings: Settings,
    meter_live: bool,
}

impl Sample {
    fn since(self, previous: Self) -> Option<i64> {
        let elapsed = self.time.checked_sub(previous.time)?;
        let seconds = self.utc.checked_sub(previous.utc)?;
        (self.settings == previous.settings
            && self.watts.is_finite()
            && previous.watts.is_finite()
            && self.watts >= 0.0
            && previous.watts >= 0.0
            && (1..=MAX_SAMPLE_GAP as i64).contains(&seconds)
            && elapsed <= Duration::from_secs(MAX_SAMPLE_GAP)
            && elapsed.abs_diff(Duration::from_secs(seconds as u64)) <= Duration::from_secs(1))
        .then_some(seconds)
    }
}

fn monitor(
    path: Option<PathBuf>,
    target: &Mutex<Snapshot>,
    system_load: &Mutex<SystemLoad>,
    revision: &AtomicU64,
    rx: &mpsc::Receiver<Command>,
    sink: Option<&(dyn Fn(&Snapshot) + Send)>,
) {
    let mut snapshot = Snapshot::default();
    let mut store = path.map_or_else(
        || Err("Local Storage is unavailable.".into()),
        |path| Store::open(path).map_err(|error| error.to_string()),
    );
    snapshot.storage_available = store.is_ok();
    let runtime = WinRt::initialize();
    let mut battery = None;
    let mut previous = None;
    let mut pending = None;
    let mut last_line = None;
    let mut next_sample = Instant::now();
    let mut meter = LocalMeter::default();
    let mut shutdown = false;
    loop {
        let now = Instant::now();
        let power = system_power();
        let line = ac_connected(power);
        let address = pending
            .unwrap_or(snapshot.settings)
            .meter_address
            .filter(|_| line == Some(true));
        let reading = meter.poll(address, now);
        if shutdown
            || now >= next_sample
            || line != last_line
            || pending.is_some()
            || reading != snapshot.meter
        {
            if now.saturating_duration_since(next_sample) >= SAMPLE_INTERVAL {
                snapshot.live_watts.clear();
            }
            last_line = line;
            next_sample = now + SAMPLE_INTERVAL;
            if battery.is_none() && runtime.is_some() {
                battery = Battery::AggregateBattery().ok();
            }
            let was_connected = snapshot.battery.plugged_in == Some(true);
            snapshot.battery = battery_reading(battery.as_ref(), power);
            snapshot.system_load = *system_load.lock().unwrap_or_else(|e| e.into_inner());
            if !was_connected && snapshot.battery.plugged_in == Some(true) {
                snapshot.live_watts.clear();
            }
            let utc = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|t| t.as_secs() as i64);
            let previous_settings = snapshot.settings;
            let previous_source = snapshot.power_breakdown().map(|power| power.source);
            snapshot.meter = reading;
            snapshot.error = match &mut store {
                Ok(store) => refresh(
                    store,
                    &mut snapshot,
                    &mut previous,
                    awake_time(),
                    utc,
                    pending.take(),
                )
                .err()
                .map(|error| format!("AC power history: {error}")),
                Err(error) => Some(error.clone()),
            };
            snapshot.live_cost_per_hour = snapshot
                .power_breakdown()
                .map_or(0.0, |power| power.hourly_cost(snapshot.settings.rate()));
            if let Some(power) = snapshot
                .power_breakdown()
                .filter(|power| power.source != PowerSourceKind::OnBattery)
            {
                if snapshot.settings != previous_settings || previous_source != Some(power.source) {
                    snapshot.live_watts.clear();
                }
                if power.wall_watts.is_finite() && power.wall_watts >= 0.0 {
                    if snapshot.live_watts.len() == LIVE_SAMPLE_LIMIT {
                        snapshot.live_watts.pop_front();
                    }
                    snapshot.live_watts.push_back(power.wall_watts);
                }
            }
            snapshot.ready = true;
            if let Some(sink) = sink {
                sink(&snapshot);
            }
            *target.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.clone();
            revision.fetch_add(1, Ordering::Release);
        }
        if shutdown {
            break;
        }
        match rx.recv_timeout(
            CONNECTION_INTERVAL.min(next_sample.saturating_duration_since(Instant::now())),
        ) {
            Ok(Command::Save(settings)) => pending = Some(settings),
            Ok(Command::Position(panel, position)) => {
                if let Ok(store) = &store {
                    if store.save_position(panel, position).is_ok() {
                        snapshot.positions = store.positions().unwrap_or(snapshot.positions);
                        target.lock().unwrap_or_else(|e| e.into_inner()).positions =
                            snapshot.positions;
                        revision.fetch_add(1, Ordering::Release);
                    }
                }
            }
            Ok(Command::Data(action, reply)) => {
                let changes_history = !matches!(action, DataAction::Export(_));
                let result = match &mut store {
                    Ok(store) => store
                        .data_action(action)
                        .map_err(|error| format!("{error:#}")),
                    Err(error) => Err(error.clone()),
                };
                if changes_history && result.is_ok() {
                    previous = None;
                    snapshot.live_watts.clear();
                    snapshot.meter = None;
                    next_sample = Instant::now();
                }
                let _ = reply.send(result);
            }
            Ok(Command::ResetAutoCalibration) => {
                if let Ok(store) = &store {
                    let _ = store.save_auto_calibration(AutoCalibration::default());
                }
                snapshot.auto_calibration = AutoCalibration::default();
                snapshot.live_watts.clear();
                next_sample = Instant::now();
            }
            Ok(Command::Shutdown) => shutdown = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn refresh(
    store: &mut Store,
    snapshot: &mut Snapshot,
    previous: &mut Option<Sample>,
    now: Duration,
    utc: Option<i64>,
    pending: Option<Settings>,
) -> anyhow::Result<()> {
    let last = previous.take();
    if let Some(settings) = pending {
        store.save(settings)?;
    }
    snapshot.settings = store.settings()?;
    snapshot.auto_calibration = store.auto_calibration()?;
    snapshot.positions = store.positions()?;
    if snapshot.battery.plugged_in == Some(false) && snapshot.settings.auto_calibrate {
        if let Some(discharge) = snapshot.battery.discharge_watts {
            if snapshot
                .auto_calibration
                .observe_dc(discharge, snapshot.system_load)
            {
                let _ = store.save_auto_calibration(snapshot.auto_calibration);
            }
        }
    }
    if snapshot.battery.plugged_in == Some(true) {
        store.mark_connected()?;
    }
    if let Some(utc) = utc {
        *previous = if snapshot.settings.enabled {
            snapshot.wall_power().map(|power| Sample {
                time: now,
                utc,
                watts: power.watts,
                charging: snapshot.battery.charging,
                settings: snapshot.settings,
                meter_live: power.source == WallSource::LiveMeter,
            })
        } else {
            None
        };
        let closing_sample = last
            .filter(|_| snapshot.battery.plugged_in == Some(false))
            .map(|last| Sample {
                time: now,
                utc,
                settings: snapshot.settings,
                ..last
            });
        if let Some((current, last)) = previous
            .or(closing_sample)
            .zip(last)
            .filter(|(current, last)| current.since(*last).is_some())
        {
            store.record(last, current)?;
        }
        store.read_totals(utc, snapshot)?;
    }
    if snapshot.battery.plugged_in == Some(false) {
        store.mark_disconnected()?;
    }
    snapshot.session = store.session()?.1;
    Ok(())
}

struct Store(Connection);

impl Store {
    fn open(path: PathBuf) -> rusqlite::Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        Self::initialize(db)
    }

    fn initialize(mut db: Connection) -> rusqlite::Result<Self> {
        db.busy_timeout(Duration::from_millis(3000))?;
        let _ = db.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        let _ = db.pragma_update(None, "synchronous", "NORMAL");
        db.pragma_update(None, "secure_delete", true)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS charging_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL, away INTEGER NOT NULL,
                home_rate REAL NOT NULL, away_rate REAL NOT NULL,
                use_meter INTEGER NOT NULL, meter_watts REAL NOT NULL,
                efficiency REAL NOT NULL, system_watts REAL NOT NULL,
                recorded_until INTEGER NOT NULL DEFAULT 0,
                idle_meter_watts REAL NOT NULL DEFAULT 0,
                meter_ipv4 TEXT,
                auto_calibrate INTEGER NOT NULL DEFAULT 1,
                auto_idle_watts REAL,
                auto_samples INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS charging_day (
                day TEXT NOT NULL, away INTEGER NOT NULL,
                kwh REAL NOT NULL, rupiah REAL NOT NULL,
                seconds INTEGER NOT NULL, peak_watts REAL NOT NULL,
                PRIMARY KEY(day, away)
            );
            CREATE TABLE IF NOT EXISTS charging_day_idle (
                day TEXT NOT NULL, away INTEGER NOT NULL,
                seconds INTEGER NOT NULL,
                PRIMARY KEY(day, away)
            );
            CREATE TABLE IF NOT EXISTS charging_session (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                connected INTEGER NOT NULL, home_kwh REAL NOT NULL, away_kwh REAL NOT NULL,
                rupiah REAL NOT NULL, seconds INTEGER NOT NULL, idle_seconds INTEGER NOT NULL,
                peak_watts REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS charging_panel_position (
                panel TEXT PRIMARY KEY CHECK (panel IN ('tray', 'floating')),
                x REAL NOT NULL, y REAL NOT NULL
            );",
        )?;
        let has_idle_meter: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('charging_settings') WHERE name = 'idle_meter_watts')",
            [], |row| row.get(0),
        )?;
        if !has_idle_meter {
            tx.execute_batch("ALTER TABLE charging_settings ADD COLUMN idle_meter_watts REAL NOT NULL DEFAULT 0;")?;
        }
        let has_meter_address: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('charging_settings') WHERE name = 'meter_ipv4')",
            [], |row| row.get(0),
        )?;
        if !has_meter_address {
            tx.execute_batch("ALTER TABLE charging_settings ADD COLUMN meter_ipv4 TEXT;")?;
        }
        let has_auto_calibrate: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('charging_settings') WHERE name = 'auto_calibrate')",
            [], |row| row.get(0),
        )?;
        if !has_auto_calibrate {
            tx.execute_batch(
                "ALTER TABLE charging_settings ADD COLUMN auto_calibrate INTEGER NOT NULL DEFAULT 1;",
            )?;
        }
        let has_auto_idle: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('charging_settings') WHERE name = 'auto_idle_watts')",
            [], |row| row.get(0),
        )?;
        if !has_auto_idle {
            tx.execute_batch("ALTER TABLE charging_settings ADD COLUMN auto_idle_watts REAL;")?;
        }
        let has_auto_samples: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('charging_settings') WHERE name = 'auto_samples')",
            [], |row| row.get(0),
        )?;
        if !has_auto_samples {
            tx.execute_batch(
                "ALTER TABLE charging_settings ADD COLUMN auto_samples INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        tx.commit()?;
        let store = Self(db);
        Self::write_settings(&store.0, Settings::default(), true)?;
        Ok(store)
    }

    fn settings(&self) -> rusqlite::Result<Settings> {
        self.0.query_row(
            "SELECT enabled, away, home_rate, away_rate, use_meter, meter_watts, efficiency,
                system_watts, idle_meter_watts, meter_ipv4, auto_calibrate
             FROM charging_settings WHERE id = 1",
            [],
            |row| {
                Ok(Settings {
                    enabled: row.get(0)?,
                    away: row.get(1)?,
                    home_rate: row.get(2)?,
                    away_rate: row.get(3)?,
                    use_meter: row.get(4)?,
                    meter_watts: row.get(5)?,
                    efficiency: row.get(6)?,
                    system_watts: row.get(7)?,
                    idle_meter_watts: row.get(8)?,
                    meter_address: row
                        .get::<_, Option<String>>(9)?
                        .and_then(|value| value.parse::<Ipv4Addr>().ok())
                        .filter(Ipv4Addr::is_private),
                    auto_calibrate: row.get(10)?,
                })
            },
        )
    }

    fn auto_calibration(&self) -> rusqlite::Result<AutoCalibration> {
        self.0.query_row(
            "SELECT auto_idle_watts, auto_samples FROM charging_settings WHERE id = 1",
            [],
            |row| {
                let idle_watts = row.get::<_, Option<f64>>(0)?.filter(|w| {
                    w.is_finite()
                        && (AUTO_CALIBRATION_MIN_WATTS..=AUTO_CALIBRATION_MAX_WATTS).contains(w)
                });
                let samples = row.get::<_, i64>(1)?.clamp(0, i64::from(u32::MAX)) as u32;
                Ok(AutoCalibration {
                    idle_watts: (samples > 0).then_some(idle_watts).flatten(),
                    samples: if idle_watts.is_some() { samples } else { 0 },
                })
            },
        )
    }

    fn save_auto_calibration(&self, cal: AutoCalibration) -> rusqlite::Result<()> {
        let idle = cal.idle_watts.filter(|w| {
            w.is_finite()
                && (AUTO_CALIBRATION_MIN_WATTS..=AUTO_CALIBRATION_MAX_WATTS).contains(w)
        });
        let samples = if idle.is_some() {
            i64::from(cal.samples)
        } else {
            0
        };
        self.0.execute(
            "UPDATE charging_settings SET auto_idle_watts = ?1, auto_samples = ?2 WHERE id = 1",
            params![idle, samples],
        )?;
        Ok(())
    }

    fn save(&self, settings: Settings) -> rusqlite::Result<()> {
        Self::write_settings(&self.0, settings, false)
    }

    fn session(&self) -> rusqlite::Result<(bool, Totals)> {
        Ok(self
            .0
            .query_row(
                "SELECT connected, home_kwh, away_kwh, rupiah, seconds, idle_seconds, peak_watts
             FROM charging_session WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        Totals {
                            home_kwh: row.get(1)?,
                            away_kwh: row.get(2)?,
                            rupiah: row.get(3)?,
                            seconds: row.get::<_, i64>(4)?.max(0) as u64,
                            idle_seconds: row.get::<_, i64>(5)?.max(0) as u64,
                            peak_watts: row.get(6)?,
                        },
                    ))
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    fn mark_connected(&self) -> rusqlite::Result<()> {
        let already_connected: Option<bool> = self
            .0
            .query_row(
                "SELECT connected FROM charging_session WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if already_connected == Some(true) {
            return Ok(());
        }
        self.0.execute(
            "INSERT INTO charging_session VALUES (1, 1, 0, 0, 0, 0, 0, 0)
             ON CONFLICT(id) DO UPDATE SET connected = 1, home_kwh = 0, away_kwh = 0,
                rupiah = 0, seconds = 0, idle_seconds = 0, peak_watts = 0 WHERE connected = 0",
            [],
        )?;
        Ok(())
    }

    fn mark_disconnected(&self) -> rusqlite::Result<()> {
        let already_connected: Option<bool> = self
            .0
            .query_row(
                "SELECT connected FROM charging_session WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if already_connected != Some(true) {
            return Ok(());
        }
        self.0.execute(
            "UPDATE charging_session SET connected = 0 WHERE id = 1 AND connected = 1",
            [],
        )?;
        Ok(())
    }

    fn save_position(&self, panel: PanelWindow, position: [f32; 2]) -> rusqlite::Result<()> {
        let [x, y] = position;
        if [x, y]
            .iter()
            .any(|value| !value.is_finite() || value.abs() > 1_000_000.0)
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "invalid window position".to_owned(),
            ));
        }
        self.0.execute(
            "INSERT INTO charging_panel_position VALUES (?1, ?2, ?3)
             ON CONFLICT(panel) DO UPDATE SET x = excluded.x, y = excluded.y",
            params![panel.name(), x, y],
        )?;
        Ok(())
    }

    fn positions(&self) -> rusqlite::Result<PanelPositions> {
        let mut stmt = self
            .0
            .prepare_cached("SELECT panel, x, y FROM charging_panel_position")?;
        let mut rows = stmt.query([])?;
        let mut positions = PanelPositions::default();
        while let Some(row) = rows.next()? {
            let position = Some([row.get(1)?, row.get(2)?]);
            match row.get_ref(0)?.as_str()? {
                "tray" => positions.tray = position,
                "floating" => positions.floating = position,
                _ => {}
            }
        }
        Ok(positions)
    }

    fn write_settings(
        db: &Connection,
        settings: Settings,
        insert_only: bool,
    ) -> rusqlite::Result<()> {
        if !settings.valid() {
            return Err(rusqlite::Error::InvalidParameterName(
                "settings are out of range".into(),
            ));
        }
        db.execute(
            "INSERT INTO charging_settings
                (id, enabled, away, home_rate, away_rate, use_meter, meter_watts, efficiency,
                 system_watts, idle_meter_watts, meter_ipv4, auto_calibrate)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, away = excluded.away,
                home_rate = excluded.home_rate, away_rate = excluded.away_rate, use_meter = excluded.use_meter,
                meter_watts = excluded.meter_watts, efficiency = excluded.efficiency,
                system_watts = excluded.system_watts, idle_meter_watts = excluded.idle_meter_watts,
                meter_ipv4 = excluded.meter_ipv4, auto_calibrate = excluded.auto_calibrate
                WHERE NOT ?12",
            params![settings.enabled, settings.away, settings.home_rate, settings.away_rate,
                settings.use_meter, settings.meter_watts, settings.efficiency, settings.system_watts,
                settings.idle_meter_watts, settings.meter_address.map(|address| address.to_string()),
                settings.auto_calibrate, insert_only],
        )?;
        Ok(())
    }

    fn record(&mut self, previous: Sample, current: Sample) -> rusqlite::Result<Totals> {
        let end = current.utc;
        if end <= previous.utc
            || end - previous.utc > MAX_SAMPLE_GAP as i64
            || !previous.watts.is_finite()
            || !current.watts.is_finite()
            || previous.watts < 0.0
            || current.watts < 0.0
        {
            return Ok(Totals::default());
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Multiple Lumina windows can see the same battery. Keep the last timestamp
        // in the same transaction as the totals so overlaps are never counted twice.
        let recorded_until: i64 = tx.query_row(
            "SELECT recorded_until FROM charging_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        let recorded_until = if recorded_until > end + MAX_SAMPLE_GAP as i64 {
            // A substantial backward clock correction starts a new timeline.
            0
        } else {
            recorded_until
        };
        let mut start = previous.utc.max(recorded_until);
        // Both readings are on AC. If battery charging changed between them,
        // estimate the switch at the midpoint, including when a day rolls over.
        let halfway = previous.utc + (end - previous.utc) / 2;
        let changed =
            previous.charging != current.charging || previous.meter_live != current.meter_live;
        let power_at = |utc: i64| {
            let fraction = (utc - previous.utc) as f64 / (end - previous.utc) as f64;
            previous.watts + fraction * (current.watts - previous.watts)
        };
        let mut recorded = Totals::default();
        while start < end {
            let day = local_day(&tx, start)?;
            let mut split = end;
            if local_day(&tx, end - 1)? != day {
                // An interval is at most 15 seconds, so only its tail can be on the next day.
                split = start + 1;
                while split < end && local_day(&tx, split)? == day {
                    split += 1;
                }
            }
            let (charging, start_watts, end_watts) = if changed {
                let sample = if start < halfway {
                    split = split.min(halfway);
                    previous
                } else {
                    current
                };
                (sample.charging, sample.watts, sample.watts)
            } else {
                (current.charging, power_at(start), power_at(split))
            };
            let avg = (start_watts + end_watts) / 2.0;
            let peak = start_watts.max(end_watts);
            let seconds = split - start;
            let (kwh, rupiah) = energy_cost(avg, seconds as f64, current.settings.rate());
            tx.execute(
                "INSERT INTO charging_day VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(day, away) DO UPDATE SET kwh = kwh + excluded.kwh,
                    rupiah = rupiah + excluded.rupiah, seconds = seconds + excluded.seconds,
                    peak_watts = MAX(peak_watts, excluded.peak_watts)",
                params![day, current.settings.away, kwh, rupiah, seconds, peak],
            )?;
            let idle_seconds = if charging { 0 } else { seconds };
            if idle_seconds > 0 {
                tx.execute(
                    "INSERT INTO charging_day_idle (day, away, seconds) VALUES (?1, ?2, ?3)
                     ON CONFLICT(day, away) DO UPDATE SET seconds = seconds + excluded.seconds",
                    params![day, current.settings.away, idle_seconds],
                )?;
            }
            recorded.add(Totals {
                home_kwh: if current.settings.away { 0.0 } else { kwh },
                away_kwh: if current.settings.away { kwh } else { 0.0 },
                rupiah,
                seconds: seconds as u64,
                idle_seconds: idle_seconds as u64,
                peak_watts: peak,
            });
            start = split;
        }
        if end > recorded_until {
            tx.execute(
                "UPDATE charging_settings SET recorded_until = ?1 WHERE id = 1",
                [end],
            )?;
        }
        if recorded.seconds > 0 {
            tx.execute(
                "INSERT INTO charging_session VALUES (1, 1, ?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET home_kwh = home_kwh + excluded.home_kwh,
                    away_kwh = away_kwh + excluded.away_kwh, rupiah = rupiah + excluded.rupiah,
                    seconds = seconds + excluded.seconds, idle_seconds = idle_seconds + excluded.idle_seconds,
                    peak_watts = MAX(peak_watts, excluded.peak_watts)",
                params![recorded.home_kwh, recorded.away_kwh, recorded.rupiah, recorded.seconds as i64,
                    recorded.idle_seconds as i64, recorded.peak_watts],
            )?;
        }
        tx.commit()?;
        Ok(recorded)
    }

    fn read_totals(&self, utc: i64, snapshot: &mut Snapshot) -> rusqlite::Result<()> {
        let today = local_day(&self.0, utc)?;
        let week_start: String = self
            .0
            .query_row("SELECT date(?1, '-6 days')", [&today], |row| row.get(0))?;
        let month_window_start: String = self
            .0
            .query_row("SELECT date(?1, '-29 days')", [&today], |row| row.get(0))?;
        let mut query = self.0.prepare_cached(
            "SELECT day, SUM(CASE WHEN away = 0 THEN kwh ELSE 0 END),
             SUM(CASE WHEN away = 1 THEN kwh ELSE 0 END), SUM(rupiah), SUM(usage.seconds),
             MAX(peak_watts), COALESCE(SUM(idle.seconds), 0)
             FROM charging_day AS usage LEFT JOIN charging_day_idle AS idle USING(day, away)
             WHERE day <= ?1 GROUP BY day ORDER BY day DESC LIMIT 31",
        )?;
        let history = query
            .query_map([&today], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Totals {
                        home_kwh: row.get(1)?,
                        away_kwh: row.get(2)?,
                        rupiah: row.get(3)?,
                        seconds: row.get::<_, i64>(4)?.max(0) as u64,
                        peak_watts: row.get(5)?,
                        idle_seconds: row.get::<_, i64>(6)?.max(0) as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        snapshot.today = Totals::default();
        snapshot.week = Totals::default();
        snapshot.month = Totals::default();
        let mut recent_kwh = 0.0f64;
        let mut recent_rupiah = 0.0f64;
        let mut active_days = 0usize;
        for (day, totals) in &history {
            if day == &today {
                snapshot.today = *totals;
            }
            if day.as_str() >= week_start.as_str() && day.as_str() <= today.as_str() {
                snapshot.week.add(*totals);
            }
            if day.get(..7) == today.get(..7) {
                snapshot.month.add(*totals);
            }
            if day.as_str() >= month_window_start.as_str()
                && day.as_str() <= today.as_str()
                && totals.seconds > 0
            {
                recent_kwh += totals.kwh();
                recent_rupiah += totals.rupiah;
                active_days += 1;
            }
        }
        snapshot.all_time = self.0.prepare_cached(
            "SELECT COALESCE(SUM(CASE WHEN away = 0 THEN kwh ELSE 0 END), 0),
             COALESCE(SUM(CASE WHEN away = 1 THEN kwh ELSE 0 END), 0),
             COALESCE(SUM(rupiah), 0),
             COALESCE(SUM(usage.seconds), 0),
             COALESCE(MAX(peak_watts), 0),
             COALESCE(SUM(idle.seconds), 0)
             FROM charging_day AS usage LEFT JOIN charging_day_idle AS idle USING(day, away)",
        )?
        .query_row([], |row| {
            Ok(Totals {
                home_kwh: row.get(0)?,
                away_kwh: row.get(1)?,
                rupiah: row.get(2)?,
                seconds: row.get::<_, i64>(3)?.max(0) as u64,
                peak_watts: row.get(4)?,
                idle_seconds: row.get::<_, i64>(5)?.max(0) as u64,
            })
        })?;
        if active_days > 0 {
            snapshot.daily_average_kwh = recent_kwh / active_days as f64;
            snapshot.daily_average_cost = recent_rupiah / active_days as f64;
            snapshot.projected_monthly_kwh =
                (snapshot.daily_average_kwh * 30.0).max(snapshot.month.kwh());
            snapshot.projected_monthly_cost =
                (snapshot.daily_average_cost * 30.0).max(snapshot.month.rupiah);
        } else {
            snapshot.daily_average_kwh = 0.0;
            snapshot.daily_average_cost = 0.0;
            snapshot.projected_monthly_kwh = 0.0;
            snapshot.projected_monthly_cost = 0.0;
        }
        snapshot.today_co2_kg = co2_kg(snapshot.today.kwh());
        snapshot.month_co2_kg = co2_kg(snapshot.month.kwh());
        snapshot.history = history;
        Ok(())
    }
}

fn local_day(db: &Connection, utc: i64) -> rusqlite::Result<String> {
    db.query_row("SELECT date(?1, 'unixepoch', 'localtime')", [utc], |row| {
        row.get(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-8, "{actual} != {expected}");
    }

    fn watts(settings: Settings, battery: Reading) -> Option<f64> {
        settings.wall_power(battery).map(|power| power.watts)
    }

    #[test]
    fn calculator_and_wall_estimates_use_correct_units() {
        let (kwh, rupiah) = energy_cost(30.0, 3600.0, EXAMPLE_RATE);
        close(kwh, 0.03);
        close(rupiah, 43.341);
        let battery = Reading {
            plugged_in: Some(true),
            charging: true,
            charge_watts: Some(18.0),
            remaining_wh: Some(21.0),
            full_wh: Some(48.0),
            ..Reading::default()
        };
        let settings = Settings {
            system_watts: 9.0,
            ..Settings::default()
        };
        close(watts(settings, battery).unwrap(), 30.0);
        assert_eq!(battery.minutes_to_full(), Some(90.0));
        let missing_rate = Reading {
            charge_watts: None,
            ..battery
        };
        assert_eq!(watts(settings, missing_rate), Some(10.0));
        let idle = Reading {
            charging: false,
            ..battery
        };
        assert_eq!(watts(settings, idle), Some(10.0));
        let unplugged = Reading {
            plugged_in: Some(false),
            ..idle
        };
        assert_eq!(watts(settings, unplugged), None);
        let legacy = Settings {
            system_watts: 0.0,
            ..settings
        };
        close(watts(legacy, idle).unwrap(), EXAMPLE_SYSTEM_WATTS / 0.9);
        let manual = Settings {
            use_meter: true,
            ..settings
        };
        assert_eq!(watts(manual, missing_rate), Some(30.0));
        assert_eq!(watts(manual, idle), Some(10.0));
        assert_eq!(watts(manual, Reading::default()), None);
        let calibrated = Settings {
            idle_meter_watts: 13.5,
            ..settings
        };
        assert_eq!(watts(calibrated, idle), Some(13.5));
        assert_eq!(watts(calibrated, battery), Some(33.5));
        assert_eq!(
            watts(
                Settings {
                    use_meter: true,
                    ..calibrated
                },
                battery
            ),
            Some(30.0)
        );
    }

    #[test]
    fn recording_splits_midnight_and_does_not_rebill_or_duplicate_samples() {
        let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let midnight: i64 = store
            .0
            .query_row("SELECT unixepoch('2026-12-01', 'utc')", [], |row| {
                row.get(0)
            })
            .unwrap();
        let home_settings = Settings {
            home_rate: 2_000.0,
            ..Settings::default()
        };
        store.save(home_settings).unwrap();
        let mut store = Store::initialize(store.0).unwrap();
        assert_eq!(store.settings().unwrap(), home_settings);

        let start = Sample {
            time: Duration::from_secs(60),
            utc: midnight - 2,
            settings: home_settings,
            watts: 18.0,
            charging: true,
            meter_live: false,
        };
        let end = Sample {
            time: start.time + SAMPLE_INTERVAL,
            utc: start.utc + 5,
            watts: 36.0,
            charging: false,
            ..start
        };
        store.record(start, end).unwrap();
        store.record(start, end).unwrap();
        let away_settings = Settings {
            away: true,
            ..home_settings
        };
        store.save(away_settings).unwrap();
        let away = Sample {
            settings: away_settings,
            ..end
        };
        let away_end = Sample {
            time: away.time + SAMPLE_INTERVAL,
            utc: away.utc + 5,
            ..away
        };
        store.record(away, away_end).unwrap();

        let mut snapshot = Snapshot::default();
        store.read_totals(away_end.utc, &mut snapshot).unwrap();
        assert_eq!(snapshot.history.len(), 2);
        assert_eq!(snapshot.history[1].1.seconds, 2);
        assert_eq!(snapshot.history[1].1.idle_seconds, 0);
        close(snapshot.history[1].1.kwh(), 0.00001);
        close(snapshot.history[1].1.peak_watts, 18.0);
        assert_eq!(snapshot.today.seconds, 8);
        assert_eq!(snapshot.today.idle_seconds, 8);
        assert_eq!(snapshot.month.seconds, 8);
        close(snapshot.today.home_kwh, 0.00003);
        close(snapshot.today.away_kwh, 0.00005);
        close(snapshot.month.rupiah, 0.06);
        close(snapshot.month.peak_watts, 36.0);
    }

    #[test]
    fn plugged_in_usage_is_recorded_after_legacy_charging_and_stops_on_battery() {
        let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        store
            .0
            .execute_batch(
                "DROP TABLE charging_day_idle;
            ALTER TABLE charging_settings DROP COLUMN idle_meter_watts;
            ALTER TABLE charging_settings DROP COLUMN meter_ipv4;
            UPDATE charging_settings SET home_rate = 1000, system_watts = 9, use_meter = 1;
            INSERT INTO charging_day VALUES ('2026-12-01', 0, 0.01, 10, 30, 25);",
            )
            .unwrap();
        let utc: i64 = store
            .0
            .query_row(
                "SELECT unixepoch('2026-12-01 12:00:00', 'utc')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut store = Store::initialize(store.0).unwrap();
        let settings = store.settings().unwrap();
        assert!(settings.use_meter);
        close(settings.home_rate, 1_000.0);
        close(settings.system_watts, 9.0);
        close(settings.idle_meter_watts, 0.0);
        assert_eq!(settings.meter_address, None);
        let configured = Settings {
            meter_address: Some(Ipv4Addr::new(192, 168, 1, 50)),
            ..settings
        };
        store.save(configured).unwrap();
        assert_eq!(store.settings().unwrap(), configured);
        let mut snapshot = Snapshot::default();
        let mut previous = None;
        let mut now = Duration::from_secs(60);
        let mut stamp = utc;
        for connected in [true, true, false, false, true, true] {
            snapshot.battery = Reading {
                plugged_in: Some(connected),
                ..Reading::default()
            };
            refresh(
                &mut store,
                &mut snapshot,
                &mut previous,
                now,
                Some(stamp),
                None,
            )
            .unwrap();
            now += SAMPLE_INTERVAL;
            stamp += SAMPLE_INTERVAL.as_secs() as i64;
        }
        assert_eq!(snapshot.today.seconds, 45);
        assert_eq!(snapshot.today.idle_seconds, 15);
        close(snapshot.today.home_kwh, 0.01 + 150.0 / 3_600_000.0);
        close(snapshot.today.rupiah, 10.0 + 150.0 / 3600.0);
        close(snapshot.today.peak_watts, 25.0);
    }

    #[test]
    fn sample_pair_requires_stable_settings_and_no_suspend_or_clock_jump() {
        let a = Sample {
            time: Duration::from_secs(60),
            utc: 1000,
            watts: 30.0,
            charging: true,
            meter_live: false,
            settings: Settings::default(),
        };
        let b = Sample {
            time: a.time + SAMPLE_INTERVAL,
            utc: a.utc + 5,
            ..a
        };
        assert_eq!(b.since(a), Some(5));
        assert_eq!(
            Sample {
                time: a.time + Duration::from_secs(2),
                ..b
            }
            .since(a),
            None
        );
        assert_eq!(
            Sample {
                utc: a.utc + 10,
                ..b
            }
            .since(a),
            None
        );
        assert_eq!(
            Sample {
                time: a.time + Duration::from_secs(60),
                utc: a.utc + 60,
                ..b
            }
            .since(a),
            None
        );
        assert_eq!(
            Sample {
                settings: Settings {
                    away: true,
                    ..a.settings
                },
                ..b
            }
            .since(a),
            None
        );
    }

    #[test]
    fn wall_power_and_energy_cost_guard_against_non_finite_and_negative_values() {
        assert_eq!(energy_cost(f64::NAN, 10.0, 1_444.70), (0.0, 0.0));
        assert_eq!(energy_cost(f64::INFINITY, 10.0, 1_444.70), (0.0, 0.0));
        assert_eq!(energy_cost(-5.0, 10.0, 1_444.70), (0.0, 0.0));

        let battery = Reading {
            plugged_in: Some(true),
            charging: true,
            charge_watts: Some(f64::NAN),
            ..Reading::default()
        };
        let power = Settings::default().wall_power(battery).unwrap();
        assert!(power.watts.is_finite() && power.watts >= 0.0);

        let negative_manual = Settings {
            use_meter: true,
            meter_watts: -10.0,
            ..Settings::default()
        };
        // Negative manual reading falls back to safe finite estimate rather than poisoning charts.
        let power = negative_manual.wall_power(battery).unwrap();
        assert!(power.watts.is_finite() && power.watts >= 0.0);
        assert_eq!(power.source, WallSource::Estimated);

        let mut snap = Snapshot {
            battery,
            settings: Settings {
                meter_address: Some(Ipv4Addr::new(192, 168, 1, 10)),
                ..Settings::default()
            },
            meter: Some(MeterReading::for_test(
                Ipv4Addr::new(192, 168, 1, 10),
                f64::NAN,
            )),
            ..Snapshot::default()
        };
        // Non-finite live meter reading is ignored instead of poisoning `live_watts`.
        assert_eq!(snap.wall_power().unwrap().source, WallSource::Estimated);
        snap.meter = Some(MeterReading::for_test(
            Ipv4Addr::new(192, 168, 1, 10),
            42.5,
        ));
        let live = snap.wall_power().unwrap();
        assert_eq!(live.source, WallSource::LiveMeter);
        close(live.watts, 42.5);
    }

    #[test]
    fn power_breakdown_covers_charging_full_ac_dc_smart_meter_and_dynamic_load() {
        let mut snap = Snapshot {
            settings: Settings {
                efficiency: 85.0,
                system_watts: 12.0,
                home_rate: 1_444.70,
                ..Settings::default()
            },
            battery: Reading {
                plugged_in: Some(true),
                charging: true,
                charge_watts: Some(25.0),
                ..Reading::default()
            },
            system_load: SystemLoad {
                cpu_percent: Some(50.0),
                gpu_percent: Some(0.0),
                gpu_power_watts: Some(15.0),
                brightness_percent: Some(100),
            },
            ..Snapshot::default()
        };

        // 1. Charging on AC with live CPU/GPU/brightness telemetry.
        let charging = snap.power_breakdown().unwrap();
        assert_eq!(charging.source, PowerSourceKind::Estimated);
        close(charging.battery_charge_watts, 25.0);
        assert!(charging.system_load_watts > 12.0 + 15.0);
        close(
            charging.battery_charge_watts + charging.system_load_watts + charging.adapter_loss_watts,
            charging.wall_watts,
        );
        close(
            charging.wall_watts,
            (charging.battery_charge_watts + charging.system_load_watts) / 0.85,
        );
        assert!(charging.hourly_cost(1_444.70) > 0.0);

        // 2. Full / 80%-limit AC (plugged_in = true, charging = false): still counts real AC system draw.
        snap.battery.charging = false;
        let full_ac = snap.power_breakdown().unwrap();
        close(full_ac.battery_charge_watts, 0.0);
        assert!(full_ac.system_load_watts > 25.0);
        assert!(full_ac.adapter_loss_watts > 0.0);
        close(full_ac.wall_watts, full_ac.system_load_watts / 0.85);
        assert!(snap.wall_power().is_some());

        // 3. On Battery (DC): NEVER double-count wall electricity (`wall_watts == 0.0`).
        snap.battery.plugged_in = Some(false);
        snap.battery.discharge_watts = Some(18.5);
        snap.battery.remaining_wh = Some(37.0);
        let on_dc = snap.power_breakdown().unwrap();
        assert_eq!(on_dc.source, PowerSourceKind::OnBattery);
        close(on_dc.wall_watts, 0.0);
        close(on_dc.battery_charge_watts, 0.0);
        close(on_dc.adapter_loss_watts, 0.0);
        close(on_dc.battery_discharge_watts, 18.5);
        close(on_dc.hourly_cost(1_444.70), 0.0);
        assert!(snap.wall_power().is_none());
        close(snap.battery.minutes_to_empty().unwrap(), 120.0);

        // 4. Smart Meter overrides model directly on AC.
        snap.battery.plugged_in = Some(true);
        snap.battery.charging = true;
        snap.settings.meter_address = Some(Ipv4Addr::new(192, 168, 1, 20));
        snap.meter = Some(MeterReading::for_test(
            Ipv4Addr::new(192, 168, 1, 20),
            64.0,
        ));
        let smart = snap.power_breakdown().unwrap();
        assert_eq!(smart.source, PowerSourceKind::SmartMeter);
        close(smart.wall_watts, 64.0);
        close(
            smart.battery_charge_watts + smart.system_load_watts + smart.adapter_loss_watts,
            smart.wall_watts,
        );
    }

    #[test]
    fn dc_auto_calibration_ema_learns_bounded_idle_baseline_and_persists() {
        let mut cal = AutoCalibration::default();
        // Reject non-finite or out-of-range readings.
        assert!(!cal.observe_dc(f64::NAN, SystemLoad::default()));
        assert!(!cal.observe_dc(0.5, SystemLoad::default()));
        assert!(!cal.observe_dc(500.0, SystemLoad::default()));
        assert_eq!(cal.samples, 0);

        // Observe steady ~11.5 W idle DC draw (at 50% brightness, 0% CPU/GPU).
        let idle_load = SystemLoad {
            cpu_percent: Some(0.0),
            gpu_percent: Some(0.0),
            gpu_power_watts: None,
            brightness_percent: Some(50),
        };
        for _ in 0..5 {
            assert!(cal.observe_dc(11.5, idle_load));
        }
        assert_eq!(cal.samples, 5);
        close(cal.idle_watts.unwrap(), 11.5);

        // Persists across SQLite reopen and drives `PowerSourceKind::AutoCalibrated` on AC.
        let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        store.save_auto_calibration(cal).unwrap();
        let reopened = Store::initialize(store.0).unwrap();
        let loaded = reopened.auto_calibration().unwrap();
        assert_eq!(loaded.samples, 5);
        close(loaded.idle_watts.unwrap(), 11.5);

        let snap = Snapshot {
            settings: Settings {
                efficiency: 88.0,
                auto_calibrate: true,
                ..Settings::default()
            },
            battery: Reading {
                plugged_in: Some(true),
                charging: false,
                ..Reading::default()
            },
            auto_calibration: loaded,
            ..Snapshot::default()
        };
        let breakdown = snap.power_breakdown().unwrap();
        assert_eq!(breakdown.source, PowerSourceKind::AutoCalibrated);
        close(breakdown.system_load_watts, 11.5);
        close(breakdown.wall_watts, 11.5 / 0.88);
    }

    #[test]
    fn aggregates_compute_week_month_all_time_projection_and_co2() {
        let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        // Seed 4 days: today (2026-12-06), 3 days ago (same week & month),
        // 10 days ago (prior month, outside 7d), and 45 days ago (beyond 31d history window).
        store
            .0
            .execute_batch(
                "INSERT INTO charging_day VALUES
                    ('2026-12-06', 0, 0.50, 722.35, 3600, 45.0),
                    ('2026-12-03', 0, 0.30, 433.41, 2400, 38.0),
                    ('2026-11-26', 1, 0.20, 0.0, 1800, 30.0),
                    ('2026-10-20', 0, 2.00, 2889.40, 14400, 60.0);",
            )
            .unwrap();
        let utc: i64 = store
            .0
            .query_row(
                "SELECT unixepoch('2026-12-06 12:00:00', 'utc')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut snapshot = Snapshot::default();
        store.read_totals(utc, &mut snapshot).unwrap();

        close(snapshot.today.kwh(), 0.50);
        close(snapshot.week.kwh(), 0.80); // Dec 06 + Dec 03
        close(snapshot.month.kwh(), 0.80); // Dec 06 + Dec 03
        close(snapshot.all_time.kwh(), 3.00); // Includes Oct 20 beyond 31-day cap
        assert_eq!(snapshot.all_time.seconds, 22_200);
        // Active days within the last 30 calendar days: Dec 06 (0.50) + Dec 03 (0.30) + Nov 26 (0.20)
        // = 1.00 kWh across 3 active days (Oct 20 is >30d ago so it counts only in all_time).
        close(snapshot.daily_average_kwh, 1.0 / 3.0);
        close(snapshot.projected_monthly_kwh, 10.0);
        close(snapshot.today_co2_kg, co2_kg(0.50));
        close(snapshot.month_co2_kg, co2_kg(0.80));
        assert_eq!(co2_kg(f64::NAN), 0.0);
        assert_eq!(co2_kg(-1.0), 0.0);
        assert_eq!(EFFICIENCY_PRESETS.len(), 3);
    }

    #[test]
    fn record_rejects_sleep_jump_and_non_finite_samples() {
        let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let busy_ms: i64 = store
            .0
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(busy_ms, 3000);
        let base = Sample {
            time: Duration::from_secs(100),
            utc: 1_796_143_200,
            watts: 35.0,
            charging: true,
            meter_live: false,
            settings: Settings::default(),
        };
        // Waking from an 8-hour sleep must never inject fake electricity usage.
        let after_sleep = Sample {
            time: base.time + Duration::from_secs(28_800),
            utc: base.utc + 28_800,
            ..base
        };
        assert!(after_sleep.since(base).is_none());
        let recorded = store.record(base, after_sleep).unwrap();
        assert_eq!(recorded.seconds, 0);
        close(recorded.kwh(), 0.0);

        // Non-finite watt sample is also rejected cleanly.
        let nan_sample = Sample {
            time: base.time + Duration::from_secs(5),
            utc: base.utc + 5,
            watts: f64::NAN,
            ..base
        };
        assert!(nan_sample.since(base).is_none());
        let recorded_nan = store.record(base, nan_sample).unwrap();
        assert_eq!(recorded_nan.seconds, 0);
    }
}
