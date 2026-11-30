//! HTTPS speed-test measurements and per-stage server fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use super::windows_http::Failure;
use super::windows_http::{Client, Request as HttpsRequest, Response};

const MIB: usize = 1024 * 1024;
const DOWNLOAD_BYTES: usize = 4 * MIB;
const UPLOAD_BYTES: usize = MIB;
const MIN_DOWNLOAD_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Server {
    Cloudflare,
    Prague,
    London,
}

impl Server {
    const ORDER: [Self; 3] = [Self::Cloudflare, Self::Prague, Self::London];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cloudflare => "Cloudflare",
            Self::Prague => "LibreSpeed · Prague",
            Self::London => "LibreSpeed · London",
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Self::Cloudflare => "speed.cloudflare.com",
            Self::Prague => "speedtest.cesnet.cz",
            Self::London => "lon.speedtest.clouvider.net",
        }
    }

    fn path(self, request: Request, nonce: u128) -> String {
        match (self, request) {
            (Self::Cloudflare, Request::Latency) => format!("/__down?bytes=1024&r={nonce}"),
            (Self::Cloudflare, Request::Download(bytes)) => {
                format!("/__down?bytes={bytes}&r={nonce}")
            }
            (Self::Cloudflare, Request::Upload(_)) => format!("/__up?r={nonce}"),
            (_, Request::Download(bytes)) => {
                format!("/backend/garbage.php?ckSize={}&r={nonce}", bytes / MIB)
            }
            (_, _) => format!("/backend/empty.php?r={nonce}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServerChoice {
    #[default]
    Auto,
    Manual(Server),
}

impl ServerChoice {
    pub const OPTIONS: [Self; 4] = [
        Self::Auto,
        Self::Manual(Server::Cloudflare),
        Self::Manual(Server::Prague),
        Self::Manual(Server::London),
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (fallback)",
            Self::Manual(server) => server.label(),
        }
    }

    fn servers(&self) -> &[Server] {
        match self {
            Self::Auto => &Server::ORDER,
            Self::Manual(server) => std::slice::from_ref(server),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Latency,
    Download,
    Upload,
}

impl Stage {
    const ALL: [Self; 3] = [Self::Latency, Self::Download, Self::Upload];

    pub fn label(self) -> &'static str {
        match self {
            Self::Latency => "Latency",
            Self::Download => "Download",
            Self::Upload => "Upload",
        }
    }

    pub fn number(self) -> usize {
        match self {
            Self::Latency => 1,
            Self::Download => 2,
            Self::Upload => 3,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum Phase {
    #[default]
    Idle,
    Running {
        stage: Stage,
        server: Server,
    },
    Finished,
    Cancelled,
    Error(String),
}

impl Phase {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Finished | Self::Cancelled | Self::Error(_))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Measurement {
    pub value: f64,
    pub server: Server,
    pub partial: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SpeedTestProgress {
    pub phase: Phase,
    pub latency: Option<Measurement>,
    pub jitter: Option<Measurement>,
    pub download: Option<Measurement>,
    pub upload: Option<Measurement>,
    pub failures: Vec<AttemptFailure>,
}

impl SpeedTestProgress {
    pub fn result_count(&self) -> usize {
        [self.latency, self.jitter, self.download, self.upload]
            .iter()
            .flatten()
            .count()
    }
}

#[derive(Debug, Clone)]
pub struct AttemptFailure {
    pub stage: Stage,
    pub server: Server,
    pub reason: Failure,
}

pub fn run(choice: ServerChoice, cancel: &AtomicBool, tx: Sender<SpeedTestProgress>) {
    let client = match Client::new() {
        Ok(client) => client,
        Err(error) => {
            let _ = tx.send(SpeedTestProgress {
                phase: Phase::Error(format!("Could not initialize Windows HTTP: {error}")),
                ..SpeedTestProgress::default()
            });
            return;
        }
    };
    run_stages(
        choice,
        cancel,
        |server, stage| measure(&client, server, stage, cancel),
        |progress| tx.send(progress.clone()).is_ok(),
    );
}

#[derive(Debug, Clone, Copy)]
struct StageReading {
    value: f64,
    jitter: Option<f64>,
    partial: bool,
}

impl StageReading {
    fn complete(value: f64) -> Self {
        Self {
            value,
            jitter: None,
            partial: false,
        }
    }
}

fn run_stages(
    choice: ServerChoice,
    cancel: &AtomicBool,
    mut measure: impl FnMut(Server, Stage) -> Result<StageReading, Failure>,
    mut publish: impl FnMut(&SpeedTestProgress) -> bool,
) {
    let mut state = SpeedTestProgress::default();
    for stage in Stage::ALL {
        for &server in choice.servers() {
            if cancel.load(Ordering::Relaxed) {
                state.phase = Phase::Cancelled;
                publish(&state);
                return;
            }
            state.phase = Phase::Running { stage, server };
            if !publish(&state) {
                return;
            }
            match measure(server, stage) {
                Ok(reading) => {
                    let result = Measurement {
                        value: reading.value,
                        server,
                        partial: reading.partial,
                    };
                    match stage {
                        Stage::Latency => {
                            state.latency = Some(result);
                            state.jitter =
                                reading.jitter.map(|value| Measurement { value, ..result });
                        }
                        Stage::Download => state.download = Some(result),
                        Stage::Upload => state.upload = Some(result),
                    }
                    break;
                }
                Err(Failure::Cancelled) => {
                    state.phase = Phase::Cancelled;
                    publish(&state);
                    return;
                }
                Err(reason) => {
                    state.failures.push(AttemptFailure {
                        stage,
                        server,
                        reason,
                    });
                }
            }
        }
    }
    state.phase = if cancel.load(Ordering::Relaxed) {
        Phase::Cancelled
    } else {
        Phase::Finished
    };
    publish(&state);
}

fn measure(
    client: &Client,
    server: Server,
    stage: Stage,
    cancel: &AtomicBool,
) -> Result<StageReading, Failure> {
    let request = |request| transfer(client, server, request, cancel);
    match stage {
        Stage::Latency => {
            let first = response_latency(&request(Request::Latency)?)?;
            let mut samples = vec![first];
            for _ in 0..2 {
                match request(Request::Latency).and_then(|reply| response_latency(&reply)) {
                    Ok(sample) => samples.push(sample),
                    Err(Failure::Cancelled) => return Err(Failure::Cancelled),
                    Err(_) => break,
                }
            }
            let jitter = (samples.len() > 1).then(|| {
                samples
                    .windows(2)
                    .map(|pair| (pair[1] - pair[0]).abs())
                    .sum::<f64>()
                    / (samples.len() - 1) as f64
            });
            samples.sort_by(f64::total_cmp);
            let middle = samples.len() / 2;
            Ok(StageReading {
                value: if samples.len() == 2 {
                    (samples[0] + samples[1]) / 2.0
                } else {
                    samples[middle]
                },
                jitter,
                partial: false,
            })
        }
        Stage::Download => {
            let read = |bytes| {
                let reply = request(Request::Download(bytes))?;
                let body_time = reply.total.saturating_sub(reply.headers_at);
                let seconds = if body_time.is_zero() {
                    reply.total
                } else {
                    body_time
                }
                .as_secs_f64();
                Ok(StageReading {
                    value: mbps(reply.bytes, seconds)?,
                    jitter: None,
                    partial: reply.timed_out,
                })
            };
            match read(DOWNLOAD_BYTES) {
                Err(Failure::Http(403 | 413) | Failure::InvalidResponse | Failure::Timing)
                    if server == Server::Cloudflare =>
                {
                    read(MIB)
                }
                result => result,
            }
        }
        Stage::Upload => {
            let read = |bytes| {
                let reply = request(Request::Upload(bytes))?;
                Ok(StageReading::complete(mbps(
                    bytes,
                    reply.headers_at.as_secs_f64(),
                )?))
            };
            match read(UPLOAD_BYTES) {
                Err(
                    Failure::Timeout | Failure::Http(413) | Failure::Incomplete | Failure::Timing,
                ) => read(256 * 1024),
                result => result,
            }
        }
    }
}

fn response_latency(reply: &Response) -> Result<f64, Failure> {
    (!reply.headers_at.is_zero())
        .then_some(reply.headers_at.as_secs_f64() * 1000.0)
        .ok_or(Failure::Timing)
}

fn mbps(bytes: usize, seconds: f64) -> Result<f64, Failure> {
    (bytes > 0 && seconds.is_finite() && seconds > 0.0)
        .then_some(bytes as f64 * 8.0 / seconds / 1_000_000.0)
        .ok_or(Failure::Timing)
}

#[derive(Clone, Copy)]
enum Request {
    Latency,
    Download(usize),
    Upload(usize),
}

impl Request {
    fn max_response_bytes(self) -> usize {
        match self {
            Self::Download(bytes) => bytes,
            Self::Latency | Self::Upload(_) => 4096,
        }
    }
}

fn transfer(
    client: &Client,
    server: Server,
    request: Request,
    cancel: &AtomicBool,
) -> Result<Response, Failure> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Failure::Cancelled);
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let timeout = if matches!(request, Request::Latency) {
        5
    } else {
        12
    };
    let upload = match request {
        Request::Upload(bytes) => Some(test_payload(bytes, nonce as u32)),
        _ => None,
    };
    let reply = client.request(
        HttpsRequest {
            host: server.host(),
            path: &server.path(request, nonce),
            upload: upload.as_deref(),
            limit: request.max_response_bytes(),
            collect: false,
            timeout: Duration::from_secs(timeout),
        },
        cancel,
    )?;
    validate_response(server, request, reply)
}

fn test_payload(bytes: usize, seed: u32) -> Vec<u8> {
    let mut buffer = vec![0; bytes];
    let mut noise = seed.max(1);
    for part in buffer.chunks_mut(4) {
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        part.copy_from_slice(&noise.to_le_bytes()[..part.len()]);
    }
    buffer
}

fn validate_response(
    server: Server,
    request: Request,
    reply: Response,
) -> Result<Response, Failure> {
    if reply.timed_out
        && (!matches!(request, Request::Download(_)) || reply.bytes < MIN_DOWNLOAD_BYTES)
    {
        return Err(Failure::Timeout);
    }
    match request {
        Request::Latency
            if reply.bytes
                != if server == Server::Cloudflare {
                    1024
                } else {
                    0
                } =>
        {
            return Err(Failure::InvalidResponse);
        }
        Request::Download(expected) => {
            let mime = reply
                .content_type
                .as_deref()
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();
            if !mime.eq_ignore_ascii_case("application/octet-stream") || reply.bytes > expected {
                return Err(Failure::InvalidResponse);
            }
            if !reply.timed_out && reply.bytes != expected {
                return Err(Failure::Incomplete);
            }
        }
        Request::Upload(_) if server != Server::Cloudflare && reply.bytes != 0 => {
            return Err(Failure::InvalidResponse);
        }
        _ => {}
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_mode_retries_failed_stages_and_preserves_successful_sources() {
        let mut seen = Vec::new();
        let mut last = SpeedTestProgress::default();
        run_stages(
            ServerChoice::Auto,
            &AtomicBool::new(false),
            |server, stage| {
                seen.push((server, stage));
                match (server, stage) {
                    (Server::Cloudflare, Stage::Latency | Stage::Download) => {
                        Err(Failure::Http(403))
                    }
                    (Server::Prague, Stage::Latency) => Ok(StageReading {
                        value: 48.0,
                        jitter: Some(2.0),
                        partial: false,
                    }),
                    (Server::Prague, Stage::Download) => Ok(StageReading::complete(110.0)),
                    (Server::Cloudflare, Stage::Upload) => Ok(StageReading::complete(36.0)),
                    _ => panic!("Unexpected fallback: {server:?} {stage:?}"),
                }
            },
            |state| {
                last = state.clone();
                true
            },
        );
        assert!(matches!(last.phase, Phase::Finished));
        assert_eq!(last.result_count(), 4);
        assert_eq!(last.latency.unwrap().server, Server::Prague);
        assert_eq!(last.download.unwrap().server, Server::Prague);
        assert_eq!(last.upload.unwrap().server, Server::Cloudflare);
        assert_eq!(last.failures.len(), 2);
        assert_eq!(seen.len(), 5);
    }

    #[test]
    fn manual_mode_keeps_partial_results_on_the_selected_server() {
        let mut last = SpeedTestProgress::default();
        run_stages(
            ServerChoice::Manual(Server::London),
            &AtomicBool::new(false),
            |server, stage| {
                assert_eq!(server, Server::London);
                if stage == Stage::Download {
                    Err(Failure::Timeout)
                } else {
                    Ok(StageReading::complete(14.0))
                }
            },
            |state| {
                last = state.clone();
                true
            },
        );
        assert!(matches!(last.phase, Phase::Finished));
        assert!(last.download.is_none());
        assert_eq!(last.upload.unwrap().server, Server::London);
        assert_eq!(last.failures[0].reason, Failure::Timeout);
    }

    #[test]
    fn cancellation_preserves_measurements_already_collected() {
        let cancel = AtomicBool::new(false);
        let mut last = SpeedTestProgress::default();
        run_stages(
            ServerChoice::Auto,
            &cancel,
            |_, stage| {
                if stage == Stage::Latency {
                    Ok(StageReading::complete(27.0))
                } else {
                    Err(Failure::Cancelled)
                }
            },
            |state| {
                last = state.clone();
                true
            },
        );
        assert!(matches!(last.phase, Phase::Cancelled));
        assert_eq!(last.latency.unwrap().value, 27.0);
        assert!(last.upload.is_none());
    }

    #[test]
    fn validates_download_size_content_type_and_timeout() {
        let read = |bytes, mime: &str, timed_out| {
            validate_response(
                Server::Cloudflare,
                Request::Download(DOWNLOAD_BYTES),
                Response {
                    bytes,
                    body: Vec::new(),
                    content_type: Some(mime.to_owned()),
                    headers_at: Duration::from_millis(100),
                    total: Duration::from_secs(2),
                    timed_out,
                },
            )
        };
        assert_eq!(
            read(DOWNLOAD_BYTES, "text/html", false).unwrap_err(),
            Failure::InvalidResponse
        );
        assert_eq!(
            read(1024, "application/octet-stream", false).unwrap_err(),
            Failure::Incomplete
        );
        assert_eq!(
            read(1024, "application/octet-stream", true).unwrap_err(),
            Failure::Timeout
        );
        let accepted = read(MIB, "application/octet-stream", true).unwrap();
        assert!(accepted.timed_out);
        assert_eq!(accepted.bytes, MIB);
    }

    #[test]
    #[ignore = "contacts the public HTTPS test servers"]
    fn measures_all_public_servers() {
        for server in Server::ORDER {
            let (sender, updates) = std::sync::mpsc::channel();
            run(
                ServerChoice::Manual(server),
                &AtomicBool::new(false),
                sender,
            );
            let last = updates.into_iter().last().unwrap();
            assert_eq!(last.result_count(), 4, "{server:?}: {:?}", last.failures);
        }
        assert!(crate::backend::tools::lookup_public_network()
            .expect("Native public IP lookup")
            .ip
            .parse::<std::net::IpAddr>()
            .is_ok());
    }
}
