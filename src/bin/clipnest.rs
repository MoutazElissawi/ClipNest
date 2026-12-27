//! The ClipNest app: window, tray, notifications, shortcuts and the recorder engine thread.
#![windows_subsystem = "windows"]

use std::os::windows::io::IntoRawHandle;
use std::rc::Rc;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clipnest::config::{self, Settings};
use clipnest::engine::{Command, Engine, Event, Paths, AUTO_START_RETRIES, DESKTOP, MIC};
use clipnest::hotkeys::Hotkeys;
use clipnest::system_events::SystemEvents;
use clipnest::{autostart, editor, icons, library, media, runtime, theme, toast};
use serde_json::Value;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::TrayIconBuilder;
use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING};

slint::include_modules!();

const MIC_MODES: [&str; 3] = ["Always on", "Push to talk", "Muted"];
const CAPTURE_TARGETS: [&str; 5] = ["games", "display", "displays", "window", "game"];
const REPLAY_MODES: [&str; 2] = ["classic", "continuous"];
const CAPTURE_METHODS: [i64; 3] = [2, 0, 1];
const NVENC_PRESETS: [&str; 4] = ["p1", "p3", "p4", "p5"];
const RECORDING_SIZES: [(i64, i64); 5] = [(3840, 2160), (2560, 1440), (1920, 1080), (1600, 900), (1280, 720)];

/// The recorder's device lists as (name, value), filled when it reports them.
#[derive(Default)]
struct Devices {
    monitors: Vec<(String, Value)>,
    monitor_property: Option<String>,
    windows: Vec<(String, Value)>,
    mics: Vec<(String, Value)>,
    outputs: Vec<(String, Value)>,
    audio_apps: Vec<(String, Value)>,
}

fn items(list: &Value) -> Vec<(String, Value)> {
    list.as_array().into_iter().flatten()
        .filter(|i| i["itemEnabled"].as_bool().unwrap_or(true))
        .map(|i| (i["itemName"].as_str().unwrap_or("").to_string(), i["itemValue"].clone()))
        .collect()
}

/// Names for a picker, with the saved value kept (and chosen) even before the recorder lists it.
fn choices(list: &[(String, Value)], saved: &Value) -> (Vec<(String, Value)>, i32) {
    let mut list = list.to_vec();
    if !saved.is_null() && !list.iter().any(|(_, v)| v == saved) {
        let name = match saved.as_str() {
            Some("default") => "Default".to_string(),
            Some(s) if !s.is_empty() => s.split(':').next().unwrap_or(s).replace("#3A", ":").to_string(),
            _ => "Saved choice".to_string(),
        };
        list.insert(0, (name, saved.clone()));
    }
    let index = list.iter().position(|(_, v)| v == saved).unwrap_or(0) as i32;
    (list, index)
}

fn names(list: &[(String, Value)]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(list.iter().map(|(n, _)| SharedString::from(n.as_str())).collect::<Vec<_>>()))
}

fn audio_app_key(value: &str) -> Option<String> {
    let window = value.strip_prefix("app:").unwrap_or(value);
    let exe = window.rsplit(':').next()?;
    (!exe.is_empty() && window.split(':').count() == 3).then(|| exe.to_ascii_lowercase())
}

fn audio_option_index(options: &[(String, Value)], selected: &str) -> i32 {
    let app = audio_app_key(selected);
    options.iter().position(|(_, value)| value.as_str().is_some_and(|value| {
        value == selected || app.is_some() && audio_app_key(value) == app
    })).unwrap_or(0) as i32
}

fn recording_audio_options(devices: &Devices, saved_app: &str, saved_tracks: &[&str]) -> (Vec<(String, Value)>, Vec<(String, Value)>) {
    let mut running = std::collections::BTreeMap::new();
    let candidates = if devices.audio_apps.is_empty() { &devices.windows } else { &devices.audio_apps };
    for (name, value) in candidates {
        if let Some(key) = value.as_str().and_then(audio_app_key) {
            running.entry(key).or_insert_with(|| (name.clone(), value.clone()));
        }
    }
    let mut apps: Vec<_> = running.values().cloned().collect();
    apps.sort_by_key(|(name, _)| name.to_ascii_lowercase());
    apps.insert(0, ("Off".into(), "".into()));
    if !saved_app.is_empty() && audio_option_index(&apps, saved_app) == 0 {
        apps.push(("Saved application (not running)".into(), saved_app.into()));
    }

    for track in config::default_audio_tracks() {
        if let Some(window) = track.strip_prefix("app:") {
            if let Some(key) = audio_app_key(window) {
                let label = window.split(':').next().unwrap_or(window).to_string();
                running.entry(key).or_insert((label, window.into()));
            }
        }
    }
    let mut sources: Vec<_> = [
        ("Off", "off"), ("Everything · Mix", "mix"), ("Everything you hear · Desktop", "desktop"),
        ("Microphone", "mic"), ("The game you're playing", "game"),
    ].into_iter().map(|(label, value)| (label.to_string(), Value::from(value))).collect();
    let mut app_sources: Vec<_> = running.into_values().filter_map(|(name, value)| {
        let window = value.as_str()?;
        let title = config::app_track_name(window);
        Some((if title.is_empty() { name } else { title }, Value::from(format!("app:{window}"))))
    }).collect();
    app_sources.sort_by_key(|(name, _)| name.to_ascii_lowercase());
    sources.extend(app_sources);
    for &saved in saved_tracks {
        if let Some(window) = saved.strip_prefix("app:") {
            if audio_option_index(&sources, saved) == 0 {
                sources.push((format!("{} (not running)", config::app_track_name(window)), saved.into()));
            }
        }
    }
    (apps, sources)
}

fn recording_audio_values(ui: &AppWindow) -> (String, Vec<String>) {
    let app = ui.get_recording_app_values().row_data(ui.get_recording_app_index().max(0) as usize)
        .unwrap_or_default().to_string();
    let sources = ui.get_recording_track_values();
    let tracks = ui.get_recording_track_indices().iter().map(|index| {
        sources.row_data(index.max(0) as usize).map(|value| value.to_string()).unwrap_or_else(|| "off".into())
    }).collect();
    (app, tracks)
}

fn fill_devices(ui: &AppWindow, devices: &Devices, settings: &Settings) {
    let saved = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let (list, index) = choices(&devices.monitors, &saved("monitor_value"));
    ui.set_monitor_names(names(&list));
    ui.set_monitor_index(index);
    let (list, index) = choices(&devices.windows, &saved("window_value"));
    ui.set_window_names(names(&list));
    ui.set_window_index(index);
    let (list, index) = choices(&devices.mics, &saved("mic_device"));
    ui.set_mic_names(names(&list));
    ui.set_mic_index(index);
    let (list, index) = choices(&devices.outputs, &saved("desktop_device"));
    ui.set_output_names(names(&list));
    ui.set_output_index(index);

    let app = settings["app_audio"].as_str().unwrap_or("");
    let tracks: Vec<_> = settings["audio_tracks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let (apps, sources) = recording_audio_options(devices, app, &tracks);
    let values = |options: &[(String, Value)]| ModelRc::new(VecModel::from(
        options.iter().map(|(_, value)| SharedString::from(value.as_str().unwrap_or(""))).collect::<Vec<_>>()
    ));
    ui.set_recording_app_labels(names(&apps));
    ui.set_recording_app_values(values(&apps));
    ui.set_recording_app_index(audio_option_index(&apps, app));
    ui.set_recording_track_labels(names(&sources));
    ui.set_recording_track_values(values(&sources));
    ui.set_recording_track_indices(ModelRc::new(VecModel::from(
        (0..config::MAX_TRACKS).map(|index| audio_option_index(&sources, tracks.get(index).copied().unwrap_or("off"))).collect::<Vec<_>>()
    )));
}
const SYNCHRONIZE: u32 = 0x0010_0000;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The installed app, a source checkout or the installer already holds this mutex while running.
fn another_clipnest_running() -> bool {
    let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide("Local\\ClipNest.Running").as_ptr()) };
    !handle.is_null()
}

/// A windowed app has no console, so stderr (every log line) goes to DATA/clipnest-rs.log.
fn log_to_file(data: &std::path::Path) {
    let path = data.join("clipnest-rs.log");
    if path.metadata().is_ok_and(|m| m.len() > 5_000_000) {
        let _ = std::fs::rename(&path, data.join("clipnest-rs.previous.log"));
    }
    if let Ok(file) = std::fs::File::options().create(true).append(true).open(&path) {
        unsafe { SetStdHandle(STD_ERROR_HANDLE, file.into_raw_handle() as _) };
    }
}

fn text(settings: &Settings, key: &str) -> String {
    match settings.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn size_text(bytes: u64) -> String {
    match bytes {
        b if b >= 1_000_000_000 => format!("{:.1} GB", b as f64 / 1e9),
        b => format!("{:.0} MB", b as f64 / 1e6),
    }
}

fn fill_settings(ui: &AppWindow, settings: &Settings) {
    ui.set_output(text(settings, "output").into());
    ui.set_storage_limit(text(settings, "storage_limit_gb").into());
    ui.set_replay_seconds(text(settings, "replay_seconds").into());
    ui.set_fps(text(settings, "fps").into());
    ui.set_bitrate(text(settings, "bitrate").into());
    ui.set_replay_key(text(settings, "replay_key").into());
    ui.set_record_key(text(settings, "record_key").into());
    ui.set_ptt_key(text(settings, "ptt_key").into());
    let labels: Vec<SharedString> = config::ENCODERS.iter().map(|(label, _)| SharedString::from(*label)).collect();
    let encoder = text(settings, "encoder");
    ui.set_encoder_index(config::ENCODERS.iter().position(|(label, _)| *label == encoder).unwrap_or(0) as i32);
    ui.set_encoders(ModelRc::new(VecModel::from(labels)));
    ui.set_hdr_by_encoder(ModelRc::new(VecModel::from(config::ENCODERS.iter()
        .map(|(label, _)| config::HDR_ENCODERS.contains(label)).collect::<Vec<_>>())));
    ui.set_record_hdr(config::flag(settings, "hdr"));
    ui.set_nvenc_preset_index(NVENC_PRESETS.iter().position(|preset| *preset == text(settings, "nvenc_preset")).unwrap_or(2) as i32);
    let size = (config::int(settings, "width").unwrap_or(1920), config::int(settings, "height").unwrap_or(1080));
    ui.set_recording_size_index(RECORDING_SIZES.iter().position(|choice| *choice == size).unwrap_or(RECORDING_SIZES.len()) as i32);
    ui.set_recording_width(size.0.to_string().into());
    ui.set_recording_height(size.1.to_string().into());
    let method_index = |key| {
        let method = config::int(settings, key).unwrap_or(2);
        CAPTURE_METHODS.iter().position(|choice| *choice == method).unwrap_or(0) as i32
    };
    ui.set_display_method_index(method_index("capture_method"));
    ui.set_window_method_index(method_index("window_method"));
    ui.set_game_layer(config::flag(settings, "game_layer"));
    ui.set_guess_fullscreen_games(config::flag(settings, "guess_fullscreen_games"));
    ui.set_game_audio_index(if config::flag(settings, "game_audio_only") { 1 } else if config::flag(settings, "game_audio_track") { 2 } else { 0 });
    ui.set_recording_audio_layout_index(i32::from(text(settings, "audio_layout") == "apps"));
    ui.set_recording_audio_bitrate(text(settings, "audio_bitrate").into());
    ui.set_recording_mic_bitrate(text(settings, "mic_bitrate").into());
    ui.set_launch_at_login(config::flag(settings, "launch_at_login"));
    ui.set_auto_replay(config::flag(settings, "auto_replay"));
    ui.set_close_to_tray(config::flag(settings, "close_to_tray"));
    ui.set_notifications_enabled(config::flag(settings, "notifications_enabled"));
    let corner = text(settings, "notification_corner");
    ui.set_corner_index(CORNERS.iter().position(|c| *c == corner).unwrap_or(0) as i32);
    ui.set_notification_seconds(text(settings, "notification_seconds").into());
    ui.set_notification_style_index(i32::from(text(settings, "notification_style") == "icon"));
    let (screens, index) = notification_screens(settings);
    ui.set_notification_screens(names(&screens));
    ui.set_notification_screen_index(index);
    ui.set_export_sound(config::flag(settings, "export_sound"));
    let mode = text(settings, "mic_mode");
    ui.set_mic_mode(MIC_MODES.iter().position(|m| *m == mode).unwrap_or(0) as i32);
    let target = text(settings, "capture_target");
    ui.set_capture_index(CAPTURE_TARGETS.iter().position(|t| *t == target).unwrap_or(1) as i32);
    let mode = text(settings, "replay_mode");
    ui.set_replay_mode_index(REPLAY_MODES.iter().position(|m| *m == mode).unwrap_or(0) as i32);
    ui.set_fact_resolution(format!("{} × {}", text(settings, "width"), text(settings, "height")).into());
    ui.set_fact_fps(format!("{} fps", text(settings, "fps")).into());
    ui.set_fact_bitrate(format!("{} kbps", thousands(config::int(settings, "bitrate").unwrap_or(0))).into());
    ui.set_fact_encoder(text(settings, "encoder").into());
    ui.set_mic_gain(config::int(settings, "mic_volume").unwrap_or(100) as i32);
    show_capture_switch(ui, &text(settings, "capture_target"));
}

/// Where notifications can appear; a chosen screen that is unplugged stays in the list.
fn notification_screens(settings: &Settings) -> (Vec<(String, Value)>, i32) {
    let mut list = vec![("Display with the active app".to_string(), Value::from(""))];
    list.extend(toast::screens().into_iter().map(|s| (s.name.clone(), Value::from(s.name))));
    let saved = text(settings, "notification_screen");
    let index = list.iter().position(|(_, v)| *v == saved).unwrap_or_else(|| {
        list.push((format!("{saved} (not connected)"), saved.into()));
        list.len() - 1
    });
    (list, index as i32)
}

/// 15000 -> "15,000", as the Python Dial shows the bitrate.
fn thousands(value: i64) -> String {
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if value < 0 { format!("-{out}") } else { out }
}

/// The Dial's Screen / Game only switch offers two of the capture targets; any other shows no option.
const DIAL_TARGETS: [&str; 2] = ["display", "games"];

thread_local! {
    /// A target picked on the Dial, kept on screen until the engine reports it or 15 s pass, so state
    /// updates from before the change do not flick the switch back.
    static HELD_TARGET: std::cell::Cell<Option<(i32, std::time::Instant)>> = const { std::cell::Cell::new(None) };
}

fn show_capture_switch(ui: &AppWindow, target: &str) {
    let index = DIAL_TARGETS.iter().position(|t| *t == target).map_or(-1, |i| i as i32);
    if let Some((held, since)) = HELD_TARGET.with(|h| h.get()) {
        if held != index && since.elapsed() < Duration::from_secs(15) {
            return;
        }
        HELD_TARGET.with(|h| h.set(None));
    }
    ui.set_capture_switch(index);
}

/// The settings with the window's fields applied; numbers stay numbers, as validate expects.
fn edited_settings(ui: &AppWindow, current: &Settings, devices: &Devices) -> Settings {
    let mut settings = current.clone();
    let saved = |key: &str| current.get(key).cloned().unwrap_or(Value::Null);
    let pick = |list: &[(String, Value)], key: &str, index: i32| choices(list, &saved(key)).0.get(index.max(0) as usize).map(|(_, v)| v.clone());
    for (key, list, index) in [("monitor_value", &devices.monitors, ui.get_monitor_index()), ("window_value", &devices.windows, ui.get_window_index()),
                               ("mic_device", &devices.mics, ui.get_mic_index()), ("desktop_device", &devices.outputs, ui.get_output_index())] {
        if let Some(value) = pick(list, key, index) {
            settings.insert(key.into(), value);
        }
    }
    if let Some(property) = &devices.monitor_property {
        settings.insert("monitor_property".into(), property.clone().into());
    }
    settings.insert("capture_target".into(), CAPTURE_TARGETS.get(ui.get_capture_index().max(0) as usize).copied().unwrap_or("display").into());
    settings.insert("replay_mode".into(), REPLAY_MODES.get(ui.get_replay_mode_index().max(0) as usize).copied().unwrap_or("classic").into());
    let number = |value: SharedString| value.trim().parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(value.to_string()));
    settings.insert("output".into(), ui.get_output().to_string().into());
    let storage_limit = ui.get_storage_limit();
    let quota = storage_limit.trim().parse::<f64>().ok().filter(|quota| quota.is_finite())
        .map(Value::from).unwrap_or_else(|| Value::from(storage_limit.to_string()));
    settings.insert("storage_limit_gb".into(), quota);
    settings.insert("replay_seconds".into(), number(ui.get_replay_seconds()));
    settings.insert("fps".into(), number(ui.get_fps()));
    settings.insert("bitrate".into(), number(ui.get_bitrate()));
    settings.insert("replay_key".into(), ui.get_replay_key().to_string().into());
    settings.insert("record_key".into(), ui.get_record_key().to_string().into());
    settings.insert("ptt_key".into(), ui.get_ptt_key().to_string().into());
    let index = ui.get_encoder_index().max(0) as usize;
    let encoder = config::ENCODERS.get(index).map_or("NVIDIA H.264", |(label, _)| label);
    settings.insert("encoder".into(), encoder.into());
    settings.insert("hdr".into(), (ui.get_record_hdr() && config::HDR_ENCODERS.contains(&encoder)).into());
    settings.insert("nvenc_preset".into(), NVENC_PRESETS.get(ui.get_nvenc_preset_index().max(0) as usize).copied().unwrap_or("p4").into());
    let (width, height) = RECORDING_SIZES.get(ui.get_recording_size_index() as usize)
        .map(|&(width, height)| (width.into(), height.into()))
        .unwrap_or_else(|| (number(ui.get_recording_width()), number(ui.get_recording_height())));
    settings.insert("width".into(), width);
    settings.insert("height".into(), height);
    for (key, index) in [("capture_method", ui.get_display_method_index()), ("window_method", ui.get_window_method_index())] {
        settings.insert(key.into(), CAPTURE_METHODS.get(index.max(0) as usize).copied().unwrap_or(2).into());
    }
    settings.insert("game_layer".into(), ui.get_game_layer().into());
    settings.insert("guess_fullscreen_games".into(), ui.get_guess_fullscreen_games().into());
    settings.insert("game_audio_only".into(), (ui.get_game_audio_index() == 1).into());
    settings.insert("game_audio_track".into(), (ui.get_game_audio_index() == 2).into());
    settings.insert("audio_layout".into(), if ui.get_recording_audio_layout_index() == 1 { "apps" } else { "standard" }.into());
    settings.insert("audio_bitrate".into(), number(ui.get_recording_audio_bitrate()));
    settings.insert("mic_bitrate".into(), number(ui.get_recording_mic_bitrate()));
    let (application, tracks) = recording_audio_values(ui);
    settings.insert("app_audio".into(), application.into());
    settings.insert("audio_tracks".into(), serde_json::json!(tracks));
    settings.insert("launch_at_login".into(), ui.get_launch_at_login().into());
    settings.insert("auto_replay".into(), ui.get_auto_replay().into());
    settings.insert("close_to_tray".into(), ui.get_close_to_tray().into());
    settings.insert("notifications_enabled".into(), ui.get_notifications_enabled().into());
    settings.insert("notification_corner".into(), CORNERS.get(ui.get_corner_index().max(0) as usize).copied().unwrap_or("Top right").into());
    settings.insert("notification_seconds".into(), number(ui.get_notification_seconds()));
    settings.insert("notification_style".into(), if ui.get_notification_style_index() == 1 { "icon" } else { "pill" }.into());
    if let Some((_, screen)) = notification_screens(current).0.into_iter().nth(ui.get_notification_screen_index().max(0) as usize) {
        settings.insert("notification_screen".into(), screen);
    }
    settings.insert("export_sound".into(), ui.get_export_sound().into());
    settings
}

