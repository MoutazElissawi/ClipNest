//! Backend regressions from the Python ClipNest suite.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use clipnest::{catalog, config, join, library, media, process, replay};
use serde_json::{json, Value};

#[test]
#[cfg(target_pointer_width = "64")]
fn native_struct_layout_matches_the_pinned_obs_headers() {
    use clipnest::obs::{AudioInfo, CallData, Vec2, VideoInfo};
    use std::mem::{offset_of, size_of};

    assert_eq!(size_of::<VideoInfo>(), 56);
    assert_eq!(size_of::<AudioInfo>(), 8);
    assert_eq!(size_of::<CallData>(), 32);
    assert_eq!(size_of::<Vec2>(), 8);
    assert_eq!(offset_of!(VideoInfo, gpu_conversion), 40);
    assert_eq!(offset_of!(VideoInfo, colorspace), 44);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let timestamp = UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("clipnest-parity-{}-{timestamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let file = self.0.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        file
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn disposable_sessions_keep_runtime_and_default_clips_inside_the_data_root() {
    const DATA: &str = "CLIPNEST_TEST_EXPECT_ISOLATED_DATA";
    if let Some(data) = std::env::var_os(DATA) {
        let data = PathBuf::from(data);
        assert_eq!(config::data_dir(), data);
        assert_eq!(config::engine_dir(), data.join("engine"));
        assert_eq!(config::defaults()["output"].as_str(), data.join("clips").to_str());
        return;
    }

    // A fresh process keeps this test's environment separate from the parallel tests.
    let root = Scratch::new();
    let data = root.0.join("disposable");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "disposable_sessions_keep_runtime_and_default_clips_inside_the_data_root", "--nocapture"])
        .env(DATA, &data)
        .env("CLIPNEST_DATA", &data)
        .env("LOCALAPPDATA", root.0.join("installed"))
        .output().unwrap();
    assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
}

#[test]
fn archives_only_nonempty_staged_clips() {
    let root = Scratch::new();
    let unrelated = root.write("other/clip.mkv", b"unrelated");
    let empty = root.write("_Unsorted/empty.mkv", b"");
    let staged = root.write("_Unsorted/Replay.mkv", b"original bytes");
    for refused in [&unrelated, &empty] {
        assert!(matches!(
            catalog::archive_file(refused, &root.0, "Helldivers 2"),
            Err(catalog::ArchiveError::Refused(_))
        ));
    }

    let saved = catalog::archive_file(&staged, &root.0, "Helldivers 2").unwrap();
    let name = saved.file_name().unwrap().to_str().unwrap();
    let (game, timestamp, sequence) = catalog::parse_clip_name(name).unwrap();
    assert_eq!(game, "Helldivers 2");
    assert!(name.starts_with(&format!("Helldivers 2_{}_", timestamp.format("%d-%m-%Y_%H-%M-%S"))));
    assert!(!sequence.is_empty());
    assert!(!staged.exists());
    assert_eq!(fs::read(saved).unwrap(), b"original bytes");
    assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    assert!(empty.is_file());
}

#[test]
fn storage_counts_finished_clips_and_reports_recovery_cache_separately() {
    let root = Scratch::new();
    root.write("Desktop/clip.mkv", &[0; 100]);
    root.write("Game/export.mp4", &[0; 60]);
    root.write("_Unsorted/new.mkv", &[0; 1000]);
    root.write("_Unsorted/_ReplayCache/session/segment.mkv", &[0; 1000]);
    root.write(".clipnest-export-x/partial.mp4", &[0; 1000]);
    root.write("Game/readme.txt", &[0; 200]);
    let cancelled = AtomicBool::new(false);
    let usage = library::storage_usage(&root.0, &cancelled).unwrap();
    assert_eq!((usage.count, usage.bytes, usage.cache), (2, 160, 1000));

    cancelled.store(true, Ordering::SeqCst);
    assert!(library::storage_usage(&root.0, &cancelled).is_none());
}

#[test]
fn clip_limit_is_advisory_and_independent_of_low_disk_space() {
    let storage = library::Storage {
        bytes: 2_000_000_000, count: 8, free: Some(9_000_000_000),
        capacity: Some(100_000_000_000), errors: vec![], cache: 8_000_000_000,
    };
    let at_limit = storage.warning(2.0);
    assert!(at_limit.contains("Low disk space"));
    assert!(at_limit.contains("Library limit reached"));
    assert!(at_limit.contains("recording remains enabled"));
    assert!(!storage.warning(3.0).contains("Library limit reached"));
    assert!(!storage.warning(0.0).contains("Library limit reached"));
}

