//! Combining clips with explicit compatibility checks and safe publication (port of clips/join.py),
//! plus the editor's thumbnails and waveforms (clips/editor_assets.py).
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::catalog::parse_clip_name;
use crate::media::{export_args, file_identity, probe, run_ffmpeg, Edit, Info};

type R<T> = Result<T, String>;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Port of join_dialog.combine_work: oldest first, named by combined_name. Streams are copied when the clips match;
/// otherwise they are re-encoded with `encoder` when it works, else the first encoder that does.
pub fn combine_clips(paths: &[PathBuf], ffmpeg: &Path, ffprobe: &Path, encoder: &str, bitrate: i64, cancel: &AtomicBool,
                     progress: &mut dyn FnMut(u32)) -> R<PathBuf> {
    let ordered = oldest_first(paths.to_vec());
    let infos = ordered.iter().map(|p| probe(p, ffprobe, Some(cancel))).collect::<R<Vec<_>>>()?;
    if infos.iter().any(|i| i.audio.len() != infos[0].audio.len()) {
        return Err("These clips have different numbers of audio tracks, so they cannot be combined.".into());
    }
    let reencode = !copy_compatible(&infos);
    let mut chosen = encoder.to_string();
    if reencode {
        let (available, _) = crate::media::available_encoders(ffmpeg, Some(cancel))?;
        let first = available.first().ok_or("No working encoder was found to re-encode these clips.")?;
        if !available.contains(&chosen) {
            chosen = first.clone();
        }
    }
    let target = combined_name(&ordered);
    combine(&ordered, ffmpeg, ffprobe, &target, &CombineOptions { reencode, encoder: chosen, bitrate, confirm_audio_order: false }, cancel, progress)
}

/// The first clip's name followed by each later clip's number, in the first clip's folder; never an existing file.
pub fn combined_name(paths: &[PathBuf]) -> PathBuf {
    let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let first = &paths[0];
    let mut parts = vec![stem(first)];
    for path in &paths[1..] {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        parts.push(parse_clip_name(&name).map(|(_, _, number)| number).filter(|n| !n.is_empty()).unwrap_or_else(|| stem(path)));
    }
    let suffix = first.extension().map(|e| e.to_string_lossy().to_lowercase()).filter(|e| e == "mkv" || e == "mp4")
        .unwrap_or_else(|| "mkv".into());
    let mut name = parts.join("_");
    let folder = first.parent().unwrap_or(Path::new("."));
    while folder.join(format!("{name}.{suffix}")).exists() {
        name.push_str("_copy");
    }
    folder.join(format!("{name}.{suffix}"))
}

/// Clips in the order they were recorded: by the date and time in a ClipNest file name, else by the file's own date.
pub fn oldest_first(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let recorded = |path: &PathBuf| -> f64 {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        match parse_clip_name(&name) {
            Some((_, saved, _)) => saved.and_local_timezone(chrono::Local).single().map_or(0.0, |t| t.timestamp() as f64),
            None => path.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64()),
        }
    };
    paths.sort_by(|a, b| recorded(a).partial_cmp(&recorded(b)).unwrap());
    paths
}

fn signature(info: &Info) -> (Vec<Value>, Vec<(Vec<Value>, Value)>) {
    const VIDEO: [&str; 16] = ["codec_name", "profile", "level", "width", "height", "pix_fmt", "sample_aspect_ratio", "field_order",
        "r_frame_rate", "avg_frame_rate", "time_base", "extradata", "color_range", "color_space", "color_transfer", "color_primaries"];
    const AUDIO: [&str; 7] = ["codec_name", "profile", "sample_rate", "channels", "channel_layout", "time_base", "extradata"];
    (VIDEO.iter().map(|k| info.video[*k].clone()).collect(),
     info.audio.iter().map(|a| (AUDIO.iter().map(|k| a[*k].clone()).collect(), a["tags"]["title"].clone())).collect())
}

pub fn copy_compatible(infos: &[Info]) -> bool {
    infos.len() >= 2 && infos[1..].iter().all(|info| signature(info) == signature(&infos[0]))
}

fn titles(info: &Info) -> Vec<String> {
    info.audio.iter().map(|a| a["tags"]["title"].as_str().unwrap_or("").to_string()).collect()
}

pub struct CombineOptions {
    pub reencode: bool,
    pub encoder: String,
    pub bitrate: i64,
    pub confirm_audio_order: bool,
}