struct App {
    settings: Mutex<Settings>,
    devices: Mutex<Devices>,
    commands: Sender<Command>,
    hotkeys: Mutex<Hotkeys>,
    /// The window's own event queue, for work that runs beside the engine (Combine).
    events: Sender<Event>,
}

impl App {
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn configure_hotkeys(&self) -> Result<(), String> {
        let settings = self.settings.lock().unwrap().clone();
        let ptt = (text(&settings, "mic_mode") == "Push to talk").then(|| text(&settings, "ptt_key"));
        self.hotkeys.lock().unwrap().configure(&text(&settings, "replay_key"), &text(&settings, "record_key"), ptt.as_deref())
    }

    fn mic(&self, pressed: bool) {
        let settings = self.settings.lock().unwrap();
        let volume = config::int(&settings, "mic_volume").unwrap_or(100);
        self.send(Command::Mic { mode: text(&settings, "mic_mode"), volume, pressed });
    }

    /// The sound for a finished export. It has its own setting, so it works with notifications off.
    fn export_beep(&self) {
        use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
        if config::flag(&self.settings.lock().unwrap(), "export_sound") {
            unsafe { MessageBeep(windows_sys::Win32::UI::WindowsAndMessaging::MB_OK) };
        }
    }
}

/// Rescans the clips folder in the background, reading tags and favourites from the shared database.
fn refresh_clips(ui: slint::Weak<AppWindow>, settings: &Settings) {
    let output = text(settings, "output");
    let quota = settings["storage_limit_gb"].as_f64().unwrap_or(0.0);
    let scan = CLIP_SCAN.with(|generation| {
        let next = generation.get().wrapping_add(1);
        generation.set(next);
        next
    });
    std::thread::spawn(move || {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let root = std::path::PathBuf::from(&output);
        let (mut clips, truncated, _) = library::scan_clips(&root, &cancel, 10_000);
        clips.sort_by(|a, b| b.modified.cmp(&a.modified));
        let annotations = library::Annotations::new(config::data_dir().join("clips.sqlite3")).load_all().unwrap_or_default();
        if !annotations.is_empty() {
            for clip in &mut clips {
                if let Some((tags, favorite)) = library::clip_key(&clip.path).ok().and_then(|key| annotations.get(&key).cloned()) {
                    clip.tags = tags;
                    clip.favorite = favorite;
                }
            }
        }
        let storage = library::storage_usage(&root, &cancel);
        let space = storage.as_ref().and_then(|s| s.free.zip(s.capacity));
        let warning = storage.as_ref().map(|s| s.warning(quota)).unwrap_or_default();
        let storage_line = storage.map(|s| {
            let limit = if quota > 0.0 { format!(" / {quota} GB limit") } else { String::new() };
            let free = s.free.map(|bytes| format!(" · {} free", size_text(bytes))).unwrap_or_default();
            let cache = if s.cache > 0 { format!(" · {} replay cache", size_text(s.cache)) } else { String::new() };
            format!("{} clips · {}{limit}{free}{cache}", s.count, size_text(s.bytes))
        }).unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            if !CLIP_SCAN.with(|generation| generation.get() == scan) { return }
            let Some(ui) = ui.upgrade() else { return };
            SELECTED.with(|s| s.borrow_mut().retain(|p| clips.iter().any(|c| &c.path == p)));
            ui.set_selected_count(SELECTED.with(|s| s.borrow().len()) as i32);
            ALL_CLIPS.with(|all| *all.borrow_mut() = (clips, truncated));
            ui.set_storage_line(storage_line.into());
            ui.set_storage_warning(warning.into());
            match space {
                Some((free, capacity)) if capacity > 0 => {
                    ui.set_free_space(format!("{} GB", thousands((free as f64 / 1024f64.powi(3)).round() as i64)).into());
                    ui.set_used_fraction(capacity.saturating_sub(free) as f32 / capacity as f32);
                }
                _ => {
                    ui.set_free_space("Unavailable".into());
                    ui.set_used_fraction(0.0);
                }
            }
            apply_filter(&ui);
            find_game_icons(&ui);
        });
    });
}

thread_local! {
    /// The games in the menu after "All games", in its order.
    static GAMES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The icons ClipNest has kept, or the game's first letter.
fn show_game_icons(ui: &AppWindow) {
    let data = config::data_dir();
    let marks = GAMES.with(|games| std::iter::once(GameMark { icon: Default::default(), letter: "*".into() }).chain(games.borrow().iter().map(|game| {
        if game.eq_ignore_ascii_case("desktop") {
            return GameMark { icon: Default::default(), letter: "-".into() };
        }
        let picture = icons::picture(&data, game);
        let icon = if picture.is_file() { slint::Image::load_from_path(&picture).unwrap_or_default() } else { Default::default() };
        GameMark { icon, letter: game.chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string().into() }
    })).collect::<Vec<_>>());
    ui.set_game_marks(ModelRc::new(VecModel::from(marks)));
}

/// Keeps icons that are missing, away from the window: a game that moved is searched for on disk.
fn find_game_icons(ui: &AppWindow) {
    static SEARCHED: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());
    let games = GAMES.with(|games| games.borrow().clone());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let mut searched = SEARCHED.lock().unwrap(); // held throughout, so two scans never write the same picture
        icons::keep(&config::data_dir(), &games, icons::install_folders, &mut searched);
        let _ = weak.upgrade_in_event_loop(|ui| show_game_icons(&ui));
    });
}

/// The top-level folder of a clip is its game.
fn game_of(clip: &library::Clip) -> String {
    clip.folder.split(['\\', '/']).next().unwrap_or("").to_string()
}

/// Rebuilds the visible rows and the game list from the last scan and the window's filters.
fn apply_filter(ui: &AppWindow) {
    ALL_CLIPS.with(|all| {
        let (clips, truncated) = &*all.borrow();
        let mut games: Vec<(String, usize)> = Vec::new();
        for clip in clips {
            let game = game_of(clip);
            match games.iter_mut().find(|(g, _)| *g == game) {
                Some(entry) => entry.1 += 1,
                None => games.push((game, 1)),
            }
        }
        games.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let index = ui.get_game_index().max(0) as usize;
        let chosen = index.checked_sub(1).and_then(|i| games.get(i)).map(|(g, _)| g.clone());
        let mut labels = vec![SharedString::from(format!("All games ({})", clips.len()))];
        labels.extend(games.iter().map(|(g, n)| SharedString::from(format!("{} ({n})", if g == "." { "Other" } else { g }))));
        ui.set_games(ModelRc::new(VecModel::from(labels)));
        let games: Vec<String> = games.into_iter().map(|(game, _)| game).collect();
        if GAMES.with(|shown| shown.replace(games.clone()) != games) {
            show_game_icons(ui);
        }
        ui.set_game_index(if chosen.is_some() { index as i32 } else { 0 });
        let (query, favourites) = (ui.get_query().to_string(), ui.get_favourites_only());
        let shown: Vec<&library::Clip> = clips.iter()
            .filter(|c| chosen.as_ref().map_or(true, |g| game_of(c) == *g))
            .filter(|c| library::matches(c, &query, favourites)).collect();
        let rows: Vec<ClipRow> = shown.iter().map(|c| ClipRow {
            name: c.name.clone().into(), folder: c.folder.clone().into(),
            date: chrono::DateTime::<chrono::Local>::from(c.modified).format("%d %b %Y %H:%M").to_string().into(),
            size: size_text(c.size).into(), path: c.path.display().to_string().into(), thumb: slint::Image::default(), favorite: c.favorite,
            selected: SELECTED.with(|s| s.borrow().contains(&c.path)), tags: c.tags.join(", ").into() }).collect();
        let note = format!("{} of {} clips{}", rows.len(), clips.len(), if *truncated { ", newest 10,000 scanned" } else { "" });
        let paths: Vec<std::path::PathBuf> = shown.iter().take(THUMBNAILS).map(|c| c.path.clone()).collect();
        CLIPS.with(|model| model.set_vec(rows));
        ui.set_clips(CLIPS.with(|model| ModelRc::from(model.clone())));
        ui.set_clips_note(note.into());
        let generation = REFRESH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        std::thread::spawn(move || load_thumbnails(paths, generation));
    });
}

/// Flips a clip's favourite in the shared database and in place, so the list keeps its thumbnails.
fn toggle_favourite(ui: &AppWindow, path: &std::path::Path) {
    let favorite = ALL_CLIPS.with(|all| all.borrow().0.iter().find(|c| c.path == path).map(|c| !c.favorite));
    let Some(favorite) = favorite else { return };
    if let Err(error) = library::Annotations::new(config::data_dir().join("clips.sqlite3")).set(path, None, Some(favorite)) {
        eprintln!("Could not save favourite for {}: {error}", path.display());
        return;
    }
    ALL_CLIPS.with(|all| all.borrow_mut().0.iter_mut().filter(|c| c.path == path).for_each(|c| c.favorite = favorite));
    if ui.get_favourites_only() {
        apply_filter(ui);
        return;
    }
    let key = SharedString::from(path.display().to_string());
    CLIPS.with(|clips| {
        use slint::Model;
        if let Some(row) = (0..clips.row_count()).find(|&i| clips.row_data(i).is_some_and(|c| c.path == key)) {
            let mut clip = clips.row_data(row).unwrap();
            clip.favorite = favorite;
            clips.set_row_data(row, clip);
        }
    });
}

/// Undo window for a delete. The file only goes to the Recycle Bin when it ends, or when another delete starts.
const UNDO_SECONDS: u64 = 6;

thread_local! {
    static PENDING: std::cell::RefCell<Option<std::path::PathBuf>> = std::cell::RefCell::new(None);
    static PENDING_TIMER: Timer = Timer::default();
}

fn delete_later(ui: &AppWindow, path: std::path::PathBuf) {
    if let Some(previous) = PENDING.with(|p| p.borrow_mut().take()) {
        recycle_in_background(previous, ui.as_weak());
    }
    ALL_CLIPS.with(|all| all.borrow_mut().0.retain(|c| c.path != path));
    apply_filter(ui);
    ui.set_pending_delete(path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default().into());
    PENDING.with(|p| *p.borrow_mut() = Some(path));
    let weak = ui.as_weak();
    PENDING_TIMER.with(|timer| timer.start(TimerMode::SingleShot, Duration::from_secs(UNDO_SECONDS), move || {
        if let Some(path) = PENDING.with(|p| p.borrow_mut().take()) {
            recycle_in_background(path, weak.clone());
        }
        if let Some(ui) = weak.upgrade() {
            ui.set_pending_delete("".into());
        }
    }));
}

fn recycle_in_background(path: std::path::PathBuf, ui: slint::Weak<AppWindow>) {
    std::thread::spawn(move || {
        if let Err(error) = recycle(&path) {
            eprintln!("Could not move {} to the Recycle Bin: {error}", path.display());
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_message(format!("{name} was not deleted: another app has it open. Close it and try again.").into());
                    ui.set_message_error(true);
                }
            });
        }
    });
}

/// Moves one file to the Recycle Bin with no prompts.
fn recycle(path: &std::path::Path) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW};
    let mut from = wide(&path.display().to_string());
    from.push(0); // the list ends with a second NUL
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16;
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.fAnyOperationsAborted != 0 { Err(format!("error {code}")) } else { Ok(()) }
}

thread_local! {
    static ALL_CLIPS: std::cell::RefCell<(Vec<library::Clip>, bool)> = std::cell::RefCell::new((Vec::new(), false));
    static CLIP_SCAN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Thumbnails for the newest clips only; the rest stay blank until a gallery view pages them in.
const THUMBNAILS: usize = 80;
static REFRESH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static CLIPS: Rc<VecModel<ClipRow>> = Rc::new(VecModel::default());
}

/// Makes (or reuses, shared with the Python app's DATA/thumbnails) each thumbnail, shrinks it off the
/// UI thread, and drops the work if a newer refresh started.
fn load_thumbnails(paths: Vec<std::path::PathBuf>, generation: usize) {
    let current = || REFRESH.load(std::sync::atomic::Ordering::SeqCst) == generation;
    let Ok((ffmpeg, _)) = clipnest::media::tools_path(&clipnest::media::chosen_folder(&config::data_dir())) else { return };
    let cache = config::data_dir().join("thumbnails");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    for path in paths {
        if !current() {
            return;
        }
        let Ok(file) = clipnest::join::thumbnail(&path, &ffmpeg, &cache, &cancel) else { continue };
        let Ok(picture) = image::open(&file) else { continue };
        let small = picture.thumbnail(214, 120).to_rgba8();
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(small.as_raw(), small.width(), small.height());
        let key = SharedString::from(path.display().to_string());
        let _ = slint::invoke_from_event_loop(move || {
            CLIPS.with(|clips| {
                use slint::Model;
                if let Some(row) = (0..clips.row_count()).find(|&i| clips.row_data(i).is_some_and(|c| c.path == key)) {
                    let mut clip = clips.row_data(row).unwrap();
                    clip.thumb = slint::Image::from_rgba8(buffer);
                    clips.set_row_data(row, clip);
                }
            });
        });
    }
}

const CORNERS: [&str; 4] = ["Top right", "Top left", "Bottom right", "Bottom left"];

thread_local! {
    static TOASTS: std::cell::RefCell<toast::Queue> = std::cell::RefCell::default();
    static TOAST_TIMER: Timer = Timer::default();
    /// Set while the notification window is created, for the window hook in select_backend.
    static MAKING_TOAST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The notification never takes focus (a fullscreen game would minimise), has no taskbar button and is left out of
/// recordings. Windows needs all three before the window first shows.
fn select_backend() -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
    slint::BackendSelector::new().with_winit_window_attributes_hook(|attributes| {
        if MAKING_TOAST.get() { attributes.with_active(false).with_content_protected(true).with_skip_taskbar(true) } else { attributes }
    }).select()
}

fn new_toast() -> Result<Toast, slint::PlatformError> {
    MAKING_TOAST.set(true);
    let toast = Toast::new();
    MAKING_TOAST.set(false);
    toast
}