#[test]
fn selected_ffmpeg_folder_must_contain_both_tools() {
    let root = Scratch::new();
    assert!(media::tools_in(&root.0).is_none());
    let ffmpeg = root.write("ffmpeg.exe", b"fixture");
    assert!(media::tools_in(&root.0).is_none());
    let ffprobe = root.write("ffprobe.exe", b"fixture");
    assert_eq!(media::tools_in(&root.0), Some((ffmpeg, ffprobe)));
}

#[test]
fn classic_is_the_default_but_existing_continuous_settings_survive() {
    let root = Scratch::new();
    let mut settings = config::defaults();
    assert_eq!(settings["capture_target"], "games");
    assert_eq!(settings["replay_mode"], "classic");
    assert_eq!(settings["guess_fullscreen_games"], false);

    settings["replay_mode"] = "continuous".into();
    config::atomic_json(&root.0.join("settings.json"), &Value::Object(settings)).unwrap();
    let reloaded = config::load_settings(&root.0);
    assert_eq!(reloaded["replay_mode"], "continuous");

    config::atomic_json(&root.0.join("settings.json"), &json!({"replay_seconds": 120})).unwrap();
    let legacy = config::load_settings(&root.0);
    assert_eq!(legacy["replay_mode"], "continuous");
    assert_eq!(legacy["replay_seconds"], 120);
}

#[test]
fn audio_estimate_accounts_for_silent_tracks_remixing_and_stream_copy() {
    let root = Scratch::new();
    let source = root.write("clip.mkv", &[0; 2000]);
    let mut info = media::Info {
        path: source.display().to_string(),
        duration: 20.0,
        ..media::Info::default()
    };
    let mut edit = media::Edit::new(5.0, 15.0);
    edit.bitrate = 8000;
    edit.audio = vec![(1, "Desktop".into(), 1.0), (2, "Mic".into(), 1.0)];
    assert_eq!(media::estimated_size(&edit, Some(&info)), 10.0 * 8384.0 * 125.0);
    info.audio_kbps.insert(2, 4.0);
    assert_eq!(media::estimated_size(&edit, Some(&info)), 10.0 * 8196.0 * 125.0);
    edit.remix = true;
    assert_eq!(media::estimated_size(&edit, Some(&info)), 10.0 * 8192.0 * 125.0);
    edit.encoder = media::COPY.into();
    assert_eq!(media::estimated_size(&edit, Some(&info)), 1000.0);
}

#[test]
fn audio_only_exports_require_a_track() {
    let info = media::Info {
        path: "source.mkv".into(),
        duration: 1.0,
        video: json!({"index": 0}),
        ..media::Info::default()
    };
    for suffix in ["mp3", "m4a", "wav", "flac"] {
        let target = PathBuf::from(format!("out.{suffix}"));
        let error = media::export_args(&info, &media::Edit::new(0.0, 1.0), Path::new("ffmpeg"), &target).unwrap_err();
        assert!(error.contains("Select an audio"), "{error}");
    }
}

fn tool(program: &Path, arguments: &[&str], path: &Path) -> String {
    let args = std::iter::once(program.display().to_string())
        .chain(arguments.iter().map(|argument| (*argument).to_owned()))
        .chain(std::iter::once(path.display().to_string()))
        .collect::<Vec<_>>();
    let output = process::run(&args, Duration::from_secs(25), None).unwrap();
    assert_eq!(output.code, 0, "{}", output.stderr);
    output.stdout
}

fn render(ffmpeg: &Path, path: &Path, video: &str) {
    tool(ffmpeg, &[
        "-v", "error", "-f", "lavfi", "-i", video,
        "-f", "lavfi", "-i", "sine=frequency=440:duration=1",
        "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-threads:v", "1",
        "-c:a", "aac", "-metadata:s:a:0", "title=Desktop", "-shortest",
    ], path);
}

