//! Bounded disk replay segments (port of recorder/replay.py). libobs owns capture and keyframe
//! splitting; this thread checks each closed ~2 s segment, keeps the newest `seconds` of them and
//! joins them into a clip on request. Successful saves consume closed segments; capture keeps
//! writing the next one. Failed saves retain their sources.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::MAX_TRACKS;
use crate::process::{self, tail, RunError};

/// Segments kept for recovery (a damaged interval, or the sources of a failed save) get their own
/// budget; the oldest are deleted past it. Only replay cache files count, never finished clips.
pub const RECOVERY_BUDGET: u64 = 2_000_000_000;
const CANCELLED: &str = "Closing ClipNest; unfinished replay sources were retained";

/// Bytes in the replay cache under a clips folder: the live buffer plus any recovery files.
pub fn cache_usage(output: &Path) -> u64 {
    files_under(&output.join("_Unsorted").join("_ReplayCache")).iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum()
}

fn files_under(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.filter_map(Result::ok) {
            match entry.file_type() {
                Ok(t) if t.is_dir() => pending.push(entry.path()),
                Ok(t) if t.is_file() => found.push(entry.path()),
                _ => {}
            }
        }
    }
    found
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub path: PathBuf,
    pub duration: f64,
    pub start: f64,
}

/// Why a segment's timing could not be used. `Unreadable` falls back to ffprobe.
#[derive(Debug, PartialEq)]
pub enum TimingError {
    Unreadable(String),
    Invalid(String),
    Cancelled,
}

/// (track, pts, dts, keyframe) in file order; the reader leaves video dts empty.
pub type Packet = (u64, Option<f64>, Option<f64>, bool);

// Matroska element IDs, marker bits included.
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_A966;
const TIMESTAMP_SCALE: u64 = 0x2A_D7B1;
const TRACKS: u64 = 0x1654_AE6B;
const TRACK_ENTRY: u64 = 0xAE;
const TRACK_NUMBER: u64 = 0xD7;
const TRACK_TYPE: u64 = 0x83;
const DEFAULT_DURATION: u64 = 0x23_E383;
const CLUSTER: u64 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u64 = 0xE7;
const SIMPLE_BLOCK: u64 = 0xA3;
const BLOCK_GROUP: u64 = 0xA0;
const BLOCK: u64 = 0xA1;
const REFERENCE_BLOCK: u64 = 0xFB;
/// B-frames reorder a few frames; a frame older than this many packets is a timestamp reversal.
const REORDER_WINDOW: usize = 16;

fn unreadable(message: &str) -> TimingError {
    TimingError::Unreadable(message.into())
}

fn vint_length(byte: u8) -> usize {
    byte.leading_zeros() as usize + 1
}

fn uint(data: &[u8]) -> u64 {
    data.iter().fold(0, |value, &b| value << 8 | b as u64)
}

/// (id, body start, body end) of each EBML element in data[start..end].
fn elements(data: &[u8], start: usize, end: usize) -> Result<Vec<(u64, usize, usize)>, TimingError> {
    let mut found = Vec::new();
    let mut pos = start;
    while pos < end {
        let id_length = vint_length(*data.get(pos).ok_or_else(|| unreadable("Truncated element"))?);
        let size_length = if (1..=4).contains(&id_length) {
            vint_length(*data.get(pos + id_length).ok_or_else(|| unreadable("Truncated element"))?)
        } else {
            0
        };
        if !(1..=8).contains(&size_length) {
            return Err(unreadable("Invalid element header"));
        }
        let header = data.get(pos..pos + id_length + size_length).ok_or_else(|| unreadable("Truncated element"))?;
        let ident = uint(&header[..id_length]);
        let all_ones = (1u64 << (7 * size_length)) - 1;
        let mut size = uint(&header[id_length..]) & all_ones;
        let body = pos + id_length + size_length;
        if size == all_ones {
            // Unknown size, only written by unseekable muxing.
            if ident != SEGMENT {
                return Err(unreadable("Element of unknown size"));
            }
            size = (end - body) as u64;
        }
        let body_end = body.checked_add(size as usize).filter(|&e| e <= end).ok_or_else(|| unreadable("Truncated element"))?;
        found.push((ident, body, body_end));
        pos = body_end;
    }
    Ok(found)
}