/// Shows a notification in the chosen corner of the chosen screen, then the next one waiting.
fn show_toast(toast: &Toast, app: &Arc<App>, settings: &Settings, item: toast::Item) {
    let corner = text(settings, "notification_corner");
    let icon_only = text(settings, "notification_style") == "icon";
    toast.set_heading(item.title.into());
    toast.set_detail(item.detail.into());
    toast.set_tone(item.tone.as_str().into());
    toast.set_icon_only(icon_only);
    let screens = toast::screens();
    let active = clipnest::fullscreen::foreground_window().map(|w| w.device);
    if let Some(screen) = toast::pick(&screens, &text(settings, "notification_screen"), active.as_deref()) {
        let (width, height) = if icon_only { (48.0, 48.0) } else { (380.0, 76.0) };
        let size = ((width * screen.scale) as i32, (height * screen.scale) as i32);
        let (x, y) = toast::place(screen.area, size, &corner, screen.scale);
        // Moved first: arriving on a screen with another scale resizes the window.
        toast.window().set_position(slint::PhysicalPosition::new(x, y));
        toast.window().set_size(slint::PhysicalSize::new(size.0 as u32, size.1 as u32));
    }
    toast.set_slide(if corner.contains("left") { -1.0 } else { 1.0 });
    let _ = toast.window().with_winit_window(|window| window.set_cursor_hittest(false)); // clicks reach the game
    let _ = toast.show();
    toast.set_reveal(1.0); // slides and fades in (app.slint animates reveal)
    let (weak, app) = (toast.as_weak(), app.clone());
    let time = toast::duration(config::int(settings, "notification_seconds").unwrap_or(3), &item.tone);
    TOAST_TIMER.with(|timer| timer.start(TimerMode::SingleShot, time, move || {
        let Some(toast) = weak.upgrade() else { return };
        toast.set_reveal(0.0);
        // Hidden once the fade has drawn its last, empty frame, unless a newer notification showed meanwhile.
        let (weak, app) = (weak.clone(), app.clone());
        Timer::single_shot(Duration::from_millis(300), move || {
            if let Some(toast) = weak.upgrade().filter(|t| t.get_reveal() == 0.0) {
                let _ = toast.hide();
                if let Some(next) = TOASTS.with(|t| t.borrow_mut().finished()) {
                    let settings = app.settings.lock().unwrap().clone();
                    show_toast(&toast, &app, &settings, next);
                }
            }
        });
    }));
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(at) = args.iter().position(|a| a == "--snapshot") {
        return snapshot(&args[at + 1..]);
    }
    if args.iter().any(|a| a == "--ui-check") {
        return ui_check();
    }
    if args.iter().any(|a| a == "--toast-check") {
        return toast_check();
    }
    let data = config::data_dir();
    let _ = std::fs::create_dir_all(&data);
    log_to_file(&data);
    // A crash shows a message instead of the window vanishing; the default hook still writes it to the log.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        message_box("ClipNest error", r"ClipNest hit an internal error and has to close. Details are in %LOCALAPPDATA%\ClipNest\clipnest-rs.log.", MB_ICONERROR);
    }));
    if another_clipnest_running() {
        unsafe {
            MessageBoxW(std::ptr::null_mut(), wide("ClipNest is already running. Use its tray icon, or close it before starting this copy.").as_ptr(),
                        wide("ClipNest").as_ptr(), MB_ICONINFORMATION)
        };
        return Ok(());
    }
    // Held until exit, so the installer and other copies see this one running.
    let _mutex = unsafe { CreateMutexW(std::ptr::null(), 0, wide("Local\\ClipNest.Running").as_ptr()) };
    let startup = std::env::args().any(|a| a == autostart::STARTUP_FLAG);
    let settings = config::load_settings(&data);
    eprintln!("ClipNest {} starting; data {}", clipnest::VERSION, data.display());

    let (events, event_rx) = channel::<Event>();
    let app_events = events.clone();
    let mut paths = Paths::standard();
    paths.data = data.clone();
    let (engine, commands) = Engine::new(settings.clone(), paths, events);
    let runtime_ready = runtime::is_ready(&config::engine_dir());
    let (setup_done, setup_result) = channel::<bool>();
    std::thread::Builder::new().name("ClipNest engine".into()).spawn(move || {
        // Commands queue up meanwhile (auto start, hotkeys); they run once the runtime is in place.
        if runtime_ready || setup_result.recv().unwrap_or(false) {
            engine.run();
        }
    }).expect("engine thread");

    let ui = match select_backend().and_then(|()| AppWindow::new()) {
        Ok(ui) => ui,
        Err(error) => {
            message_box("Startup error", &format!("ClipNest could not open its window: {error}"), MB_ICONERROR);
            return Err(error);
        }
    };
    let toast = new_toast()?;
    CLASSIC.with(|c| *c.borrow_mut() = PALETTE_FIELDS.iter().map(|&f| (f, palette_color(&ui.global::<Palette>(), f))).collect());
    fill_settings(&ui, &settings);
    ui.set_ffmpeg_folder(media::chosen_folder(&data).into());
    let _ = show_theme(&ui, &toast, &text(&settings, "theme_file"));

    let hotkey_commands = commands.clone();
    let ptt_state: Arc<Mutex<Option<Arc<App>>>> = Arc::default();
    let ptt_app = ptt_state.clone();
    let hotkeys = Hotkeys::new(
        Arc::new(move |command| {
            let _ = hotkey_commands.send(if command == "save_replay" { Command::SaveReplay } else { Command::ToggleRecord });
        }),
        Arc::new(move |pressed| {
            if let Some(app) = ptt_app.lock().unwrap().as_ref() {
                app.mic(pressed);
            }
        }),
    );
    let app = Arc::new(App { settings: Mutex::new(settings.clone()), devices: Mutex::default(), commands: commands.clone(), hotkeys: Mutex::new(hotkeys), events: app_events });
    fill_devices(&ui, &Devices::default(), &settings);
    *ptt_state.lock().unwrap() = Some(app.clone());
    if let Err(e) = app.configure_hotkeys() {
        ui.set_message(e.into());
        ui.set_message_error(true);
    }
    let _system_events = SystemEvents::start(commands.clone()).map_err(|e| eprintln!("System events unavailable: {e}")).ok();
    let _ = autostart::sync(config::flag(&settings, "launch_at_login"));
    if config::flag(&settings, "auto_replay") {
        app.send(Command::AutoStart(AUTO_START_RETRIES));
    }

    // Window callbacks queue engine commands; the engine reports back as events.
    {
        let a = app.clone();
        ui.on_start_engine(move || a.send(Command::Connect));
        let a = app.clone();
        ui.on_toggle_replay(move || a.send(Command::ToggleReplay));
        let a = app.clone();
        ui.on_save_replay(move || a.send(Command::SaveReplay));
        let a = app.clone();
        ui.on_toggle_record(move || a.send(Command::ToggleRecord));
        let a = app.clone();
        ui.on_mic_mode_changed(move |index| {
            let mode = MIC_MODES.get(index as usize).copied().unwrap_or("Always on");
            a.settings.lock().unwrap().insert("mic_mode".into(), mode.into());
            let _ = a.configure_hotkeys();
            a.mic(false);
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_refresh_clips(move || refresh_clips(weak.clone(), &a.settings.lock().unwrap()));
        let weak = ui.as_weak();
        ui.on_filter_clips(move || {
            if let Some(ui) = weak.upgrade() {
                apply_filter(&ui);
            }
        });
        ui.on_open_clip(|path| {
            let _ = std::process::Command::new("explorer.exe").arg(path.as_str()).spawn();
        });
        ui.on_show_in_folder(|path| {
            let _ = std::process::Command::new("explorer.exe").arg(format!("/select,{}", path.as_str())).spawn();
        });
        let a = app.clone();
        ui.on_mic_gain_changed(move |volume| {
            a.settings.lock().unwrap().insert("mic_volume".into(), volume.into());
            a.mic(false);
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_capture_switched(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                ui.set_message("Stop recording before switching between screen and game capture.".into());
                ui.set_message_error(true);
                return;
            }
            let Some(target) = DIAL_TARGETS.get(index.max(0) as usize) else { return };
            HELD_TARGET.with(|h| h.set(Some((index, std::time::Instant::now()))));
            ui.set_capture_switch(index);
            let mut settings = a.settings.lock().unwrap().clone();
            settings.insert("capture_target".into(), (*target).into());
            // Capture settings apply only while replay is stopped, so replay stops around the change.
            let restart = ui.get_connected() && ui.get_replay();
            if restart {
                a.send(Command::ToggleReplay);
            }
            a.send(Command::Apply(settings));
            if restart {
                a.send(Command::ToggleReplay);
            }
        });
        let weak = ui.as_weak();
        ui.on_open_game(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_game_index(index);
            ui.set_page(1);
            apply_filter(&ui);
        });
        let weak = ui.as_weak();
        let toast_weak = toast.as_weak();
        let a = app.clone();
        ui.on_load_theme(move || {
            let (Some(ui), Some(toast)) = (weak.upgrade(), toast_weak.upgrade()) else { return };
            let current = text(&a.settings.lock().unwrap(), "theme_file");
            if let Some(path) = choose_theme_file(&current) {
                select_theme(&ui, &toast, &a, &path);
            }
        });
        let weak = ui.as_weak();
        let toast_weak = toast.as_weak();
        let a = app.clone();
        ui.on_reload_theme(move || {
            let (Some(ui), Some(toast)) = (weak.upgrade(), toast_weak.upgrade()) else { return };
            let current = text(&a.settings.lock().unwrap(), "theme_file");
            select_theme(&ui, &toast, &a, &current);
        });
        let weak = ui.as_weak();
        let toast_weak = toast.as_weak();
        let a = app.clone();
        ui.on_builtin_theme(move || {
            let (Some(ui), Some(toast)) = (weak.upgrade(), toast_weak.upgrade()) else { return };
            select_theme(&ui, &toast, &a, "");
        });
        let weak = ui.as_weak();
        ui.on_select_clip(move |path, on| {
            let Some(ui) = weak.upgrade() else { return };
            let path = std::path::PathBuf::from(path.as_str());
            let first = SELECTED.with(|s| {
                let mut selected = s.borrow_mut();
                if on { selected.insert(path.clone()); } else { selected.remove(&path); }
                selected.len()
            });
            if on && first == 1 {
                // As the Python dialog: the first clip's tags are the starting text.
                let tags = ALL_CLIPS.with(|all| all.borrow().0.iter().find(|c| c.path == path).map(|c| c.tags.join(", ")).unwrap_or_default());
                ui.set_tags_edit(tags.into());
            }
            ui.set_selected_count(first as i32);
            set_row(&path, |row| row.selected = on);
        });
        let weak = ui.as_weak();
        ui.on_clear_selection(move || {
            let Some(ui) = weak.upgrade() else { return };
            SELECTED.with(|s| s.borrow_mut().clear());
            ui.set_selected_count(0);
            apply_filter(&ui);
        });
        let weak = ui.as_weak();
        ui.on_save_tags(move || {
            let Some(ui) = weak.upgrade() else { return };
            save_tags(&ui);
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_combine_selected(move || {
            let Some(ui) = weak.upgrade() else { return };
            combine_selected(&ui, &a);
        });
        wire_editor(&ui, &app);
        let weak = ui.as_weak();
        ui.on_toggle_favourite(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            toggle_favourite(&ui, std::path::Path::new(path.as_str()));
        });
        let weak = ui.as_weak();
        ui.on_delete_clip(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            delete_later(&ui, std::path::PathBuf::from(path.as_str()));
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_undo_delete(move || {
            let Some(ui) = weak.upgrade() else { return };
            PENDING.with(|p| p.borrow_mut().take());
            ui.set_pending_delete("".into());
            refresh_clips(weak.clone(), &a.settings.lock().unwrap());
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_apply_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = edited_settings(&ui, &a.settings.lock().unwrap(), &a.devices.lock().unwrap());
            a.send(Command::Apply(settings));
        });
        let a = app.clone();
        ui.on_refresh_devices(move || a.send(Command::RefreshDevices));
        let a = app.clone();
        ui.on_reconnect_capture(move || a.send(Command::RecoverCapture("Manual capture reconnect".into())));
        ui.on_open_data_folder(|| {
            let _ = std::process::Command::new("explorer.exe").arg(config::data_dir()).spawn();
        });
        wire_register_game(&ui, &app);
        // Shows the choices on the page, applied or not, even while notifications are off.
        let (weak, toast_weak) = (ui.as_weak(), toast.as_weak());
        let a = app.clone();
        ui.on_preview_notification(move || {
            let (Some(ui), Some(toast)) = (weak.upgrade(), toast_weak.upgrade()) else { return };
            let settings = edited_settings(&ui, &a.settings.lock().unwrap(), &a.devices.lock().unwrap());
            show_toast(&toast, &a, &settings, toast::Item { title: "Clip saved".into(), detail: "Your highlight is ready to edit".into(), tone: "saved".into() });
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_choose_ffmpeg_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(folder) = choose_folder_dialog("Choose the folder containing FFmpeg and FFprobe") {
                apply_ffmpeg_folder(&ui, &a, Some(&folder));
            }
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_clear_ffmpeg_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            apply_ffmpeg_folder(&ui, &a, None);
        });
        let weak = ui.as_weak();
        ui.on_recording_size_changed(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(&(width, height)) = RECORDING_SIZES.get(index as usize) {
                ui.set_recording_width(width.to_string().into());
                ui.set_recording_height(height.to_string().into());
            }
        });
        let weak = ui.as_weak();
        ui.on_select_recording_track(move |slot, source| {
            let Some(ui) = weak.upgrade() else { return };
            let indices = ui.get_recording_track_indices();
            if (0..indices.row_count() as i32).contains(&slot) && source >= 0 {
                indices.set_row_data(slot as usize, source);
            }
        });
    }

    // Engine events to the window, on the UI thread.
    {
        let weak = ui.as_weak();
        let toast_weak = toast.as_weak();
        let a = app.clone();
        std::thread::Builder::new().name("ClipNest events".into()).spawn(move || {
            for event in event_rx {
                let (weak, toast_weak, a) = (weak.clone(), toast_weak.clone(), a.clone());
                let done = matches!(event, Event::ShutdownDone(_));
                let _ = slint::invoke_from_event_loop(move || {
                    let (Some(ui), Some(toast)) = (weak.upgrade(), toast_weak.upgrade()) else { return };
                    apply_event(&ui, &toast, &a, event);
                });
                if done {
                    let _ = slint::invoke_from_event_loop(|| { let _ = slint::quit_event_loop(); });
                    break;
                }
            }
        }).expect("events thread");
    }

    // The tray menu matches the Python app's: Show, Save replay, Start/stop recording, Exit.
    let menu = Menu::new();
    let (show, save, record, exit) = (MenuItem::new("Show ClipNest", true, None), MenuItem::new("Save replay", true, None),
                                      MenuItem::new("Start / stop recording", true, None), MenuItem::new("Exit", true, None));
    let _ = menu.append_items(&[&show, &save, &record, &exit]);
    let icon_path = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("clipnest.ico")))
        .filter(|p| p.is_file()).unwrap_or_else(|| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/clipnest.ico")));
    let tray = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("ClipNest")
        .with_icon(tray_icon::Icon::from_path(&icon_path, Some((32, 32))).map_err(|e| slint::PlatformError::Other(e.to_string()))?)
        .build().map_err(|e| slint::PlatformError::Other(e.to_string()))?;
    let (show_id, save_id, record_id, exit_id) = (show.id().clone(), save.id().clone(), record.id().clone(), exit.id().clone());
    let menu_timer = Timer::default();
    {
        let weak = ui.as_weak();
        let a = app.clone();
        menu_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == show_id {
                    if let Some(ui) = weak.upgrade() {
                        let _ = ui.show();
                    }
                } else if event.id == save_id {
                    a.send(Command::SaveReplay);
                } else if event.id == record_id {
                    a.send(Command::ToggleRecord);
                } else if event.id == exit_id {
                    a.send(Command::Shutdown);
                }
            }
        });
    }

    // Closing the window keeps ClipNest in the tray when asked; otherwise it finishes files and exits.
    {
        let a = app.clone();
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if config::flag(&a.settings.lock().unwrap(), "close_to_tray") {
                return slint::CloseRequestResponse::HideWindow;
            }
            // During setup the engine is not running yet: closing cancels the download, and setup then quits.
            if SETUP_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
                SETUP_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Finishing recordings and closing the recorder...".into());
            }
            a.send(Command::Shutdown);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    // First-time setup shows its progress in the window, even when Windows started ClipNest at sign-in.
    if !startup || !runtime_ready {
        ui.show()?;
    }
    if !runtime_ready {
        start_runtime_setup(&ui, data.clone(), setup_done);
    }
    refresh_clips(ui.as_weak(), &settings);
    slint::run_event_loop_until_quit()?;
    drop(tray);
    app.hotkeys.lock().unwrap().close();
    eprintln!("ClipNest closed");
    Ok(())
}

thread_local! {
    /// The last active app other than ClipNest, as the engine reports it.
    static LAST_APP: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// The folder that app's clips go to.
    static LAST_CATEGORY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// The app whose folder name is being typed; the active app may change meanwhile.
    static REGISTERING: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// "Register game folder", as in Python: names the folder for clips of the last active app.
fn wire_register_game(ui: &AppWindow, app: &Arc<App>) {
    let weak = ui.as_weak();
    ui.on_start_register_game(move || {
        let Some(ui) = weak.upgrade() else { return };
        let exe = LAST_APP.with(|a| a.borrow().clone());
        let Some(name) = std::path::Path::new(&exe).file_name() else {
            ui.set_message("Start the engine, focus the game, then return here.".into());
            ui.set_message_error(true);
            return;
        };
        ui.set_register_name("".into());
        ui.set_register_app(name.to_string_lossy().into_owned().into());
        REGISTERING.with(|r| *r.borrow_mut() = exe.clone());
    });
    let weak = ui.as_weak();
    ui.on_cancel_register_game(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_register_app("".into());
        }
    });
    let (weak, a) = (ui.as_weak(), app.clone());
    ui.on_register_game(move || {
        let Some(ui) = weak.upgrade() else { return };
        let name = ui.get_register_name().trim().to_string();
        if name.is_empty() {
            return;
        }
        let exe = REGISTERING.with(|r| r.borrow().clone());
        // Kept in the window's settings too, or the next Apply would send the list without this game.
        if let Some(games) = a.settings.lock().unwrap().entry("games").or_insert_with(|| serde_json::json!({})).as_object_mut() {
            games.insert(exe.to_lowercase(), name.clone().into());
        }
        a.send(Command::MapGame(exe, name));
        ui.set_register_app("".into());
    });
}

