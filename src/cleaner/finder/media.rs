use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use image::imageops::FilterType;

use super::{
    open_regular, stopped, CleanerError, DiskTree, Group, Item, Mode, Progress, ResultSet, MAX_ROWS,
};

const MAX_IMAGES: usize = 1_200;
const MAX_AV: usize = 160;
const FRAME_SIDE: usize = 16;
const FRAME_BYTES: usize = FRAME_SIDE * FRAME_SIDE;
const FRAME_LIMIT: usize = 8;
const AUDIO_RATE: usize = 8_000;
const AUDIO_BYTES: usize = AUDIO_RATE * 48 * 2;

enum Fingerprint {
    Image {
        bits: u128,
        mean: [u8; 3],
        ratio: f64,
    },
    Video(Vec<Option<VideoFrame>>),
    Audio(Vec<Option<u32>>),
}

struct VideoFrame {
    hash: u64,
    luminance: u8,
}

pub(super) fn scan(
    tree: &DiskTree,
    mode: Mode,
    stop: &AtomicBool,
    progress: &impl Fn(Progress),
) -> Result<ResultSet, CleanerError> {
    let ffmpeg = if mode == Mode::Images {
        None
    } else {
        Some(ffmpeg_path().ok_or_else(|| CleanerError::Io(if crate::cleaner::is_elevated() {
            "Set LUMINA_FFMPEG to the absolute path of a trusted FFmpeg executable to sample media in Administrator mode."
        } else {
            "FFmpeg is required for audio and video sampling. Put ffmpeg.exe on PATH or set LUMINA_FFMPEG."
        }.into()))?)
    };
    let limit = if mode == Mode::Images {
        MAX_IMAGES
    } else {
        MAX_AV
    };
    let mut candidates = Vec::new();
    let mut result = ResultSet::default();
    let mut checked = 0;
    for (index, name) in tree.indexed_names().enumerate() {
        if stopped(stop) {
            return Err(CleanerError::Cancelled);
        }
        if !supported(mode, name) {
            continue;
        }
        if checked == limit {
            result.limited = true;
            break;
        }
        checked += 1;
        progress(Progress {
            phase: "Reading media fingerprints",
            checked,
            total: 0,
        });
        let entry = tree.indexed_file(index);
        if let Some(fingerprint) =
            fingerprint(ffmpeg.as_deref(), mode, &entry.path, entry.size_bytes, stop)
        {
            candidates.push((Item::from(entry), fingerprint));
        } else {
            result.skipped += 1;
        }
    }

    for (i, (left, sample)) in candidates.iter().enumerate() {
        if stopped(stop) {
            return Err(CleanerError::Cancelled);
        }
        progress(Progress {
            phase: "Comparing media fingerprints",
            checked: i,
            total: candidates.len(),
        });
        for (right, other) in &candidates[i + 1..] {
            if let Some(score) = similarity(sample, other) {
                result.matches += 1;
                result.groups.push(Group {
                    members: vec![copy_item(left), copy_item(right)],
                    possible_bytes: 0,
                    similarity: Some(score),
                });
                if result.groups.len() >= MAX_ROWS * 2 {
                    retain_best(&mut result);
                }
            }
        }
    }
    retain_best(&mut result);
    Ok(result)
}

fn copy_item(item: &Item) -> Item {
    Item {
        path: item.path.clone(),
        detail: item.detail.clone(),
        bytes: item.bytes,
        links: item.links,
    }
}

fn retain_best(result: &mut ResultSet) {
    result.groups.sort_by(|a, b| {
        b.similarity.cmp(&a.similarity).then_with(|| {
            a.members
                .first()
                .map(|m| &m.path)
                .cmp(&b.members.first().map(|m| &m.path))
        })
    });
    if result.groups.len() > MAX_ROWS {
        result.groups.truncate(MAX_ROWS);
        result.limited = true;
    }
}