/// FFmpeg's average frame rate for a Matroska DefaultDuration in ns: av_reduce(1e9, duration, 30000).
pub fn frame_rate(default_duration: u64) -> (u64, u64) {
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let limit = 30000;
    let common = gcd(1_000_000_000, default_duration.max(1));
    let (mut num, mut den) = (1_000_000_000 / common, default_duration.max(1) / common);
    if num <= limit && den <= limit {
        return (num, den);
    }
    let (mut a0, mut a1) = ((0u64, 1u64), (1u64, 0u64));
    while den != 0 {
        let (x, next_den) = (num / den, num % den);
        let a2 = (x * a1.0 + a0.0, x * a1.1 + a0.1);
        if a2.0 > limit || a2.1 > limit {
            let x = (if a1.0 != 0 { (limit - a0.0) / a1.0 } else { x }).min(if a1.1 != 0 { (limit - a0.1) / a1.1 } else { x });
            if den * (2 * x * a1.1 + a0.1) > num * a1.1 {
                a1 = (x * a1.0 + a0.0, x * a1.1 + a0.1);
            }
            break;
        }
        a0 = a1;
        a1 = a2;
        num = den;
        den = next_den;
    }
    a1
}

/// Streams and packets of a closed Matroska segment without starting ffprobe:
/// (video track, video rate, audio tracks, packets). The video DTS is FFmpeg's guess, so this
/// checks the video's reorder window itself.
pub fn matroska_packets(data: &[u8]) -> Result<(u64, f64, Vec<u64>, Vec<Packet>), TimingError> {
    let mut scale = 1_000_000u64;
    let mut tracks: Vec<(Option<u64>, Option<u64>, Option<u64>)> = Vec::new();
    let mut packets: Vec<(u64, f64, bool)> = Vec::new();
    let (_, seg_body, seg_end) = *elements(data, 0, data.len())?.iter().find(|e| e.0 == SEGMENT).ok_or_else(|| unreadable("No segment"))?;
    for (ident, body, end) in elements(data, seg_body, seg_end)? {
        if ident == INFO {
            if let Some((_, b, e)) = elements(data, body, end)?.into_iter().find(|e| e.0 == TIMESTAMP_SCALE) {
                scale = uint(&data[b..e]);
            }
        } else if ident == TRACKS {
            for (entry, b, e) in elements(data, body, end)? {
                if entry == TRACK_ENTRY {
                    let mut fields = (None, None, None);
                    for (i, fb, fe) in elements(data, b, e)? {
                        let value = Some(uint(&data[fb..fe]));
                        match i {
                            TRACK_NUMBER => fields.0 = value,
                            TRACK_TYPE => fields.1 = value,
                            DEFAULT_DURATION => fields.2 = value,
                            _ => {}
                        }
                    }
                    tracks.push(fields);
                }
            }
        } else if ident == CLUSTER {
            let mut cluster = 0u64;
            for (child, b, e) in elements(data, body, end)? {
                if child == CLUSTER_TIMESTAMP {
                    cluster = uint(&data[b..e]);
                } else if child == SIMPLE_BLOCK || child == BLOCK_GROUP {
                    let (mut b, mut e, mut keyframe) = (b, e, None);
                    if child == BLOCK_GROUP {
                        let group = elements(data, b, e)?;
                        let block = group.iter().find(|g| g.0 == BLOCK).map(|g| (g.1, g.2)).unwrap_or((b, b));
                        keyframe = Some(!group.iter().any(|g| g.0 == REFERENCE_BLOCK));
                        (b, e) = block;
                    }
                    let length = vint_length(*data.get(b).ok_or_else(|| unreadable("Laced or empty block"))?);
                    if !(1..=8).contains(&length) || b + length + 3 > e || data[b + length + 2] & 0x06 != 0 {
                        return Err(unreadable("Laced or empty block")); // FFmpeg never laces; leave it to ffprobe
                    }
                    let track = uint(&data[b..b + length]) & ((1u64 << (7 * length)) - 1);
                    let offset = i16::from_be_bytes([data[b + length], data[b + length + 1]]) as i64;
                    let keyframe = keyframe.unwrap_or(data[b + length + 2] & 0x80 != 0);
                    packets.push((track, (cluster as i64 + offset) as f64 * scale as f64 / 1e9, keyframe));
                }
            }
        }
    }
    let video = tracks.iter().find(|t| t.1 == Some(1));
    let audio: Vec<u64> = tracks.iter().filter(|t| t.1 == Some(2)).filter_map(|t| t.0).collect();
    let (Some(index), Some(duration)) = (video.and_then(|v| v.0), video.and_then(|v| v.2).filter(|&d| d > 0)) else {
        return Err(unreadable("No video frame duration"));
    };
    let (num, den) = frame_rate(duration);
    let stamps: Vec<f64> = packets.iter().filter(|p| p.0 == index).map(|p| p.1).collect();
    let mut newest = f64::NEG_INFINITY;
    for i in REORDER_WINDOW..stamps.len() {
        newest = newest.max(stamps[i - REORDER_WINDOW]);
        if stamps[i] < newest {
            return Err(TimingError::Invalid("Replay segment has invalid media timestamps. Cache retained.".into()));
        }
    }
    let packets = packets.into_iter().map(|(t, pts, k)| (t, Some(pts), if t == index { None } else { Some(pts) }, k)).collect();
    Ok((index, num as f64 / den as f64, audio, packets))
}

