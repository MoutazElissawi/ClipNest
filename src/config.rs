//! Settings shared by the host and the app (port of clipnest/config.py and recorder/encoding.py).
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

pub type Settings = Map<String, Value>;

fn data_override() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("CLIPNEST_DATA").filter(|path| !path.is_empty())?);
    Some(std::path::absolute(&path).unwrap_or(path))
}

/// %LOCALAPPDATA%\ClipNest, or CLIPNEST_DATA for a throwaway folder (development and tests), so a test
/// build never shares settings, clips database or journal with the installed app.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = data_override() {
        return dir;
    }
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("ClipNest"),
        None => PathBuf::from(".local/share/ClipNest"),
    }
}

/// A staged host loads its neighboring OBS files. For the app, an explicit
/// CLIPNEST_DATA takes precedence over a packaged or default runtime.
pub fn engine_dir() -> PathBuf {
    let exe = std::env::current_exe().ok();
    let packaged = exe.as_deref().and_then(packaged_engine_dir);
    let staged_host = exe.as_deref().and_then(Path::file_name)
        .is_some_and(|name| name.eq_ignore_ascii_case(crate::client::HOST_NAME));
    if let Some(engine) = packaged.as_ref().filter(|_| staged_host) {
        return engine.clone();
    }
    data_override().map(|data| data.join("engine")).or(packaged).unwrap_or_else(|| data_dir().join("engine"))
}

fn packaged_engine_dir(exe: &Path) -> Option<PathBuf> {
    let name = exe.file_name()?.to_str()?;
    let parent = exe.parent()?;
    if name.eq_ignore_ascii_case("ClipNest3.exe") {
        return Some(parent.join("engine"));
    }
    if name.eq_ignore_ascii_case(crate::client::HOST_NAME) && parent.ends_with("bin/64bit") {
        return parent.parent()?.parent().map(Path::to_path_buf);
    }
    None
}

pub const ENCODERS: [(&str, &str); 6] = [
    ("NVIDIA H.264", "obs_nvenc_h264_tex"),
    ("NVIDIA AV1", "obs_nvenc_av1_tex"),
    ("CPU H.264 (fallback)", "obs_x264"),
    ("AMD H.264", "h264_texture_amf"),
    ("AMD HEVC", "h265_texture_amf"),
    ("AMD AV1", "av1_texture_amf"),
];
pub const HDR_ENCODERS: [&str; 3] = ["NVIDIA AV1", "AMD AV1", "AMD HEVC"];
/// OBS mixer for the separate game audio track; 1-3 are Mix/Desktop/Microphone, 4 the application.
pub const GAME_TRACK: usize = 5;
/// libobs mixes audio into at most six tracks.
pub const MAX_TRACKS: usize = 6;
const TRACK_TITLES: [(&str, &str); 4] = [("mix", "Mix"), ("desktop", "Desktop"), ("mic", "Microphone"), ("game", "Game")];
const APP_PRESETS: [&str; 3] = ["Discord::Discord.exe", "Spotify::Spotify.exe", "Google Chrome::chrome.exe"];

pub fn encoder_id(label: &str) -> Option<&'static str> {
    ENCODERS.iter().find(|(name, _)| *name == label).map(|(_, id)| *id)
}

fn track_title(kind: &str) -> Option<&'static str> {
    TRACK_TITLES.iter().find(|(k, _)| *k == kind).map(|(_, title)| *title)
}

pub fn default_audio_tracks() -> Vec<String> {
    let mut tracks = vec!["mix".to_string(), "game".to_string()];
    tracks.extend(APP_PRESETS.iter().map(|w| format!("app:{w}")));
    tracks.push("mic".into());
    tracks
}

fn str_or<'a>(s: &'a Settings, key: &str, default: &'a str) -> &'a str {
    s.get(key).and_then(Value::as_str).unwrap_or(default)
}

