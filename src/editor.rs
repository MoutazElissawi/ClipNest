//! The editor's choices turned into an export, after editor.py: which tracks go out at what gain, the trim range,
//! and where the file goes. The window (src/bin/clipnest.rs) only collects the choices.
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::media::{Edit, Info, COPY, ENCODERS};

/// Export sizes offered in the editor (the sizes a Python preset may hold): label, and None for the clip's own size.
pub const RESOLUTIONS: [(&str, Option<(i64, i64)>); 6] = [("Original", None), ("1080p", Some((1920, 1080))), ("720p", Some((1280, 720))),
    ("Vertical 1080 × 1920", Some((1080, 1920))), ("1440p", Some((2560, 1440))), ("4K", Some((3840, 2160)))];
/// Frame rates offered: label, and 0 for the clip's own rate.
pub const FRAME_RATES: [(&str, i64); 4] = [("Original", 0), ("60 fps", 60), ("30 fps", 30), ("24 fps", 24)];
/// Crops offered: label, and the aspect to cut the largest centred box of.
pub const CROPS: [(&str, Option<(i64, i64)>); 4] = [("Off", None), ("16:9", Some((16, 9))), ("9:16", Some((9, 16))), ("1:1", Some((1, 1)))];

/// An export choice as editor.json stores it, shared with the Python editor.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub encoder: String,
    pub bitrate: i64,
    pub resolution: Option<(i64, i64)>,
    pub fps: i64,
}

/// The Python editor's built-in presets.
pub fn quick_presets() -> Vec<(&'static str, Choice)> {
    let cpu = |bitrate, resolution, fps| Choice { encoder: "CPU H.264".into(), bitrate, resolution: Some(resolution), fps };
    vec![("Quick: 1080p60", cpu(16000, (1920, 1080), 60)), ("Quick: Smaller 720p30", cpu(5000, (1280, 720), 30)),
         ("Quick: Vertical fit 1080p60", cpu(12000, (1080, 1920), 60)),
         // The bitrate is the highest used; size_limit lowers it to fit the selection.
         ("Quick: Discord 20 MB", cpu(8000, (1280, 720), 30)), ("Quick: Discord 100 MB", cpu(16000, (1920, 1080), 60))]
}

/// MB a file exported with this preset stays under; 0 for no limit.
pub fn size_limit(preset: &str) -> i64 {
    match preset {
        "Quick: Discord 20 MB" => 20,
        "Quick: Discord 100 MB" => 100,
        _ => 0,
    }
}

/// editor.valid_choice: a known encoder, 1000-200000 kbps, a listed size, 0/24/30/60 fps.
pub fn valid_choice(value: &Value) -> Option<Choice> {
    let encoder = value["encoder"].as_str().filter(|e| *e == COPY || ENCODERS.iter().any(|(label, _)| label == e))?;
    let bitrate = value["bitrate"].as_i64().filter(|b| value["bitrate"].is_i64() && (1000..=200_000).contains(b))?;
    let resolution = match &value["resolution"] {
        Value::Null => None,
        size => {
            let pair = size.as_array().filter(|a| a.len() == 2).and_then(|a| Some((a[0].as_i64()?, a[1].as_i64()?)))?;
            Some(pair).filter(|p| RESOLUTIONS.iter().any(|(_, r)| *r == Some(*p)))?;
            Some(pair)
        }
    };
    let fps = value.get("fps").map_or(Some(0), |f| f.as_i64()).filter(|f| [0, 24, 30, 60].contains(f))?;
    Some(Choice { encoder: encoder.into(), bitrate, resolution, fps })
}

pub fn choice_value(choice: &Choice) -> Value {
    json!({"encoder": choice.encoder, "bitrate": choice.bitrate, "resolution": choice.resolution.map(|(w, h)| json!([w, h])), "fps": choice.fps})
}