fn parse_rate(text: &str) -> f64 {
    match text.split_once('/') {
        Some((n, d)) => n.parse::<f64>().unwrap_or(f64::NAN) / d.parse::<f64>().unwrap_or(f64::NAN),
        None => text.parse().unwrap_or(f64::NAN),
    }
}

/// The same streams and packets as `matroska_packets`, read by ffprobe.
fn ffprobe_timing(path: &Path, ffprobe: &Path, cancel: Option<&AtomicBool>) -> Result<(Option<u64>, f64, Vec<u64>, Vec<Packet>), TimingError> {
    let args: Vec<String> = [ffprobe.display().to_string(), "-v".into(), "error".into(), "-show_packets".into(), "-show_entries".into(),
        "packet=stream_index,pts_time,dts_time,duration_time,flags:stream=index,codec_type,avg_frame_rate".into(),
        "-show_streams".into(), "-of".into(), "json".into(), path.display().to_string()].into();
    let result = process::run(&args, Duration::from_secs(20), cancel).map_err(|e| match e {
        RunError::Cancelled => TimingError::Cancelled,
        RunError::TimedOut => TimingError::Invalid("ffprobe timed out reading a replay segment".into()),
        RunError::Failed(m) => TimingError::Invalid(m),
    })?;
    if result.code != 0 {
        let message = tail(&result.stderr, 1000);
        return Err(TimingError::Invalid(if message.is_empty() { "Segment is not ready".into() } else { message }));
    }
    let data: Value = serde_json::from_str(&result.stdout).map_err(|e| TimingError::Invalid(e.to_string()))?;
    let streams = data["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| s["codec_type"] == "video");
    let audio = streams.iter().filter(|s| s["codec_type"] == "audio").filter_map(|s| s["index"].as_u64()).collect();
    let number = |p: &Value, key: &str| p.get(key).and_then(|v| v.as_str()).and_then(|v| v.parse::<f64>().ok());
    let packets = data["packets"].as_array().cloned().unwrap_or_default().iter()
        .map(|p| (p["stream_index"].as_u64().unwrap_or(u64::MAX), number(p, "pts_time"), number(p, "dts_time"),
                  p["flags"].as_str().unwrap_or("").contains('K')))
        .collect();
    let rate = parse_rate(video.and_then(|v| v["avg_frame_rate"].as_str()).unwrap_or("30/1"));
    Ok((video.and_then(|v| v["index"].as_u64()), rate, audio, packets))
}

/// The checks a closed segment must pass before it joins a clip; returns its (duration, start) video span.
pub fn check_timing(video: Option<u64>, rate: f64, audio: &[u64], packets: &[Packet]) -> Result<(f64, f64), String> {
    // Standard: Mix, Desktop, Microphone (+ application, + game). One track per app: 1-6 chosen sources.
    let Some(video) = video.filter(|_| (1..=MAX_TRACKS).contains(&audio.len())) else {
        return Err("Replay segment is missing video or one of its audio tracks. Cache retained.".into());
    };
    let streams: Vec<u64> = std::iter::once(video).chain(audio.iter().copied()).collect();
    if streams.iter().any(|s| !packets.iter().any(|p| p.0 == *s)) {
        return Err("Replay segment contains an empty media track. Cache retained.".into());
    }
    let frames: Vec<&Packet> = packets.iter().filter(|p| p.0 == video).collect();
    if frames.first().is_some_and(|f| !f.3) {
        return Err("Replay segment does not begin with a keyframe. Cache retained.".into());
    }
    for stream in &streams {
        let times: Vec<f64> = packets.iter().filter(|p| p.0 == *stream).filter_map(|p| p.2).collect();
        if times.iter().any(|t| !t.is_finite()) || times.windows(2).any(|w| w[1] < w[0]) {
            return Err("Replay segment has invalid media timestamps. Cache retained.".into());
        }
    }
    let stamps: Vec<f64> = frames.iter().filter_map(|f| f.1).collect();
    if stamps.is_empty() {
        return Err("Segment has no video packets".into());
    }
    if !rate.is_finite() || rate <= 0.0 || stamps.iter().any(|t| !t.is_finite()) {
        return Err("Replay segment has invalid video timing. Cache retained.".into());
    }
    let (low, high) = stamps.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), &t| (l.min(t), h.max(t)));
    Ok((high - low + 1.0 / rate, low))
}

