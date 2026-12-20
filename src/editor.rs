//! The editor's choices turned into an export, after editor.py: which tracks go out at what gain, the trim range,
//! and where the file goes. The window (src/bin/clipnest.rs) only collects the choices.
use std::path::{Path, PathBuf};

use crate::media::{Edit, Info, COPY};

/// Export sizes offered in the editor: label, and None for the clip's own size.
pub const RESOLUTIONS: [(&str, Option<(i64, i64)>); 4] =
    [("Original", None), ("1080p", Some((1920, 1080))), ("720p", Some((1280, 720))), ("Vertical 1080 × 1920", Some((1080, 1920)))];
/// Frame rates offered: label, and 0 for the clip's own rate.
pub const FRAME_RATES: [(&str, i64); 3] = [("Original", 0), ("60 fps", 60), ("30 fps", 30)];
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
    use serde_json::json;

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