fn apply_event(ui: &AppWindow, toast: &Toast, app: &Arc<App>, event: Event) {
    match event {
        Event::State(state) => {
            let connected = state["connected"].as_bool().unwrap_or(false);
            ui.set_connected(connected);
            ui.set_replay(state["replay"].as_bool().unwrap_or(false));
            ui.set_recording(state["recording"].as_bool().unwrap_or(false));
            ui.set_saving(state["saving"].as_bool().unwrap_or(false));
            if let Some(timecode) = state["timecode"].as_str() {
                ui.set_timecode(timecode.into());
            }
            if let Some(exe) = state["app"]["exe"].as_str() {
                LAST_APP.with(|a| *a.borrow_mut() = exe.to_string());
                LAST_CATEGORY.with(|c| *c.borrow_mut() = state["app"]["category"].as_str().unwrap_or_default().to_string());
            }
            let game = state["game"].as_str().or(state["app"]["category"].as_str()).unwrap_or("Desktop");
            ui.set_game(game.into());
            ui.set_dial_title(match state["app"]["category"].as_str() {
                Some(category) if !category.is_empty() => format!("Saving to {category}"),
                _ => "Capture".to_string(),
            }.into());
            let settings = app.settings.lock().unwrap();
            show_capture_switch(ui, state["capture_target"].as_str().unwrap_or(&text(&settings, "capture_target")));
            ui.set_capture_line(format!("{} · {} fps · {}", state["capture_target"].as_str().unwrap_or("display"),
                                        text(&settings, "fps"), text(&settings, "encoder")).into());
            let status = if !connected {
                "Recorder offline. Start the engine to begin.".to_string()
            } else if state["replay"].as_bool().unwrap_or(false) {
                format!("Instant replay is keeping the last {} seconds. Press {} to save a clip.", text(&settings, "replay_seconds"), text(&settings, "replay_key"))
            } else {
                "Engine ready. Start replay to begin buffering.".to_string()
            };
            ui.set_status(status.into());
        }
        Event::Message(text) => {
            ui.set_message(text.into());
            ui.set_message_error(false);
        }
        Event::Error(text) => {
            eprintln!("Error: {text}");
            // As the Python window's show_error: errors also notify, except the two that bring their own notification.
            let lower = text.to_lowercase();
            if !lower.contains("stopped with error") && !lower.contains("native recorder connection lost") {
                apply_event(ui, toast, app, Event::Notification { title: "ClipNest needs attention".into(), detail: text.clone(), tone: "error".into() });
            }
            ui.set_message(text.into());
            ui.set_message_error(true);
        }
        Event::Notification { title, detail, tone } => {
            let settings = app.settings.lock().unwrap().clone();
            if settings.get("notifications_enabled").and_then(Value::as_bool).unwrap_or(true) {
                let item = toast::Item { title, detail, tone };
                if let Some(item) = TOASTS.with(|t| t.borrow_mut().push(item, std::time::Instant::now())) {
                    show_toast(toast, app, &settings, item);
                }
            }
        }
        Event::Meters(levels) => {
            ui.set_mic_level(levels.get(MIC).and_then(Value::as_f64).unwrap_or(0.0) as f32);
            ui.set_desktop_level(levels.get(DESKTOP).and_then(Value::as_f64).unwrap_or(0.0) as f32);
        }
        Event::Saved(path) => {
            let folder = std::path::Path::new(&path).parent().and_then(|p| p.file_name()).unwrap_or_default().to_string_lossy().into_owned();
            // Only while that game is still the active app: its program supplies the icon.
            let exe = LAST_APP.with(|a| Some(a.borrow().clone())).filter(|_| LAST_CATEGORY.with(|c| *c.borrow() == folder));
            if let Some(Err(error)) = exe.map(|exe| icons::remember_captured(&config::data_dir(), &folder, &exe)) {
                eprintln!("Game icon not remembered: {error}");
            }
            refresh_clips(ui.as_weak(), &app.settings.lock().unwrap());
        }
        Event::Applied(settings) => {
            let previous = std::mem::replace(&mut *app.settings.lock().unwrap(), settings.clone());
            fill_settings(ui, &settings);
            fill_devices(ui, &app.devices.lock().unwrap(), &settings);
            if previous.get("output") != settings.get("output") || previous.get("storage_limit_gb") != settings.get("storage_limit_gb") {
                refresh_clips(ui.as_weak(), &settings);
            }
            if let Err(e) = app.configure_hotkeys() {
                ui.set_message(e.into());
                ui.set_message_error(true);
            }
            if let Err(e) = autostart::sync(config::flag(&settings, "launch_at_login")) {
                ui.set_message(e.into());
                ui.set_message_error(true);
            }
        }
        Event::Devices(found) => {
            let mut devices = app.devices.lock().unwrap();
            *devices = Devices { monitors: items(&found["monitors"]), monitor_property: found["monitor_property"].as_str().map(String::from),
                                 windows: items(&found["windows"]), mics: items(&found["microphones"]), outputs: items(&found["outputs"]),
                                 audio_apps: items(&found["audio_apps"]) };
            // Device refreshes can arrive while the user is editing an audio choice.
            let (application, tracks) = recording_audio_values(ui);
            let mut displayed = app.settings.lock().unwrap().clone();
            displayed.insert("app_audio".into(), application.into());
            displayed.insert("audio_tracks".into(), serde_json::json!(tracks));
            fill_devices(ui, &devices, &displayed);
        }
        Event::ShutdownDone(_) => {
            let _ = ui.hide();
            let _ = toast.hide();
        }
    }
}


// Themes. A theme file recolours the window's palette by role, may name the Dial layout, and may name a font.

/// Palette fields, in app.slint's order.
const PALETTE_FIELDS: [&str; 24] = ["ground", "sidebar", "panel", "raised", "text", "bright", "muted", "faint", "accent", "accent-hover",
    "on-accent", "recording", "recording-edge", "error-fill", "hover", "track", "button-hover", "disabled", "row-hover", "thumb",
    "toast", "toast-edge", "card", "border"];


thread_local! {
    static CLASSIC: std::cell::RefCell<Vec<(&'static str, slint::Color)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn hex(color: &str) -> slint::Color {
    let value = u32::from_str_radix(color.trim_start_matches('#'), 16).unwrap_or(0);
    slint::Color::from_rgb_u8((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

/// `a` moved toward `b` by `t` (0..1).
fn mix(a: slint::Color, b: slint::Color, t: f32) -> slint::Color {
    let step = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    slint::Color::from_rgb_u8(step(a.red(), b.red()), step(a.green(), b.green()), step(a.blue(), b.blue()))
}

/// Each palette field from the theme's roles: the same meaning the Python app gives its colours.
fn themed_colors(theme: &theme::Theme) -> Vec<(&'static str, slint::Color)> {
    let role = |name: &str| hex(&theme.colors[name]);
    let white = slint::Color::from_rgb_u8(255, 255, 255);
    vec![
        ("ground", role("background")), ("sidebar", role("surface")), ("panel", role("raised")), ("raised", role("border")),
        ("text", role("text")), ("bright", role("text")), ("muted", role("muted")), ("faint", mix(role("muted"), role("background"), 0.35)),
        ("accent", role("accent")), ("accent-hover", role("accent_hover")), ("on-accent", role("accent_text")),
        ("recording", role("danger")), ("recording-edge", mix(role("danger_hover"), white, 0.4)), ("error-fill", role("danger_hover")),
        ("hover", mix(role("surface"), role("raised"), 0.5)), ("track", role("background")),
        ("button-hover", mix(role("border"), role("text"), 0.12)), ("disabled", role("surface")), ("row-hover", role("border")),
        ("thumb", role("surface")), ("toast", role("raised")), ("toast-edge", role("border")), ("card", role("background")),
        ("border", role("border")),
    ]
}

fn palette_color(p: &Palette, field: &str) -> slint::Color {
    match field {
        "ground" => p.get_ground(), "sidebar" => p.get_sidebar(), "panel" => p.get_panel(), "raised" => p.get_raised(),
        "text" => p.get_text(), "bright" => p.get_bright(), "muted" => p.get_muted(), "faint" => p.get_faint(),
        "accent" => p.get_accent(), "accent-hover" => p.get_accent_hover(), "on-accent" => p.get_on_accent(),
        "recording" => p.get_recording(), "recording-edge" => p.get_recording_edge(), "error-fill" => p.get_error_fill(),
        "hover" => p.get_hover(), "track" => p.get_track(), "button-hover" => p.get_button_hover(), "disabled" => p.get_disabled(),
        "row-hover" => p.get_row_hover(), "thumb" => p.get_thumb(), "toast" => p.get_toast(), "toast-edge" => p.get_toast_edge(),
        "card" => p.get_card(), "border" => p.get_border(),
        _ => unreachable!("unknown palette field {field}"),
    }
}

fn set_palette_color(p: &Palette, field: &str, c: slint::Color) {
    match field {
        "ground" => p.set_ground(c), "sidebar" => p.set_sidebar(c), "panel" => p.set_panel(c), "raised" => p.set_raised(c),
        "text" => p.set_text(c), "bright" => p.set_bright(c), "muted" => p.set_muted(c), "faint" => p.set_faint(c),
        "accent" => p.set_accent(c), "accent-hover" => p.set_accent_hover(c), "on-accent" => p.set_on_accent(c),
        "recording" => p.set_recording(c), "recording-edge" => p.set_recording_edge(c), "error-fill" => p.set_error_fill(c),
        "hover" => p.set_hover(c), "track" => p.set_track(c), "button-hover" => p.set_button_hover(c), "disabled" => p.set_disabled(c),
        "row-hover" => p.set_row_hover(c), "thumb" => p.set_thumb(c), "toast" => p.set_toast(c), "toast-edge" => p.set_toast_edge(c),
        "card" => p.set_card(c), "border" => p.set_border(c),
        _ => unreachable!("unknown palette field {field}"),
    }
}

/// Recolours the window and the notification (each has its own copy of the palette) and switches the layout.
/// None is the built-in Classic look.
fn apply_theme(ui: &AppWindow, toast: &Toast, theme: Option<&theme::Theme>, font: &str) {
    let colors = theme.map(themed_colors).unwrap_or_else(|| CLASSIC.with(|c| c.borrow().clone()));
    for palette in [ui.global::<Palette>(), toast.global::<Palette>()] {
        for (field, color) in &colors {
            set_palette_color(&palette, field, *color);
        }
        palette.set_font(font.into());
    }
    let dial = theme.is_some_and(|t| t.layout == "dial");
    if dial != ui.get_dial() && ui.get_page() == 1 {
        ui.set_page(0); // the Dial opens clips from its game menu, the Classic layout from its own button
    }
    ui.set_dial(dial);
}

/// Reads a theme and loads its font, if it names one; returns the theme and the font's family name.
fn load_theme(file: &str) -> Result<(theme::Theme, String), String> {
    use slint::fontique_012::{fontique, shared_collection};
    let path = std::path::Path::new(file);
    let theme = theme::load(path)?;
    let Some(name) = &theme.font else { return Ok((theme, String::new())) };
    let data = std::fs::read(path.with_file_name(name)).map_err(|e| format!("Could not read {name}: {e}"))?;
    // Loading the same file again finds the family it already has.
    let mut fonts = shared_collection();
    let family = fonts.register_fonts(fontique::Blob::new(Arc::new(data)), None).first()
        .and_then(|(id, _)| fonts.family_name(*id).map(String::from))
        .ok_or_else(|| format!("{name} is not a font ClipNest can read."))?;
    Ok((theme, family))
}

/// The line under "Color theme file", and the theme to show. A theme that fails to load keeps the built-in look.
fn show_theme(ui: &AppWindow, toast: &Toast, file: &str) -> Result<(), String> {
    if file.is_empty() {
        apply_theme(ui, toast, None, "");
        ui.set_theme_line("Built-in ClipNest colors".into());
        ui.set_theme_error(false);
        return Ok(());
    }
    match load_theme(file) {
        Ok((theme, font)) => {
            apply_theme(ui, toast, Some(&theme), &font);
            ui.set_theme_line(format!("{} ({file})", theme.name).into());
            ui.set_theme_error(false);
            Ok(())
        }
        Err(error) => {
            apply_theme(ui, toast, None, "");
            ui.set_theme_line(format!("{file}: {error}").into());
            ui.set_theme_error(true);
            Err(error)
        }
    }
}

/// Shows a theme and saves the choice; a theme that does not load keeps the current look and setting.
fn select_theme(ui: &AppWindow, toast: &Toast, app: &Arc<App>, file: &str) {
    if !file.is_empty() {
        if let Err(error) = load_theme(file) {
            ui.set_message(format!("Theme not loaded: {error}").into());
            ui.set_message_error(true);
            message_box("Theme could not be loaded", &error, MB_ICONWARNING);
            return;
        }
    }
    let _ = show_theme(ui, toast, file);
    let mut settings = app.settings.lock().unwrap().clone();
    settings.insert("theme_file".into(), file.into());
    app.send(Command::Apply(settings));
}

/// The Windows open-file dialog for a theme, starting in the current theme's folder.
fn choose_theme_file(current: &str) -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut buffer = vec![0u16; 1024];
    let filter: Vec<u16> = "ClipNest themes (*.json)\0*.json\0".encode_utf16().chain([0]).collect();
    let folder = std::path::Path::new(current).parent().filter(|p| p.is_dir()).map(|p| wide(&p.display().to_string()));
    let title = wide("Load a ClipNest theme");
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.lpstrInitialDir = folder.as_ref().map_or(std::ptr::null(), |f| f.as_ptr());
    dialog.hwndOwner = owner();
    dialog.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

/// `clipnest --snapshot <folder> [theme.json]`: draws every page and the notification with sample data into JPEG
/// files, using Slint's software renderer. It starts no engine or recorder and reads no user settings, so it is
/// safe to run while the installed ClipNest records; it is how the UI gets checked without opening a window.
/// Windows drawn by Slint's software renderer into memory instead of on screen, for --snapshot and --ui-check.
/// Every window the app creates is kept, in creation order.
struct Offscreen(std::cell::RefCell<Vec<Rc<slint::platform::software_renderer::MinimalSoftwareWindow>>>);

impl slint::platform::Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        self.0.borrow_mut().push(window.clone());
        Ok(window)
    }
}

fn offscreen() -> Result<Rc<Offscreen>, slint::PlatformError> {
    struct Shared(Rc<Offscreen>);
    impl slint::platform::Platform for Shared {
        fn create_window_adapter(&self) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            self.0.create_window_adapter()
        }
    }
    let platform = Rc::new(Offscreen(Default::default()));
    slint::platform::set_platform(Box::new(Shared(platform.clone()))).map_err(|e| slint::PlatformError::Other(e.to_string()))?;
    Ok(platform)
}

/// Lets animations settle, then draws the window at this size.
fn draw(window: &slint::platform::software_renderer::MinimalSoftwareWindow, width: u32, height: u32) -> image::RgbImage {
    window.set_size(slint::PhysicalSize::new(width, height));
    for _ in 0..40 {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(10));
    }
    window.request_redraw();
    let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
    window.draw_if_needed(|renderer| { renderer.render(&mut pixels, width as usize); });
    image::RgbImage::from_raw(width, height, pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect()).expect("buffer size")
}

