//! Editor FFmpeg pipeline (port of clips/media.py). Never touches recorder processes or originals.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;

use crate::process::{self, tail};

pub const ENCODERS: [(&str, &str); 6] = [("NVIDIA H.264", "h264_nvenc"), ("NVIDIA AV1", "av1_nvenc"), ("AMD H.264", "h264_amf"),
    ("AMD HEVC", "hevc_amf"), ("AMD AV1", "av1_amf"), ("CPU H.264", "libx264")];
/// Stream copy: video packets pass through untouched; audio is copied unless edited.
pub const COPY: &str = "Copy (no re-encode)";
const HDR_TRANSFERS: [&str; 2] = ["smpte2084", "arib-std-b67"]; // PQ and HLG
const HDR_EXPORT_ENCODERS: [&str; 3] = ["NVIDIA AV1", "AMD HEVC", "AMD AV1"];
/// HDR to SDR for sharing: linear light with 250-nit white, Mobius curve, then the sRGB curve OBS uses
/// for SDR (not BT.709, which lifts shadows), tagged bt709 as OBS does. Needs FFmpeg with zscale.
const TONEMAP: &str = "zscale=t=linear:npl=250,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=mobius:desat=0,zscale=t=iec61966-2-1:m=bt709:r=tv,format=yuv420p,setparams=color_trc=bt709";
/// Recorder tracks with a source of their own. Any other title is an app or the game, which the
/// Desktop track also contains (system output capture cannot leave one out).
const OWN_SOURCE_TRACKS: [&str; 3] = ["mix", "desktop", "microphone"];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type R<T> = Result<T, String>;

/// Both tools must be present in the same explicitly selected folder.
pub fn tools_in(folder: &Path) -> Option<(PathBuf, PathBuf)> {
    let (ffmpeg, ffprobe) = (folder.join("ffmpeg.exe"), folder.join("ffprobe.exe"));
    if ffmpeg.is_file() && ffprobe.is_file() {
        Some((std::path::absolute(&ffmpeg).unwrap_or(ffmpeg), std::path::absolute(&ffprobe).unwrap_or(ffprobe)))
    } else {
        None
    }
}

/// (ffmpeg, ffprobe): from the chosen folder, else ClipNest's bundled tools/ffmpeg, else PATH.
pub fn tools_path(folder: &str) -> Result<(PathBuf, PathBuf), String> {
    let mut folders: Vec<PathBuf> = Vec::new();
    if !folder.is_empty() {
        folders.push(PathBuf::from(folder));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            folders.push(dir.join("tools/ffmpeg"));
        }
    }
    for base in &folders {
        if let Some(tools) = tools_in(base) {
            return Ok(tools);
        }
    }
    if folder.is_empty() {
        if let (Some(ffmpeg), Some(ffprobe)) = (on_path("ffmpeg.exe"), on_path("ffprobe.exe")) {
            return Ok((ffmpeg, ffprobe));
        }
    }
    Err("Choose a folder containing both ffmpeg.exe and ffprobe.exe in Settings under FFmpeg folder.".into())
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file()))
}

/// The ffmpeg folder chosen in the editor (DATA/editor.json), or "".
pub fn chosen_folder(data: &Path) -> String {
    std::fs::read_to_string(data.join("editor.json")).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["ffmpeg_folder"].as_str().map(String::from))
        .unwrap_or_default()
}

/// Titles that repeat other tracks when combined: Mix holds every track, and Desktop holds every app and the game.
pub fn doubled_tracks<'a>(titles: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut titles: Vec<String> = titles.into_iter().map(|t| t.trim().to_lowercase()).collect();
    titles.sort();
    titles.dedup();
    let mut doubled = Vec::new();
    if titles.len() > 1 && titles.iter().any(|t| t == "mix") {
        doubled.push("mix".to_string());
    }
    if titles.iter().any(|t| !OWN_SOURCE_TRACKS.contains(&t.as_str())) && titles.iter().any(|t| t == "desktop") {
        doubled.push("desktop".to_string());
    }
    doubled
}

/// Python's float repr for the values FFmpeg filters receive: 1.0 stays "1.0".
fn py_float(value: f64) -> String {
    if value.fract() == 0.0 && value.is_finite() { format!("{value:.1}") } else { format!("{value}") }
}

/// A reduced fraction from "num/den" or "num:den", or None for garbage and zero denominators.
pub fn fraction(text: &str) -> Option<(i64, i64)> {
    fn gcd(a: i64, b: i64) -> i64 {
        if b == 0 { a.abs() } else { gcd(b, a % b) }
    }
    let text = text.replace(':', "/");
    let (num, den) = match text.split_once('/') {
        Some((n, d)) => (n.trim().parse::<i64>().ok()?, d.trim().parse::<i64>().ok()?),
        None => (text.trim().parse::<i64>().ok()?, 1),
    };
    if den == 0 {
        return None;
    }
    let g = gcd(num, den).max(1) * den.signum();
    Some((num / g, den / g))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub path: String,
    pub duration: f64,
    pub video: Value,
    pub audio: Vec<Value>,
    /// Each audio stream's real average rate in kb/s; silent tracks are only a few kb/s.
    pub audio_kbps: HashMap<i64, f64>,
}