#[test]
#[ignore = "requires FFmpeg and FFprobe on PATH"]
fn exports_video_and_audio_formats_and_preserves_the_source() {
    let root = Scratch::new();
    let (ffmpeg, ffprobe) = media::tools_path("").unwrap();
    let source = root.0.join("source 1.mkv");
    render(&ffmpeg, &source, "color=size=64x64:rate=30:duration=1");
    let original = fs::read(&source).unwrap();
    let info = media::probe(&source, &ffprobe, None).unwrap();
    let mut edit = media::Edit::new(0.0, 0.8);
    edit.audio = vec![(info.audio[0]["index"].as_i64().unwrap(), "Mix".into(), 0.5)];
    let cancel = AtomicBool::new(false);

    for (extension, codec, count) in [
        ("mkv", "h264", 2), ("mp4", "h264", 2), ("mp3", "mp3", 1),
        ("m4a", "aac", 1), ("wav", "pcm_s16le", 1), ("flac", "flac", 1),
    ] {
        let output = root.0.join(format!("export.{extension}"));
        let mut last = 0;
        media::export_clip(&info, &edit, &ffmpeg, &output, &cancel, &mut |progress| last = progress, false, None).unwrap();
        assert_eq!(last, 100);
        let raw = tool(&ffprobe, &["-v", "error", "-show_streams", "-of", "json"], &output);
        let result: Value = serde_json::from_str(&raw).unwrap();
        let streams = result["streams"].as_array().unwrap();
        assert_eq!(streams.len(), count, "{extension}");
        assert_eq!(streams[0]["codec_name"], codec, "{extension}");
    }
    assert_eq!(fs::read(source).unwrap(), original);
}

#[test]
#[ignore = "requires FFmpeg and FFprobe on PATH"]
fn exported_mute_affects_only_the_selected_track_and_time_range() {
    let root = Scratch::new();
    let (ffmpeg, ffprobe) = media::tools_path("").unwrap();
    let source = root.0.join("two tracks.mkv");
    tool(&ffmpeg, &[
        "-v", "error", "-f", "lavfi", "-i", "color=s=64x64:r=30:d=1",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=1",
        "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:v", "libx264", "-threads:v", "1",
        "-c:a", "pcm_s16le", "-shortest",
    ], &source);
    let info = media::probe(&source, &ffprobe, None).unwrap();
    let desktop = info.audio[0]["index"].as_i64().unwrap();
    let mic = info.audio[1]["index"].as_i64().unwrap();
    let mut edit = media::Edit::new(0.0, 0.9);
    edit.audio = vec![(desktop, "Desktop".into(), 1.0), (mic, "Microphone".into(), 1.0)];
    edit.mutes.insert(mic, vec![(0.25, 0.55)]);
    let output = root.0.join("muted.mkv");
    let cancel = AtomicBool::new(false);
    media::export_clip(&info, &edit, &ffmpeg, &output, &cancel, &mut |_| {}, false, None).unwrap();

    let peak = |track: &str, start: &str| {
        let args: Vec<_> = [
            &ffmpeg.display().to_string(), "-hide_banner", "-ss", start, "-i",
            &output.display().to_string(), "-map", track, "-t", "0.10",
            "-af", "volumedetect", "-f", "null", "-",
        ].into_iter().map(str::to_owned).collect();
        let result = process::run(&args, Duration::from_secs(10), None).unwrap();
        assert_eq!(result.code, 0, "{}", result.stderr);
        result.stderr.lines()
            .find_map(|line| line.split_once("max_volume: "))
            .and_then(|(_, peak)| peak.split_whitespace().next())
            .unwrap().parse::<f64>().unwrap()
    };
    assert!(peak("0:a:1", "0.35") < -50.0);
    assert!(peak("0:a:0", "0.35") > -30.0);
    assert!(peak("0:a:1", "0.65") > -30.0);
}