/// `clipnest --toast-check`: shows two notifications for about a second each on the real desktop and checks what no
/// headless test can: focus stays where it was, clicks pass through, and screen capture does not see them.
fn toast_check() -> Result<(), slint::PlatformError> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };
    fn window(toast: &Toast) -> HWND {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        toast.window().with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as HWND,
            _ => std::ptr::null_mut(),
        }).unwrap_or(std::ptr::null_mut())
    }
    /// Pixels across the middle of the notification, as screen capture sees them.
    fn pixels(hwnd: HWND) -> (windows_sys::Win32::Foundation::RECT, Vec<u32>) {
        unsafe {
            let mut r = std::mem::zeroed();
            GetWindowRect(hwnd, &mut r);
            let screen = GetDC(std::ptr::null_mut());
            let row = (1..12).map(|i| GetPixel(screen, r.left + (r.right - r.left) * i / 12, (r.top + r.bottom) / 2)).collect();
            ReleaseDC(std::ptr::null_mut(), screen);
            (r, row)
        }
    }
    select_backend()?;
    let toast = new_toast()?;
    let mut settings = config::defaults();
    settings.insert("notification_corner".into(), "Bottom left".into());
    let app = Arc::new(App { settings: Mutex::new(settings.clone()), devices: Mutex::default(), commands: channel().0,
                             hotkeys: Mutex::new(Hotkeys::new(Arc::new(|_| {}), Arc::new(|_| {}))), events: channel().0 });
    let (weak, before) = (toast.as_weak(), std::cell::Cell::new((0usize, Vec::new())));
    let (step, failed) = (std::cell::Cell::new(0), Rc::new(std::cell::Cell::new(0)));
    let failures = failed.clone();
    let check = move |what: &str, ok: bool, detail: String| {
        println!("{} {what} ({detail})", if ok { "PASS" } else { "FAIL" });
        failures.set(failures.get() + i32::from(!ok));
    };
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(900), move || {
        let toast = weak.unwrap();
        let hwnd = window(&toast);
        let (style, at) = if step.get() < 4 { ("pill", step.get()) } else { ("icon", step.get() - 4) };
        let protect = |on| { let _ = toast.window().with_winit_window(|w| w.set_content_protected(on)); };
        match at {
            0 => {
                settings.insert("notification_style".into(), style.into());
                before.set((unsafe { GetForegroundWindow() } as usize, Vec::new()));
                show_toast(&toast, &app, &settings, toast::Item { title: "Clip saved".into(), detail: "Notification check".into(), tone: "saved".into() });
            }
            1 => unsafe {
                let (rect, hidden) = pixels(hwnd);
                let (foreground, _) = before.take();
                let now = GetForegroundWindow();
                check(&format!("{style}: focus stays on the active app"), now != hwnd && now as usize == foreground, format!("{foreground:#x} -> {now:?}"));
                let style_bits = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                check(&format!("{style}: clicks pass through"), style_bits & (WS_EX_TRANSPARENT | WS_EX_LAYERED) == WS_EX_TRANSPARENT | WS_EX_LAYERED, format!("{style_bits:#x}"));
                let mut affinity = 0;
                GetWindowDisplayAffinity(hwnd, &mut affinity);
                check(&format!("{style}: kept out of recordings"), affinity == 0x11, format!("affinity {affinity:#x}"));
                println!("{style} at {},{} {}x{}", rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top);
                before.set((foreground, hidden));
                protect(false);
            },
            2 => {
                // With protection off, capture sees the notification: it really is drawn, and really was left out.
                let (_, shown) = pixels(hwnd);
                let (foreground, hidden) = before.take();
                let changed = shown.iter().zip(&hidden).filter(|(a, b)| a != b).count();
                check(&format!("{style}: visible on screen, absent from capture"), changed * 2 > shown.len(), format!("{changed} of {} samples differ", shown.len()));
                before.set((foreground, hidden));
                protect(true);
                let _ = toast.hide();
                toast.set_reveal(0.0);
            }
            _ if style == "icon" => { let _ = slint::quit_event_loop(); }
            _ => {}
        }
        step.set(step.get() + 1);
    });
    slint::run_event_loop_until_quit()?;
    if failed.get() > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn snapshot(args: &[String]) -> Result<(), slint::PlatformError> {
    use slint::platform::software_renderer::MinimalSoftwareWindow;
    let folder = std::path::PathBuf::from(args.first().ok_or_else(|| slint::PlatformError::Other("--snapshot needs a folder".into()))?);
    let _ = std::fs::create_dir_all(&folder);
    let platform = offscreen()?;
    let ui = AppWindow::new()?;
    let toast = Toast::new()?;
    let (window, toast_window) = { let w = platform.0.borrow(); (w[0].clone(), w[1].clone()) };
    CLASSIC.with(|c| *c.borrow_mut() = PALETTE_FIELDS.iter().map(|&f| (f, palette_color(&ui.global::<Palette>(), f))).collect());

    let mut settings = config::defaults();
    settings.insert("output".into(), r"D:\Clips".into());
    fill_settings(&ui, &settings);
    ui.set_connected(true);
    ui.set_replay(true);
    ui.set_status("Instant replay is keeping the last 90 seconds. Press Ctrl+Shift+F10 to save a clip.".into());
    ui.set_game("Fortnite".into());
    ui.set_dial_title("Saving to Fortnite".into());
    ui.set_capture_line("display · 60 fps · NVIDIA H.264".into());
    ui.set_mic_level(0.45);
    ui.set_desktop_level(0.7);
    ui.set_free_space("956 GB".into());
    ui.set_used_fraction(0.48);
    ui.set_storage_line("214 clips · 61.2 GB · 956 GB free".into());
    ui.set_games(ModelRc::new(VecModel::from(["All games (214)", "Fortnite (120)", "Crab Champions (64)", "VALORANT (30)"]
        .map(SharedString::from).to_vec())));
    GAMES.with(|games| *games.borrow_mut() = ["Fortnite", "Crab Champions", "VALORANT"].map(String::from).to_vec());
    show_game_icons(&ui);
    let rows: Vec<ClipRow> = [("Fortnite 2026-12-08 21-14-03.mp4", "Fortnite", true), ("Crab Champions 2026-12-06 19-02-41.mp4", "Crab Champions", false),
                              ("VALORANT 2026-12-01 22-40-17.mp4", "VALORANT", false)]
        .iter().map(|(name, folder, favorite)| ClipRow { name: (*name).into(), folder: (*folder).into(), date: "08 Dec 2026 21:14".into(),
            size: "48.2 MB".into(), path: (*name).into(), thumb: slint::Image::default(), favorite: *favorite,
            selected: *favorite || name.starts_with("Crab"), tags: if *favorite { "clutch, ace".into() } else { "".into() } }).collect();
    ui.set_clips(ModelRc::new(VecModel::from(rows)));
    ui.set_clips_note("3 of 214 clips".into());
    ui.set_register_app("cs2.exe".into());
    ui.set_selected_count(2);
    ui.set_tags_edit("clutch, ace".into());
    ui.set_editor_name("Fortnite 2026-12-08 21-14-03.mp4".into());
    ui.set_editor_loaded(true);
    ui.set_duration(42.0);
    ui.set_playhead(12.4);
    ui.set_trim_start(3.2);
    ui.set_trim_end(38.0);
    ui.set_playhead_text(editor::timecode(12.4).into());
    ui.set_trim_text("Start 0:03.20 · End 0:38.00 · 34.80 s".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![TrackRow { title: "Game".into(), include: true, gain: 100, muted: 0 },
        TrackRow { title: "Microphone".into(), include: true, gain: 150, muted: 2 }, TrackRow { title: "Discord".into(), include: false, gain: 100, muted: 0 }])));
    ui.set_wave_track(1);
    ui.set_wave(ModelRc::new(VecModel::from((0..240).map(|i| (i as f32 * 0.37).sin().abs() * 0.8 + 0.1).collect::<Vec<f32>>())));
    ui.set_mute_spans(ModelRc::new(VecModel::from(vec![Span { start: 0.2, end: 0.3 }, Span { start: 0.6, end: 0.66 }])));
    ui.set_wave_sel_a(0.45);
    ui.set_wave_sel_b(0.52);
    ui.set_mute_text("Microphone muted: 0:08.40–0:12.60, 0:25.20–0:27.72".into());
    ui.set_crop_index(2);
    ui.set_crop_x(0.34);
    ui.set_crop_w(0.32);
    ui.set_crop_h(1.0);
    ui.set_export_folder(r"D:\Clips\Exports".into());
    show_presets(&ui);
    ui.set_clip_hdr(true);
    ui.set_remix(true);
    ui.set_recent_names(ModelRc::new(VecModel::from(vec![SharedString::from("Recent clips...")])));
    show_encoders(&ui);
    ui.set_export_encoder_index(6);
    ui.set_export_bitrate("20000".into());
    ui.set_export_estimate("About 83.1 MB for 34.8 s".into());
    ui.set_pending_delete("Fortnite 2026-12-08 21-02-55.mp4".into());
    toast.set_heading("Clip saved".into());
    toast.set_detail("Fortnite 2026-12-08 21-14-03.mp4".into());
    toast.set_tone("saved".into());
    toast.set_reveal(1.0);

    let save = |window: &MinimalSoftwareWindow, width: u32, height: u32, name: &str| {
        let path = folder.join(name);
        match draw(window, width, height).save_with_format(&path, image::ImageFormat::Jpeg) {
            Ok(()) => println!("{}", path.display()),
            Err(error) => eprintln!("Could not save {}: {error}", path.display()),
        }
    };
    let themes: Vec<(&str, String)> = std::iter::once(("classic", String::new()))
        .chain(args.get(1).map(|file| ("theme", file.clone()))).collect();
    for (look, file) in themes {
        if let Err(error) = show_theme(&ui, &toast, &file) {
            eprintln!("Theme not loaded: {error}");
        }
        for (page, name) in [(0, "capture"), (1, "clips"), (2, "settings"), (3, "editor")] {
            ui.set_page(page);
            save(&window, 1120, 720, &format!("{look}-{name}.jpg"));
        }
        // Tall enough for everything that normally scrolls.
        ui.set_editor_tab(2);
        save(&window, 1120, 1100, &format!("{look}-editor-export.jpg"));
        ui.set_editor_tab(0);
        ui.set_page(2);
        save(&window, 1120, 1900, &format!("{look}-settings-all.jpg"));
        toast.set_icon_only(false);
        save(&toast_window, 380, 76, &format!("{look}-toast.jpg"));
        toast.set_icon_only(true);
        save(&toast_window, 48, 48, &format!("{look}-toast-icon.jpg"));
    }
    Ok(())
}


/// ClipNest's window when called from its UI thread, so dialogs open over it and block only it; none otherwise.
/// A dialog without an owner could open behind the window and freeze it unseen (found in the live test).
fn owner() -> windows_sys::Win32::Foundation::HWND {
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow() }
}

fn message_box(title: &str, text: &str, icon: u32) {
    unsafe { MessageBoxW(owner(), wide(text).as_ptr(), wide(title).as_ptr(), icon) };
}

static SETUP_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SETUP_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Downloads the recorder runtime in the background, with progress in the window. The engine starts when it is
/// ready; a failure explains itself and closes ClipNest, which retries on the next launch (as bootstrap.py did).
fn start_runtime_setup(ui: &AppWindow, data: std::path::PathBuf, done: Sender<bool>) {
    SETUP_RUNNING.store(true, std::sync::atomic::Ordering::SeqCst);
    ui.set_status("Preparing the recorder runtime. Internet is needed once; existing OBS installations are not changed.".into());
    let weak = ui.as_weak();
    std::thread::Builder::new().name("ClipNest setup".into()).spawn(move || {
        let progress_ui = weak.clone();
        let progress = move |line: String| {
            eprintln!("Setup: {line}");
            let weak = progress_ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_message(line.into());
                    ui.set_message_error(false);
                }
            });
        };
        let result = runtime::setup(&data, &config::engine_dir(), &progress, &SETUP_CANCEL);
        SETUP_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = done.send(result.is_ok());
        let _ = slint::invoke_from_event_loop(move || match result {
            Ok(()) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_status("Recorder offline. Start the engine to begin.".into());
                }
            }
            Err(error) if SETUP_CANCEL.load(std::sync::atomic::Ordering::SeqCst) => {
                eprintln!("Setup cancelled: {error}");
                let _ = slint::quit_event_loop();
            }
            Err(error) => {
                eprintln!("First setup failed: {error}");
                message_box("ClipNest setup failed", &format!("The recorder runtime could not be prepared: {error}\n\n\
                    Check your connection and launch ClipNest to retry. Details are in %LOCALAPPDATA%\\ClipNest\\clipnest-rs.log."), MB_ICONERROR);
                let _ = slint::quit_event_loop();
            }
        });
    }).expect("setup thread");
}


// Ticked clips: tags and Combine, after the Python gallery (desktop.py and join_dialog.py).

thread_local! {
    static SELECTED: std::cell::RefCell<std::collections::BTreeSet<std::path::PathBuf>> = std::cell::RefCell::new(Default::default());
}

/// Changes one visible row in place, so the list keeps its thumbnails and scroll position.
fn set_row(path: &std::path::Path, change: impl FnOnce(&mut ClipRow)) {
    let key = SharedString::from(path.display().to_string());
    CLIPS.with(|clips| {
        use slint::Model;
        if let Some(row) = (0..clips.row_count()).find(|&i| clips.row_data(i).is_some_and(|c| c.path == key)) {
            let mut clip = clips.row_data(row).unwrap();
            change(&mut clip);
            clips.set_row_data(row, clip);
        }
    });
}

/// Replaces the tags on every ticked clip, as the Python "Clip tags" dialog does.
fn save_tags(ui: &AppWindow) {
    let tags: Vec<String> = ui.get_tags_edit().split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
    let paths: Vec<std::path::PathBuf> = SELECTED.with(|s| s.borrow().iter().cloned().collect());
    let annotations = library::Annotations::new(config::data_dir().join("clips.sqlite3"));
    for path in &paths {
        if let Err(error) = annotations.set(path, Some(&tags), None) {
            message_box("Clip annotations", &error, MB_ICONWARNING);
            return;
        }
        ALL_CLIPS.with(|all| all.borrow_mut().0.iter_mut().filter(|c| &c.path == path).for_each(|c| c.tags = tags.clone()));
        set_row(path, |row| row.tags = tags.join(", ").into());
    }
    ui.set_message(format!("Tags saved on {} clip{}.", paths.len(), if paths.len() == 1 { "" } else { "s" }).into());
    ui.set_message_error(false);
}

static COMBINING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Combines the ticked clips in the background, oldest first, next to the first clip. The result arrives as a
/// notification; the new clip appears in the list when it is saved.
fn combine_selected(ui: &AppWindow, app: &Arc<App>) {
    let notify = |title: &str, detail: &str, tone: &str| {
        let _ = app.events.send(Event::Notification { title: title.into(), detail: detail.into(), tone: tone.into() });
    };
    if COMBINING.load(std::sync::atomic::Ordering::SeqCst) {
        notify("Already combining clips", "Wait for the current combine to finish.", "error");
        return;
    }
    let paths: Vec<std::path::PathBuf> = SELECTED.with(|s| s.borrow().iter().cloned().collect());
    if paths.len() < 2 {
        ui.set_message("Tick two or more clips first.".into());
        ui.set_message_error(true);
        return;
    }
    let Ok((ffmpeg, ffprobe)) = clipnest::media::tools_path(&clipnest::media::chosen_folder(&config::data_dir())) else {
        notify("Clips not combined", "FFmpeg was not found. Set the FFmpeg folder first.", "error");
        return;
    };
    let (encoder, bitrate) = {
        let settings = app.settings.lock().unwrap();
        (text(&settings, "encoder"), config::int(&settings, "bitrate").unwrap_or(20000))
    };
    COMBINING.store(true, std::sync::atomic::Ordering::SeqCst);
    ui.set_combining(true);
    notify(&format!("Combining {} clips", paths.len()), "Oldest first, saved next to the first clip", "");
    let events = app.events.clone();
    let app = app.clone();
    let weak = ui.as_weak();
    std::thread::Builder::new().name("ClipNest combine".into()).spawn(move || {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut last = u32::MAX;
        let progress_events = events.clone();
        let result = clipnest::join::combine_clips(&paths, &ffmpeg, &ffprobe, &encoder, bitrate, &cancel, &mut |percent| {
            if percent != last {
                last = percent;
                let _ = progress_events.send(Event::Message(format!("Combining clips: {percent}%")));
            }
        });
        COMBINING.store(false, std::sync::atomic::Ordering::SeqCst);
        let send = |title: &str, detail: String, tone: &str| {
            let _ = events.send(Event::Notification { title: title.into(), detail, tone: tone.into() });
        };
        match result {
            Ok(path) => {
                eprintln!("Combined {} clips into {}", paths.len(), path.display());
                app.export_beep();
                send("Clips combined", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "saved");
                let _ = events.send(Event::Message(format!("Combined clip saved: {}", path.display())));
                let _ = events.send(Event::Saved(path.display().to_string()));
            }
            Err(error) => {
                eprintln!("Combine failed: {error}");
                send("Clips not combined", error, "error");
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_combining(false);
                SELECTED.with(|s| s.borrow_mut().clear());
                ui.set_selected_count(0);
                apply_filter(&ui);
            }
        });
    }).expect("combine thread");
}


// The editor (page 3): one clip at a time. Codex's player decodes the frame under the playhead; the export runs
// media::export_clip on its own thread, like the Python editor's Job.

struct EditorState {
    path: std::path::PathBuf,
    info: media::Info,
    tracks: Vec<editor::Track>,
    player: clipnest::player::Player,
    /// Playing with sound; None while paused or scrubbing.
    playback: Option<clipnest::playback::Playback>,
    /// Stream index -> muted (start, end) in clip seconds.
    mutes: std::collections::HashMap<i64, Vec<(f64, f64)>>,
    /// A crop box dragged on the picture, in source pixels; used when the crop choice is Custom.
    custom_crop: Option<(i64, i64, i64, i64)>,
}

/// The crop list's "Custom (drag on the picture)" entry, after editor::CROPS.
const CUSTOM_CROP: i32 = editor::CROPS.len() as i32;

thread_local! {
    static EDITOR: std::cell::RefCell<Option<EditorState>> = const { std::cell::RefCell::new(None) };
    static PREVIEW_TIMER: Timer = Timer::default();
}
static EXPORT_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The quick presets, then the saved ones (shared with the Python editor through editor.json).
fn preset_list() -> Vec<(String, editor::Choice)> {
    editor::quick_presets().into_iter().map(|(n, c)| (n.to_string(), c))
        .chain(editor::saved_presets(&editor::read_prefs(&config::data_dir()))).collect()
}

/// The selected preset's name, empty for "Custom / last used".
fn preset_name(ui: &AppWindow) -> String {
    (ui.get_preset_index() as usize).checked_sub(1).and_then(|i| preset_list().into_iter().nth(i)).map(|(name, _)| name).unwrap_or_default()
}

fn show_presets(ui: &AppWindow) {
    let names: Vec<SharedString> = std::iter::once("Custom / last used".to_string()).chain(preset_list().into_iter().map(|(n, _)| n))
        .map(SharedString::from).collect();
    ui.set_preset_names(ModelRc::new(VecModel::from(names)));
    ui.set_preset_index(0);
}

/// Opens a track's waveform (worked out off the UI thread) to mute parts of it.
fn open_waveform(ui: &AppWindow, row: i32) {
    ui.set_wave_track(row);
    ui.set_wave(ModelRc::default());
    ui.set_wave_sel_a(-1.0);
    ui.set_wave_sel_b(-1.0);
    show_mutes(ui);
    let Ok((ffmpeg, _)) = media::tools_path(&media::chosen_folder(&config::data_dir())) else { return };
    let Some((info, index)) = EDITOR.with(|e| e.borrow().as_ref().and_then(|e| Some((e.info.clone(), e.tracks.get(row as usize)?.index)))) else { return };
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let peaks = clipnest::join::waveform(&info, index, &ffmpeg, &std::sync::atomic::AtomicBool::new(false), 240);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_wave_track() != row {
                return;
            }
            match peaks {
                Ok(peaks) => ui.set_wave(ModelRc::new(VecModel::from(peaks))),
                Err(error) => ui.set_mute_text(format!("The waveform could not be read: {error}").into()),
            }
        });
    });
}

/// The open track's muted parts, over its waveform and as a line of text.
fn show_mutes(ui: &AppWindow) {
    let duration = (ui.get_duration() as f64).max(0.001);
    let (title, ranges) = EDITOR.with(|e| e.borrow().as_ref().and_then(|e| {
        let track = e.tracks.get(ui.get_wave_track().max(0) as usize)?;
        Some((track.title.clone(), e.mutes.get(&track.index).cloned().unwrap_or_default()))
    })).unwrap_or_default();
    let spans: Vec<Span> = ranges.iter().map(|(a, b)| Span { start: (a / duration) as f32, end: (b / duration) as f32 }).collect();
    ui.set_mute_spans(ModelRc::new(VecModel::from(spans)));
    let parts: Vec<String> = ranges.iter().map(|(a, b)| format!("{}–{}", editor::timecode(*a), editor::timecode(*b))).collect();
    ui.set_mute_text(if parts.is_empty() {
        format!("{title}: drag across the waveform, then mute the selection.")
    } else {
        format!("{title} muted: {}", parts.join(", "))
    }.into());
}

/// The Windows save dialog, starting at `suggested`; None when cancelled.
fn save_file_dialog(suggested: &std::path::Path, extension: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW};
    let mut buffer: Vec<u16> = suggested.display().to_string().encode_utf16().collect();
    buffer.resize(1024, 0);
    let filter: Vec<u16> = format!("{} (*.{extension})\0*.{extension}\0", extension.to_uppercase()).encode_utf16().chain([0]).collect();
    let (title, default_ext) = (wide("Export clip"), wide(extension));
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.lpstrDefExt = default_ext.as_ptr();
    dialog.hwndOwner = owner();
    dialog.Flags = OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR; // replacing is asked separately, as the Python editor does
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..end])))
}

