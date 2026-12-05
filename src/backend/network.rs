//! Interface rates and local rolling traffic history for Network Monitor.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use super::status::NetworkSample;
#[cfg(windows)]
#[path = "network_trace.rs"]
mod trace;
#[cfg(windows)]
pub use trace::{ProcessRow, ProcessTraffic};

pub const MAX_HISTORY_MINUTES: u64 = 30 * 24 * 60;
pub const LIVE_HISTORY_SECONDS: u64 = 60;
const MINUTES_PER_DAY: u64 = 24 * 60;

#[derive(Clone, Copy, Debug, Default)]
pub struct Traffic {
    pub down: u64,
    pub up: u64,
}

impl Traffic {
    pub fn add(&mut self, amount: Self) {
        self.down = self.down.saturating_add(amount.down);
        self.up = self.up.saturating_add(amount.up);
    }

    pub fn total(self) -> u64 {
        self.down.saturating_add(self.up)
    }
}

#[derive(Clone, Copy, Default)]
struct Minute {
    minute: u64,
    traffic: Traffic,
    seconds: f64,
}

impl Minute {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(',');
        let minute = fields.next()?.parse().ok()?;
        let down = fields.next()?.parse().ok()?;
        let up = fields.next()?.parse().ok()?;
        let seconds: f64 = fields.next()?.parse().ok()?;
        (seconds.is_finite() && seconds > 0.0 && seconds <= 65.0 && fields.next().is_none())
            .then_some(Self {
                minute,
                traffic: Traffic { down, up },
                seconds,
            })
    }
}

#[derive(Clone, Copy, Default)]
pub struct HistoryBand {
    pub traffic: Traffic,
    pub monitored_seconds: f64,
}

impl HistoryBand {
    fn add(&mut self, traffic: Traffic, seconds: f64) {
        self.traffic.add(traffic);
        self.monitored_seconds += seconds;
    }
}

pub struct HistoryView {
    pub bins: Vec<HistoryBand>,
    pub totals: HistoryBand,
}

#[derive(Default)]
struct State {
    interface: String,
    rate: Option<Traffic>,
    recent: VecDeque<(Instant, HistoryBand)>,
    history: VecDeque<Minute>,
    current: Minute,
    storage_error: Option<String>,
}

pub struct NetworkMonitor {
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
    visible: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    state: Arc<Mutex<State>>,
}

impl NetworkMonitor {
    pub fn new(ctx: egui::Context) -> Self {
        let (stop, receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(State::default()));
        let visible = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let worker = {
            let state = Arc::clone(&state);
            let visible = Arc::clone(&visible);
            let generation = Arc::clone(&generation);
            thread::spawn(move || sample_loop(receiver, &state, &visible, &generation, &ctx))
        };
        Self {
            stop,
            worker: Some(worker),
            visible,
            generation,
            state,
        }
    }

    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    /// Monotonically increasing counter bumped whenever new network data is sampled.
    /// UI panels can compare this against their last rendered generation to skip redundant
    /// mutex locks and history recomputation on unchanged frames.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn with_test_sample(traffic: Traffic) -> Self {
        let (stop, _) = mpsc::channel();
        Self {
            stop,
            worker: None,
            visible: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(1)),
            state: Arc::new(Mutex::new(State {
                interface: "Ethernet".into(),
                rate: Some(traffic),
                recent: VecDeque::from([(
                    Instant::now(),
                    HistoryBand {
                        traffic,
                        monitored_seconds: 1.0,
                    },
                )]),
                current: Minute {
                    minute: epoch_minute(),
                    traffic,
                    seconds: 1.0,
                },
                ..State::default()
            })),
        }
    }

    pub fn live(&self) -> (String, Option<Traffic>, Option<String>) {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (
            state.interface.clone(),
            state.rate,
            state.storage_error.clone(),
        )
    }

    pub fn history(&self, minutes: u64, count: usize) -> HistoryView {
        if minutes == 0 || count == 0 {
            return HistoryView {
                bins: vec![HistoryBand::default(); count],
                totals: HistoryBand::default(),
            };
        }
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let now = epoch_minute();
        let start = now.saturating_add(1).saturating_sub(minutes);
        let mut bins = vec![HistoryBand::default(); count];
        let mut totals = HistoryBand::default();
        // `state.history` is maintained in ascending `minute` order, so binary search
        // directly to the first relevant minute instead of scanning up to 43,200 entries.
        let first_idx = state.history.partition_point(|sample| sample.minute < start);
        for sample in state
            .history
            .range(first_idx..)
            .chain(std::iter::once(&state.current))
        {
            if sample.minute < start || sample.minute > now || sample.seconds == 0.0 {
                continue;
            }
            totals.add(sample.traffic, sample.seconds);
            let index =
                ((sample.minute - start) as u128 * count as u128 / minutes as u128) as usize;
            if let Some(bin) = bins.get_mut(index) {
                bin.add(sample.traffic, sample.seconds);
            }
        }
        HistoryView { bins, totals }
    }

    pub fn live_history(&self) -> HistoryView {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        recent_history(&state.recent, Instant::now())
    }
}