pub fn probe(path: &Path, ffprobe: &Path, cancel: Option<&AtomicBool>) -> R<Info> {
    let args = vec![ffprobe.display().to_string(), "-v".into(), "error".into(), "-show_streams".into(), "-show_data".into(),
                    "-show_format".into(), "-of".into(), "json".into(), path.display().to_string()];
    let output = process::run(&args, Duration::from_secs(30), cancel).map_err(|e| format!("{e:?}"))?;
    if output.code != 0 {
        let message = tail(&output.stderr, 2000);
        return Err(if message.is_empty() { "Cannot inspect this clip.".into() } else { message });
    }
    let info: Value = serde_json::from_str(&output.stdout).map_err(|e| e.to_string())?;
    let streams = info["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .cloned().ok_or("This file has no video stream.")?;
    let duration = info["format"]["duration"].as_str().or(video["duration"].as_str()).and_then(|d| d.parse::<f64>().ok()).unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        return Err("This clip has no finite duration. Finish recording before opening it.".into());
    }
    Ok(Info { path: std::path::absolute(path).unwrap_or(path.to_path_buf()).display().to_string(), duration, video,
              audio: streams.into_iter().filter(|s| s["codec_type"] == "audio").collect(), audio_kbps: HashMap::new() })
}

/// Each audio stream's real average rate in kb/s, from its packet sizes.
pub fn audio_rates(path: &Path, ffprobe: &Path, duration: f64) -> HashMap<i64, f64> {
    let args = vec![ffprobe.display().to_string(), "-v".into(), "error".into(), "-select_streams".into(), "a".into(), "-show_entries".into(),
                    "packet=stream_index,size".into(), "-of".into(), "csv=p=0".into(), path.display().to_string()];
    let Ok(output) = process::run(&args, Duration::from_secs(30), None) else { return HashMap::new() };
    if output.code != 0 {
        return HashMap::new();
    }
    let mut totals: HashMap<i64, i64> = HashMap::new();
    for line in output.stdout.lines() {
        let (index, size) = line.split_once(',').unwrap_or((line, ""));
        if let (Ok(index), Ok(size)) = (index.parse::<i64>(), size.trim().parse::<i64>()) {
            *totals.entry(index).or_default() += size;
        }
    }
    totals.into_iter().map(|(index, total)| (index, total as f64 * 8.0 / duration / 1000.0)).collect()
}

/// Actually encodes two frames: listing an encoder does not prove GPU support.
pub fn available_encoders(ffmpeg: &Path, cancel: Option<&AtomicBool>) -> R<(Vec<String>, HashMap<String, String>)> {
    let (mut available, mut failures) = (Vec::new(), HashMap::new());
    for (label, encoder) in ENCODERS {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err("Encoder inspection cancelled.".into());
        }
        let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "color=s=1280x720:r=30",
                                 "-frames:v", "2", "-c:v", encoder, "-pix_fmt", "yuv420p", "-f", "null", "-"].iter().map(|s| s.to_string()).collect();
        match process::run(&args, Duration::from_secs(20), cancel) {
            Ok(output) if output.code == 0 => available.push(label.to_string()),
            Ok(output) => { failures.insert(label.to_string(), tail(&output.stderr, 1200)); }
            Err(process::RunError::Cancelled) => return Err("Encoder inspection cancelled.".into()),
            Err(e) => { failures.insert(label.to_string(), format!("{e:?}")); }
        }
    }
    Ok((available, failures))
}

/// The stream's average frame rate as "num/den", or None when ffprobe does not know it.
pub fn source_rate(video: &Value) -> Option<String> {
    for key in ["avg_frame_rate", "r_frame_rate"] {
        if let Some((num, den)) = video[key].as_str().and_then(fraction) {
            if num > 0 && num as f64 / den as f64 <= 1000.0 {
                return Some(format!("{num}/{den}"));
            }
        }
    }
    None
}

/// Short-lived editor capability checks; a manual recheck always bypasses.
pub struct EncoderProbeCache {
    entry: Mutex<Option<(String, Instant, (Vec<String>, HashMap<String, String>))>>,
}

impl EncoderProbeCache {
    pub fn new() -> EncoderProbeCache {
        EncoderProbeCache { entry: Mutex::new(None) }
    }

