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
use clipnest::{autostart, library};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::TrayIconBuilder;
use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenMutexW};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, MessageBoxW, MB_ICONINFORMATION, SM_CXSCREEN};

slint::include_modules!();

const MIC_MODES: [&str; 3] = ["Always on", "Push to talk", "Muted"];
const CAPTURE_TARGETS: [&str; 5] = ["games", "display", "displays", "window", "game"];
const REPLAY_MODES: [&str; 2] = ["classic", "continuous"];

/// The recorder's device lists as (name, value), filled when it reports them.
#[derive(Default)]
struct Devices {
    monitors: Vec<(String, Value)>,
    monitor_property: Option<String>,
    windows: Vec<(String, Value)>,
    mics: Vec<(String, Value)>,
    outputs: Vec<(String, Value)>,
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
    ui.set_launch_at_login(config::flag(settings, "launch_at_login"));
    ui.set_auto_replay(config::flag(settings, "auto_replay"));
    ui.set_close_to_tray(config::flag(settings, "close_to_tray"));
    ui.set_notifications_enabled(config::flag(settings, "notifications_enabled"));
    let corner = text(settings, "notification_corner");
    ui.set_corner_index(CORNERS.iter().position(|c| *c == corner).unwrap_or(0) as i32);
    ui.set_notification_seconds(text(settings, "notification_seconds").into());
    let mode = text(settings, "mic_mode");
    ui.set_mic_mode(MIC_MODES.iter().position(|m| *m == mode).unwrap_or(0) as i32);
    let target = text(settings, "capture_target");
    ui.set_capture_index(CAPTURE_TARGETS.iter().position(|t| *t == target).unwrap_or(1) as i32);
    let mode = text(settings, "replay_mode");
    ui.set_replay_mode_index(REPLAY_MODES.iter().position(|m| *m == mode).unwrap_or(0) as i32);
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
    settings.insert("replay_seconds".into(), number(ui.get_replay_seconds()));
    settings.insert("fps".into(), number(ui.get_fps()));
    settings.insert("bitrate".into(), number(ui.get_bitrate()));
    settings.insert("replay_key".into(), ui.get_replay_key().to_string().into());
    settings.insert("record_key".into(), ui.get_record_key().to_string().into());
    settings.insert("ptt_key".into(), ui.get_ptt_key().to_string().into());
    let index = ui.get_encoder_index().max(0) as usize;
    settings.insert("encoder".into(), config::ENCODERS.get(index).map_or("NVIDIA H.264", |(l, _)| l).into());
    settings.insert("launch_at_login".into(), ui.get_launch_at_login().into());
    settings.insert("auto_replay".into(), ui.get_auto_replay().into());
    settings.insert("close_to_tray".into(), ui.get_close_to_tray().into());
    settings.insert("notifications_enabled".into(), ui.get_notifications_enabled().into());
    settings.insert("notification_corner".into(), CORNERS.get(ui.get_corner_index().max(0) as usize).copied().unwrap_or("Top right").into());
    settings.insert("notification_seconds".into(), number(ui.get_notification_seconds()));
    settings
}

struct App {
    settings: Mutex<Settings>,
    devices: Mutex<Devices>,
    commands: Sender<Command>,
    hotkeys: Mutex<Hotkeys>,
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
}

/// Rescans the clips folder in the background, reading tags and favourites from the shared database.
fn refresh_clips(ui: slint::Weak<AppWindow>, output: String) {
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
        let storage_line = storage.map(|s| format!("{} clips · {}{}", s.count, size_text(s.bytes),
            s.free.map(|f| format!(" · {} free", size_text(f))).unwrap_or_default())).unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui.upgrade() else { return };
            ALL_CLIPS.with(|all| *all.borrow_mut() = (clips, truncated));
            ui.set_storage_line(storage_line.into());
            apply_filter(&ui);
        });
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
        ui.set_game_index(if chosen.is_some() { index as i32 } else { 0 });
        let (query, favourites) = (ui.get_query().to_string(), ui.get_favourites_only());
        let shown: Vec<&library::Clip> = clips.iter()
            .filter(|c| chosen.as_ref().map_or(true, |g| game_of(c) == *g))
            .filter(|c| library::matches(c, &query, favourites)).collect();
        let rows: Vec<ClipRow> = shown.iter().map(|c| ClipRow {
            name: c.name.clone().into(), folder: c.folder.clone().into(),
            date: chrono::DateTime::<chrono::Local>::from(c.modified).format("%d %b %Y %H:%M").to_string().into(),
            size: size_text(c.size).into(), path: c.path.display().to_string().into(), thumb: slint::Image::default(), favorite: c.favorite }).collect();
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