pub fn flag(s: &Settings, key: &str) -> bool {
    s.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// Python's int(): numbers truncate, numeric strings parse.
pub fn int(s: &Settings, key: &str) -> Result<i64, String> {
    match s.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
    .ok_or_else(|| format!("Setting {key} must be a number."))
}

fn int_or(s: &Settings, key: &str, default: i64) -> Result<i64, String> {
    if s.contains_key(key) { int(s, key) } else { Ok(default) }
}

fn is_bool_or_missing(s: &Settings, key: &str) -> bool {
    s.get(key).map_or(true, Value::is_boolean)
}

fn tracks(s: &Settings) -> Option<Vec<String>> {
    match s.get("audio_tracks") {
        None => Some(default_audio_tracks()),
        Some(Value::Array(items)) => items.iter().map(|t| t.as_str().map(String::from)).collect(),
        Some(_) => None,
    }
}

/// Track title for the per-application audio track, e.g. "Spotify" or "Chrome".
pub fn app_track_name(window_value: &str) -> String {
    let exe = window_value.rsplit(':').next().unwrap_or("").replace("#3A", ":");
    let stem: String = Path::new(&exe).file_stem().map(|s| s.to_string_lossy().chars().take(40).collect()).unwrap_or_default();
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// "One track per app" tracks in file order as (title, kind, window); None for the standard layout.
pub fn track_layout(s: &Settings) -> Option<Vec<(String, String, String)>> {
    if str_or(s, "audio_layout", "standard") != "apps" {
        return None;
    }
    let mut layout = Vec::new();
    for track in tracks(s).unwrap_or_default() {
        let (kind, window) = track.split_once(':').unwrap_or((&track, ""));
        if kind != "off" {
            let title = track_title(kind).map(String::from).filter(|t| !t.is_empty())
                .or_else(|| Some(app_track_name(window)).filter(|t| !t.is_empty()))
                .unwrap_or_else(|| "Application".into());
            layout.push((title, kind.to_string(), window.to_string()));
        }
    }
    Some(layout)
}

pub fn validate(s: &Settings) -> Result<(), String> {
    let fail = |message: &str| Err(message.to_string());
    for key in ["audio_bitrate", "mic_bitrate"] {
        let ok = match s.get(key) {
            None => true,
            Some(v) => v.as_i64().is_some_and(|b| [64, 96, 128, 160, 192, 256, 320].contains(&b)) && !v.is_f64(),
        };
        if !ok {
            return fail("Audio bitrate must be 64, 96, 128, 160, 192, 256 or 320 kb/s.");
        }
    }
    let limit = s.get("storage_limit_gb").map_or(Some(0.0), Value::as_f64);
    if !limit.is_some_and(|l| (0.0..=1_000_000.0).contains(&l)) {
        return fail("Storage limit must be 0 (unlimited) to 1,000,000 GB.");
    }
    if !["p1", "p3", "p4", "p5"].contains(&str_or(s, "nvenc_preset", "p4")) {
        return fail("Choose a supported NVIDIA quality preset.");
    }
    if !["dark", "glass"].contains(&str_or(s, "ui_theme", "dark")) {
        return fail("Choose a supported appearance.");
    }
    if !(25..=85).contains(&int_or(s, "glass_tint", 46)?) {
        return fail("Glass tint must be between 25 and 85 percent.");
    }
    if !["pill", "icon"].contains(&str_or(s, "notification_style", "pill")) {
        return fail("Choose a notification style.");
    }
    if !is_bool_or_missing(s, "guess_fullscreen_games") {
        return fail("Choose whether unknown fullscreen programs count as games.");
    }
    if !["classic", "continuous"].contains(&str_or(s, "replay_mode", "classic")) {
        return fail("Choose a supported replay mode.");
    }
    if !["games", "display", "displays", "window", "game"].contains(&str_or(s, "capture_target", "display")) {
        return fail("Choose Games only, Display or Window capture.");
    }
    match s.get("app_audio") {
        None => {}
        Some(Value::String(app)) if app.is_empty() || app.split(':').count() == 3 => {}
        _ => return fail("Choose a valid application for the extra audio track."),
    }
    for (key, message) in [
        ("export_sound", "Export sound must be on or off."),
        ("game_layer", "Game layer must be on or off."),
        ("game_audio_only", "Game-only audio must be on or off."),
        ("game_audio_track", "The separate game audio track must be on or off."),
    ] {
        if !is_bool_or_missing(s, key) {
            return fail(message);
        }
    }
    if !["standard", "apps"].contains(&str_or(s, "audio_layout", "standard")) {
        return fail("Choose standard audio tracks or one track per app.");
    }
    let Some(track_list) = tracks(s).filter(|t| t.len() <= MAX_TRACKS) else {
        return Err(format!("Choose up to {MAX_TRACKS} audio tracks."));
    };
    let mut sources = Vec::new();
    for track in &track_list {
        let (kind, window) = track.split_once(':').unwrap_or((track, ""));
        if kind == "app" && window.split(':').count() == 3 {
            sources.push(window.rsplit(':').next().unwrap_or("").to_lowercase());
        } else if track_title(kind).is_some() && window.is_empty() {
            sources.push(kind.to_string());
        } else if track != "off" {
            return fail("Choose a valid source for every audio track.");
        }
    }
    let mut unique = sources.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != sources.len() {
        return fail("Each audio track needs a different source.");
    }
    if str_or(s, "audio_layout", "standard") == "apps" && sources.is_empty() {
        return fail("Choose at least one audio track.");
    }
    for key in ["launch_at_login", "login_start_offered", "auto_replay", "close_to_tray"] {
        if !is_bool_or_missing(s, key) {
            return fail("Startup options must be on or off.");
        }
    }
    if flag(s, "game_audio_only") && flag(s, "game_audio_track") {
        return fail("Choose either game-only audio or a separate game track, not both.");
    }
    if ![0, 1, 2].contains(&int_or(s, "window_method", 2)?) {
        return fail("Choose a supported window capture method.");
    }
    if s.get("window_value").is_some_and(|v| !v.is_string()) {
        return fail("Choose a valid capture window.");
    }
    if ![0, 1, 2].contains(&int_or(s, "capture_method", 2)?) {
        return fail("Choose a supported screen capture method.");
    }
    if !(5..=1800).contains(&int(s, "replay_seconds")?) {
        return fail("Replay length must be 5 to 1800 seconds.");
    }
    let encoder = str_or(s, "encoder", "");
    if encoder_id(encoder).is_none() {
        return fail("Choose a supported encoder.");
    }
    if !is_bool_or_missing(s, "hdr") {
        return fail("HDR must be on or off.");
    }
    if flag(s, "hdr") && !HDR_ENCODERS.contains(&encoder) {
        return fail("HDR needs an AV1 or HEVC encoder. Choose NVIDIA AV1, AMD AV1 or AMD HEVC, or turn HDR off.");
    }
    for key in ["width", "height"] {
        let size = int(s, key)?;
        if !(64..=4096).contains(&size) || size % 2 != 0 {
            return fail("Resolution must use even dimensions between 64 and 4096.");
        }
    }
    if ![24, 30, 60, 90, 120].contains(&int(s, "fps")?) {
        return fail("Choose 24, 30, 60, 90, or 120 fps.");
    }
    if !(1000..=200_000).contains(&int(s, "bitrate")?) {
        return fail("Bitrate must be 1,000 to 200,000 Kbps.");
    }
    if !Path::new(str_or(s, "output", "")).is_absolute() {
        return fail("Choose an absolute output folder.");
    }
    Ok(())
}

/// Writes JSON beside the target, then replaces it, so a crash never leaves half a file.
pub fn atomic_json(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    std::fs::write(&temp, serde_json::to_string_pretty(value).unwrap_or_default())?;
    std::fs::rename(&temp, path)
}

fn old_default_audio_tracks() -> Vec<String> {
    let mut tracks = vec!["mix".to_string(), "game".to_string(), "mic".to_string()];
    tracks.extend(APP_PRESETS.iter().map(|w| format!("app:{w}")));
    tracks
}

pub fn defaults() -> Settings {
    let output = data_override().map(|data| data.join("clips")).unwrap_or_else(|| {
        let home = std::env::var_os("USERPROFILE").unwrap_or_default();
        PathBuf::from(home).join("Videos").join("ClipNest")
    });
    json!({"output": output, "replay_seconds": 90, "storage_limit_gb": 0, "replay_mode": "classic",
           "width": 1920, "height": 1080, "fps": 60, "bitrate": 20000, "encoder": "NVIDIA H.264", "nvenc_preset": "p4", "hdr": false,
           "mic_device": "default", "desktop_device": "default", "audio_bitrate": 192, "mic_bitrate": 192,
           "monitor_property": "monitor_id", "monitor_value": null, "capture_method": 2, "capture_target": "games", "window_value": "",
           "window_method": 2, "game_layer": true, "game_audio_only": false, "game_audio_track": false, "app_audio": "", "export_sound": true,
           "mic_mode": "Always on", "mic_volume": 100, "ptt_key": "F8", "replay_key": "Ctrl+Shift+F10", "record_key": "Ctrl+Shift+F9",
           "games": {}, "ui_theme": "dark", "theme_file": "", "glass_tint": 46, "notifications_enabled": true, "notification_corner": "Top right",
           "notification_style": "pill", "notification_seconds": 3, "notification_screen": "", "launch_at_login": true, "login_start_offered": true,
           "auto_replay": true, "close_to_tray": false, "audio_layout": "standard", "audio_tracks": default_audio_tracks(), "guess_fullscreen_games": false})
        .as_object().unwrap().clone()
}

/// Python's `type(a) is type(b)` for JSON values: int and float differ, null matches anything.
fn same_type(value: &Value, expected: &Value) -> bool {
    match (value, expected) {
        (_, Value::Null) => true,
        (Value::Number(a), Value::Number(b)) => a.is_f64() == b.is_f64(),
        (Value::Bool(_), Value::Bool(_)) | (Value::String(_), Value::String(_)) | (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_)) => true,
        _ => false,
    }
}

/// Saved settings over the defaults; any value that is the wrong type or fails validation falls back
/// to its default, and the original file is kept as settings.recovered-<time>.json.
pub fn load_settings(data: &Path) -> Settings {
    let path = data.join("settings.json");
    let pristine = defaults();
    let mut settings = pristine.clone();
    let mut repaired: Vec<String> = Vec::new();
    if path.exists() {
        let saved: Settings = match std::fs::read_to_string(&path).ok().map(|t| t.trim_start_matches('\u{feff}').to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            Some(Value::Object(map)) => map,
            _ => {
                repaired.push("unreadable settings".into());
                Settings::new()
            }
        };
        let mut saved = saved;
        if !saved.is_empty() && !saved.contains_key("replay_mode") {
            saved.insert("replay_mode".into(), "continuous".into()); // the default before 2.3; keep what existing installs had
        }
        for (key, value) in &saved {
            let Some(expected) = pristine.get(key) else { continue };
            let mut value = value.clone();
            if key == "encoder" {
                let text = value.as_str().unwrap_or("").to_string();
                let renamed = match text.as_str() {
                    "CPU H.264" | "obs_x264" => Some("CPU H.264 (fallback)"),
                    other => ENCODERS.iter().find(|(_, id)| *id == other).map(|(label, _)| *label),
                };
                if let Some(label) = renamed {
                    value = label.into();
                }
            }
            let mut candidate = pristine.clone();
            candidate.insert(key.clone(), value.clone());
            if key == "hdr" {
                candidate.insert("encoder".into(), HDR_ENCODERS[0].into()); // paired with the saved encoder below
            }
            let games_ok = key != "games" || value.as_object().is_some_and(|m| m.values().all(Value::is_string));
            if same_type(&value, expected) && validate(&candidate).is_ok() && games_ok {
                settings.insert(key.clone(), value);
            } else {
                repaired.push(key.clone());
                if key == "encoder" {
                    settings.insert(key.clone(), "CPU H.264 (fallback)".into());
                }
            }
        }
        if flag(&settings, "hdr") && !HDR_ENCODERS.contains(&settings["encoder"].as_str().unwrap_or("")) {
            settings.insert("hdr".into(), false.into());
            repaired.push("hdr".into());
        }
        if !saved.contains_key("close_to_tray") {
            settings.insert("auto_replay".into(), true.into()); // saved before replay started with the app
        }
        if !saved.contains_key("login_start_offered") {
            // Saved before ClipNest started with Windows by default. Windows reopens apps after an update
            // restart but not after a shutdown, so switch it on once; unticking it later sticks.
            settings.insert("launch_at_login".into(), true.into());
        }
        if !repaired.is_empty() {
            let backup = data.join(format!("settings.recovered-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S-%6f")));
            let _ = std::fs::copy(&path, &backup);
            eprintln!("Recovered settings {}; original saved to {}", repaired.join(", "), backup.display());
        }
    }
    // Appearance belongs to the UI. Recorder settings may be written later by an already queued
    // command, so they must not overwrite a newer UI choice.
    if let Some(Value::Object(appearance)) = std::fs::read_to_string(data.join("appearance.json")).ok().and_then(|t| serde_json::from_str(&t).ok()) {
        if let Some(theme) = appearance.get("ui_theme").and_then(Value::as_str).filter(|t| ["dark", "glass"].contains(t)) {
            settings.insert("ui_theme".into(), theme.into());
        }
        if let Some(file) = appearance.get("theme_file").filter(|f| f.is_string()) {
            settings.insert("theme_file".into(), file.clone());
        }
        if let Some(tint) = appearance.get("glass_tint").and_then(Value::as_i64).filter(|t| (25..=85).contains(t)) {
            settings.insert("glass_tint".into(), tint.into());
        }
    }
    if flag(&settings, "game_audio_only") && flag(&settings, "game_audio_track") {
        settings.insert("game_audio_track".into(), false.into()); // each was valid alone; game-only audio wins
    }
    if tracks(&settings) == Some(old_default_audio_tracks()) {
        settings.insert("audio_tracks".into(), json!(default_audio_tracks())); // nobody picked the old order
    }
    settings
}