    fn key(ffmpeg: &Path) -> String {
        let path = std::path::absolute(ffmpeg).unwrap_or(ffmpeg.to_path_buf());
        match path.metadata() {
            Ok(m) => format!("{}|{}|{:?}", path.display(), m.len(), m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok())),
            Err(_) => path.display().to_string(),
        }
    }

    /// The last result for this ffmpeg and whether it is still fresh; never runs the test.
    pub fn cached(&self, ffmpeg: &Path) -> Option<((Vec<String>, HashMap<String, String>), bool)> {
        let entry = self.entry.lock().unwrap();
        let (key, until, result) = entry.as_ref()?;
        (*key == Self::key(ffmpeg)).then(|| (result.clone(), Instant::now() < *until))
    }

    pub fn get(&self, ffmpeg: &Path, force: bool, inspect: impl FnOnce(&Path) -> (Vec<String>, HashMap<String, String>)) -> (Vec<String>, HashMap<String, String>) {
        let key = Self::key(ffmpeg);
        let mut entry = self.entry.lock().unwrap();
        if let Some((cached, until, result)) = entry.as_ref() {
            if !force && *cached == key && Instant::now() < *until {
                return result.clone();
            }
        }
        let result = inspect(ffmpeg);
        // A busy or unavailable GPU can recover quickly; don't pin failures.
        let fresh = Duration::from_secs(if result.1.is_empty() { 300 } else { 30 });
        *entry = Some((key, Instant::now() + fresh, result.clone()));
        result
    }
}

