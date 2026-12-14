use std::net::Ipv4Addr;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::super::windows_http::Client;
use super::SAMPLE_INTERVAL;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct MeterReading {
    pub address: Ipv4Addr,
    pub watts: f64,
    at: Instant,
}

#[cfg(test)]
impl MeterReading {
    pub(super) fn for_test(address: Ipv4Addr, watts: f64) -> Self {
        Self {
            address,
            watts,
            at: Instant::now(),
        }
    }
}

#[derive(Default)]
pub(super) struct LocalMeter {
    worker: Option<MeterWorker>,
    address: Option<Ipv4Addr>,
    next_request: Option<Instant>,
    reading: Option<MeterReading>,
}

struct MeterWorker {
    requests: SyncSender<Ipv4Addr>,
    replies: Receiver<(Ipv4Addr, Option<MeterReading>)>,
}

impl MeterWorker {
    fn start() -> Option<Self> {
        let (requests, incoming) = mpsc::sync_channel::<Ipv4Addr>(1);
        let (outgoing, replies) = mpsc::channel();
        std::thread::Builder::new()
            .name("lumina-wall-meter".into())
            .spawn(move || {
                let mut client: Option<Client> = None;
                while let Ok(address) = incoming.recv() {
                    let host = address.to_string();
                    let body = match client.as_ref() {
                        Some(c) => c.shelly_status_with(&host, 80),
                        None => match Client::new_no_proxy() {
                            Ok(c) => {
                                let res = c.shelly_status_with(&host, 80);
                                client = Some(c);
                                res
                            }
                            Err(err) => Err(err),
                        },
                    };
                    let reading = body
                        .ok()
                        .and_then(|body| watts(&body))
                        .map(|watts| MeterReading {
                            address,
                            watts,
                            at: Instant::now(),
                        });
                    if outgoing.send((address, reading)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { requests, replies })
    }
}

const METER_STALENESS_LIMIT: Duration = Duration::from_secs(8);

fn merge_meter_reading(
    current: Option<MeterReading>,
    incoming: Option<MeterReading>,
    now: Instant,
) -> Option<MeterReading> {
    let latest = incoming.or(current);
    latest.filter(|reading| now.saturating_duration_since(reading.at) <= METER_STALENESS_LIMIT)
}

impl LocalMeter {
    pub fn poll(&mut self, address: Option<Ipv4Addr>, now: Instant) -> Option<MeterReading> {
        if self.address != address {
            self.address = address;
            self.next_request = None;
            self.reading = None;
            self.worker = None;
        }
        let address = address.filter(Ipv4Addr::is_private)?;
        if self.worker.is_none() {
            self.worker = MeterWorker::start();
        }
        let worker = self.worker.as_ref()?;
        while let Ok((response_address, reading)) = worker.replies.try_recv() {
            if address == response_address {
                if let Some(fresh) = reading {
                    self.reading = Some(fresh);
                }
            }
        }
        if self.next_request.is_none_or(|deadline| now >= deadline) {
            let _ = worker.requests.try_send(address);
            self.next_request = Some(now + SAMPLE_INTERVAL);
        }
        merge_meter_reading(self.reading, None, now)
    }
}

#[derive(Deserialize)]
struct SwitchStatus {
    apower: f64,
}

fn watts(body: &[u8]) -> Option<f64> {
    let status: SwitchStatus = serde_json::from_slice(body).ok()?;
    (0.0..=4_000.0)
        .contains(&status.apower)
        .then_some(status.apower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn reads_only_measured_active_power_from_local_meter_status() {
        let meter = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = meter.local_addr().unwrap().port();
        let fixture = std::thread::spawn(move || {
            let (mut connection, _) = meter.accept().unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0u8; 4096];
            let count = connection.read(&mut request).unwrap();
            assert!(request[..count].starts_with(b"GET /rpc/Switch.GetStatus?id=0 "));
            let body = br#"{"id":0,"apower":27.34,"voltage":225.8}"#;
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            connection.write_all(body).unwrap();
        });
        let body = Client::shelly_status("127.0.0.1", port).unwrap();
        assert_eq!(watts(&body), Some(27.34));
        assert_eq!(watts(br#"{"apower":0}"#), Some(0.0));
        assert_eq!(watts(br#"{"voltage":225,"current":0.12}"#), None);
        assert_eq!(watts(br#"{"apower":-12}"#), None);
        fixture.join().unwrap();
    }

    #[test]
    fn transient_meter_drop_preserves_recent_reading_until_staleness_window_expires() {
        let addr = Ipv4Addr::new(192, 168, 1, 50);
        let t0 = Instant::now();
        let fresh = MeterReading {
            address: addr,
            watts: 31.5,
            at: t0,
        };
        // A single failed poll (`None`) within 8s keeps the last valid reading without flickering.
        let held = merge_meter_reading(Some(fresh), None, t0 + Duration::from_secs(3));
        assert_eq!(held.map(|r| r.watts), Some(31.5));
        // Past the 8s staleness limit, the stale reading expires cleanly.
        assert!(merge_meter_reading(Some(fresh), None, t0 + Duration::from_secs(9)).is_none());
        // A newer valid reading replaces the previous one immediately.
        let newer = MeterReading {
            address: addr,
            watts: 42.0,
            at: t0 + Duration::from_secs(2),
        };
        let updated = merge_meter_reading(Some(fresh), Some(newer), t0 + Duration::from_secs(3));
        assert_eq!(updated.map(|r| r.watts), Some(42.0));
    }
}