fn supported(mode: Mode, name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    match mode {
        Mode::Images => &["jpg", "jpeg", "png", "webp", "bmp", "gif"][..],
        Mode::Video => &[
            "mp4", "m4v", "mov", "mkv", "avi", "webm", "wmv", "mpg", "mpeg", "m2ts",
        ][..],
        Mode::Music => &[
            "mp3", "aac", "m4a", "wav", "flac", "ogg", "opus", "wma", "aiff",
        ][..],
        _ => return false,
    }
    .iter()
    .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

fn fingerprint(
    exe: Option<&Path>,
    mode: Mode,
    path: &Path,
    size: u64,
    stop: &AtomicBool,
) -> Option<Fingerprint> {
    if mode == Mode::Images && size > 64 * 1024 * 1024 {
        return None;
    }
    let (file, stamp) = open_regular(path, size).ok()?;
    if mode == Mode::Images {
        let mut reader = image::ImageReader::new(BufReader::new(file))
            .with_guessed_format()
            .ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(12_000);
        limits.max_image_height = Some(12_000);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let image = reader.decode().ok()?;
        if image.width() == 0 || image.height() == 0 {
            return None;
        }
        let ratio = f64::from(image.width()) / f64::from(image.height());
        let rgb = image
            .resize_exact(FRAME_SIDE as u32, FRAME_SIDE as u32, FilterType::Triangle)
            .to_rgb8();
        let mut totals = [0u32; 3];
        let mut gray = [0; FRAME_BYTES];
        for (index, pixel) in rgb.pixels().enumerate() {
            for (sum, value) in totals.iter_mut().zip(pixel.0) {
                *sum += u32::from(value);
            }
            gray[index] =
                ((54 * u32::from(pixel[0]) + 183 * u32::from(pixel[1]) + 19 * u32::from(pixel[2]))
                    >> 8) as u8;
        }
        return Some(Fingerprint::Image {
            bits: perceptual(&gray),
            mean: totals.map(|sum| (sum / FRAME_BYTES as u32) as u8),
            ratio,
        });
    }
    let bytes = sample(exe?, mode, path, stop)?;
    if super::stamp(&file).ok()? != stamp {
        return None;
    }
    if mode == Mode::Video {
        let frames: Vec<_> = bytes
            .as_chunks::<FRAME_BYTES>().0.iter()
            .map(|frame| {
                let range = frame.iter().max()? - frame.iter().min()?;
                (range >= 24).then(|| video_frame(frame))
            })
            .collect();
        return (frames.iter().flatten().count() >= 2).then_some(Fingerprint::Video(frames));
    }
    let frames = audio_fingerprint(&bytes);
    (frames.iter().flatten().count() >= 8).then_some(Fingerprint::Audio(frames))
}

fn perceptual(gray: &[u8]) -> u128 {
    let sample = |x: usize, y: usize| gray[(2 * y) * FRAME_SIDE + 2 * x];
    let mut hash = 0u128;
    for y in 0..8 {
        for x in 0..8 {
            let i = 8 * y + x;
            if gray[(2 * y) * FRAME_SIDE + 2 * x + 1] > sample(x, y) {
                hash |= 1 << i;
            }
            if gray[(2 * y + 1) * FRAME_SIDE + 2 * x] > sample(x, y) {
                hash |= 1 << (64 + i);
            }
        }
    }
    hash
}

fn video_frame(gray: &[u8]) -> VideoFrame {
    // Use low-frequency DCT coefficients to keep recompression noise and resizing
    // from flipping the many near-equal pixel comparisons in a gradient hash.
    static COSINES: std::sync::OnceLock<[[f64; FRAME_SIDE]; 8]> = std::sync::OnceLock::new();
    let cosines = COSINES.get_or_init(|| {
        std::array::from_fn(|frequency| {
            std::array::from_fn(|sample| {
                ((2 * sample + 1) as f64 * frequency as f64 * std::f64::consts::PI
                    / (2 * FRAME_SIDE) as f64)
                    .cos()
            })
        })
    });
    let mut rows = [[0.0; 8]; FRAME_SIDE];
    for (row, data) in rows.iter_mut().zip(gray.as_chunks::<FRAME_SIDE>().0.iter()) {
        for (coefficient, weights) in row.iter_mut().zip(cosines) {
            *coefficient = data
                .iter()
                .zip(weights)
                .map(|(&pixel, &weight)| f64::from(pixel) * weight)
                .sum();
        }
    }
    let mut coefficients = [0.0; 63];
    for (position, coefficient) in coefficients.iter_mut().enumerate() {
        let (vertical, horizontal) = ((position + 1) / 8, (position + 1) % 8);
        let value: f64 = rows
            .iter()
            .zip(&cosines[vertical])
            .map(|(row, &weight)| row[horizontal] * weight)
            .sum();
        *coefficient = (value / 16.0).round();
    }
    let mut ordered = coefficients;
    let (_, median, _) = ordered.select_nth_unstable_by(31, f64::total_cmp);
    let hash = coefficients.iter().enumerate().fold(0, |bits, (i, value)| {
        if *value > *median {
            bits | (1 << i)
        } else {
            bits
        }
    });
    let luminance =
        (gray.iter().map(|&pixel| u32::from(pixel)).sum::<u32>() / FRAME_BYTES as u32) as u8;
    VideoFrame { hash, luminance }
}

fn audio_fingerprint(bytes: &[u8]) -> Vec<Option<u32>> {
    const WINDOW: usize = 800;
    const STRIDE: usize = AUDIO_RATE / 4 * 2;
    let coefficients: [f64; 24] = std::array::from_fn(|i| {
        let freq = 90.0 * 1.17_f64.powi(i as i32);
        2.0 * (2.0 * std::f64::consts::PI * freq / AUDIO_RATE as f64).cos()
    });
    let window: [f64; WINDOW] = std::array::from_fn(|i| {
        0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / WINDOW as f64).cos()
    });
    let mut frames = Vec::new();
    for chunk in bytes.chunks(STRIDE) {
        if chunk.len() < WINDOW * 2 {
            break;
        }
        let mut samples = [0.0; WINDOW];
        for ((output, sample), taper) in samples.iter_mut().zip(chunk.as_chunks::<2>().0.iter()).zip(window) {
            *output = f64::from(i16::from_le_bytes([sample[0], sample[1]])) * taper;
        }
        if samples.iter().map(|v| v.abs()).sum::<f64>() < WINDOW as f64 * 24.0 {
            frames.push(None);
            continue;
        }
        let mut power: [(usize, f64); 24] = std::array::from_fn(|index| {
            let c = coefficients[index];
            let (mut prev, mut older) = (0.0, 0.0);
            for value in samples {
                let next = value + c * prev - older;
                older = prev;
                prev = next;
            }
            (index, prev * prev + older * older - c * prev * older)
        });
        power.sort_by(|a, b| b.1.total_cmp(&a.1));
        frames.push(Some(
            power[..5].iter().fold(0, |mask, (i, _)| mask | (1 << i)),
        ));
    }
    frames
}