fn recent_history(samples: &VecDeque<(Instant, HistoryBand)>, now: Instant) -> HistoryView {
    let mut bins = vec![HistoryBand::default(); LIVE_HISTORY_SECONDS as usize];
    let mut totals = HistoryBand::default();
    for (sampled_at, sample) in samples {
        // Round to the nearest second so slight timer jitter (~1.01s / ~0.99s) does not skip
        // integer slots and create artificial zero gaps in the live chart.
        let age = now.saturating_duration_since(*sampled_at).as_secs_f64().round() as u64;
        if age < LIVE_HISTORY_SECONDS {
            let slot = (LIVE_HISTORY_SECONDS - 1 - age) as usize;
            bins[slot].add(sample.traffic, sample.monitored_seconds);
            totals.add(sample.traffic, sample.monitored_seconds);
        }
    }
    HistoryView { bins, totals }
}

impl Drop for NetworkMonitor {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn epoch_minute() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

fn sample_loop(
    stop: mpsc::Receiver<()>,
    state: &Mutex<State>,
    visible: &AtomicBool,
    generation: &AtomicU64,
    ctx: &egui::Context,
) {
    let mut store = match HistoryStore::open() {
        Ok((store, history)) => {
            state.lock().unwrap_or_else(|e| e.into_inner()).history = history;
            generation.fetch_add(1, Ordering::Release);
            Some(store)
        }
        Err(error) => {
            state.lock().unwrap_or_else(|e| e.into_inner()).storage_error =
                Some(format!("History storage unavailable: {error}"));
            generation.fetch_add(1, Ordering::Release);
            None
        }
    };
    #[cfg(windows)]
    let mut previous = NetworkSample::read();
    // Fixed-deadline 1s ticker avoids cumulative wake-up drift that previously skipped live slots.
    let mut next_tick = Instant::now() + Duration::from_secs(1);
    loop {
        let wait = next_tick.saturating_duration_since(Instant::now());
        if !matches!(
            stop.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let current = state.lock().unwrap_or_else(|e| e.into_inner()).current;
            persist(&mut store, state, current);
            break;
        }
        let tick_now = Instant::now();
        next_tick += Duration::from_secs(1);
        if tick_now.saturating_duration_since(next_tick) >= Duration::from_secs(2) {
            next_tick = tick_now + Duration::from_secs(1);
        }
        #[cfg(windows)]
        let (interface, bytes) = {
            let current = NetworkSample::read();
            let bytes = current
                .as_ref()
                .zip(previous.as_ref())
                .and_then(|(new, old)| new.bytes_since(old));
            let interface = current
                .as_ref()
                .map(|sample| sample.label.clone())
                .unwrap_or_default();
            previous = current;
            (interface, bytes)
        };
        #[cfg(not(windows))]
        let (interface, bytes): (String, Option<(u64, u64, f64)>) = (String::new(), None);
        let minute = epoch_minute();
        let sampled_at = Instant::now();
        let finished = {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            state.interface = interface;
            state.rate = None;
            while state.recent.front().is_some_and(|(time, _)| {
                sampled_at.saturating_duration_since(*time).as_secs_f64().round() as u64
                    >= LIVE_HISTORY_SECONDS
            }) {
                state.recent.pop_front();
            }
            let mut finished = Minute::default();
            if state.current.minute != minute {
                finished = state.current;
                state.current = Minute {
                    minute,
                    ..Minute::default()
                };
                if finished.seconds > 0.0 {
                    if state
                        .history
                        .back()
                        .is_some_and(|last| last.minute > finished.minute)
                    {
                        let pos = state
                            .history
                            .partition_point(|s| s.minute <= finished.minute);
                        state.history.insert(pos, finished);
                    } else {
                        state.history.push_back(finished);
                    }
                }
                let cutoff = minute.saturating_sub(MAX_HISTORY_MINUTES - 1);
                while state
                    .history
                    .front()
                    .is_some_and(|sample| sample.minute < cutoff)
                {
                    state.history.pop_front();
                }
                while state
                    .history
                    .back()
                    .is_some_and(|sample| sample.minute > minute)
                {
                    state.history.pop_back();
                }
            }
            if let Some((down, up, seconds)) =
                bytes.filter(|(_, _, seconds)| seconds.is_finite() && (0.05..=5.0).contains(seconds))
            {
                state.rate = Some(Traffic {
                    down: (down as f64 / seconds).round() as u64,
                    up: (up as f64 / seconds).round() as u64,
                });
                state.current.traffic.add(Traffic { down, up });
                state.current.seconds += seconds;
                if seconds <= 2.5 {
                    state.recent.push_back((
                        sampled_at,
                        HistoryBand {
                            traffic: Traffic { down, up },
                            monitored_seconds: seconds,
                        },
                    ));
                }
            }
            finished
        };
        generation.fetch_add(1, Ordering::Release);
        persist(&mut store, state, finished);
        if visible.load(Ordering::Relaxed) {
            ctx.request_repaint();
        }
    }
}

fn persist(store: &mut Option<HistoryStore>, state: &Mutex<State>, minute: Minute) {
    if let Some(store) = store.as_mut() {
        if minute.seconds > 0.0 {
            if let Err(error) = store.append(minute) {
                state.lock().unwrap_or_else(|e| e.into_inner()).storage_error =
                    Some(format!("History could not be saved: {error}"));
            }
        }
    }
}

struct HistoryStore {
    directory: PathBuf,
    last_day: u64,
    _lock: Option<fs::File>,
}

impl HistoryStore {
    fn open() -> std::io::Result<(Self, VecDeque<Minute>)> {
        let local = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Local AppData is unavailable")
        })?;
        let directory = PathBuf::from(local)
            .join("LuminaPro")
            .join("network-history");
        fs::create_dir_all(&directory)?;
        if !crate::cleaner::is_plain_path(&directory) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "History folder is redirected",
            ));
        }
        // Windows keeps this handle exclusive for the lifetime of the sampler.
        let lock = {
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(0);
            }
            options.open(directory.join("history.lock")).ok()
        };
        let now = epoch_minute();
        let cutoff = now.saturating_sub(MAX_HISTORY_MINUTES - 1);
        let mut history = Vec::new();
        for entry in fs::read_dir(&directory)?.flatten() {
            let path = entry.path();
            let Some(day) = history_day(&path) else {
                continue;
            };
            if day < cutoff / MINUTES_PER_DAY {
                if lock.is_some() {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if day > now / MINUTES_PER_DAY || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let Ok(file) = fs::File::open(&path) else {
                continue;
            };
            for line in BufReader::new(file)
                .lines()
                .take(12 * MINUTES_PER_DAY as usize)
                .map_while(Result::ok)
            {
                if let Some(sample) = Minute::parse(&line).filter(|sample| {
                    sample.minute >= cutoff
                        && sample.minute <= now
                        && sample.minute / MINUTES_PER_DAY == day
                }) {
                    history.push(sample);
                }
            }
        }
        history.sort_unstable_by_key(|sample| sample.minute);
        Ok((
            Self {
                directory,
                last_day: now / MINUTES_PER_DAY,
                _lock: lock,
            },
            history.into(),
        ))
    }

    fn append(&mut self, sample: Minute) -> std::io::Result<()> {
        if self._lock.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "history is locked by another instance",
            ));
        }
        let day = sample.minute / MINUTES_PER_DAY;
        let path = self.directory.join(format!("{day}.csv"));
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(
            file,
            "{},{},{},{:.3}",
            sample.minute, sample.traffic.down, sample.traffic.up, sample.seconds
        )?;
        if day > self.last_day {
            let minimum = sample.minute.saturating_sub(MAX_HISTORY_MINUTES - 1) / MINUTES_PER_DAY;
            for entry in fs::read_dir(&self.directory)?.flatten() {
                if history_day(&entry.path()).is_some_and(|day| day < minimum) {
                    let _ = fs::remove_file(entry.path());
                }
            }
            self.last_day = day;
        }
        Ok(())
    }
}