/// DATA/editor.json, shared with the Python editor; unknown keys are kept.
pub fn read_prefs(data: &Path) -> Map<String, Value> {
    std::fs::read_to_string(data.join("editor.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

pub fn write_prefs(data: &Path, prefs: &Map<String, Value>) -> std::io::Result<()> {
    crate::config::atomic_json(&data.join("editor.json"), &Value::Object(prefs.clone()))
}

/// The saved presets, by name; invalid entries are skipped as the Python editor does.
pub fn saved_presets(prefs: &Map<String, Value>) -> Vec<(String, Choice)> {
    let mut presets: Vec<(String, Choice)> = prefs.get("export_presets").and_then(|p| p.as_object()).into_iter().flatten()
        .filter(|(name, _)| !name.trim().is_empty()).filter_map(|(name, value)| Some((name.clone(), valid_choice(value)?))).collect();
    presets.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    presets
}

/// The largest centred box of this aspect inside the frame, in even pixels: (x, y, width, height).
pub fn centred_crop((aw, ah): (i64, i64), (width, height): (i64, i64)) -> (i64, i64, i64, i64) {
    let (w, h) = if width * ah > height * aw { (height * aw / ah, height) } else { (width, width * ah / aw) };
    let (w, h) = (w / 2 * 2, h / 2 * 2);
    ((width - w) / 2 / 2 * 2, (height - h) / 2 / 2 * 2, w, h)
}

/// The clip's frame rate from ffprobe, else 30.
pub fn frame_rate(video: &Value) -> f64 {
    crate::media::source_rate(video).and_then(|rate| {
        let (num, den) = rate.split_once('/')?;
        Some(num.parse::<f64>().ok()? / den.parse::<f64>().ok()?)
    }).filter(|f| *f > 0.0).unwrap_or(30.0)
}

/// One frame back or forward from the frame at `time`, counted as Avidemux does from the frame on screen;
/// never before the first frame or past the end.
pub fn frame_step(time: f64, fps: f64, direction: i64, duration: f64) -> f64 {
    let frame = (time * fps).round() as i64 + direction;
    (frame.max(0) as f64 / fps).min(duration)
}

/// Rows to untick when combining into one track, as editor.remix_changed: the Mix already holds the other
/// tracks, and with Game or app tracks, Desktop holds those too.
pub fn remix_unticks(tracks: &[Track]) -> Vec<usize> {
    if tracks.len() < 2 {
        return Vec::new();
    }
    let doubled = crate::media::doubled_tracks(tracks.iter().map(|t| t.title.as_str()));
    tracks.iter().enumerate().filter(|(_, t)| doubled.contains(&t.title.trim().to_lowercase())).map(|(i, _)| i).collect()
}

/// editor.json's recent clips: newest first, no repeats, ten at most.
pub fn push_recent(prefs: &mut Map<String, Value>, path: &Path) {
    let path = path.display().to_string();
    let mut recent: Vec<Value> = vec![path.clone().into()];
    recent.extend(prefs.get("recent").and_then(|r| r.as_array()).into_iter().flatten()
        .filter(|p| p.as_str().is_some_and(|p| p != path)).take(9).cloned());
    prefs.insert("recent".into(), Value::Array(recent));
}

pub fn recent(prefs: &Map<String, Value>) -> Vec<String> {
    prefs.get("recent").and_then(|r| r.as_array()).into_iter().flatten().filter_map(|p| p.as_str().map(String::from)).take(10).collect()
}

/// A box dragged over the picture, as fractions of the frame, in even source pixels; None when it is too small to mean a crop.
pub fn dragged_crop((x, y, w, h): (f64, f64, f64, f64), (width, height): (i64, i64)) -> Option<(i64, i64, i64, i64)> {
    let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    let (w, h) = (w.clamp(0.0, 1.0 - x), h.clamp(0.0, 1.0 - y));
    if w < 0.02 || h < 0.02 {
        return None;
    }
    let even = |v: f64, size: i64| ((v * size as f64).round() as i64 / 2 * 2).min(size);
    let (cw, ch) = (even(w, width).max(2), even(h, height).max(2));
    Some((even(x, width).min(width - cw), even(y, height).min(height - ch), cw, ch))
}

/// Adds a muted range (either order), merged with any it touches, kept sorted.
pub fn add_mute(ranges: &mut Vec<(f64, f64)>, a: f64, b: f64) {
    let (mut start, mut end) = (a.min(b), a.max(b));
    if end - start < 0.01 {
        return;
    }
    ranges.retain(|&(s, e)| {
        let touches = s <= end && e >= start;
        if touches {
            start = start.min(s);
            end = end.max(e);
        }
        !touches
    });
    ranges.push((start, end));
    ranges.sort_by(|x, y| x.0.total_cmp(&y.0));
}
pub const FORMATS: [&str; 2] = ["mp4", "mkv"];

/// One audio stream as the editor lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub index: i64,
    pub title: String,
    pub include: bool,
    /// 1.0 is unchanged.
    pub gain: f64,
}

/// The clip's audio streams, titled as the recorder named them, else "Audio N"; all included at full gain.
pub fn tracks(info: &Info) -> Vec<Track> {
    info.audio.iter().enumerate().map(|(n, stream)| Track {
        index: stream["index"].as_i64().unwrap_or(n as i64 + 1),
        title: stream["tags"]["title"].as_str().filter(|t| !t.trim().is_empty()).map(String::from).unwrap_or_else(|| format!("Audio {}", n + 1)),
        include: true,
        gain: 1.0,
    }).collect()
}

/// The export for these choices. Copy keeps the clip's own size and rate, as editor.current_edit does, so leftover
/// size or rate choices never block a copy.
pub fn edit(start: f64, end: f64, encoder: &str, bitrate: i64, tracks: &[Track], resolution: Option<(i64, i64)>, fps: i64) -> Edit {
    let mut edit = Edit::new(start, end);
    edit.encoder = encoder.to_string();
    edit.bitrate = bitrate;
    edit.audio = tracks.iter().filter(|t| t.include).map(|t| (t.index, t.title.clone(), t.gain)).collect();
    if encoder != COPY {
        edit.resolution = resolution;
        edit.fps = fps;
    }
    edit
}

/// `<folder>/<clip>_edited.<ext>`, or `_edited_2`, `_edited_3`... so an export never replaces a file.
pub fn export_target(folder: &Path, source: &Path, extension: &str) -> PathBuf {
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "clip".into());
    let mut target = folder.join(format!("{stem}_edited.{extension}"));
    let mut n = 2;
    while target.exists() {
        target = folder.join(format!("{stem}_edited_{n}.{extension}"));
        n += 1;
    }
    target
}

/// 83.25 -> "1:23.25", for the trim and playhead labels.
pub fn timecode(seconds: f64) -> String {
    let seconds = seconds.max(0.0);
    let whole = seconds.floor() as i64;
    format!("{}:{:02}.{:02}", whole / 60, whole % 60, ((seconds - whole as f64) * 100.0).floor() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_follow_the_python_rules() {
        let good = json!({"encoder": "NVIDIA AV1", "bitrate": 15000, "resolution": [2560, 1440], "fps": 60});
        assert_eq!(valid_choice(&good), Some(Choice { encoder: "NVIDIA AV1".into(), bitrate: 15000, resolution: Some((2560, 1440)), fps: 60 }));
        assert_eq!(valid_choice(&choice_value(&valid_choice(&good).unwrap())), valid_choice(&good), "round trip");
        assert!(valid_choice(&json!({"encoder": COPY, "bitrate": 20000, "resolution": null})).is_some(), "fps may be absent");
        for bad in [json!({"encoder": "Magic", "bitrate": 15000, "resolution": null}), json!({"encoder": "CPU H.264", "bitrate": 500, "resolution": null}),
                    json!({"encoder": "CPU H.264", "bitrate": 15000.5, "resolution": null}), json!({"encoder": "CPU H.264", "bitrate": 15000, "resolution": [100, 100]}),
                    json!({"encoder": "CPU H.264", "bitrate": 15000, "resolution": null, "fps": 50})] {
            assert_eq!(valid_choice(&bad), None, "{bad}");
        }
        assert!(quick_presets().iter().all(|(_, c)| valid_choice(&choice_value(c)).as_ref() == Some(c)));
    }

    #[test]
    fn saved_presets_skip_invalid_entries_and_sort_by_name() {
        let prefs = json!({"ffmpeg_folder": "C:/ff", "export_presets": {
            "zeta": {"encoder": "CPU H.264", "bitrate": 8000, "resolution": null, "fps": 30},
            "Alpha": {"encoder": "CPU H.264", "bitrate": 9000, "resolution": [1280, 720]},
            "broken": {"encoder": "CPU H.264", "bitrate": 1}}});
        let names: Vec<String> = saved_presets(prefs.as_object().unwrap()).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["Alpha", "zeta"]);
    }

    #[test]
    fn prefs_keep_unknown_keys() {
        let dir = std::env::temp_dir().join(format!("clipnest-editor-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("editor.json"), r#"{"ffmpeg_folder": "C:/ff", "recent": [1]}"#).unwrap();
        let mut prefs = read_prefs(&dir);
        prefs.insert("export_folder".into(), "D:/Exports".into());
        write_prefs(&dir, &prefs).unwrap();
        let back = read_prefs(&dir);
        assert_eq!((back["ffmpeg_folder"].as_str(), back["export_folder"].as_str(), back["recent"][0].as_i64()), (Some("C:/ff"), Some("D:/Exports"), Some(1)));
    }

    #[test]
    fn crops_are_centred_even_and_as_large_as_fit() {
        assert_eq!(centred_crop((16, 9), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(centred_crop((9, 16), (1920, 1080)), (656, 0, 606, 1080));
        assert_eq!(centred_crop((1, 1), (1920, 1080)), (420, 0, 1080, 1080));
        assert_eq!(centred_crop((16, 9), (1080, 1920)), (0, 656, 1080, 606));
    }

    #[test]
    fn frames_step_from_the_frame_on_screen() {
        let video = json!({"avg_frame_rate": "60/1"});
        assert_eq!(frame_rate(&video), 60.0);
        assert_eq!(frame_rate(&json!({})), 30.0);
        assert_eq!(frame_step(1.0, 60.0, 1, 10.0), 61.0 / 60.0);
        assert_eq!(frame_step(1.004, 60.0, -1, 10.0), 59.0 / 60.0, "counted from the nearest frame");
        assert_eq!(frame_step(0.0, 60.0, -1, 10.0), 0.0, "the first frame is the end of the road");
        assert_eq!(frame_step(10.0, 60.0, 1, 10.0), 10.0);
    }

    #[test]
    fn combining_unticks_tracks_the_mix_already_holds() {
        let track = |title: &str| Track { index: 1, title: title.into(), include: true, gain: 1.0 };
        let tracks = [track("Mix"), track("Desktop"), track("Microphone"), track("Discord")];
        let mut expected: Vec<usize> = crate::media::doubled_tracks(["Mix", "Desktop", "Microphone", "Discord"]).iter()
            .map(|d| tracks.iter().position(|t| t.title.to_lowercase() == *d).unwrap()).collect();
        let mut unticked = remix_unticks(&tracks);
        unticked.sort();
        expected.sort();
        assert_eq!(unticked, expected);
        assert!(!unticked.is_empty(), "the Mix holds the other tracks");
        assert!(remix_unticks(&tracks[..1]).is_empty());
    }

    #[test]
    fn recent_clips_are_newest_first_without_repeats() {
        let mut prefs = Map::new();
        for n in 0..12 {
            push_recent(&mut prefs, Path::new(&format!("C:/c{n}.mkv")));
        }
        push_recent(&mut prefs, Path::new("C:/c5.mkv"));
        let list = recent(&prefs);
        assert_eq!(list.len(), 10);
        assert_eq!(list[0], "C:/c5.mkv");
        assert_eq!(list[1], "C:/c11.mkv");
        assert_eq!(list.iter().filter(|p| *p == "C:/c5.mkv").count(), 1);
    }

    #[test]
    fn a_dragged_box_becomes_an_even_crop_inside_the_frame() {
        assert_eq!(dragged_crop((0.25, 0.0, 0.5, 1.0), (1920, 1080)), Some((480, 0, 960, 1080)));
        assert_eq!(dragged_crop((0.9, 0.9, 0.5, 0.5), (1920, 1080)), Some((1728, 972, 192, 108)), "clipped to the frame");
        assert_eq!(dragged_crop((0.5, 0.5, 0.001, 0.4), (1920, 1080)), None, "a click is not a crop");
    }

    #[test]
    fn muted_ranges_merge_when_they_touch() {
        let mut ranges = Vec::new();
        add_mute(&mut ranges, 5.0, 3.0);
        add_mute(&mut ranges, 10.0, 12.0);
        assert_eq!(ranges, [(3.0, 5.0), (10.0, 12.0)]);
        add_mute(&mut ranges, 4.0, 11.0);
        assert_eq!(ranges, [(3.0, 12.0)]);
        add_mute(&mut ranges, 20.0, 20.001);
        assert_eq!(ranges, [(3.0, 12.0)], "a click is not a range");
    }

    #[test]
    fn tracks_take_the_recorders_titles_and_number_the_rest() {
        let info = Info { audio: vec![json!({"index": 1, "tags": {"title": "Game"}}), json!({"index": 2, "tags": {}}), json!({"index": 3})], ..Info::default() };
        let titles: Vec<(i64, String)> = tracks(&info).into_iter().map(|t| (t.index, t.title)).collect();
        assert_eq!(titles, [(1, "Game".to_string()), (2, "Audio 2".to_string()), (3, "Audio 3".to_string())]);
    }

    #[test]
    fn edit_keeps_only_included_tracks_and_copy_ignores_size_and_rate() {
        let tracks = [Track { index: 1, title: "Game".into(), include: true, gain: 0.5 },
                      Track { index: 2, title: "Mic".into(), include: false, gain: 1.0 }];
        let encoded = edit(2.0, 9.5, "CPU H.264", 8000, &tracks, Some((1280, 720)), 30);
        assert_eq!((encoded.start, encoded.end, encoded.bitrate), (2.0, 9.5, 8000));
        assert_eq!(encoded.audio, vec![(1, "Game".to_string(), 0.5)]);
        assert_eq!((encoded.resolution, encoded.fps), (Some((1280, 720)), 30));
        let copied = edit(0.0, 5.0, COPY, 8000, &tracks, Some((1280, 720)), 30);
        assert_eq!((copied.resolution, copied.fps), (None, 0));
    }

    #[test]
    fn export_target_never_replaces_a_file() {
        let dir = std::env::temp_dir().join(format!("clipnest-editor-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = Path::new(r"D:\Clips\Fortnite\Fortnite_2026-12-08_21-14-03.mkv");
        let first = export_target(&dir, source, "mp4");
        assert_eq!(first, dir.join("Fortnite_2026-12-08_21-14-03_edited.mp4"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(export_target(&dir, source, "mp4"), dir.join("Fortnite_2026-12-08_21-14-03_edited_2.mp4"));
    }

    #[test]
    fn timecodes_show_minutes_seconds_and_hundredths() {
        assert_eq!(timecode(0.0), "0:00.00");
        assert_eq!(timecode(83.257), "1:23.25");
        assert_eq!(timecode(-1.0), "0:00.00");
    }

    /// A crop, colour change and a muted part in one real export: FFmpeg accepts the filters and the size follows the crop.
    #[test]
    fn crop_colour_and_mutes_export_together() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;
        let Ok((ffmpeg, ffprobe)) = crate::media::tools_path(&crate::media::chosen_folder(&crate::config::data_dir())) else { return };
        let dir = std::env::temp_dir().join(format!("clipnest-editor-filters-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("clip.mkv");
        let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=640x360:r=30:d=2",
            "-f", "lavfi", "-i", "sine=d=2", "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"]
            .iter().map(|s| s.to_string()).chain([source.display().to_string()]).collect();
        assert_eq!(crate::process::run(&args, Duration::from_secs(60), None).unwrap().code, 0);
        let info = crate::media::probe(&source, &ffprobe, None).unwrap();
        let list = tracks(&info);
        let mut chosen = edit(0.0, 2.0, "CPU H.264", 2000, &list, None, 0);
        chosen.crop = Some(centred_crop((1, 1), (640, 360)));
        (chosen.brightness, chosen.contrast, chosen.saturation) = (0.1, 1.2, 0.5);
        let mut muted = Vec::new();
        add_mute(&mut muted, 0.5, 1.0);
        chosen.mutes.insert(list[0].index, muted);
        let out = crate::media::export_clip(&info, &chosen, &ffmpeg, &dir.join("out.mp4"), &AtomicBool::new(false), &mut |_| {}, false, None).unwrap();
        let video = crate::media::probe(&out, &ffprobe, None).unwrap().video;
        assert_eq!((video["width"].as_i64(), video["height"].as_i64()), (Some(360), Some(360)));
    }

    /// A 3 s clip made with the user's FFmpeg on the CPU, cut to 1-2 s with its one track at half volume.
    /// Skips when FFmpeg is not set up.
    #[test]
    fn a_trimmed_export_has_the_chosen_length() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;
        let Ok((ffmpeg, ffprobe)) = crate::media::tools_path(&crate::media::chosen_folder(&crate::config::data_dir())) else { return };
        let dir = std::env::temp_dir().join(format!("clipnest-editor-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("Test_2026-12-20_10-00-00_1.mkv");
        let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=320x180:r=30:d=3",
            "-f", "lavfi", "-i", "sine=d=3", "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"]
            .iter().map(|s| s.to_string()).chain([source.display().to_string()]).collect();
        assert_eq!(crate::process::run(&args, Duration::from_secs(60), None).unwrap().code, 0);
        let info = crate::media::probe(&source, &ffprobe, None).unwrap();
        let mut list = tracks(&info);
        list[0].gain = 0.5;
        let target = export_target(&dir.join("Exports"), &source, "mp4");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let out = crate::media::export_clip(&info, &edit(1.0, 2.0, "CPU H.264", 2000, &list, None, 0), &ffmpeg, &target,
                                            &AtomicBool::new(false), &mut |_| {}, false, None).unwrap();
        let length = crate::media::probe(&out, &ffprobe, None).unwrap().duration;
        assert!((0.9..1.2).contains(&length), "{length}");
    }
}