/// The Windows folder picker; None when cancelled.
fn choose_folder_dialog(title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW};
    let title = wide(title);
    let mut info: BROWSEINFOW = unsafe { std::mem::zeroed() };
    info.lpszTitle = title.as_ptr();
    info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    info.hwndOwner = owner();
    let list = unsafe { SHBrowseForFolderW(&info) };
    if list.is_null() {
        return None;
    }
    let mut path = vec![0u16; 1024];
    let ok = unsafe { SHGetPathFromIDListW(list, path.as_mut_ptr()) } != 0;
    unsafe { CoTaskMemFree(list as _) };
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    ok.then(|| std::path::PathBuf::from(String::from_utf16_lossy(&path[..end])))
}

fn apply_ffmpeg_folder(ui: &AppWindow, app: &App, folder: Option<&std::path::Path>) {
    if ui.get_exporting() || ui.get_combining() || ui.get_playing() {
        ui.set_message("Wait for the current clip operation to finish before changing FFmpeg.".into());
        ui.set_message_error(true);
        return;
    }
    if folder.is_some_and(|path| media::tools_in(path).is_none()) {
        ui.set_message("Choose a folder containing both ffmpeg.exe and ffprobe.exe.".into());
        ui.set_message_error(true);
        return;
    }
    let data = config::data_dir();
    let mut prefs = editor::read_prefs(&data);
    let selected = folder.map(|path| path.display().to_string()).unwrap_or_default();
    if folder.is_some() {
        prefs.insert("ffmpeg_folder".into(), selected.clone().into());
    } else {
        prefs.remove("ffmpeg_folder");
    }
    match editor::write_prefs(&data, &prefs) {
        Ok(()) => {
            ui.set_ffmpeg_folder(selected.into());
            ui.set_message("FFmpeg preference saved.".into());
            ui.set_message_error(false);
            refresh_clips(ui.as_weak(), &app.settings.lock().unwrap());
        }
        Err(error) => {
            ui.set_message(format!("Could not save the FFmpeg folder: {error}").into());
            ui.set_message_error(true);
        }
    }
}

fn ask_yes_no(title: &str, text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO};
    unsafe { MessageBoxW(owner(), wide(text).as_ptr(), wide(title).as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

/// What each encoder that failed "Check encoders" reported; empty until a check has run.
static ENCODER_ERRORS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Stream copy first, then every encoder the export knows and no check has found broken.
fn export_encoders() -> Vec<&'static str> {
    let broken = ENCODER_ERRORS.lock().unwrap();
    std::iter::once(media::COPY).chain(media::ENCODERS.iter().map(|(label, _)| *label)
        .filter(|label| !broken.iter().any(|(name, _)| name == label))).collect()
}

fn show_encoders(ui: &AppWindow) {
    ui.set_export_encoders(ModelRc::new(VecModel::from(export_encoders().into_iter().map(SharedString::from).collect::<Vec<_>>())));
}

/// Selects an export encoder, or the CPU one when it cannot be used here; false then.
fn select_encoder(ui: &AppWindow, wanted: &str) -> bool {
    let encoders = export_encoders();
    let found = encoders.iter().position(|e| *e == wanted);
    ui.set_export_encoder_index(found.or_else(|| encoders.iter().position(|e| *e == "CPU H.264")).unwrap_or(0) as i32);
    found.is_some()
}

/// Lists only the encoders that passed, keeping the selected one if it did. Returns the line for the user.
fn encoders_checked(ui: &AppWindow, available: &[String], errors: Vec<(String, String)>) -> String {
    let selected = export_encoders().get(ui.get_export_encoder_index().max(0) as usize).copied().unwrap_or(media::COPY);
    let failed: Vec<String> = errors.iter().map(|(name, _)| name.clone()).collect();
    *ENCODER_ERRORS.lock().unwrap() = errors;
    show_encoders(ui);
    let kept = select_encoder(ui, selected);
    let mut line = format!("Available: {}.", if available.is_empty() { "none".into() } else { available.join(", ") });
    if !failed.is_empty() {
        line += &format!(" Unavailable: {}. See Diagnostics for details.", failed.join(", "));
    }
    if !kept {
        line += &format!(" {selected} was selected, so the export now uses CPU H.264.");
    }
    line
}

/// "Check encoders": really encodes two frames with each, as listing an encoder does not prove the GPU has it.
fn check_encoders(ui: &AppWindow) {
    let (ffmpeg, _) = match media::tools_path(&media::chosen_folder(&config::data_dir())) {
        Ok(tools) => tools,
        Err(error) => {
            ui.set_message(error.into());
            ui.set_message_error(true);
            return;
        }
    };
    ui.set_checking_encoders(true);
    ui.set_message("Testing encoders with two frames each...".into());
    ui.set_message_error(false);
    let weak = ui.as_weak();
    std::thread::Builder::new().name("ClipNest encoder check".into()).spawn(move || {
        let result = media::available_encoders(&ffmpeg, None);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_checking_encoders(false);
            let line = result.map(|(available, errors)| {
                // In the export list's order.
                let errors = media::ENCODERS.iter().filter_map(|(label, _)| errors.get(*label).map(|e| (label.to_string(), e.clone()))).collect();
                let line = encoders_checked(&ui, &available, errors);
                ui.invoke_export_changed();
                line
            });
            ui.set_message_error(line.is_err());
            ui.set_message(line.unwrap_or_else(|error| error).into());
        });
    }).expect("encoder check thread");
}

fn encoder_diagnostics() {
    let ffmpeg = media::tools_path(&media::chosen_folder(&config::data_dir())).map_or_else(|error| error, |(ffmpeg, _)| ffmpeg.display().to_string());
    let errors: Vec<String> = ENCODER_ERRORS.lock().unwrap().iter().map(|(name, error)| format!("{name}:\n{}", error.trim())).collect();
    let errors = if errors.is_empty() { "No encoder errors recorded. Run Check encoders again.".into() } else { errors.join("\n\n") };
    message_box("Encoder diagnostics", &format!("This is the editor's FFmpeg check, separate from the working recorder. Ctrl+C copies this text.\n\n\
        FFmpeg: {ffmpeg}\n\n{errors}"), MB_ICONINFORMATION);
}