/// Recorder settings use each encoder's own option types (Windows only).
pub fn video_encoder_settings(s: &Settings) -> Value {
    let label = str_or(s, "encoder", "");
    let mut result = json!({"rate_control": "CBR", "bitrate": s.get("bitrate").cloned().unwrap_or(Value::Null), "keyint_sec": 2});
    let extra = if label.starts_with("CPU") {
        json!({"profile": "high", "preset": "veryfast"})
    } else if label.starts_with("NVIDIA") {
        json!({"profile": if label.contains("AV1") { "main" } else { "high" },
               "preset": str_or(s, "nvenc_preset", "p4"), "tune": "hq", "multipass": "disabled",
               "bf": 2, "lookahead": false, "adaptive_quantization": false})
    } else if label.starts_with("AMD") {
        json!({"profile": if label.contains("H.264") { "high" } else { "main" }, "preset": "balanced"})
    } else {
        json!({})
    };
    result.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_gui_and_staged_host_use_the_same_private_engine() {
        let install = Path::new(r"C:\Test\Rust ClipNest");
        let engine = install.join("engine");
        assert_eq!(packaged_engine_dir(&install.join("ClipNest3.exe")).as_ref(), Some(&engine));
        let host = engine.join("bin/64bit").join(crate::client::HOST_NAME);
        assert_eq!(packaged_engine_dir(&host).as_ref(), Some(&engine));
        assert!(packaged_engine_dir(Path::new(r"C:\Source\target\debug\clipnest.exe")).is_none());
    }

    fn base() -> Settings {
        json!({"replay_seconds": 90, "encoder": "NVIDIA AV1", "width": 1920, "height": 1080,
               "fps": 90, "bitrate": 15000, "output": "D:\\Clips"})
            .as_object().unwrap().clone()
    }

    #[test]
    fn the_users_settings_pass() {
        let mut s = base();
        s.insert("audio_layout".into(), "apps".into());
        assert_eq!(validate(&s), Ok(()));
    }

    #[test]
    fn hdr_needs_an_av1_or_hevc_encoder() {
        let mut s = base();
        s.insert("hdr".into(), true.into());
        s.insert("encoder".into(), "NVIDIA H.264".into());
        assert!(validate(&s).unwrap_err().starts_with("HDR needs"));
    }

    #[test]
    fn odd_resolution_and_duplicate_tracks_fail() {
        let mut s = base();
        s.insert("width".into(), 1921.into());
        assert!(validate(&s).is_err());
        let mut s = base();
        s.insert("audio_tracks".into(), json!(["mic", "mic"]));
        assert_eq!(validate(&s).unwrap_err(), "Each audio track needs a different source.");
    }

    #[test]
    fn per_app_layout_names_tracks_like_python() {
        let mut s = base();
        s.insert("audio_layout".into(), "apps".into());
        let titles: Vec<String> = track_layout(&s).unwrap().into_iter().map(|(t, _, _)| t).collect();
        assert_eq!(titles, ["Mix", "Game", "Discord", "Spotify", "Chrome", "Microphone"]);
        assert_eq!(track_layout(&base()), None);
    }

    #[test]
    fn saved_settings_keep_good_values_and_repair_bad_ones() {
        let data = std::env::temp_dir().join(format!("clipnest-settings-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.json"), r#"{"replay_seconds": 120, "fps": 61, "encoder": "obs_nvenc_av1_tex",
            "mic_volume": 115.5, "storage_limit_gb": 2, "close_to_tray": false, "login_start_offered": true, "launch_at_login": false}"#).unwrap();
        let s = load_settings(&data);
        assert_eq!(s["replay_seconds"], 120);
        assert_eq!(s["encoder"], "NVIDIA AV1"); // old encoder ids map to their labels
        assert_eq!(s["fps"], 60); // 61 fails validation
        assert_eq!(s["mic_volume"], 100); // a float where an int belongs
        assert_eq!(s["replay_mode"], "continuous"); // installs from before 2.3
        assert_eq!(s["launch_at_login"], false); // unticked after the 2.4.3 offer sticks
        let backups = std::fs::read_dir(&data).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("settings.recovered-")).count();
        assert_eq!(backups, 1);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn nvenc_av1_uses_main_profile() {
        let settings = video_encoder_settings(&base());
        assert_eq!(settings["profile"], "main");
        assert_eq!(settings["bf"], 2);
    }
}