fn history_day(path: &Path) -> Option<u64> {
    (path.extension()? == "csv")
        .then(|| path.file_stem()?.to_str()?.parse::<u64>().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_history_keeps_gaps_and_excludes_expired_samples() {
        let start = Instant::now();
        let now = start + Duration::from_secs(65);
        let reading = |down| HistoryBand {
            traffic: Traffic { down, up: 0 },
            monitored_seconds: 1.0,
        };
        let history = recent_history(
            &VecDeque::from([
                (start, reading(100_000)),
                (now - Duration::from_secs(2), reading(100)),
                (now, reading(250)),
            ]),
            now,
        );
        assert_eq!(history.bins.len(), 60);
        assert_eq!(history.bins[57].traffic.down, 100);
        assert_eq!(history.bins[58].monitored_seconds, 0.0);
        assert_eq!(history.bins[59].traffic.down, 250);
        assert_eq!(history.totals.traffic.down, 350);
    }

    #[test]
    fn network_history_parser_rejects_invalid_times() {
        let minute = Minute::parse("28581790,12345,54321,59.900").unwrap();
        assert_eq!(minute.minute, 28_581_790);
        assert_eq!(minute.traffic.total(), 66_666);
        assert_eq!(minute.seconds, 59.9);
        for invalid in ["1,2,3,NaN", "1,2,3,0", "1,2,3,90", "1,2,3,5,4", "1,2,3"] {
            assert!(Minute::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn history_handles_zero_window_or_bins_and_binary_searches_sorted_samples() {
        let monitor = NetworkMonitor::with_test_sample(Traffic { down: 100, up: 50 });
        let zero_min = monitor.history(0, 12);
        assert_eq!(zero_min.bins.len(), 12);
        assert_eq!(zero_min.totals.traffic.total(), 0);

        let zero_bins = monitor.history(60, 0);
        assert!(zero_bins.bins.is_empty());
        assert_eq!(zero_bins.totals.traffic.total(), 0);

        let now = epoch_minute();
        {
            let mut state = monitor.state.lock().unwrap();
            state.history = VecDeque::from([
                Minute {
                    minute: now.saturating_sub(120),
                    traffic: Traffic { down: 999, up: 0 },
                    seconds: 60.0,
                },
                Minute {
                    minute: now.saturating_sub(10),
                    traffic: Traffic { down: 400, up: 100 },
                    seconds: 60.0,
                },
            ]);
        }
        let view = monitor.history(60, 6);
        // Includes the -10m sample (500) + current sample (150), excludes -120m (999).
        assert_eq!(view.totals.traffic.down, 500);
        assert_eq!(view.totals.traffic.up, 150);
        assert_eq!(monitor.generation(), 1);
    }

    #[test]
    fn live_history_handles_subsecond_timer_jitter_without_fake_gaps() {
        let base = Instant::now();
        let now = base + Duration::from_secs(10);
        let reading = |down| HistoryBand {
            traffic: Traffic { down, up: 0 },
            monitored_seconds: 1.0,
        };
        // Slight OS timer jitter: 2.02s, 0.98s, and 0.01s ago should map cleanly to slots 57, 58, 59
        // without creating artificial empty slots between consecutive 1s samples.
        let history = recent_history(
            &VecDeque::from([
                (now - Duration::from_millis(2020), reading(100)),
                (now - Duration::from_millis(980), reading(200)),
                (now - Duration::from_millis(10), reading(300)),
            ]),
            now,
        );
        assert_eq!(history.bins[57].traffic.down, 100);
        assert_eq!(history.bins[58].traffic.down, 200);
        assert_eq!(history.bins[59].traffic.down, 300);
        assert_eq!(history.totals.traffic.down, 600);
    }
}