fn similarity(left: &Fingerprint, right: &Fingerprint) -> Option<u8> {
    match (left, right) {
        (
            Fingerprint::Image {
                bits: a,
                mean: colors_a,
                ratio: w,
            },
            Fingerprint::Image {
                bits: b,
                mean: colors_b,
                ratio: h,
            },
        ) => {
            let distance = (a ^ b).count_ones();
            let color_distance = colors_a
                .iter()
                .zip(colors_b)
                .map(|(&a, &b)| u32::from(a.abs_diff(b)))
                .sum::<u32>();
            (distance <= 17 && color_distance <= 62 && (w / h).ln().abs() <= 0.16)
                .then_some((100 - distance * 100 / 128) as u8)
        }
        (Fingerprint::Video(a), Fingerprint::Video(b)) if a.len().abs_diff(b.len()) <= 1 => {
            match_sequences(a, b, 1, 2, |a, b| {
                (a.hash ^ b.hash).count_ones() <= 10 && a.luminance.abs_diff(b.luminance) <= 30
            })
        }
        (Fingerprint::Audio(a), Fingerprint::Audio(b)) if a.len().abs_diff(b.len()) <= 8 => {
            match_sequences(a, b, 2, 8, |a, b| (a & b).count_ones() >= 4)
        }
        _ => None,
    }
}