pub fn combine(paths: &[PathBuf], ffmpeg: &Path, ffprobe: &Path, target: &Path, options: &CombineOptions, cancel: &AtomicBool,
               progress: &mut dyn FnMut(u32)) -> R<PathBuf> {
    let cancelled = || cancel.load(Ordering::SeqCst);
    let target = std::path::absolute(target).map_err(|e| e.to_string())?;
    let paths: Vec<PathBuf> = paths.iter().map(|p| std::path::absolute(p).unwrap_or(p.clone())).collect();
    let mut unique = paths.clone();
    unique.sort();
    unique.dedup();
    if paths.len() < 2 || unique.len() != paths.len() {
        return Err("Select at least two different clips.".into());
    }
    if paths.contains(&target) || target.exists() {
        return Err("Choose a new destination filename. Existing files and source clips are protected.".into());
    }
    let suffix = target.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if suffix != "mkv" && suffix != "mp4" {
        return Err("Choose MKV or MP4.".into());
    }
    let mut identities = Vec::new();
    let mut infos = Vec::new();
    for path in &paths {
        if cancelled() {
            return Err("Combine cancelled.".into());
        }
        identities.push(file_identity(path));
        infos.push(probe(path, ffprobe, Some(cancel))?);
    }
    if !options.reencode && !copy_compatible(&infos) {
        return Err("These clips need re-encoding. Choose the re-encode option.".into());
    }
    let count = infos[0].audio.len();
    if infos.iter().any(|i| i.audio.len() != count) {
        return Err("Audio track counts differ. Export clips with the same intended tracks before combining; no tracks were dropped.".into());
    }
    if options.reencode && infos.iter().any(|i| titles(i) != titles(&infos[0])) && !options.confirm_audio_order {
        return Err("Audio titles differ. Confirm that tracks should match by their position.".into());
    }
    let total: f64 = infos.iter().map(|i| i.duration).sum();
    let parent = target.parent().ok_or("Choose a folder for the combined clip.")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let temp = parent.join(format!(".clipnest-join-{}", std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
    std::fs::create_dir(&temp).map_err(|e| e.to_string())?;
    let result = (|| -> R<PathBuf> {
        let mut inputs = paths.clone();
        if options.reencode {
            inputs.clear();
            let first = &infos[0];
            let even = |key: &str| first.video[key].as_i64().unwrap_or(0) / 2 * 2;
            let resolution = (even("width"), even("height"));
            let mut elapsed = 0.0;
            for (n, info) in infos.iter().enumerate() {
                let partial = temp.join(format!("part-{n}.mkv"));
                let mut edit = Edit::new(0.0, info.duration);
                edit.encoder = options.encoder.clone();
                edit.bitrate = options.bitrate;
                edit.resolution = Some(resolution);
                edit.fps = 60;
                edit.audio = info.audio.iter().enumerate().map(|(i, a)| {
                    let title = first.audio[i]["tags"]["title"].as_str().map(String::from).unwrap_or_else(|| format!("Audio {}", i + 1));
                    (a["index"].as_i64().unwrap_or(0), title, 1.0)
                }).collect();
                let mut args = export_args(info, &edit, ffmpeg, &partial)?;
                // Normalize every audio track to stereo/48kHz and equal duration.
                for i in 0..count {
                    let at = args.iter().position(|a| *a == format!("-filter:a:{i}")).ok_or("Missing audio filter")? + 1;
                    args[at].push_str(&format!(",aresample=48000,aformat=channel_layouts=stereo,apad,atrim=duration={:.6}", info.duration));
                }
                let (done, duration) = (elapsed, info.duration);
                run_ffmpeg(&args, info.duration, cancel, &mut |v| progress((90.0 * (done + duration * v as f64 / 100.0) / total) as u32),
                           "Combine cancelled. Source clips are unchanged.", "Combine failed.")?;
                inputs.push(partial);
                elapsed += info.duration;
            }
        }
        let mut lines = String::new();
        for path in &inputs {
            let name = path.display().to_string().replace('\\', "/");
            if name.contains('\n') || name.contains('\r') {
                return Err("A clip path contains a newline; rename it before combining.".into());
            }
            lines.push_str(&format!("file '{}'\n", name.replace('\'', "'\\''")));
        }
        let manifest = temp.join("inputs.txt");
        std::fs::write(&manifest, lines).map_err(|e| e.to_string())?;
        let output = temp.join(format!("combined.{suffix}"));
        let mut args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-hide_banner", "-v", "error", "-nostdin", "-n", "-f", "concat", "-safe", "0",
            "-i"].iter().map(|s| s.to_string()).collect();
        args.push(manifest.display().to_string());
        args.extend(["-map", "0:v:0", "-map", "0:a?", "-c", "copy", "-map_chapters", "-1", "-progress", "pipe:1", "-nostats"].map(String::from));
        if suffix == "mp4" {
            args.extend(["-movflags".to_string(), "+faststart".to_string()]);
        }
        args.push(output.display().to_string());
        let reencode = options.reencode;
        run_ffmpeg(&args, total, cancel, &mut |v| progress(if reencode { 90 + (v as f64 * 0.09) as u32 } else { v }),
                   "Combine cancelled. Source clips are unchanged.", "Combine failed.")?;
        if cancelled() {
            return Err("Combine cancelled.".into());
        }
        if output.metadata().map(|m| m.len() == 0).unwrap_or(true) {
            return Err("No output was produced.".into());
        }
        if probe(&output, ffprobe, Some(cancel))?.audio.len() != count {
            return Err("Output audio verification failed. No file was published.".into());
        }
        if paths.iter().zip(&identities).any(|(path, identity)| file_identity(path) != *identity) {
            return Err("A source changed during combining. No file was published.".into());
        }
        if cancelled() {
            return Err("Combine cancelled.".into());
        }
        // Hard-link publication is exclusive and on the destination filesystem.
        std::fs::hard_link(&output, &target).map_err(|e| e.to_string())?;
        Ok(target.clone())
    })();
    let _ = std::fs::remove_dir_all(&temp);
    if result.is_ok() {
        progress(100);
    }
    result
}

/// Runs a command and returns its stdout bytes, with cancellation and a deadline.
fn captured(args: &[String], cancel: &AtomicBool, timeout: Duration) -> R<Vec<u8>> {
    let mut child = Command::new(&args[0]).args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW).spawn().map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || { let mut b = Vec::new(); let _ = stdout.read_to_end(&mut b); b });
    let err = std::thread::spawn(move || { let mut s = String::new(); let _ = stderr.read_to_string(&mut s); s });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        let stop = if cancel.load(Ordering::SeqCst) { Some("Analysis cancelled.") } else if Instant::now() > deadline { Some("Analysis timed out.") } else { None };
        if let Some(message) = stop {
            let _ = child.kill();
            let _ = child.wait();
            return Err(message.into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let (bytes, errors) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if !status.success() {
        let message = crate::process::tail(&errors, 1500);
        return Err(if message.is_empty() { "Cannot analyse this clip.".into() } else { message });
    }
    Ok(bytes)
}

/// Peak levels of one audio stream in `bins` buckets, scaled so the loudest is 1.
pub fn waveform(info: &Info, index: i64, ffmpeg: &Path, cancel: &AtomicBool, bins: usize) -> R<Vec<f32>> {
    let args: Vec<String> = [ffmpeg.display().to_string(), "-v".into(), "error".into(), "-nostdin".into(), "-i".into(), info.path.clone(),
        "-map".into(), format!("0:{index}"), "-vn".into(), "-ac".into(), "1".into(), "-ar".into(), "8000".into(), "-f".into(), "f32le".into(), "-".into()].into();
    let data = captured(&args, cancel, Duration::from_secs(120))?;
    let count = data.len() / 4;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut peaks = vec![0f32; bins];
    for (i, sample) in data.chunks_exact(4).enumerate() {
        let value = f32::from_le_bytes(sample.try_into().unwrap()).abs();
        let bin = (i * bins / count).min(bins - 1);
        peaks[bin] = peaks[bin].max(value);
    }
    let maximum = peaks.iter().cloned().fold(0.0f32, f32::max).max(0.001);
    Ok(peaks.into_iter().map(|p| p / maximum).collect())
}

/// A cached Full HD JPEG of the clip's first frame; HDR clips get the same SDR conversion as shared exports.
pub fn thumbnail(path: &Path, ffmpeg: &Path, cache: &Path, cancel: &AtomicBool) -> R<PathBuf> {
    let meta = path.metadata().map_err(|e| e.to_string())?;
    let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let absolute = std::path::absolute(path).unwrap_or(path.to_path_buf());
    let key = format!("{:x}", Sha256::digest(format!("fullhd-v2:{}:{}:{modified}", absolute.display(), meta.len())));
    std::fs::create_dir_all(cache).map_err(|e| e.to_string())?;
    let target = cache.join(format!("{key}.jpg"));
    if target.exists() {
        return Ok(target);
    }
    let ffprobe = ffmpeg.with_file_name(ffmpeg.file_name().unwrap_or_default().to_string_lossy().replace("ffmpeg", "ffprobe"));
    let transfer = crate::process::run(&[ffprobe.display().to_string(), "-v".into(), "error".into(), "-select_streams".into(), "v:0".into(),
        "-show_entries".into(), "stream=color_transfer".into(), "-of".into(), "csv=p=0".into(), path.display().to_string()], Duration::from_secs(10), Some(cancel))
        .map(|o| o.stdout.trim().to_string()).unwrap_or_default();
    let scale = "scale=w='min(1920,iw)':h='min(1080,ih)':force_original_aspect_ratio=decrease";
    let video = crate::media::is_hdr(&serde_json::json!({"color_transfer": transfer}));
    let filter = if video { format!("{},{scale}", crate::media::tonemap()) } else { scale.to_string() };
    let args: Vec<String> = [ffmpeg.display().to_string(), "-v".into(), "error".into(), "-nostdin".into(), "-i".into(), path.display().to_string(),
        "-frames:v".into(), "1".into(), "-vf".into(), filter, "-q:v".into(), "2".into(), "-an".into(), "-f".into(), "image2pipe".into(),
        "-vcodec".into(), "mjpeg".into(), "-".into()].into();
    let image = captured(&args, cancel, Duration::from_secs(10))?;
    if !image.is_empty() {
        // No partial thumbnails are visible to another browser instance.
        let temp = cache.join(format!("{key}.{}.tmp", std::process::id()));
        std::fs::write(&temp, image).map_err(|e| e.to_string())?;
        std::fs::rename(&temp, &target).map_err(|e| e.to_string())?;
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two one-second clips made with the user's FFmpeg on the CPU, joined by stream copy. Skips without FFmpeg.
    #[test]
    fn matching_clips_combine_by_copy_into_one_clip() {
        let Ok((ffmpeg, ffprobe)) = crate::media::tools_path(&crate::media::chosen_folder(&crate::config::data_dir())) else { return };
        let dir = std::env::temp_dir().join(format!("clipnest-join-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for name in ["Test_2026-12-20_10-00-00_1.mkv", "Test_2026-12-20_10-00-05_2.mkv"] {
            let path = dir.join(name);
            let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=320x180:r=30:d=1",
                "-f", "lavfi", "-i", "sine=d=1", "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"]
                .iter().map(|s| s.to_string()).chain([path.display().to_string()]).collect();
            assert_eq!(crate::process::run(&args, Duration::from_secs(60), None).unwrap().code, 0);
            paths.push(path);
        }
        let cancel = AtomicBool::new(false);
        let out = combine_clips(&[paths[1].clone(), paths[0].clone()], &ffmpeg, &ffprobe, "CPU H.264", 2000, &cancel, &mut |_| {}).unwrap();
        assert_eq!(out, dir.join("Test_2026-12-20_10-00-00_1_2.mkv"));
        let duration = probe(&out, &ffprobe, None).unwrap().duration;
        assert!((1.8..2.3).contains(&duration), "{duration}");
    }

    #[test]
    fn combined_clip_is_named_after_the_first_clip_and_the_later_numbers() {
        let dir = std::env::temp_dir().join(format!("clipnest-join-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("Helldivers 2_11-11-2026_00-50-41_423062.mkv");
        let paths = [first.clone(), dir.join("Helldivers 2_11-11-2026_00-52-10_816355.mkv"), dir.join("other clip.mp4")];
        let target = combined_name(&paths);
        assert_eq!(target, dir.join("Helldivers 2_11-11-2026_00-50-41_423062_816355_other clip.mkv"));
        std::fs::write(&target, b"x").unwrap();
        assert_eq!(combined_name(&paths), dir.join("Helldivers 2_11-11-2026_00-50-41_423062_816355_other clip_copy.mkv"), "never replaces a file");
        assert_eq!(combined_name(&[dir.join("a.mov"), dir.join("b.mov")]), dir.join("a_b.mkv"));
    }

    fn info(codec: &str, title: &str) -> Info {
        Info { video: json!({"codec_name": codec, "width": 1920}), audio: vec![json!({"codec_name": "aac", "tags": {"title": title}})], ..Info::default() }
    }

    #[test]
    fn only_identical_formats_join_without_reencoding() {
        assert!(copy_compatible(&[info("av1", "Mix"), info("av1", "Mix")]));
        assert!(!copy_compatible(&[info("av1", "Mix"), info("h264", "Mix")]));
        assert!(!copy_compatible(&[info("av1", "Mix"), info("av1", "Game")]));
        assert!(!copy_compatible(&[info("av1", "Mix")]));
    }

    #[test]
    fn clips_are_ordered_by_the_time_in_their_names() {
        let order = oldest_first(vec![PathBuf::from("Valorant_14-12-2026_14-28-42_1.mp4"), PathBuf::from("Valorant_2025-01-02_03-04-05.mkv"),
                                      PathBuf::from("Valorant_01-12-2026_10-00-00_2.mp4")]);
        assert_eq!(order[0], PathBuf::from("Valorant_2025-01-02_03-04-05.mkv"));
        assert_eq!(order[2], PathBuf::from("Valorant_14-12-2026_14-28-42_1.mp4"));
    }
}