fn wire_editor(ui: &AppWindow, app: &Arc<App>) {
    show_encoders(ui);
    let weak = ui.as_weak();
    ui.on_check_encoders(move || {
        if let Some(ui) = weak.upgrade() {
            check_encoders(&ui);
        }
    });
    ui.on_encoder_diagnostics(encoder_diagnostics);
    let labels = |list: Vec<&str>| ModelRc::new(VecModel::from(list.into_iter().map(SharedString::from).collect::<Vec<_>>()));
    ui.set_resolution_names(labels(editor::RESOLUTIONS.iter().map(|(l, _)| *l).collect()));
    ui.set_fps_names(labels(editor::FRAME_RATES.iter().map(|(l, _)| *l).collect()));
    ui.set_export_folder(library::export_folder(&config::data_dir(), std::path::Path::new(&text(&app.settings.lock().unwrap(), "output")))
        .display().to_string().into());
    show_presets(ui);
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_apply_preset(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Some((name, choice)) = preset_list().into_iter().nth((index - 1).max(0) as usize).filter(|_| index > 0) else { return };
        let position = |found: Option<usize>| found.unwrap_or(0) as i32;
        if !select_encoder(&ui, &choice.encoder) {
            ui.set_message(format!("{} is not available here, so CPU H.264 is selected.", choice.encoder).into());
            ui.set_message_error(true);
        }
        ui.set_export_bitrate(choice.bitrate.to_string().into());
        ui.set_resolution_index(position(editor::RESOLUTIONS.iter().position(|(_, r)| *r == choice.resolution)));
        ui.set_fps_index(position(editor::FRAME_RATES.iter().position(|(_, f)| *f == choice.fps)));
        if !name.starts_with("Quick: ") {
            ui.set_preset_name(name.into());
        }
        if editor::size_limit(&preset_name(&ui)) > 0 {
            // What Discord plays in the chat: H.264 in MP4, in SDR. Only the first audio track would be heard.
            ui.set_export_format_index(0);
            ui.set_hdr_index(0);
            ui.set_remix(true);
            ui.invoke_remix_changed();
        }
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    ui.on_save_preset(move || {
        let Some(ui) = weak.upgrade() else { return };
        let name = ui.get_preset_name().trim().to_string();
        let choice = editor::Choice {
            encoder: export_encoders().get(ui.get_export_encoder_index().max(0) as usize).copied().unwrap_or(media::COPY).into(),
            bitrate: ui.get_export_bitrate().trim().parse().unwrap_or(0),
            resolution: editor::RESOLUTIONS.get(ui.get_resolution_index().max(0) as usize).and_then(|(_, r)| *r),
            fps: editor::FRAME_RATES.get(ui.get_fps_index().max(0) as usize).map_or(0, |(_, f)| *f),
        };
        if name.is_empty() || name.starts_with("Quick: ") || editor::valid_choice(&editor::choice_value(&choice)).is_none() {
            ui.set_message("Name the preset, and use a bitrate from 1,000 to 200,000 Kbps.".into());
            ui.set_message_error(true);
            return;
        }
        let data = config::data_dir();
        let mut prefs = editor::read_prefs(&data);
        let presets = prefs.entry("export_presets").or_insert_with(|| serde_json::json!({}));
        if !presets.is_object() {
            *presets = serde_json::json!({});
        }
        presets.as_object_mut().unwrap().insert(name.clone(), editor::choice_value(&choice));
        match editor::write_prefs(&data, &prefs) {
            Ok(()) => {
                show_presets(&ui);
                if let Some(at) = preset_list().iter().position(|(n, _)| *n == name) {
                    ui.set_preset_index(at as i32 + 1);
                }
                ui.set_message(format!("Preset \"{name}\" saved.").into());
                ui.set_message_error(false);
            }
            Err(error) => message_box("Export preset", &format!("The preset could not be saved: {error}"), MB_ICONWARNING),
        }
    });
    let weak = ui.as_weak();
    ui.on_delete_preset(move || {
        let Some(ui) = weak.upgrade() else { return };
        let name = ui.get_preset_name().trim().to_string();
        let data = config::data_dir();
        let mut prefs = editor::read_prefs(&data);
        let removed = prefs.get_mut("export_presets").and_then(|p| p.as_object_mut()).and_then(|p| p.remove(&name)).is_some();
        if !removed {
            ui.set_message("Type or pick the name of a saved preset to delete it.".into());
            ui.set_message_error(true);
            return;
        }
        if let Err(error) = editor::write_prefs(&data, &prefs) {
            message_box("Export preset", &format!("The preset could not be deleted: {error}"), MB_ICONWARNING);
            return;
        }
        ui.set_preset_name("".into());
        show_presets(&ui);
        ui.set_message(format!("Preset \"{name}\" deleted.").into());
        ui.set_message_error(false);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_filters_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        show_crop(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_reset_filters(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_crop_index(0);
        ui.set_brightness(100);
        ui.set_contrast(100);
        ui.set_saturation(100);
        show_crop(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    ui.on_pick_wave_track(move |index| {
        if let Some(ui) = weak.upgrade() {
            open_waveform(&ui, index);
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_mute_selection(move || {
        let Some(ui) = weak.upgrade() else { return };
        let (a_frac, b_frac, duration) = (ui.get_wave_sel_a() as f64, ui.get_wave_sel_b() as f64, ui.get_duration() as f64);
        EDITOR.with(|e| {
            if let Some(editor) = e.borrow_mut().as_mut() {
                if let Some(track) = editor.tracks.get(ui.get_wave_track().max(0) as usize) {
                    editor::add_mute(editor.mutes.entry(track.index).or_default(), a_frac * duration, b_frac * duration);
                }
            }
        });
        ui.set_wave_sel_a(-1.0);
        ui.set_wave_sel_b(-1.0);
        show_mutes(&ui);
        show_tracks(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_clear_mutes(move || {
        let Some(ui) = weak.upgrade() else { return };
        EDITOR.with(|e| {
            if let Some(editor) = e.borrow_mut().as_mut() {
                if let Some(index) = editor.tracks.get(ui.get_wave_track().max(0) as usize).map(|t| t.index) {
                    editor.mutes.remove(&index);
                }
            }
        });
        show_mutes(&ui);
        show_tracks(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    ui.on_choose_export_folder(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Some(folder) = choose_folder_dialog("Default export folder") else { return };
        let data = config::data_dir();
        let mut prefs = editor::read_prefs(&data);
        prefs.insert("export_folder".into(), folder.display().to_string().into());
        match editor::write_prefs(&data, &prefs) {
            Ok(()) => ui.set_export_folder(folder.display().to_string().into()),
            Err(error) => message_box("Default export folder", &format!("The folder could not be saved: {error}"), MB_ICONWARNING),
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_preview_export(move || {
        if let Some(ui) = weak.upgrade() {
            preview_export(&ui, &a);
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_open_recent(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let path = editor::recent(&editor::read_prefs(&config::data_dir())).into_iter().nth((index - 1).max(0) as usize).filter(|_| index > 0);
        match path.map(std::path::PathBuf::from) {
            Some(path) if path.is_file() => open_editor(&ui, &a, path),
            Some(path) => {
                ui.set_message(format!("{} is no longer there.", path.display()).into());
                ui.set_message_error(true);
                ui.set_recent_index(0);
            }
            None => {}
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_remix_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_remix() {
            EDITOR.with(|e| {
                if let Some(editor) = e.borrow_mut().as_mut() {
                    for row in editor::remix_unticks(&editor.tracks) {
                        editor.tracks[row].include = false;
                    }
                }
            });
        }
        show_tracks(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    ui.on_step_frame(move |direction| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(fps) = EDITOR.with(|e| e.borrow().as_ref().map(|e| editor::frame_rate(&e.info.video))) else { return };
        seek(&ui, editor::frame_step(ui.get_playhead() as f64, fps, direction as i64, ui.get_duration() as f64));
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_crop_dragged(move |x, y, w, h| {
        let Some(ui) = weak.upgrade() else { return };
        let dragged = EDITOR.with(|e| {
            let mut editor = e.borrow_mut();
            let editor = editor.as_mut()?;
            let size = (editor.info.video["width"].as_i64()?, editor.info.video["height"].as_i64()?);
            let crop = editor::dragged_crop((x as f64, y as f64, w as f64, h as f64), size)?;
            editor.custom_crop = Some(crop);
            Some(())
        });
        if dragged.is_some() {
            ui.set_crop_index(CUSTOM_CROP);
        }
        show_crop(&ui); // a click puts the earlier box back
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_edit_clip(move |path| {
        if let Some(ui) = weak.upgrade() {
            open_editor(&ui, &a, std::path::PathBuf::from(path.as_str()));
        }
    });
    let weak = ui.as_weak();
    ui.on_close_editor(move || {
        let Some(ui) = weak.upgrade() else { return };
        EDITOR.with(|e| e.borrow_mut().take());
        PREVIEW_TIMER.with(|t| t.stop());
        ui.set_playing(false);
        ui.set_preview(slint::Image::default());
        ui.set_editor_loaded(false);
        ui.set_page(1);
    });
    let weak = ui.as_weak();
    ui.on_scrub(move |time| {
        if let Some(ui) = weak.upgrade() {
            seek(&ui, time as f64);
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_set_start(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_trim_start(ui.get_playhead().min(ui.get_trim_end() - 0.1).max(0.0));
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_set_end(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_trim_end(ui.get_playhead().max(ui.get_trim_start() + 0.1).min(ui.get_duration()));
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_track_include(move |index, on| {
        let Some(ui) = weak.upgrade() else { return };
        EDITOR.with(|e| e.borrow_mut().as_mut().and_then(|e| e.tracks.get_mut(index as usize)).map(|t| t.include = on));
        show_tracks(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_track_gain(move |index, percent| {
        let Some(ui) = weak.upgrade() else { return };
        EDITOR.with(|e| e.borrow_mut().as_mut().and_then(|e| e.tracks.get_mut(index as usize)).map(|t| t.gain = percent as f64 / 100.0));
        show_tracks(&ui);
        show_export(&ui, &a);
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_export_changed(move || {
        if let Some(ui) = weak.upgrade() {
            leave_size_limit(&ui, &a);
            show_export(&ui, &a);
        }
    });
    let weak = ui.as_weak();
    let a = app.clone();
    ui.on_export_clip(move || {
        if let Some(ui) = weak.upgrade() {
            start_export(&ui, &a);
        }
    });
    ui.on_cancel_export(|| EXPORT_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst));
    let weak = ui.as_weak();
    ui.on_go_to_start(move || {
        if let Some(ui) = weak.upgrade() {
            seek(&ui, ui.get_trim_start() as f64);
        }
    });
    let weak = ui.as_weak();
    ui.on_go_to_end(move || {
        if let Some(ui) = weak.upgrade() {
            seek(&ui, ui.get_trim_end() as f64);
        }
    });
    let weak = ui.as_weak();
    ui.on_toggle_play(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_playing() {
            stop_playback(&ui);
            return;
        }
        let (playhead, duration) = (ui.get_playhead() as f64, ui.get_duration() as f64);
        start_playback(&ui, if playhead >= duration - 0.05 { 0.0 } else { playhead }, duration);
    });
    let weak = ui.as_weak();
    ui.on_play_selection(move || {
        let Some(ui) = weak.upgrade() else { return };
        start_playback(&ui, ui.get_trim_start() as f64, ui.get_trim_end() as f64);
    });
}

/// Plays from..to with every included track mixed at its gain, as it will export.
fn start_playback(ui: &AppWindow, from: f64, to: f64) {
    stop_playback(ui);
    let Ok((ffmpeg, _)) = media::tools_path(&media::chosen_folder(&config::data_dir())) else { return };
    let result = EDITOR.with(|e| {
        let mut editor = e.borrow_mut();
        let editor = editor.as_mut()?;
        let size = |key: &str| editor.info.video[key].as_u64().unwrap_or(0) as u32;
        let options = clipnest::playback::Options {
            from, to, hdr: media::is_hdr(&editor.info.video), source_size: (size("width"), size("height")), max_width: 960,
            audio: editor.tracks.iter().filter(|t| t.include).map(|t| (t.index, t.gain)).collect(),
        };
        Some(clipnest::playback::Playback::start(&ffmpeg, &editor.path, options).map(|p| editor.playback = Some(p)))
    });
    match result {
        Some(Ok(())) => ui.set_playing(true),
        Some(Err(error)) => {
            ui.set_message(format!("Could not play the clip: {error}").into());
            ui.set_message_error(true);
        }
        None => {}
    }
}

fn stop_playback(ui: &AppWindow) {
    EDITOR.with(|e| {
        if let Some(editor) = e.borrow_mut().as_mut() {
            editor.playback = None;
        }
    });
    ui.set_playing(false);
}

/// Grows the window to give the editor room (1480 x 940 at most), never past the screen's work area, and keeps it on screen.
fn fit_editor(ui: &AppWindow) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut RECT as *mut _, 0) } == 0 {
        return;
    }
    let window = ui.window();
    let scale = window.scale_factor();
    let now = window.size().to_logical(scale);
    let width = now.width.max(1480f32.min((area.right - area.left) as f32 / scale - 40.0));
    let height = now.height.max(940f32.min((area.bottom - area.top) as f32 / scale - 40.0));
    if (width, height) == (now.width, now.height) {
        return;
    }
    window.set_size(slint::LogicalSize::new(width, height));
    let (w, h) = ((width * scale) as i32, (height * scale) as i32);
    let at = window.position();
    let x = at.x.min(area.right - w).max(area.left);
    let y = at.y.min(area.bottom - h).max(area.top);
    window.set_position(slint::PhysicalPosition::new(x, y));
}

/// Opens a clip: probes it off the UI thread, then starts its preview at the first frame.
fn open_editor(ui: &AppWindow, app: &Arc<App>, path: std::path::PathBuf) {
    EDITOR.with(|e| e.borrow_mut().take());
    PREVIEW_TIMER.with(|t| t.stop());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    ui.set_page(3);
    fit_editor(ui);
    ui.set_editor_name(name.clone().into());
    ui.set_editor_loaded(false);
    ui.set_editor_status("Opening the clip...".into());
    ui.set_preview(slint::Image::default());
    ui.set_tracks(ModelRc::default());
    ui.set_duration(0.0);
    ui.set_trim_start(0.0);
    ui.set_trim_end(0.0);
    // Filters and muted parts belong to one clip; presets and the export folder stay.
    ui.set_crop_index(0);
    ui.set_crop_w(0.0);
    ui.set_brightness(100);
    ui.set_contrast(100);
    ui.set_saturation(100);
    ui.set_wave_track(-1);
    ui.set_remix(false);
    ui.set_upscale(false);
    ui.set_clip_hdr(false);
    ui.set_hdr_index(0);
    show_presets(ui);
    show_recent(ui);
    {
        let settings = app.settings.lock().unwrap();
        select_encoder(ui, &text(&settings, "encoder"));
        ui.set_export_bitrate(text(&settings, "bitrate").into());
    }
    let Ok((ffmpeg, ffprobe)) = media::tools_path(&media::chosen_folder(&config::data_dir())) else {
        ui.set_editor_status("FFmpeg was not found, so clips cannot be opened. Set the FFmpeg folder first.".into());
        return;
    };
    let weak = ui.as_weak();
    let a = app.clone();
    std::thread::spawn(move || {
        let probed = media::probe(&path, &ffprobe, None);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                editor_opened(&ui, &a, path, &name, probed, ffmpeg);
            }
        });
    });
}

/// The probed clip goes into the editor: preview, tracks, filters and the recent list. Split from open_editor so the
/// headless UI check can open a clip without an event loop.
fn editor_opened(ui: &AppWindow, a: &Arc<App>, path: std::path::PathBuf, name: &str, probed: Result<media::Info, String>,
                 ffmpeg: std::path::PathBuf) {
    if ui.get_page() != 3 || ui.get_editor_name().as_str() != name {
        return; // another clip was opened, or the editor closed, meanwhile
    }
    let info = match probed {
        Ok(info) => info,
        Err(error) => {
            ui.set_editor_status(format!("Could not open the clip: {error}").into());
            return;
        }
    };
    let player = match clipnest::player::Player::new(ffmpeg, path.clone(), media::is_hdr(&info.video), 960) {
        Ok(player) => player,
        Err(error) => {
            ui.set_editor_status(format!("Could not start the preview: {error}").into());
            return;
        }
    };
    ui.set_duration(info.duration as f32);
    ui.set_trim_start(0.0);
    ui.set_trim_end(info.duration as f32);
    let tracks = editor::tracks(&info);
    let size = |key: &str| info.video[key].as_f64().unwrap_or(0.0);
    ui.set_source_aspect(if size("height") > 0.0 { (size("width") / size("height")) as f32 } else { 16.0 / 9.0 });
    ui.set_clip_hdr(media::is_hdr(&info.video));
    let data = config::data_dir();
    let mut prefs = editor::read_prefs(&data);
    editor::push_recent(&mut prefs, &path);
    if let Err(error) = editor::write_prefs(&data, &prefs) {
        eprintln!("Recent clips could not be saved: {error}");
    }
    show_recent(&ui);
    EDITOR.with(|e| *e.borrow_mut() = Some(EditorState { path, info, tracks, player, playback: None, mutes: Default::default(), custom_crop: None }));
    show_crop(&ui);
    let preview = ui.as_weak();
    PREVIEW_TIMER.with(|t| t.start(TimerMode::Repeated, Duration::from_millis(15), move || {
        let Some(ui) = preview.upgrade() else { return };
        // While playing, playback's frames and clock drive the preview and the playhead.
        let played = EDITOR.with(|e| {
            let mut editor = e.borrow_mut();
            let editor = editor.as_mut()?;
            let playback = editor.playback.as_ref()?;
            let (frame, position, done) = (playback.take_frame(), playback.position(), playback.finished());
            if done {
                editor.playback = None;
            }
            Some((frame, position, done))
        });
        if let Some((frame, position, done)) = played {
            if let Some(frame) = frame {
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&frame.rgba, frame.width, frame.height);
                ui.set_preview(slint::Image::from_rgba8(buffer));
            }
            ui.set_playhead(position as f32);
            ui.set_playhead_text(editor::timecode(position).into());
            if done {
                ui.set_playing(false);
            }
            return;
        }
        let frame = EDITOR.with(|e| e.borrow().as_ref().and_then(|e| e.player.poll()));
        match frame {
            Some(Ok(frame)) => {
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&frame.rgba, frame.width, frame.height);
                ui.set_preview(slint::Image::from_rgba8(buffer));
            }
            Some(Err(error)) => eprintln!("Preview frame failed: {error}"),
            None => {}
        }
    }));
    ui.set_editor_loaded(true);
    show_tracks(&ui);
    seek(&ui, 0.0);
    show_export(&ui, &a);
}

fn seek(ui: &AppWindow, time: f64) {
    stop_playback(ui);
    let time = time.clamp(0.0, ui.get_duration() as f64);
    ui.set_playhead(time as f32);
    ui.set_playhead_text(editor::timecode(time).into());
    EDITOR.with(|e| {
        if let Some(e) = e.borrow_mut().as_mut() {
            e.player.request(Duration::from_secs_f64(time));
        }
    });
}

fn show_tracks(ui: &AppWindow) {
    let rows: Vec<TrackRow> = EDITOR.with(|e| e.borrow().as_ref().map(|e| e.tracks.iter().map(|t| TrackRow {
        title: t.title.clone().into(), include: t.include, gain: (t.gain * 100.0).round() as i32,
        muted: e.mutes.get(&t.index).map_or(0, |m| m.len()) as i32 }).collect()).unwrap_or_default());
    ui.set_tracks(ModelRc::new(VecModel::from(rows)));
}

/// The export the window's choices describe, with the clip it applies to.
fn current_edit(ui: &AppWindow, app: &Arc<App>) -> Option<(media::Edit, media::Info, std::path::PathBuf)> {
    let encoder = *export_encoders().get(ui.get_export_encoder_index().max(0) as usize)?;
    let bitrate = ui.get_export_bitrate().trim().parse::<i64>().ok()
        .unwrap_or_else(|| config::int(&app.settings.lock().unwrap(), "bitrate").unwrap_or(20000));
    let resolution = editor::RESOLUTIONS.get(ui.get_resolution_index().max(0) as usize).and_then(|(_, r)| *r);
    let fps = editor::FRAME_RATES.get(ui.get_fps_index().max(0) as usize).map_or(0, |(_, f)| *f);
    let (start, end) = (ui.get_trim_start() as f64, ui.get_trim_end() as f64);
    EDITOR.with(|e| e.borrow().as_ref().map(|e| {
        let mut edit = editor::edit(start, end, encoder, bitrate, &e.tracks, resolution, fps);
        edit.crop = crop_box(ui, e);
        edit.brightness = (ui.get_brightness() - 100) as f64 / 100.0;
        edit.contrast = ui.get_contrast() as f64 / 100.0;
        edit.saturation = ui.get_saturation() as f64 / 100.0;
        edit.mutes = e.mutes.iter().filter(|(_, m)| !m.is_empty()).map(|(k, m)| (*k, m.clone())).collect();
        edit.remix = ui.get_remix();
        // Copy keeps the original video, so upscaling only applies to an encode, as in the Python editor.
        edit.upscale = ui.get_upscale() && encoder != media::COPY;
        edit.sdr = ui.get_hdr_index() == 0;
        let preset = preset_name(ui);
        edit.limit_mb = editor::size_limit(&preset);
        if let Some((_, choice)) = editor::quick_presets().into_iter().find(|(name, _)| edit.limit_mb > 0 && *name == preset) {
            edit.bitrate = media::fitted_bitrate(edit.limit_mb, end - start, edit.audio_tracks(), choice.bitrate);
        }
        (edit, e.info.clone(), e.path.clone())
    }))
}

/// The chosen crop in source pixels, or None.
fn crop_box(ui: &AppWindow, editor: &EditorState) -> Option<(i64, i64, i64, i64)> {
    if ui.get_crop_index() == CUSTOM_CROP {
        return editor.custom_crop;
    }
    let aspect = editor::CROPS.get(ui.get_crop_index().max(0) as usize).and_then(|(_, a)| *a)?;
    let size = (editor.info.video["width"].as_i64()?, editor.info.video["height"].as_i64()?);
    Some(editor::centred_crop(aspect, size))
}

/// The recent clips list in the editor's header.
fn show_recent(ui: &AppWindow) {
    let names: Vec<SharedString> = std::iter::once("Recent clips...".to_string())
        .chain(editor::recent(&editor::read_prefs(&config::data_dir())).iter()
            .map(|p| std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone())))
        .map(SharedString::from).collect();
    ui.set_recent_names(ModelRc::new(VecModel::from(names)));
    ui.set_recent_index(0);
}

/// The crop box over the preview, as fractions of the frame.
fn show_crop(ui: &AppWindow) {
    let shown = EDITOR.with(|e| e.borrow().as_ref().and_then(|e| {
        let (x, y, w, h) = crop_box(ui, e)?;
        let (width, height) = (e.info.video["width"].as_f64()?, e.info.video["height"].as_f64()?);
        Some((x as f64 / width, y as f64 / height, w as f64 / width, h as f64 / height))
    }));
    let (x, y, w, h) = shown.unwrap_or_default();
    ui.set_crop_x(x as f32);
    ui.set_crop_y(y as f32);
    ui.set_crop_w(w as f32);
    ui.set_crop_h(h as f32);
}

/// The trim line and the size estimate, after any change.
/// Changing a size-limited preset's encoder, bitrate, size or rate by hand ends the limit, as in Python.
fn leave_size_limit(ui: &AppWindow, app: &Arc<App>) {
    let Some((edit, _, _)) = current_edit(ui, app).filter(|(edit, _, _)| edit.limit_mb > 0) else { return };
    let name = preset_name(ui);
    let kept = editor::quick_presets().into_iter().any(|(n, c)| n == name && c.encoder == edit.encoder && c.resolution == edit.resolution && c.fps == edit.fps);
    if !kept || ui.get_export_bitrate() != edit.bitrate.to_string() {
        ui.set_preset_index(0);
    }
}

fn show_export(ui: &AppWindow, app: &Arc<App>) {
    let (start, end) = (ui.get_trim_start() as f64, ui.get_trim_end() as f64);
    ui.set_trim_text(format!("Start {} · End {} · {:.2} s", editor::timecode(start), editor::timecode(end), (end - start).max(0.0)).into());
    let estimate = current_edit(ui, app).map(|(edit, info, _)| {
        if edit.limit_mb > 0 {
            ui.set_export_bitrate(edit.bitrate.to_string().into()); // follows the trim
        }
        media::estimated_size(&edit, Some(&info))
    });
    ui.set_export_estimate(match estimate {
        Some(bytes) if bytes > 0.0 => format!("About {} for {:.1} s", size_text(bytes as u64), (end - start).max(0.0)),
        _ => String::new(),
    }.into());
}

/// "Export...": a save dialog in the default export folder, suggesting a name that is free. Picking an existing
/// file asks first; the existing file stays until the new export has finished (media::export_clip's overwrite).
fn start_export(ui: &AppWindow, app: &Arc<App>) {
    stop_playback(ui);
    let Some((edit, info, path)) = current_edit(ui, app) else { return };
    let extension = editor::FORMATS.get(ui.get_export_format_index().max(0) as usize).copied().unwrap_or("mp4");
    let folder = library::export_folder(&config::data_dir(), std::path::Path::new(&text(&app.settings.lock().unwrap(), "output")));
    let _ = std::fs::create_dir_all(&folder);
    let suggested = editor::export_target(&folder, &path, extension);
    let Some(chosen) = save_file_dialog(&suggested, extension) else { return };
    let target = chosen.with_extension(extension);
    let mut expected = None;
    if target.exists() {
        let question = format!("{} already exists. Replace it with this export?\n\nThe existing file is kept until the new export finishes.",
                               target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        if !ask_yes_no("Replace existing export?", &question) {
            return;
        }
        expected = media::file_identity(&target);
    }
    run_export(ui, app, edit, info, target, expected, false);
}

/// "Preview export": the selected range with the final filters and audio, quickly encoded on the CPU into a
/// temporary file and opened in the default player.
fn preview_export(ui: &AppWindow, app: &Arc<App>) {
    stop_playback(ui);
    let Some((mut edit, info, _)) = current_edit(ui, app) else { return };
    (edit.encoder, edit.bitrate) = ("CPU H.264".into(), 8000);
    let target = std::env::temp_dir().join(format!("clipnest-preview-{}.mkv", std::process::id()));
    let _ = std::fs::remove_file(&target);
    run_export(ui, app, edit, info, target, None, true);
}

/// Runs an export on its own thread: progress in the message line; the result as a notification, or for a
/// preview, opened in the default player.
fn run_export(ui: &AppWindow, app: &Arc<App>, edit: media::Edit, info: media::Info, target: std::path::PathBuf,
              replace: Option<(u64, Option<std::time::SystemTime>, Option<std::time::SystemTime>)>, preview: bool) {
    let Ok((ffmpeg, _)) = media::tools_path(&media::chosen_folder(&config::data_dir())) else {
        ui.set_message("FFmpeg was not found. Set the FFmpeg folder first.".into());
        ui.set_message_error(true);
        return;
    };
    let data = config::data_dir();
    EXPORT_CANCEL.store(false, std::sync::atomic::Ordering::SeqCst);
    ui.set_exporting(true);
    ui.set_message(if preview { "Preparing the preview of the selected range...".to_string() } else { format!("Exporting to {}", target.display()) }.into());
    ui.set_message_error(false);
    let events = app.events.clone();
    let app = app.clone();
    let weak = ui.as_weak();
    std::thread::Builder::new().name("ClipNest export".into()).spawn(move || {
        let mut last = u32::MAX;
        let progress_events = events.clone();
        let result = media::export_clip(&info, &edit, &ffmpeg, &target, &EXPORT_CANCEL, &mut |percent| {
            if percent != last {
                last = percent;
                let _ = progress_events.send(Event::Message(format!("{}: {percent}%", if preview { "Preparing preview" } else { "Exporting" })));
            }
        }, replace.is_some(), replace);
        let notify = |title: &str, detail: String, tone: &str| {
            let _ = events.send(Event::Notification { title: title.into(), detail, tone: tone.into() });
        };
        match result {
            Ok(out) if preview => {
                let _ = std::process::Command::new("explorer.exe").arg(&out).spawn();
                let _ = events.send(Event::Message("Preview opened in your default player.".into()));
            }
            Ok(out) => {
                eprintln!("Exported {}", out.display());
                if let Err(error) = library::register_export(&data, &out) {
                    eprintln!("Export saved, but its gallery entry could not be stored: {error}");
                }
                app.export_beep();
                notify("Export complete", out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "saved");
                let _ = events.send(Event::Message(format!("Export saved: {}", out.display())));
            }
            Err(_) if EXPORT_CANCEL.load(std::sync::atomic::Ordering::SeqCst) => {
                let _ = events.send(Event::Message("Export cancelled. The clip is unchanged.".into()));
            }
            Err(error) => {
                eprintln!("Export failed: {error}");
                notify("Export failed", error, "error");
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_exporting(false);
            }
        });
    }).expect("export thread");
}


fn check_recording_settings(ui: &AppWindow) {
    let mut settings = config::defaults();
    settings.insert("encoder".into(), "NVIDIA AV1".into());
    settings.insert("hdr".into(), true.into());
    settings.insert("width".into(), 1800.into());
    settings.insert("height".into(), 1000.into());
    settings.insert("nvenc_preset".into(), "p5".into());
    settings.insert("capture_method".into(), 1.into());
    settings.insert("window_method".into(), 0.into());
    settings.insert("game_audio_track".into(), true.into());
    settings.insert("audio_layout".into(), "apps".into());
    settings.insert("audio_tracks".into(), serde_json::json!(["mix", "app:Music::music.exe", "app:Saved::saved.exe", "mic", "off", "off"]));
    settings.insert("app_audio".into(), "Old Music::MUSIC.exe".into());
    settings.insert("storage_limit_gb".into(), 2.5.into());
    settings.insert("notification_style".into(), "icon".into());
    settings.insert("notification_screen".into(), "Unplugged".into());
    settings.insert("export_sound".into(), false.into());
    let devices = Devices {
        audio_apps: vec![
            ("Music".into(), "Current Music::Music.exe".into()),
            ("Music window 2".into(), "Other window::music.exe".into()),
        ],
        ..Devices::default()
    };
    fill_settings(ui, &settings);
    fill_devices(ui, &devices, &settings);
    assert_eq!(ui.get_recording_app_labels().row_count(), 2);
    let edited = edited_settings(ui, &settings, &devices);
    for key in ["encoder", "hdr", "width", "height", "nvenc_preset", "capture_method", "window_method", "game_audio_track", "audio_layout",
                "notification_style", "notification_screen", "export_sound"] {
        assert_eq!(edited[key], settings[key], "Recording setting {key}");
    }
    assert_eq!(edited["app_audio"], "Current Music::Music.exe");
    assert_eq!(edited["storage_limit_gb"], 2.5);
    assert_eq!(edited["audio_tracks"], serde_json::json!(["mix", "app:Current Music::Music.exe", "app:Saved::saved.exe", "mic", "off", "off"]));
    config::validate(&edited).unwrap();

    ui.set_encoder_index(0);
    ui.set_recording_size_index(1);
    let compatible = edited_settings(ui, &settings, &devices);
    assert_eq!(compatible["hdr"], false);
    assert_eq!((compatible["width"].as_i64(), compatible["height"].as_i64()), (Some(2560), Some(1440)));
    println!("PASS advanced recording settings round-trip");
}

/// `clipnest --ui-check`: drives the editor without a screen. The software renderer draws it, synthetic mouse and
/// key events act on it, and a generated HDR test clip is opened, all in a throwaway data folder. No engine, recorder
/// or user data is involved, so it is safe while the user records. Prints PASS/FAIL per check; exits 1 on a failure.
fn ui_check() -> Result<(), slint::PlatformError> {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    let platform = offscreen()?;
    let ui = AppWindow::new()?;
    check_recording_settings(&ui);
    let ffmpeg_folder = std::env::var_os("CLIPNEST_DATA").filter(|path| !path.is_empty())
        .map(|path| media::chosen_folder(std::path::Path::new(&path))).unwrap_or_default();
    let Ok((ffmpeg, ffprobe)) = media::tools_path(&ffmpeg_folder) else {
        println!("SKIP: FFmpeg was not found");
        return Ok(());
    };
    let stamp = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_nanos();
    let data = std::env::temp_dir().join(format!("clipnest-ui-check-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&data).map_err(|error| slint::PlatformError::Other(error.to_string()))?;
    std::env::set_var("CLIPNEST_DATA", &data); // every read and write below stays in the throwaway folder
    let _ = std::fs::write(data.join("editor.json"), serde_json::json!({"ffmpeg_folder": ffmpeg_folder}).to_string());
    let clip = data.join("Test_2026-12-20_10-00-00_1.mkv");
    let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=640x360:r=30:d=4",
        "-f", "lavfi", "-i", "sine=d=4", "-vf", "setparams=color_trc=smpte2084:color_primaries=bt2020:colorspace=bt2020nc",
        "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-shortest"]
        .iter().map(|s| s.to_string()).chain([clip.display().to_string()]).collect();
    match clipnest::process::run(&args, Duration::from_secs(60), None) {
        Ok(output) if output.code == 0 => {}
        _ => {
            println!("FAIL: could not make the test clip");
            std::process::exit(1);
        }
    }

    let _toast = Toast::new()?;
    let window = platform.0.borrow()[0].clone();
    CLASSIC.with(|c| *c.borrow_mut() = PALETTE_FIELDS.iter().map(|&f| (f, palette_color(&ui.global::<Palette>(), f))).collect());
    let mut settings = config::defaults();
    settings.insert("output".into(), data.display().to_string().into());
    let app = Arc::new(App { settings: Mutex::new(settings), devices: Mutex::default(), commands: channel().0,
                             hotkeys: Mutex::new(Hotkeys::new(Arc::new(|_| {}), Arc::new(|_| {}))), events: channel().0 });
    wire_editor(&ui, &app);
    draw(&window, 1120, 720);
    open_editor(&ui, &app, clip.clone());
    let name = clip.file_name().unwrap().to_string_lossy().into_owned();
    editor_opened(&ui, &app, clip.clone(), &name, media::probe(&clip, &ffprobe, None), ffmpeg);
    draw(&window, 1120, 720);

    let mut failed = 0;
    let mut check = |what: &str, ok: bool, detail: String| {
        println!("{} {what}{}", if ok { "PASS" } else { "FAIL" }, if detail.is_empty() { String::new() } else { format!(" ({detail})") });
        failed += usize::from(!ok);
    };
    let settle = || for _ in 0..10 {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(5));
    };

    check("the clip opens in the editor", ui.get_editor_loaded() && ui.get_page() == 3, ui.get_editor_status().to_string());
    check("an HDR clip offers the HDR choice", ui.get_clip_hdr(), String::new());

    // Drag a box on the picture (it fills the left of the editor at this size).
    let at = |x: f32, y: f32| slint::LogicalPosition::new(x, y);
    ui.window().dispatch_event(WindowEvent::PointerMoved { position: at(330.0, 140.0) });
    ui.window().dispatch_event(WindowEvent::PointerPressed { position: at(330.0, 140.0), button: PointerEventButton::Left });
    for step in 1..=10 {
        let f = step as f32 / 10.0;
        ui.window().dispatch_event(WindowEvent::PointerMoved { position: at(330.0 + 300.0 * f, 140.0 + 140.0 * f) });
        settle();
    }
    ui.window().dispatch_event(WindowEvent::PointerReleased { position: at(630.0, 280.0), button: PointerEventButton::Left });
    settle();
    let custom = EDITOR.with(|e| e.borrow().as_ref().and_then(|e| e.custom_crop));
    check("dragging on the picture sets a Custom crop", ui.get_crop_index() == CUSTOM_CROP && custom.is_some(),
          format!("crop {:?}, box {:.2},{:.2} {:.2}x{:.2}", custom, ui.get_crop_x(), ui.get_crop_y(), ui.get_crop_w(), ui.get_crop_h()));
    let exported = current_edit(&ui, &app).and_then(|(edit, _, _)| edit.crop);
    check("the export uses the dragged crop", exported.is_some() && exported == custom, format!("{exported:?}"));

    // Arrow keys step whole frames from the frame on screen.
    let key = |k: Key| {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: k.into() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text: k.into() });
        settle();
    };
    let frame = || (ui.get_playhead() as f64 * 30.0).round() as i64;
    let before = frame();
    for _ in 0..3 {
        key(Key::RightArrow);
    }
    let after_right = frame();
    key(Key::LeftArrow);
    let after_left = frame();
    check("Right arrow steps one frame forward", after_right == before + 3, format!("frame {before} -> {after_right}"));
    check("Left arrow steps one frame back", after_left == after_right - 1, format!("frame {after_right} -> {after_left}"));
    for _ in 0..10 {
        key(Key::LeftArrow);
    }
    check("the first frame is the end of the road", frame() == 0, format!("frame {}", frame()));

    // The HDR choice and upscaling reach the export.
    ui.set_export_encoder_index(export_encoders().iter().position(|e| *e == "CPU H.264").unwrap_or(0) as i32);
    let sdr = current_edit(&ui, &app).map(|(edit, _, _)| edit.sdr);
    ui.set_hdr_index(1);
    ui.set_upscale(true);
    let kept = current_edit(&ui, &app).map(|(edit, _, _)| (edit.sdr, edit.upscale));
    check("HDR clips export an SDR copy by default", sdr == Some(true), format!("{sdr:?}"));
    check("Keep HDR and upscaling reach the export", kept == Some((false, true)), format!("{kept:?}"));

    // A Discord preset fits the trimmed part, follows the trim, and ends when the user picks a bitrate.
    let discord = editor::quick_presets().iter().position(|(name, _)| *name == "Quick: Discord 20 MB").unwrap() as i32 + 1;
    ui.set_export_format_index(1);
    ui.set_preset_index(discord);
    ui.invoke_apply_preset(discord);
    let chosen = current_edit(&ui, &app).map(|(edit, _, _)| edit).unwrap();
    check("the Discord preset picks what Discord plays", (chosen.encoder.as_str(), chosen.limit_mb, chosen.remix, chosen.sdr, ui.get_export_format_index())
          == ("CPU H.264", 20, true, true, 0), format!("{chosen:?}"));
    EDITOR.with(|e| e.borrow_mut().as_mut().unwrap().info.duration = 200.0);
    ui.set_trim_start(0.0);
    ui.set_trim_end(90.0);
    show_export(&ui, &app);
    let tracks = chosen.audio_tracks() as i64;
    let long = ui.get_export_bitrate().to_string();
    ui.set_trim_end(45.0);
    show_export(&ui, &app);
    check("its bitrate follows the trim", (long.clone(), ui.get_export_bitrate().to_string())
          == ((1653 - 192 * tracks).to_string(), (3306 - 192 * tracks).to_string()), format!("{long} -> {}", ui.get_export_bitrate()));
    ui.invoke_export_changed();
    check("the preset stays while nothing was changed by hand", ui.get_preset_index() == discord, String::new());
    ui.set_export_bitrate("30000".into());
    ui.invoke_export_changed();
    let own = current_edit(&ui, &app).map(|(edit, _, _)| (edit.bitrate, edit.limit_mb));
    check("the user's own bitrate ends the limit", ui.get_preset_index() == 0 && own == Some((30000, 0)), format!("{own:?}"));

    let normal = data.join("editor-720.jpg");
    if draw(&window, 1120, 720).save_with_format(&normal, image::ImageFormat::Jpeg).is_ok() {
        println!("Editor drawn at {}", normal.display());
    }
    ui.set_editor_tab(2); // the Export tab, where the HDR choice and upscaling live
    // Tall enough that the whole right column shows, HDR choice included.
    let tall = data.join("editor-tall.jpg");
    if draw(&window, 1120, 1500).save_with_format(&tall, image::ImageFormat::Jpeg).is_ok() {
        println!("Editor drawn at {}", tall.display());
    }
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};

    fn test_app() -> (Arc<App>, std::sync::mpsc::Receiver<Command>) {
        let (commands, sent) = channel();
        (Arc::new(App { settings: Mutex::new(config::defaults()), devices: Mutex::default(), commands,
                        hotkeys: Mutex::new(Hotkeys::new(Arc::new(|_| {}), Arc::new(|_| {}))), events: channel().0 }), sent)
    }

    #[test]
    fn a_registered_game_survives_the_next_apply() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        let (app, sent) = test_app();
        fill_settings(&ui, &app.settings.lock().unwrap());
        wire_register_game(&ui, &app);
        LAST_APP.with(|a| a.borrow_mut().clear());
        ui.invoke_start_register_game();
        assert_eq!((ui.get_register_app().as_str(), ui.get_message_error()), ("", true), "no app has been active yet");

        LAST_APP.with(|a| *a.borrow_mut() = r"C:\Games\CS2.exe".into());
        ui.invoke_start_register_game();
        assert_eq!(ui.get_register_app(), "CS2.exe");
        LAST_APP.with(|a| *a.borrow_mut() = r"C:\Other.exe".into()); // switching apps while typing changes nothing
        ui.set_register_name("  Counter-Strike ".into());
        ui.invoke_register_game();
        assert!(matches!(sent.try_recv(), Ok(Command::MapGame(exe, name)) if exe == r"C:\Games\CS2.exe" && name == "Counter-Strike"));
        assert_eq!(ui.get_register_app(), "");
        let applied = edited_settings(&ui, &app.settings.lock().unwrap(), &Devices::default());
        assert_eq!(applied["games"][r"c:\games\cs2.exe"], "Counter-Strike");
    }

    #[test]
    fn an_encoder_that_fails_its_check_leaves_the_list() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        assert!(select_encoder(&ui, "NVIDIA AV1"));
        let line = encoders_checked(&ui, &["CPU H.264".into()], vec![("NVIDIA AV1".into(), "No capable devices found".into())]);
        let names: Vec<String> = ui.get_export_encoders().iter().map(String::from).collect();
        let selected = names[ui.get_export_encoder_index() as usize].clone();
        ENCODER_ERRORS.lock().unwrap().clear();
        assert!(!names.contains(&"NVIDIA AV1".to_string()) && names.contains(&media::COPY.to_string()), "{names:?}");
        assert_eq!(selected, "CPU H.264");
        assert_eq!(line, "Available: CPU H.264. Unavailable: NVIDIA AV1. See Diagnostics for details. NVIDIA AV1 was selected, so the export now uses CPU H.264.");
    }

    #[test]
    fn a_theme_brings_its_own_font() {
        i_slint_backend_testing::init_no_event_loop();
        let _ui = AppWindow::new().unwrap();
        let folder = std::env::temp_dir().join(format!("clipnest-theme-font-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/Sora.ttf"), folder.join("Mine.ttf")).unwrap();
        std::fs::write(folder.join("Broken.ttf"), [0, 1, 0, 0, 9, 9, 9, 9]).unwrap();
        let theme = |font: &str| {
            let file = folder.join(format!("{font}.json"));
            std::fs::write(&file, serde_json::json!({"schema_version": 2, "name": "T", "colors": {"accent": "#ff0000"}, "font": font}).to_string()).unwrap();
            load_theme(&file.display().to_string()).map(|(_, family)| family)
        };
        let results = [theme("Mine.ttf"), theme("Mine.ttf"), theme("Broken.ttf")];
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(results, [Ok("Sora".to_string()), Ok("Sora".to_string()), Err("Broken.ttf is not a font ClipNest can read.".to_string())]);
    }

    /// Screen readers and UI Automation tools (Inspect, pywinauto) see the window only through these roles and labels.
    #[test]
    fn controls_are_exposed_to_accessibility_tools() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        // Tall enough that nothing is scrolled away: Slint hides scrolled-away controls from this search, and
        // AccessKit drops them from Windows UI Automation too, so a tool only finds what is on screen.
        ui.window().set_size(slint::LogicalSize::new(1480.0, 2000.0));
        let find = |label: &str, role: AccessibleRole| {
            ElementHandle::find_by_accessible_label(&ui, label).find(|e| e.accessible_role() == Some(role)).unwrap_or_else(|| {
                let seen: Vec<String> = ui.root_element().query_descendants().find_all().iter()
                    .filter(|e| e.accessible_role().is_some_and(|r| r != AccessibleRole::None))
                    .map(|e| format!("{:?} {:?}", e.accessible_role().unwrap(), e.accessible_label().unwrap_or_default()))
                    .collect();
                panic!("no {role:?} labelled {label:?}; the window shows {seen:?}")
            })
        };

        // Every control a tool can act on has a name; built-in widgets (ComboBox, LineEdit) get none by themselves.
        let unnamed = || -> Vec<String> {
            ui.root_element().query_descendants().find_all().iter()
                .filter(|e| matches!(e.accessible_role(), Some(AccessibleRole::Button | AccessibleRole::Checkbox
                    | AccessibleRole::Combobox | AccessibleRole::Slider | AccessibleRole::Tab | AccessibleRole::TextInput)))
                .filter(|e| !e.accessible_label().is_some_and(|l| !l.is_empty()))
                .map(|e| format!("{:?} showing {:?}", e.accessible_role().unwrap(), e.accessible_value().unwrap_or_default()))
                .collect()
        };

        assert_eq!(find("Capture", AccessibleRole::Tab).accessible_item_selected(), Some(true));
        assert_eq!(unnamed(), Vec::<String>::new(), "unnamed controls on the Capture page");
        find("Settings", AccessibleRole::Tab).invoke_accessible_default_action();
        assert_eq!(ui.get_page(), 2);
        assert_eq!(find("Settings", AccessibleRole::Tab).accessible_item_selected(), Some(true));
        assert!(!ui.root_element().query_descendants().match_accessible_role(AccessibleRole::Button).find_all().is_empty());
        assert_eq!(unnamed(), Vec::<String>::new(), "unnamed controls on the Settings page");
        ui.set_page(1);
        ui.set_register_app("cs2.exe".into());
        find("Register game folder", AccessibleRole::Button);
        assert_eq!(unnamed(), Vec::<String>::new(), "unnamed controls on the Clips page");

        // The editor: its tabs, a disabled Export until a clip has loaded, and named sliders.
        ui.set_page(3);
        find("Filters", AccessibleRole::Tab).invoke_accessible_default_action();
        assert_eq!(ui.get_editor_tab(), 1);
        let brightness = find("Brightness", AccessibleRole::Slider);
        brightness.set_accessible_value("150");
        assert_eq!(ui.get_brightness(), 150);
        find("Export", AccessibleRole::Tab).invoke_accessible_default_action();
        assert_eq!(find("Export", AccessibleRole::Button).accessible_enabled(), Some(false));
        assert_eq!(find("Format", AccessibleRole::Combobox).accessible_value().as_deref(), Some("MP4"));
        assert_eq!(unnamed(), Vec::<String>::new(), "unnamed controls on the editor's Export tab");
        assert!(ElementHandle::find_by_accessible_label(&ui, "Playhead").any(|e| e.accessible_role() == Some(AccessibleRole::Slider)));
    }
}
