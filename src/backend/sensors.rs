#[derive(Clone, Debug, Default)]
#[cfg_attr(windows, derive(serde::Deserialize))]
pub struct Sensors {
    pub battery_state: Option<String>,
    pub system_c: Option<f64>,
    pub gpu_c: Option<f64>,
    pub design_mwh: Option<u64>,
    pub full_mwh: Option<u64>,
}

#[cfg(windows)]
pub fn latest() -> Sensors {
    use std::{
        sync::{Mutex, OnceLock},
        time::{Duration, Instant},
    };
    #[derive(Default)]
    struct Cache {
        data: Sensors,
        last: Option<Instant>,
        busy: bool,
    }
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let Ok(mut state) = cache.lock() else {
        return Sensors::default();
    };
    if !state.busy
        && state
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(30))
    {
        state.busy = true;
        let result = std::thread::Builder::new()
            .name("hardware-sensors".into())
            .spawn(move || {
                let sample =
                    super::optimize::powershell::<Sensors>(&[include_str!("sensors.ps1")], None)
                        .unwrap_or_default();
                if let Ok(mut state) = cache.lock() {
                    state.data = sample;
                    state.busy = false;
                    state.last = Some(Instant::now());
                }
            });
        if result.is_err() {
            state.busy = false;
            state.last = Some(Instant::now());
        }
    }
    state.data.clone()
}