fn match_sequences<T>(
    a: &[Option<T>],
    b: &[Option<T>],
    shift: isize,
    minimum: usize,
    close: impl Fn(&T, &T) -> bool,
) -> Option<u8> {
    (-shift..=shift)
        .filter_map(|offset| {
            let mut matches = 0;
            let mut compared = 0;
            for (i, a) in a.iter().enumerate() {
                if let Some((a, b)) = a.as_ref().zip(
                    b.get(i.wrapping_add_signed(offset))
                        .and_then(Option::as_ref),
                ) {
                    compared += 1;
                    matches += usize::from(close(a, b));
                }
            }
            (compared >= minimum && matches * 5 >= compared * 4)
                .then(|| (matches * 100 / compared) as u8)
        })
        .max()
}

fn ffmpeg_path() -> Option<PathBuf> {
    let validate = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("ffmpeg.exe") || name == "ffmpeg")
            && super::super::storage_review::on_fixed_drive(path)
            && super::super::is_plain_path(path)
            && path.is_file()
    };
    if let Some(explicit) = std::env::var_os("LUMINA_FFMPEG").map(PathBuf::from) {
        return validate(&explicit).then_some(explicit);
    }
    if crate::cleaner::is_elevated() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| {
            dir.join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            })
        })
        .find(|path| validate(path))
}

fn sample(exe: &Path, mode: Mode, path: &Path, stop: &AtomicBool) -> Option<Vec<u8>> {
    let mut command = Command::new(exe);
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            "mov,matroska,webm,avi,asf,mpeg,mpegts,mp3,aac,wav,flac,ogg,aiff",
            "-i",
        ])
        .arg(path)
        .args(["-t", "48", "-threads", "1"]);
    let max = if mode == Mode::Video {
        command.args([
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            "fps=1/6,scale=16:16:flags=area,format=gray",
            "-frames:v",
            "8",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
        ]);
        FRAME_BYTES * FRAME_LIMIT
    } else {
        command.args([
            "-map", "0:a:0", "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le",
        ]);
        AUDIO_BYTES
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let Some(output) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if output.take(max as u64 + 1).read_to_end(&mut bytes).is_ok() && bytes.len() <= max {
            let _ = send.send(bytes);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if stopped(stop) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return status
                    .success()
                    .then(|| receive.recv_timeout(Duration::from_millis(400)).ok())
                    .flatten()
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(35)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perceptual_hash_preserves_gradient_under_brightness_change() {
        let a: [u8; FRAME_BYTES] = std::array::from_fn(|i| ((i % FRAME_SIDE) * 9) as u8);
        let brighter = a.map(|value| value + 30);
        let inverted = a.map(|value| 200 - value);
        assert_eq!(perceptual(&a), perceptual(&brighter));
        assert!((perceptual(&a) ^ perceptual(&inverted)).count_ones() > 17);
    }

    #[test]
    fn audio_fingerprint_is_gain_tolerant_and_separates_frequencies() {
        let wave = |hz: f64, gain: f64| {
            (0..AUDIO_RATE * 3)
                .map(|i| {
                    ((i as f64 / AUDIO_RATE as f64 * hz * std::f64::consts::TAU).sin() * gain)
                        as i16
                })
                .collect::<Vec<_>>()
        };
        let encode = |samples: Vec<i16>| {
            samples
                .into_iter()
                .flat_map(i16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let a = Fingerprint::Audio(audio_fingerprint(&encode(wave(330.0, 12_000.0))));
        let b = Fingerprint::Audio(audio_fingerprint(&encode(wave(330.0, 6_000.0))));
        let c = Fingerprint::Audio(audio_fingerprint(&encode(wave(1200.0, 12_000.0))));
        assert_eq!(similarity(&a, &b), Some(100));
        assert_eq!(similarity(&a, &c), None);
    }

    #[test]
    fn video_frame_hash_tolerates_small_recompression_errors() {
        let frame: [u8; FRAME_BYTES] =
            std::array::from_fn(|i| ((i / FRAME_SIDE * 17 + i * 37) % 155) as u8 + 25);
        let recompressed: [u8; FRAME_BYTES] = std::array::from_fn(|i| frame[i] + (i % 3) as u8);
        let (first, second) = (video_frame(&frame), video_frame(&recompressed));
        assert!((first.hash ^ second.hash).count_ones() <= 10);
        assert!(first.luminance.abs_diff(second.luminance) <= 2);
    }
}