/// (duration, start) of a closed replay segment: its video span, for joining segments without gaps
/// or overlap. A segment closes every two seconds, so it is read directly; ffprobe reads anything else.
pub fn segment_timing(path: &Path, ffprobe: &Path, cancel: Option<&AtomicBool>) -> Result<(f64, f64), TimingError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(TimingError::Cancelled);
    }
    let direct = match std::fs::read(path) {
        Ok(data) if data.is_empty() => Err(unreadable("Empty segment")),
        Ok(data) => matroska_packets(&data).map(|(v, r, a, p)| (Some(v), r, a, p)),
        Err(e) => Err(TimingError::Unreadable(e.to_string())),
    };
    let (video, rate, audio, packets) = match direct {
        Err(TimingError::Unreadable(_)) => ffprobe_timing(path, ffprobe, cancel)?,
        other => other?,
    };
    check_timing(video, rate, &audio, &packets).map_err(TimingError::Invalid)
}

/// Copies encoded packets, preserving all audio tracks and explicit video spans.
pub fn concat_segments(segments: &[Segment], ffmpeg: &Path, destination: &Path, cancel: Option<&AtomicBool>) -> Result<PathBuf, String> {
    if destination.exists() {
        return Err("Replay destination already exists".into());
    }
    let parent = destination.parent().ok_or("Replay destination has no folder")?;
    let temp = parent.join(format!(".replay-save-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
    std::fs::create_dir(&temp).map_err(|e| e.to_string())?;
    let result = (|| {
        let mut lines = vec!["ffconcat version 1.0".to_string()];
        for seg in segments {
            let path = std::path::absolute(&seg.path).map_err(|e| e.to_string())?.display().to_string().replace('\\', "/");
            if path.contains('\n') || path.contains('\r') {
                return Err("Invalid replay cache path".to_string());
            }
            lines.push(format!("file '{}'", path.replace('\'', "'\\''")));
            lines.push(format!("inpoint {:.9}", seg.start));
            lines.push(format!("duration {:.9}", seg.duration));
        }
        let listing = temp.join("segments.ffconcat");
        std::fs::write(&listing, lines.join("\n") + "\n").map_err(|e| e.to_string())?;
        let partial = temp.join("saved.mkv");
        let total: f64 = segments.iter().map(|s| s.duration).sum();
        let args: Vec<String> = vec![ffmpeg.display().to_string(), "-v".into(), "error".into(), "-nostdin".into(), "-n".into(), "-copyts".into(),
            "-f".into(), "concat".into(), "-safe".into(), "0".into(), "-i".into(), listing.display().to_string(), "-map".into(), "0".into(),
            "-c".into(), "copy".into(), "-avoid_negative_ts".into(), "disabled".into(), "-t".into(), format!("{total:.9}"), partial.display().to_string()];
        let output = process::run(&args, Duration::from_secs(180), cancel).map_err(|e| match e {
            RunError::Cancelled => CANCELLED.to_string(),
            RunError::TimedOut => "Joining replay segments timed out".to_string(),
            RunError::Failed(m) => m,
        })?;
        if output.code != 0 || partial.metadata().map(|m| m.len() == 0).unwrap_or(true) {
            let message = tail(&output.stderr, 2000);
            return Err(if message.is_empty() { "Could not join replay segments".into() } else { message });
        }
        std::fs::hard_link(&partial, destination).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_dir_all(&temp);
    result.map(|_| destination.to_path_buf())
}

#[derive(Debug, PartialEq)]
pub enum ReplayResult {
    Saved { path: PathBuf, context: Value, gap: bool },
    Error { message: String, context: Value },
    Aborted { message: String, context: Value },
}

enum Command {
    Segment { path: PathBuf, next: Option<PathBuf>, context: Option<Value> },
    Close,
}

struct Worker {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    cache: PathBuf,
    seconds: f64,
    segments: Vec<Segment>,
    /// A damaged interval was left out since the last save.
    gap: bool,
    retained: Vec<PathBuf>,
    recovery_bytes: u64,
    cancel: Arc<AtomicBool>,
    results: Sender<ReplayResult>,
    wake: Box<dyn Fn() + Send>,
}

fn lower(path: &Path) -> String {
    path.display().to_string().replace('/', "\\").to_lowercase()
}

impl Worker {
    fn inside_cache(&self, path: &Path) -> bool {
        let (path, cache) = (lower(path), lower(&self.cache));
        path.len() > cache.len() + 1 && path.starts_with(&cache) && path.as_bytes()[cache.len()] == b'\\'
    }

    fn validate_path(&self, value: &Path) -> Result<PathBuf, String> {
        let path = std::path::absolute(value).map_err(|e| e.to_string())?;
        if !self.inside_cache(&path) {
            return Err("Replay segment is outside the private cache".into());
        }
        Ok(path)
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn discard(&mut self, segments: &[Segment], keep_retained: bool) {
        for seg in segments {
            if self.cancelled() {
                return;
            }
            if let Some(i) = self.retained.iter().position(|p| *p == seg.path) {
                if keep_retained {
                    continue;
                }
                self.retained.remove(i); // a later save used it, so recovery no longer needs it
            }
            // An antivirus/reader may hold a file; never fail capture or touch unrelated files.
            let _ = std::fs::remove_file(&seg.path);
        }
    }

    fn retain(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            if !self.retained.contains(&path) && path.exists() {
                self.retained.push(path);
            }
        }
        self.prune_recovery();
    }

    fn prune_recovery(&mut self) {
        let size = |p: &PathBuf| p.metadata().map(|m| m.len()).unwrap_or(0);
        let mut total: u64 = self.retained.iter().map(size).sum();
        while !self.retained.is_empty() && total > self.recovery_bytes {
            let oldest = self.retained.remove(0);
            total -= size(&oldest);
            if self.inside_cache(&oldest) {
                let _ = std::fs::remove_file(&oldest);
            }
        }
    }

    fn report(&self, result: ReplayResult) {
        let _ = self.results.send(result);
        (self.wake)();
    }

    fn segment(&mut self, raw: &Path, next: Option<&Path>, context: Option<Value>) -> Result<(), (bool, Option<PathBuf>, String, bool)> {
        let cancelled = |validated, path| (validated, path, CANCELLED.to_string(), true);
        if self.cancelled() {
            return Err(cancelled(false, None));
        }
        let path = self.validate_path(raw).map_err(|e| (false, None, e, false))?;
        // file_changed is signalled before the helper consumes the change.
        // Its new-file creation follows closing the old segment.
        if let Some(next) = next {
            let following = self.validate_path(next).map_err(|e| (false, Some(path.clone()), e, false))?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !following.exists() {
                if Instant::now() > deadline {
                    return Err((false, Some(path), "Replay segment close timed out".into(), false));
                }
                thread::sleep(Duration::from_millis(50));
                if self.cancelled() {
                    return Err(cancelled(false, Some(path)));
                }
            }
        }
        let (duration, start) = match segment_timing(&path, &self.ffprobe, Some(&self.cancel)) {
            Ok(timing) => timing,
            Err(TimingError::Cancelled) => return Err(cancelled(false, Some(path))),
            Err(TimingError::Invalid(m) | TimingError::Unreadable(m)) => return Err((false, Some(path), m, false)),
        };
        self.segments.push(Segment { path: path.clone(), duration, start });
        let mut total: f64 = self.segments.iter().map(|s| s.duration).sum();
        while self.segments.len() > 1 && total - self.segments[0].duration >= self.seconds {
            let old = self.segments.remove(0);
            total -= old.duration;
            self.discard(&[old], true); // normal rollover; recovery files are kept
        }
        if let Some(context) = context {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
            let destination = self.cache.parent().unwrap_or(&self.cache).join(format!("Saved_{stamp}.mkv"));
            let segments = self.segments.clone();
            let saved = concat_segments(&segments, &self.ffmpeg, &destination, Some(&self.cancel))
                .map_err(|m| { let aborted = m == CANCELLED; (true, Some(path.clone()), m, aborted) })?;
            self.report(ReplayResult::Saved { path: saved, context, gap: self.gap });
            self.discard(&segments, false);
            self.segments.clear();
            self.gap = false;
        }
        Ok(())
    }

    fn run(mut self, commands: Receiver<Command>) {
        while let Ok(command) = commands.recv() {
            let Command::Segment { path, next, context } = command else {
                let segments = std::mem::take(&mut self.segments);
                self.discard(&segments, true);
                return;
            };
            if let Err((validated, failed, message, aborted)) = self.segment(&path, next.as_deref(), context.clone()) {
                let mut keep: Vec<PathBuf> = self.segments.iter().map(|s| s.path.clone()).collect();
                if !validated {
                    // Keep the damaged interval for recovery and leave it out of later saves.
                    // Healthy segments after it keep rolling and expiring as usual.
                    keep.extend(failed);
                    self.segments.clear();
                    self.gap = true;
                }
                self.retain(keep); // a failed save keeps its sources
                let context = context.unwrap_or(Value::Null);
                self.report(if aborted { ReplayResult::Aborted { message, context } } else { ReplayResult::Error { message, context } });
            }
        }
    }
}

pub struct ContinuousReplay {
    commands: Sender<Command>,
    pub results: Receiver<ReplayResult>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    close_requested: bool,
    shutdown_timer: Mutex<Option<Sender<()>>>,
}

impl ContinuousReplay {
    pub fn new(ffmpeg: PathBuf, ffprobe: PathBuf, staging: &Path, seconds: f64, wake: Box<dyn Fn() + Send>, recovery_bytes: u64) -> ContinuousReplay {
        let staging = std::path::absolute(staging).unwrap_or_else(|_| staging.to_path_buf());
        let cache = staging.join("_ReplayCache");
        // Files left in the cache by earlier sessions are recovery files too.
        let mut retained: Vec<PathBuf> = files_under(&cache).into_iter().filter_map(|p| std::path::absolute(p).ok()).collect();
        retained.sort_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
        let (commands, receiver) = channel();
        let (results_tx, results) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut worker = Worker { ffmpeg, ffprobe, cache, seconds, segments: Vec::new(), gap: false, retained, recovery_bytes,
                                  cancel: cancel.clone(), results: results_tx, wake };
        worker.prune_recovery();
        let thread = thread::Builder::new().name("ClipNest replay files".into()).spawn(move || worker.run(receiver)).ok();
        ContinuousReplay { commands, results, cancel, thread, close_requested: false, shutdown_timer: Mutex::new(None) }
    }

    pub fn add(&self, path: &str, next: Option<&str>, context: Option<Value>) {
        let _ = self.commands.send(Command::Segment { path: path.into(), next: next.map(PathBuf::from), context });
    }

    pub fn close(&mut self) -> Result<(), String> {
        if !self.close_requested {
            self.close_requested = true;
            let _ = self.commands.send(Command::Close);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            if Instant::now() > deadline {
                return Err("Replay files are still finishing. Wait before closing.".into());
            }
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(stop) = self.shutdown_timer.lock().unwrap().take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        Ok(())
    }

    /// Cancels any running ffmpeg/ffprobe after `timeout`. Cache files and pending saves stay for recovery.
    pub fn begin_shutdown(&self, timeout: Duration) {
        let mut timer = self.shutdown_timer.lock().unwrap();
        if timer.is_some() {
            return;
        }
        let (stop, wait) = channel::<()>();
        let (cancel, commands) = (self.cancel.clone(), self.commands.clone());
        thread::spawn(move || {
            if wait.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                cancel.store(true, Ordering::SeqCst);
                let _ = commands.send(Command::Close);
            }
        });
        *timer = Some(stop);
    }

    pub fn abort(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.commands.send(Command::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 127);
        [id, &[0x80 | body.len() as u8], body].concat()
    }

    fn block(track: u8, offset: i16, key: bool) -> Vec<u8> {
        let [hi, lo] = offset.to_be_bytes();
        element(&[0xA3], &[0x80 | track, hi, lo, if key { 0x80 } else { 0 }, 0xAB])
    }

    fn segment(blocks: &[Vec<u8>]) -> Vec<u8> {
        let info = element(&[0x15, 0x49, 0xA9, 0x66], &element(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]));
        let video = element(&[0xAE], &[element(&[0xD7], &[1]), element(&[0x83], &[1]), element(&[0x23, 0xE3, 0x83], &[0x00, 0xA9, 0x8A, 0xC7])].concat());
        let audio = element(&[0xAE], &[element(&[0xD7], &[2]), element(&[0x83], &[2])].concat());
        let tracks = element(&[0x16, 0x54, 0xAE, 0x6B], &[video, audio].concat());
        let cluster = element(&[0x1F, 0x43, 0xB6, 0x75], &[element(&[0xE7], &[0]), blocks.concat()].concat());
        let body = [info, tracks, cluster].concat();
        // Segment with an 8-byte size, as libobs writes it.
        let mut out = vec![0x18, 0x53, 0x80, 0x67, 0x01];
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend(body);
        out
    }

    #[test]
    fn ninety_fps_duration_reduces_like_ffmpeg() {
        assert_eq!(frame_rate(11_111_111), (90, 1));
        assert_eq!(frame_rate(16_666_667), (60, 1));
        assert_eq!(frame_rate(33_366_667), (30000, 1001));
    }

    #[test]
    fn reads_a_libobs_style_segment_and_measures_its_video_span() {
        let data = segment(&[block(1, 0, true), block(2, 0, true), block(1, 11, false), block(2, 21, true), block(1, 22, false)]);
        let (video, rate, audio, packets) = matroska_packets(&data).unwrap();
        assert_eq!((video, audio.clone()), (1, vec![2]));
        assert!((rate - 90.0).abs() < 1e-9);
        let (duration, start) = check_timing(Some(video), rate, &audio, &packets).unwrap();
        assert!((duration - (0.022 + 1.0 / 90.0)).abs() < 1e-9 && start == 0.0);
    }

    #[test]
    fn a_segment_must_open_on_a_keyframe_and_carry_every_track() {
        let data = segment(&[block(1, 0, false), block(2, 0, true)]);
        let (v, r, a, p) = matroska_packets(&data).unwrap();
        assert_eq!(check_timing(Some(v), r, &a, &p).unwrap_err(), "Replay segment does not begin with a keyframe. Cache retained.");
        let data = segment(&[block(1, 0, true)]);
        let (v, r, a, p) = matroska_packets(&data).unwrap();
        assert_eq!(check_timing(Some(v), r, &a, &p).unwrap_err(), "Replay segment contains an empty media track. Cache retained.");
    }

    #[test]
    fn truncated_files_fall_back_to_ffprobe() {
        let mut data = segment(&[block(1, 0, true), block(2, 0, true)]);
        data.truncate(data.len() - 3);
        assert!(matches!(matroska_packets(&data), Err(TimingError::Unreadable(_))));
    }

    #[test]
    fn audio_going_backwards_is_damage() {
        let packets = vec![(1, Some(0.0), None, true), (2, Some(0.5), Some(0.5), true), (2, Some(0.4), Some(0.4), true)];
        assert_eq!(check_timing(Some(1), 90.0, &[2], &packets).unwrap_err(), "Replay segment has invalid media timestamps. Cache retained.");
    }

    #[test]
    fn recovery_files_are_pruned_oldest_first_and_only_inside_the_cache() {
        let root = std::env::temp_dir().join(format!("clipnest-replay-test-{}", std::process::id()));
        let cache = root.join("_ReplayCache").join("session");
        std::fs::create_dir_all(&cache).unwrap();
        for (i, name) in ["a.mkv", "b.mkv", "c.mkv"].iter().enumerate() {
            std::fs::write(cache.join(name), vec![0u8; 10]).unwrap();
            let time = std::fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1000 + i as u64));
            std::fs::File::options().write(true).open(cache.join(name)).unwrap().set_times(time).unwrap();
        }
        let mut replay = ContinuousReplay::new("ffmpeg".into(), "ffprobe".into(), &root, 90.0, Box::new(|| {}), 25);
        replay.close().unwrap();
        let left: Vec<bool> = ["a.mkv", "b.mkv", "c.mkv"].iter().map(|n| cache.join(n).exists()).collect();
        assert_eq!(left, [false, true, true]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn segments_outside_the_cache_are_refused() {
        let root = std::env::temp_dir().join(format!("clipnest-replay-outside-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (wake_tx, wake_rx) = channel();
        let mut replay = ContinuousReplay::new("ffmpeg".into(), "ffprobe".into(), &root, 90.0,
                                               Box::new(move || { let _ = wake_tx.send(()); }), RECOVERY_BUDGET);
        replay.add(&root.join("elsewhere.mkv").display().to_string(), None, Some(serde_json::json!({"id": 1})));
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(replay.results.try_recv().unwrap(), ReplayResult::Error {
            message: "Replay segment is outside the private cache".into(), context: serde_json::json!({"id": 1}) });
        replay.close().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