impl Default for EncoderProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Sorted, merged (start, end) ranges; empty or reversed ranges are dropped.
pub fn normalize_ranges(ranges: &[(f64, f64)], duration: Option<f64>) -> Vec<(f64, f64)> {
    let mut cleaned: Vec<(f64, f64)> = ranges.iter().map(|&(a, b)| match duration { Some(d) => (a.max(0.0), b.min(d)), None => (a, b) })
        .filter(|(a, b)| a.is_finite() && b.is_finite() && b - a > 1e-6).collect();
    cleaned.sort_by(|x, y| x.partial_cmp(y).unwrap());
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (a, b) in cleaned {
        match merged.last_mut() {
            Some(last) if a <= last.1 + 1e-6 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

pub fn add_range(ranges: &[(f64, f64)], a: f64, b: f64, duration: Option<f64>) -> Vec<(f64, f64)> {
    let mut all = ranges.to_vec();
    all.push((a, b));
    normalize_ranges(&all, duration)
}

pub fn remove_range(ranges: &[(f64, f64)], a: f64, b: f64) -> Vec<(f64, f64)> {
    let mut result = Vec::new();
    for (x, y) in normalize_ranges(ranges, None) {
        if y <= a || x >= b {
            result.push((x, y));
            continue;
        }
        if x < a {
            result.push((x, a));
        }
        if y > b {
            result.push((b, y));
        }
    }
    normalize_ranges(&result, None)
}

/// Mute everything on a track except a..b ("trim" that track).
pub fn keep_only_range(a: f64, b: f64, duration: f64) -> Vec<(f64, f64)> {
    normalize_ranges(&[(0.0, a), (b, duration)], Some(duration))
}

/// volume filter silencing source-time ranges inside an export that begins at start.
pub fn mute_filter(ranges: &[(f64, f64)], start: f64, end: f64) -> String {
    let parts: Vec<String> = normalize_ranges(ranges, None).into_iter()
        .map(|(a, b)| (a.max(start) - start, b.min(end) - start)).filter(|(a, b)| b - a > 1e-6)
        .map(|(a, b)| format!("between(t,{a:.6},{b:.6})")).collect();
    if parts.is_empty() { String::new() } else { format!("volume=0:enable='{}'", parts.join("+")) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    pub start: f64,
    pub end: f64,
    pub encoder: String,
    pub bitrate: i64,
    /// Stream index, title, gain: each remains a separate output track.
    pub audio: Vec<(i64, String, f64)>,
    /// x, y, width, height.
    pub crop: Option<(i64, i64, i64, i64)>,
    pub brightness: f64,
    pub contrast: f64,
    pub saturation: f64,
    pub remix: bool,
    pub resolution: Option<(i64, i64)>,
    pub fps: i64,
    pub upscale: bool,
    /// Stream index -> muted (start, end) ranges in source seconds; the track keeps its length.
    pub mutes: HashMap<i64, Vec<(f64, f64)>>,
    /// HDR sources only: true makes an SDR copy for sharing, false keeps 10-bit HDR.
    pub sdr: bool,
    /// The finished file must stay under this many MB; 0 for no limit. Set bitrate with fitted_bitrate.
    pub limit_mb: i64,
}

/// Per MB; the rest covers the container and one second of bitrate above average.
const LIMIT_KBITS: f64 = 8000.0 * 0.93;

/// The video bitrate (kbps) that keeps this many seconds under limit_mb, at most `highest`.
pub fn fitted_bitrate(limit_mb: i64, seconds: f64, audio_tracks: usize, highest: i64) -> i64 {
    highest.min((limit_mb as f64 * LIMIT_KBITS / seconds.max(0.1) - 192.0 * audio_tracks as f64) as i64)
}

impl Edit {
    pub fn new(start: f64, end: f64) -> Edit {
        Edit { start, end, encoder: "CPU H.264".into(), bitrate: 20000, audio: Vec::new(), crop: None, brightness: 0.0, contrast: 1.0,
               saturation: 1.0, remix: false, resolution: None, fps: 0, upscale: false, mutes: HashMap::new(), sdr: true, limit_mb: 0 }
    }

    /// Audio tracks in the exported file.
    pub fn audio_tracks(&self) -> usize {
        if self.remix { self.audio.len().min(1) } else { self.audio.len() }
    }

    fn colors_changed(&self) -> bool {
        (self.brightness, self.contrast, self.saturation) != (0.0, 1.0, 1.0)
    }
}

/// The HDR-to-SDR filter chain, shared with thumbnails.
pub fn tonemap() -> &'static str {
    TONEMAP
}

pub fn is_hdr(video: &Value) -> bool {
    video["color_transfer"].as_str().is_some_and(|t| HDR_TRANSFERS.contains(&t))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => std::path::absolute(a).ok() == std::path::absolute(b).ok(),
    }
}

pub fn export_args(info: &Info, edit: &Edit, ffmpeg: &Path, destination: &Path) -> R<Vec<String>> {
    let suffix = destination.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let audio_codec = match suffix.as_str() { "mp3" => Some("libmp3lame"), "wav" => Some("pcm_s16le"), "flac" => Some("flac"), "m4a" => Some("aac"), _ => None };
    if !(edit.start.is_finite() && edit.end.is_finite() && 0.0 <= edit.start && edit.start < edit.end && edit.end <= info.duration + 0.001) {
        return Err("Choose a start before the end, inside the clip.".into());
    }
    let copy = edit.encoder == COPY && audio_codec.is_none();
    if edit.limit_mb > 0 && audio_codec.is_none() && edit.bitrate < 1000 {
        let longest = (edit.limit_mb as f64 * LIMIT_KBITS / (1000 + 192 * edit.audio_tracks()) as f64) as i64;
        return Err(format!("This selection is too long for {} MB. Trim it to {longest} seconds or less, or choose a larger preset.", edit.limit_mb));
    }
    let encoder = ENCODERS.iter().find(|(label, _)| *label == edit.encoder).map(|(_, id)| *id);
    if audio_codec.is_none() && !copy && (encoder.is_none() || !(1000..=200_000).contains(&edit.bitrate)) {
        return Err("Choose an available encoder and valid bitrate.".into());
    }
    let blocking: Vec<&str> = [("crop (Filters → Reset filters)", edit.crop.is_some()), ("color changes (Filters → Reset filters)", edit.colors_changed()),
        ("resolution", edit.resolution.is_some()), ("FPS", edit.fps != 0), ("upscaling", edit.upscale)].into_iter().filter(|(_, on)| *on).map(|(n, _)| n).collect();
    if copy && !blocking.is_empty() {
        return Err(format!("Copy keeps the original video untouched, so it cannot apply your {}. Reset that, or choose an encoder to re-encode.", blocking.join(" and ")));
    }
    let hdr = is_hdr(&info.video) && audio_codec.is_none() && !copy;
    let keep_hdr = hdr && !edit.sdr;
    if keep_hdr && !HDR_EXPORT_ENCODERS.contains(&edit.encoder.as_str()) {
        return Err("Keeping HDR needs an AV1 or HEVC encoder. Choose one, or export an SDR copy for sharing.".into());
    }
    if same_file(destination, Path::new(&info.path)) {
        return Err("Export must use a new filename; the original is protected.".into());
    }
    let (width, height) = (info.video["width"].as_i64().unwrap_or(0), info.video["height"].as_i64().unwrap_or(0));
    let mut filters: Vec<String> = Vec::new();
    if let Some((x, y, w, h)) = edit.crop {
        if [x, y, w, h].iter().any(|v| *v < 0 || v % 2 != 0) || w.min(h) < 2 || x + w > width || y + h > height {
            return Err("Crop must use even pixels and stay inside the source image.".into());
        }
        filters.push(format!("crop={w}:{h}:{x}:{y}"));
    }
    if !((-1.0..=1.0).contains(&edit.brightness) && (0.0..=2.0).contains(&edit.contrast) && (0.0..=2.0).contains(&edit.saturation)) {
        return Err("Invalid color filter values.".into());
    }
    if let Some((w, h)) = edit.resolution {
        if [w, h].iter().any(|v| *v < 2 || *v > 4096 || v % 2 != 0) {
            return Err("Export resolution must use even dimensions from 2 to 4096.".into());
        }
        // Always preserve the selected canvas/aspect ratio. Without explicit opt-in, fit inside BOTH
        // the canvas and original cropped dimensions.
        let (mut sw, sh) = match edit.crop { Some((_, _, cw, ch)) => (cw as f64, ch as f64), None => (width as f64, height as f64) };
        if let Some((n, d)) = info.video["sample_aspect_ratio"].as_str().and_then(fraction) {
            let sar = n as f64 / d as f64;
            if sar.is_finite() && sar > 0.0 {
                sw *= sar;
            }
        }
        let mut scale = (w as f64 / sw).min(h as f64 / sh);
        if !edit.upscale {
            scale = scale.min(1.0);
        }
        let (fw, fh) = (2.max((sw * scale) as i64 / 2 * 2), 2.max((sh * scale) as i64 / 2 * 2));
        filters.extend([format!("scale={fw}:{fh}:flags=lanczos"), "setsar=1".into(), format!("pad={w}:{h}:(ow-iw)/2:(oh-ih)/2")]);
    }
    if ![0, 24, 30, 60].contains(&edit.fps) {
        return Err("Choose source FPS, 24, 30 or 60.".into());
    }
    if hdr && edit.sdr {
        filters.push(TONEMAP.into());
    }
    // After -ss the first frame can land a few ms after 0 s. Signal reads the frame at exactly 0 s for its
    // preview and size, so pad from 0 with copies of the first frame (audio stays in sync).
    let rate = if edit.fps != 0 { Some(edit.fps.to_string()) } else { source_rate(&info.video) };
    if let Some(rate) = rate {
        filters.push(format!("fps={rate}:start_time=0"));
    }
    // eq is 8-bit only, so a kept HDR export skips it unless the colors were changed.
    if !keep_hdr || edit.colors_changed() {
        filters.push(format!("eq=brightness={}:contrast={}:saturation={}", py_float(edit.brightness), py_float(edit.contrast), py_float(edit.saturation)));
    }
    filters.push("pad=ceil(iw/2)*2:ceil(ih/2)*2".into());
    filters.push(if keep_hdr { "format=p010le".into() } else { "format=yuv420p".into() });
    let s = |v: &str| v.to_string();
    let head = |extra: &str| -> Vec<String> {
        vec![ffmpeg.display().to_string(), s("-hide_banner"), s("-v"), s("error"), s("-nostdin"), s("-n"), s("-ss"), format!("{:.6}", edit.start),
             s("-i"), info.path.clone(), s("-t"), format!("{:.6}", edit.end - edit.start), s(extra)]
    };
    let mut args = head("-map");
    args.push(format!("0:{}", info.video["index"].as_i64().unwrap_or(0)));
    if copy {
        // Copied video must start on a keyframe, so it begins at the keyframe before Start.
        // Shifting every stream by the same offset keeps re-encoded audio in sync.
        args.extend([s("-c:v"), s("copy"), s("-avoid_negative_ts"), s("make_zero")]);
    } else {
        args.extend([s("-vf"), filters.join(","), s("-c:v"), s(encoder.unwrap_or("libx264")), s("-b:v"), format!("{}k", edit.bitrate)]);
        if edit.limit_mb > 0 {
            args.extend([s("-maxrate"), format!("{}k", edit.bitrate), s("-bufsize"), format!("{}k", edit.bitrate)]); // never far above the average
        }
        if keep_hdr {
            args.extend(["-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc"].map(s));
            if edit.encoder == "AMD HEVC" {
                args.extend([s("-profile:v"), s("main10")]);
            }
        } else if hdr {
            args.extend(["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709"].map(s));
        }
    }
    let indexes: Vec<i64> = info.audio.iter().filter_map(|a| a["index"].as_i64()).collect();
    if audio_codec.is_some() {
        if edit.audio.is_empty() {
            return Err("Select an audio track to export.".into());
        }
        if edit.audio.len() > 1 && !edit.remix {
            return Err("Audio exports need one track. Select one track or enable combining audio tracks.".into());
        }
        args = head("-vn");
    }
    if audio_codec.is_none() && !copy && encoder.is_some_and(|e| e.ends_with("_amf")) {
        args.extend([s("-rc"), s("cbr")]);
    }
    if edit.remix && edit.audio.len() > 1 && edit.audio.iter().any(|(_, title, _)| title.trim().to_lowercase() == "mix") {
        return Err("Uncheck the existing Mix track before combining isolated tracks; otherwise audio is doubled.".into());
    }
    if edit.remix && doubled_tracks(edit.audio.iter().map(|(_, t, _)| t.as_str())).iter().any(|t| t == "desktop") {
        return Err("Desktop already contains the game and every app. Uncheck Desktop, or the Game and app tracks, before combining tracks; otherwise they are doubled.".into());
    }
    for ranges in edit.mutes.values() {
        if ranges.iter().any(|&(a, b)| !(a.is_finite() && b.is_finite() && 0.0 <= a && a < b && b <= info.duration + 0.001)) {
            return Err("Muted audio ranges must lie inside the clip.".into());
        }
    }
    let mut seen = Vec::new();
    let mut mix_filters = Vec::new();
    for (i, (index, title, gain)) in edit.audio.iter().enumerate() {
        if !indexes.contains(index) || seen.contains(index) || !gain.is_finite() || !(0.0..=2.0).contains(gain) {
            return Err("Invalid audio track or volume.".into());
        }
        seen.push(*index);
        let mutes = mute_filter(edit.mutes.get(index).map_or(&[][..], |m| &m[..]), edit.start, edit.end);
        let chain = [format!("volume={}", py_float(*gain)), mutes.clone()].into_iter().filter(|f| !f.is_empty()).collect::<Vec<_>>().join(",");
        if edit.remix {
            mix_filters.push(format!("[0:{index}]{chain}[audio{i}]"));
            continue;
        }
        args.extend([s("-map"), format!("0:{index}")]);
        if copy && *gain == 1.0 && mutes.is_empty() {
            args.extend([format!("-c:a:{i}"), s("copy")]);
        } else {
            args.extend([format!("-filter:a:{i}"), chain]);
            if copy {
                args.extend([format!("-c:a:{i}"), s("aac"), format!("-b:a:{i}"), s("192k")]);
            }
        }
        args.extend([format!("-metadata:s:a:{i}"), format!("title={title}"), format!("-disposition:a:{i}"), s(if i == 0 { "default" } else { "0" })]);
    }
    if edit.remix && !edit.audio.is_empty() {
        let inputs: String = (0..edit.audio.len()).map(|i| format!("[audio{i}]")).collect();
        mix_filters.push(format!("{inputs}amix=inputs={}:normalize=0:dropout_transition=0,alimiter=limit=0.98:level=false:latency=true[remix]", edit.audio.len()));
        args.extend([s("-filter_complex"), mix_filters.join(";"), s("-map"), s("[remix]"), s("-metadata:s:a:0"), s("title=Remix"), s("-disposition:a:0"), s("default")]);
    }
    if !copy {
        args.extend([s("-c:a"), s(audio_codec.unwrap_or("aac"))]);
        if !matches!(audio_codec, Some("pcm_s16le" | "flac")) {
            args.extend([s("-b:a"), s("192k")]);
        }
    } else if edit.remix && !edit.audio.is_empty() {
        args.extend(["-c:a:0", "aac", "-b:a:0", "192k"].map(s));
    }
    args.extend(["-map_metadata", "-1", "-map_chapters", "-1", "-progress", "pipe:1", "-nostats"].map(s));
    if suffix == "mp4" {
        args.extend([s("-movflags"), s("+faststart")]);
    }
    args.push(destination.display().to_string());
    Ok(args)
}

/// Size and times that change when anything rewrites the file.
pub fn file_identity(path: &Path) -> Option<(u64, Option<std::time::SystemTime>, Option<std::time::SystemTime>)> {
    let m = path.metadata().ok()?;
    Some((m.len(), m.modified().ok(), m.created().ok()))
}

/// Runs an FFmpeg command that writes -progress to stdout, reporting 0-99% of `duration` seconds.
/// Cancelling stops FFmpeg and fails with `cancelled`; a failure returns FFmpeg's error text, or `failed`.
pub fn run_ffmpeg(args: &[String], duration: f64, cancel: &AtomicBool, progress: &mut dyn FnMut(u32), cancelled: &str, failed: &str) -> R<()> {
    let (program, rest) = args.split_first().ok_or("No program to run.")?;
    let mut child = Command::new(program).args(rest).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW).spawn().map_err(|e| format!("{failed} {e}"))?;
    let mut stderr = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let (sender, receiver) = std::sync::mpsc::channel::<u32>();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(value) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = value.trim().parse::<f64>() {
                    let _ = sender.send(((us / (duration * 10000.0)) as i64).clamp(0, 99) as u32);
                }
            }
        }
    });
    let status = loop {
        while let Ok(percent) = receiver.try_recv() {
            progress(percent);
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(cancelled.into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let _ = reader.join();
    for percent in receiver.try_iter() {
        progress(percent);
    }
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        let message = tail(&errors, 3000);
        return Err(if message.is_empty() { failed.into() } else { message });
    }
    Ok(())
}

/// Encodes into a private sibling folder, then publishes without replacing anything it was not told to.
pub fn export_clip(info: &Info, edit: &Edit, ffmpeg: &Path, target: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u32),
                   overwrite: bool, expected: Option<(u64, Option<std::time::SystemTime>, Option<std::time::SystemTime>)>) -> R<PathBuf> {
    let target = std::path::absolute(target).map_err(|e| e.to_string())?;
    let suffix = target.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !["mkv", "mp4", "mp3", "wav", "flac", "m4a"].contains(&suffix.as_str()) {
        return Err("Choose an MKV, MP4, MP3, WAV, FLAC or M4A filename.".into());
    }
    if target.exists() && !overwrite {
        return Err("That file already exists. Confirm replacement or choose a new filename.".into());
    }
    let mut approved = expected;
    if overwrite {
        let current = file_identity(&target);
        if approved.is_none() {
            approved = current;
        }
        if current.is_none() || current != approved {
            return Err("The destination changed since confirmation. Export again to confirm the current file.".into());
        }
    }
    export_args(info, edit, ffmpeg, &target)?; // validate before allocating files
    let parent = target.parent().ok_or("Choose a folder for the export.")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // Private sibling directory keeps promotion on the same filesystem.
    let temp = parent.join(format!(".clipnest-export-{}", std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
    std::fs::create_dir(&temp).map_err(|e| e.to_string())?;
    let result = (|| {
        let partial = temp.join(target.file_name().unwrap_or_default());
        run_ffmpeg(&export_args(info, edit, ffmpeg, &partial)?, edit.end - edit.start, cancel, progress, "Export cancelled. Original unchanged.", "Export failed.")?;
        if partial.metadata().map(|m| m.len() == 0).unwrap_or(true) {
            return Err("Export failed.".to_string());
        }
        // A confirmed replacement is published only after successful encoding. Unconfirmed new
        // destinations retain exclusive no-overwrite publication.
        let published = if overwrite {
            export_args(info, edit, ffmpeg, &target)?; // recheck source identity before replacement
            if file_identity(&target).is_none() || file_identity(&target) != approved {
                return Err("The destination changed during export. It was not replaced.".into());
            }
            std::fs::rename(&partial, &target)
        } else {
            std::fs::hard_link(&partial, &target)
        };
        published.map_err(|e| format!("Cannot publish export safely. Choose a new name on an NTFS/local drive. {e}"))?;
        progress(100);
        Ok(target.clone())
    })();
    let _ = std::fs::remove_dir_all(&temp);
    result
}

pub fn estimated_size(edit: &Edit, info: Option<&Info>) -> f64 {
    let span = (edit.end - edit.start).max(0.0);
    if edit.encoder == COPY {
        if let Some(info) = info {
            // Copy keeps the source bitrate; the keyframe pre-roll adds a little.
            return std::fs::metadata(&info.path).map(|m| m.len() as f64 * span / info.duration).unwrap_or(0.0);
        }
    }
    // Exports re-encode audio at 192 kb/s, but a silent track comes out at a few kb/s, as it was recorded.
    let kbps: Vec<f64> = edit.audio.iter().map(|(index, _, _)| info.and_then(|i| i.audio_kbps.get(index)).copied().unwrap_or(192.0).min(192.0)).collect();
    let audio = if kbps.is_empty() { 0.0 } else if edit.remix { kbps.iter().cloned().fold(0.0, f64::max) } else { kbps.iter().sum() };
    span * (edit.bitrate as f64 + audio) * 1000.0 / 8.0
}

/// Smoothed throughput from FFmpeg's encoded media progress.
pub struct ExportEta {
    started: Instant,
    previous: Instant,
    percent: u32,
    rate: Option<f64>,
}

impl ExportEta {
    pub fn new(now: Instant) -> ExportEta {
        ExportEta { started: now, previous: now, percent: 0, rate: None }
    }

    /// Seconds left, once there are two seconds of measurements.
    pub fn update(&mut self, percent: u32, now: Instant) -> Option<f64> {
        let elapsed = now.duration_since(self.previous).as_secs_f64();
        if percent > self.percent && elapsed > 0.0 {
            let rate = (percent - self.percent) as f64 / elapsed;
            self.rate = Some(self.rate.map_or(rate, |old| 0.25 * rate + 0.75 * old));
            self.percent = percent;
            self.previous = now;
        }
        let rate = self.rate.filter(|r| *r > 0.0)?;
        if now.duration_since(self.started) < Duration::from_secs(2) || percent == 0 {
            return None;
        }
        Some(((100 - percent.min(100)) as f64 / rate).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn info() -> Info {
        Info { path: "D:\\Clips\\Valorant\\Valorant_19-12-2026_19-02-11_1.mkv".into(), duration: 60.0,
               video: json!({"index": 0, "width": 1920, "height": 1080, "avg_frame_rate": "90/1", "sample_aspect_ratio": "1:1"}),
               audio: vec![json!({"index": 1}), json!({"index": 2}), json!({"index": 3})], audio_kbps: HashMap::new() }
    }

    fn joined(args: &[String]) -> String {
        args.join(" ")
    }

    #[test]
    fn ranges_merge_split_and_trim() {
        assert_eq!(normalize_ranges(&[(5.0, 8.0), (1.0, 3.0), (2.5, 4.0), (9.0, 9.0)], None), vec![(1.0, 4.0), (5.0, 8.0)]);
        assert_eq!(remove_range(&[(0.0, 10.0)], 3.0, 4.0), vec![(0.0, 3.0), (4.0, 10.0)]);
        assert_eq!(keep_only_range(2.0, 5.0, 10.0), vec![(0.0, 2.0), (5.0, 10.0)]);
        assert_eq!(mute_filter(&[(1.0, 2.0), (50.0, 70.0)], 10.0, 60.0), "volume=0:enable='between(t,40.000000,50.000000)'");
    }

    #[test]
    fn a_plain_reencode_matches_the_python_arguments() {
        let mut edit = Edit::new(1.5, 11.5);
        edit.encoder = "NVIDIA AV1".into();
        edit.bitrate = 15000;
        edit.audio = vec![(1, "Mix".into(), 1.0), (3, "Microphone".into(), 0.5)];
        let args = export_args(&info(), &edit, Path::new("ffmpeg.exe"), Path::new("D:\\out.mp4")).unwrap();
        let text = joined(&args);
        assert!(text.starts_with("ffmpeg.exe -hide_banner -v error -nostdin -n -ss 1.500000 -i D:\\Clips"));
        assert!(text.contains("-t 10.000000 -map 0:0 -vf fps=90/1:start_time=0,eq=brightness=0.0:contrast=1.0:saturation=1.0,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p -c:v av1_nvenc -b:v 15000k"));
        assert!(text.contains("-map 0:1 -filter:a:0 volume=1.0 -metadata:s:a:0 title=Mix -disposition:a:0 default"));
        assert!(text.contains("-map 0:3 -filter:a:1 volume=0.5 -metadata:s:a:1 title=Microphone -disposition:a:1 0"));
        assert!(text.ends_with("-c:a aac -b:a 192k -map_metadata -1 -map_chapters -1 -progress pipe:1 -nostats -movflags +faststart D:\\out.mp4"));
    }

    #[test]
    fn a_size_limit_fits_the_length_and_refuses_one_too_long() {
        assert_eq!(fitted_bitrate(20, 90.0, 1, 8000), 1461);
        assert_eq!(fitted_bitrate(20, 5.0, 1, 8000), 8000);
        let mut edit = Edit::new(0.0, 60.0);
        (edit.limit_mb, edit.audio, edit.remix) = (20, vec![(1, "Mix".into(), 1.0)], true);
        edit.bitrate = fitted_bitrate(20, 60.0, edit.audio_tracks(), 8000);
        let args = joined(&export_args(&info(), &edit, Path::new("ffmpeg.exe"), Path::new("D:\\out.mp4")).unwrap());
        assert!(args.contains("-b:v 2288k -maxrate 2288k -bufsize 2288k"), "{args}");
        edit.bitrate = fitted_bitrate(20, 300.0, 1, 8000);
        let error = export_args(&info(), &edit, Path::new("ffmpeg.exe"), Path::new("D:\\out.mp4")).unwrap_err();
        assert!(error.contains("too long for 20 MB. Trim it to 124 seconds or less"), "{error}");
    }

    #[test]
    fn copy_refuses_filters_and_keeps_untouched_audio_copied() {
        let mut edit = Edit::new(0.0, 5.0);
        edit.encoder = COPY.into();
        edit.crop = Some((0, 0, 1280, 720));
        assert!(export_args(&info(), &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap_err().starts_with("Copy keeps the original video untouched, so it cannot apply your crop"));
        edit.crop = None;
        edit.audio = vec![(1, "Mix".into(), 1.0)];
        let text = joined(&export_args(&info(), &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap());
        assert!(text.contains("-c:v copy -avoid_negative_ts make_zero -map 0:1 -c:a:0 copy"));
    }

    #[test]
    fn combining_desktop_with_the_game_track_would_double_it() {
        let mut edit = Edit::new(0.0, 5.0);
        edit.remix = true;
        edit.audio = vec![(1, "Desktop".into(), 1.0), (2, "Game".into(), 1.0)];
        assert!(export_args(&info(), &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap_err().starts_with("Desktop already contains"));
        assert_eq!(doubled_tracks(["Mix", "Microphone"]), vec!["mix"]);
        assert_eq!(doubled_tracks(["Desktop", "Microphone"]), Vec::<String>::new());
    }

    #[test]
    fn hdr_is_tone_mapped_for_sharing_unless_kept() {
        let mut hdr = info();
        hdr.video["color_transfer"] = json!("smpte2084");
        let mut edit = Edit::new(0.0, 5.0);
        let text = joined(&export_args(&hdr, &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap());
        assert!(text.contains(TONEMAP) && text.contains("-color_trc bt709"));
        edit.sdr = false;
        assert!(export_args(&hdr, &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap_err().starts_with("Keeping HDR needs"));
        edit.encoder = "AMD HEVC".into();
        let text = joined(&export_args(&hdr, &edit, Path::new("ffmpeg"), Path::new("D:\\o.mkv")).unwrap());
        assert!(text.contains("format=p010le") && !text.contains("eq=") && text.contains("-profile:v main10") && text.contains("-rc cbr"));
    }

    #[test]
    fn the_original_is_never_the_destination() {
        let edit = Edit::new(0.0, 5.0);
        let source = info();
        assert_eq!(export_args(&source, &edit, Path::new("ffmpeg"), Path::new(&source.path)).unwrap_err(),
                   "Export must use a new filename; the original is protected.");
    }

    #[test]
    fn eta_waits_two_seconds_then_smooths() {
        let t0 = Instant::now();
        let mut eta = ExportEta::new(t0);
        assert_eq!(eta.update(10, t0 + Duration::from_secs(1)), None);
        let left = eta.update(30, t0 + Duration::from_secs(3)).unwrap();
        assert!((left - 7.0).abs() < 0.5, "{left}");
    }
}