#[test]
#[ignore = "requires FFmpeg and FFprobe on PATH"]
fn combining_preserves_tracks_and_cancellation_leaves_no_partial_output() {
    let root = Scratch::new();
    let (ffmpeg, ffprobe) = media::tools_path("").unwrap();
    let first = root.0.join("part 1.mkv");
    let same = root.0.join("part 2.mkv");
    let different = root.0.join("part 3.mkv");
    render(&ffmpeg, &first, "color=c=red:s=64x64:r=30:d=1");
    render(&ffmpeg, &same, "color=c=blue:s=64x64:r=30:d=1");
    render(&ffmpeg, &different, "color=c=red:s=96x64:r=30:d=1");
    let original = [fs::read(&first).unwrap(), fs::read(&same).unwrap(), fs::read(&different).unwrap()];
    let cancel = AtomicBool::new(false);
    let mut options = join::CombineOptions {
        reencode: false, encoder: "CPU H.264".into(), bitrate: 1000, confirm_audio_order: false,
    };
    let copy = root.0.join("copy.mkv");
    join::combine(&[first.clone(), same.clone()], &ffmpeg, &ffprobe, &copy, &options, &cancel, &mut |_| {}).unwrap();
    let info = media::probe(&copy, &ffprobe, None).unwrap();
    assert_eq!(info.audio.len(), 1);
    assert_eq!(info.audio[0]["tags"]["title"], "Desktop");
    assert!((info.duration - 2.0).abs() < 0.2);

    let paths = [first, same, different];
    let output = root.0.join("reencoded.mkv");
    let error = join::combine(&paths, &ffmpeg, &ffprobe, &output, &options, &cancel, &mut |_| {}).unwrap_err();
    assert!(error.contains("need re-encoding"), "{error}");
    assert!(!output.exists());

    options.reencode = true;
    let error = join::combine(&paths, &ffmpeg, &ffprobe, &output, &options, &cancel, &mut |_| {
        cancel.store(true, Ordering::SeqCst);
    }).unwrap_err();
    assert!(error.to_lowercase().contains("cancel"), "{error}");
    assert!(!output.exists());
    assert!(!fs::read_dir(&root.0).unwrap().filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with(".clipnest-join-")));

    cancel.store(false, Ordering::SeqCst);
    let mut last = 0;
    join::combine(&paths, &ffmpeg, &ffprobe, &output, &options, &cancel, &mut |progress| last = progress).unwrap();
    let info = media::probe(&output, &ffprobe, None).unwrap();
    assert_eq!(last, 100);
    assert_eq!(info.video["width"], 64);
    assert_eq!(info.video["avg_frame_rate"], "60/1");
    assert_eq!(info.audio[0]["channels"], 2);
    assert!((info.duration - 3.0).abs() < 0.25);
    for (path, bytes) in paths.iter().zip(original) {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
#[ignore = "requires FFmpeg and FFprobe on PATH"]
fn replay_rolls_over_without_a_gap_and_a_later_save_uses_only_new_footage() {
    let root = Scratch::new();
    let (ffmpeg, ffprobe) = media::tools_path("").unwrap();
    let template = root.0.join("template.mkv");
    tool(&ffmpeg, &[
        "-v", "error", "-f", "lavfi", "-i", "color=s=64x64:r=30:d=2",
        "-f", "lavfi", "-i", "sine=frequency=440:duration=2",
        "-c:v", "libx264", "-g", "60", "-bf", "0", "-threads:v", "1",
        "-c:a", "pcm_s16le", "-shortest",
    ], &template);
    let staging = root.0.join("_Unsorted");
    let cache = staging.join("_ReplayCache/session");
    fs::create_dir_all(&cache).unwrap();
    let mut worker = replay::ContinuousReplay::new(ffmpeg, ffprobe.clone(), &staging, 6.0, Box::new(|| {}), replay::RECOVERY_BUDGET);
    let add = |sequence, request| {
        let segment = cache.join(format!("segment-{sequence}.mkv"));
        fs::copy(&template, &segment).unwrap();
        worker.add(segment.to_str().unwrap(), None, request);
    };
    for sequence in 0..4 {
        add(sequence, None);
    }
    add(4, Some(json!({"request": "a"})));
    let first = worker.results.recv_timeout(Duration::from_secs(15));
    add(5, Some(json!({"request": "b"})));
    let second = worker.results.recv_timeout(Duration::from_secs(15));
    let damaged = cache.join("damaged.mkv");
    fs::write(&damaged, b"not a Matroska segment").unwrap();
    worker.add(damaged.to_str().unwrap(), None, None);
    let rejected = worker.results.recv_timeout(Duration::from_secs(15));
    add(6, Some(json!({"request": "c"})));
    let recovered = worker.results.recv_timeout(Duration::from_secs(15));
    worker.close().unwrap();

    assert!(matches!(rejected.unwrap(), replay::ReplayResult::Error { .. }));
    assert!(damaged.is_file());
    for (result, request, expected, expected_gap) in [
        (first.unwrap(), "a", 6.0, false), (second.unwrap(), "b", 2.0, false),
        (recovered.unwrap(), "c", 2.0, true),
    ] {
        match result {
            replay::ReplayResult::Saved { path, context, gap } => {
                assert_eq!(context["request"], request);
                assert_eq!(gap, expected_gap);
                assert!((media::probe(&path, &ffprobe, None).unwrap().duration - expected).abs() < 0.6);
            }
            replay::ReplayResult::Error { message, .. } | replay::ReplayResult::Aborted { message, .. } => {
                panic!("Continuous replay failed: {message}");
            }
        }
    }
}