/// Shows a toast in the chosen corner of the work area (above the taskbar), like the Python app:
/// 20 px from the edges, 2-10 s, and at least 6 s for errors.
fn show_toast(toast: &Toast, title: &str, detail: &str, tone: &str, seconds: u64, corner: &str, timer: &Timer) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    toast.set_heading(title.into());
    toast.set_detail(detail.into());
    toast.set_tone(tone.into());
    let mut area = RECT { left: 0, top: 0, right: unsafe { GetSystemMetrics(SM_CXSCREEN) }, bottom: 0 };
    unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut area as *mut RECT as *mut _, 0) };
    let scale = toast.window().scale_factor();
    let margin = (20.0 * scale) as i32;
    let size = toast.window().size();
    let x = if corner.contains("left") { area.left + margin } else { area.right - size.width as i32 - margin };
    let y = if corner.contains("Top") { area.top + margin } else { area.bottom - size.height as i32 - margin };
    toast.window().set_position(slint::PhysicalPosition::new(x, y));
    let _ = toast.show();
    let seconds = seconds.clamp(2, 10);
    let seconds = if tone == "error" { seconds.max(6) } else { seconds };
    let weak = toast.as_weak();
    timer.start(TimerMode::SingleShot, Duration::from_secs(seconds), move || {
        if let Some(toast) = weak.upgrade() {
            let _ = toast.hide();
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let data = config::data_dir();
    let _ = std::fs::create_dir_all(&data);
    log_to_file(&data);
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
    let mut paths = Paths::standard();
    paths.data = data.clone();
    let (engine, commands) = Engine::new(settings.clone(), paths, events);
    std::thread::Builder::new().name("ClipNest engine".into()).spawn(move || engine.run()).expect("engine thread");

    let ui = AppWindow::new()?;
    let toast = Toast::new()?;
    fill_settings(&ui, &settings);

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
    let app = Arc::new(App { settings: Mutex::new(settings.clone()), devices: Mutex::default(), commands: commands.clone(), hotkeys: Mutex::new(hotkeys) });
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
        ui.on_refresh_clips(move || refresh_clips(weak.clone(), text(&a.settings.lock().unwrap(), "output")));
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
            refresh_clips(weak.clone(), text(&a.settings.lock().unwrap(), "output"));
        });
        let weak = ui.as_weak();
        let a = app.clone();
        ui.on_apply_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            let settings = edited_settings(&ui, &a.settings.lock().unwrap(), &a.devices.lock().unwrap());
            a.send(Command::Apply(settings));
        });
    }

    // Engine events to the window, on the UI thread.
    let toast_timer = Rc::new(Timer::default());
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
    TOAST_TIMER.with(|t| *t.borrow_mut() = Some(toast_timer));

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
            if let Some(ui) = weak.upgrade() {
                ui.set_status("Finishing recordings and closing the recorder...".into());
            }
            a.send(Command::Shutdown);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    if !startup {
        ui.show()?;
    }
    refresh_clips(ui.as_weak(), text(&settings, "output"));
    slint::run_event_loop_until_quit()?;
    drop(tray);
    app.hotkeys.lock().unwrap().close();
    eprintln!("ClipNest closed");
    Ok(())
}

thread_local! {
    static TOAST_TIMER: std::cell::RefCell<Option<Rc<Timer>>> = const { std::cell::RefCell::new(None) };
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
            let game = state["game"].as_str().or(state["app"]["category"].as_str()).unwrap_or("Desktop");
            ui.set_game(game.into());
            let settings = app.settings.lock().unwrap();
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
            ui.set_message(text.into());
            ui.set_message_error(true);
        }
        Event::Notification { title, detail, tone } => {
            let settings = app.settings.lock().unwrap();
            if settings.get("notifications_enabled").and_then(Value::as_bool).unwrap_or(true) {
                let seconds = config::int(&settings, "notification_seconds").unwrap_or(3).max(1) as u64;
                let corner = text(&settings, "notification_corner");
                TOAST_TIMER.with(|t| {
                    if let Some(timer) = t.borrow().as_ref() {
                        show_toast(toast, &title, &detail, &tone, seconds, &corner, timer);
                    }
                });
            }
        }
        Event::Meters(levels) => {
            ui.set_mic_level(levels.get(MIC).and_then(Value::as_f64).unwrap_or(0.0) as f32);
            ui.set_desktop_level(levels.get(DESKTOP).and_then(Value::as_f64).unwrap_or(0.0) as f32);
        }
        Event::Saved(_) => refresh_clips(ui.as_weak(), text(&app.settings.lock().unwrap(), "output")),
        Event::Applied(settings) => {
            *app.settings.lock().unwrap() = settings.clone();
            fill_settings(ui, &settings);
            fill_devices(ui, &app.devices.lock().unwrap(), &settings);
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
                                 windows: items(&found["windows"]), mics: items(&found["microphones"]), outputs: items(&found["outputs"]) };
            fill_devices(ui, &devices, &app.settings.lock().unwrap());
        }
        Event::ShutdownDone(_) => {
            let _ = ui.hide();
            let _ = toast.hide();
        }
    }
}
