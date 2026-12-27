//! The one thread that owns the recorder (port of recorder/engine.py). Others queue commands with
//! `submit`; it reports back as `Event`s. Shutdown drops queued work and refuses new work.
mod focus;
mod sources;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::catalog::{archive_file, App, ArchiveError, Catalog};
use crate::client::{ClientError, NativeClient};
use crate::config::{self, atomic_json, Settings};
use crate::replay::{ContinuousReplay, ReplayResult, RECOVERY_BUDGET};

pub const SCENE: &str = "Capture";
pub const SCREEN: &str = "CN Screen";
pub const DESKTOP: &str = "CN Desktop";
pub const MIC: &str = "CN Microphone";
pub const APP_AUDIO: &str = "CN App Audio";
pub const GAME_AUDIO: &str = "CN Game Audio";
pub const GAME_LAYER: &str = "CN Game Layer";
/// Settings the GUI uses on its own; changing only these never restarts capture.
const LIVE_SETTINGS: [&str; 20] = ["replay_key", "record_key", "ptt_key", "mic_mode", "mic_volume", "notifications_enabled",
    "notification_corner", "notification_seconds", "notification_style", "notification_screen", "ui_theme", "glass_tint",
    "theme_file", "storage_limit_gb", "export_sound", "games", "guess_fullscreen_games", "launch_at_login", "auto_replay", "close_to_tray"];
/// After a long GUI stall, output frame counts are compared this many seconds apart.
const HEALTH_SAMPLE: Duration = Duration::from_secs(2);
/// SystemEvents' reason for WM_DISPLAYCHANGE, which fullscreen games cause on Alt-Tab.
pub const DISPLAY_CHANGED: &str = "Display configuration changed";
const AUTO_START_RETRY: Duration = Duration::from_secs(5);
/// After a GPU hang the killed host can hold its files for several seconds.
const RECOVERY_RETRIES: u32 = 3;
/// About half a minute for devices to appear after sign-in.
pub const AUTO_START_RETRIES: u32 = 6;
const POLL: Duration = Duration::from_millis(800);
/// The focused game, for the game layer and Games only.
const FOCUS: Duration = Duration::from_millis(200);

type R<T> = Result<T, String>;

#[derive(Debug)]
pub enum Command {
    Connect,
    AutoStart(u32),
    ApplyAudio(Settings),
    AudioDevicesChanged { inputs: bool, outputs: bool },
    ToggleReplay,
    SaveReplay,
    ToggleRecord,
    Mic { mode: String, volume: i64, pressed: bool },
    Meters(bool),
    Apply(Settings),
    MapGame(String, String),
    RefreshDevices,
    Shutdown,
    SuspendCapture(String),
    CheckCaptureHealth { reason: String, frames: Option<HashMap<String, i64>> },
    RecoverCapture(String),
    RetryRecovery(String, u32),
    /// Queued by the recorder's reader and the replay worker when something arrives.
    Wake,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(Value),
    Devices(Value),
    Message(String),
    Error(String),
    Saved(String),
    Notification { title: String, detail: String, tone: String },
    Meters(Map<String, Value>),
    Applied(Settings),
    ShutdownDone(bool),
}

/// Where the engine keeps its files; tests point these at a throwaway folder.
#[derive(Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub engine: PathBuf,
    /// The recorder to run; None copies the built clipnest-host.exe into the engine folder.
    pub host: Option<PathBuf>,
}

impl Paths {
    pub fn standard() -> Paths {
        Paths { data: config::data_dir(), engine: config::engine_dir(), host: None }
    }
    fn journal(&self) -> PathBuf {
        self.data.join("pending.json")
    }
    fn settings(&self) -> PathBuf {
        self.data.join("settings.json")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GameTarget {
    hwnd: isize,
    exe: String,
    class: String,
    window: String,
    app: App,
}

pub(crate) struct Stitch {
    base: (i32, i32),
    output: (i32, i32),
    monitors: Vec<(crate::fullscreen::Monitor, (i32, i32, i32, i32))>,
}

type ArchiveJob = (String, Map<String, Value>, &'static str, u32);

pub struct Engine {
    paths: Paths,
    settings: Settings,
    commands: Receiver<Command>,
    me: Sender<Command>,
    events: Sender<Event>,
    rpc: Option<NativeClient>,
    client_events: Arc<Mutex<Vec<(String, Value)>>>,
    retiring: Vec<NativeClient>,
    running: bool,
    shutting_down: bool,
    shutdown_started: Option<Instant>,
    shutdown_failures: u32,
    catalog: Catalog,
    recording: bool,
    replay: bool,
    announced: HashMap<&'static str, bool>,
    expected_stops: HashSet<&'static str>,
    failed_outputs: HashSet<&'static str>,
    record_context: Option<Map<String, Value>>,
    /// Request id -> save context, until its file is filed.
    pending_replays: Map<String, Value>,
    /// One id per recorder session, part of every request id.
    session: String,
    save_count: u64,
    processed: HashSet<String>,
    muted: Option<bool>,
    meter_levels: Map<String, Value>,
    last_meter: Option<Instant>,
    /// The window shows the meters; the recorder only measures then.
    meters_shown: bool,
    last_poll: Option<Instant>,
    continuous: Option<ContinuousReplay>,
    replay_started: Option<Instant>,
    archive_retry: Vec<ArchiveJob>,
    next_retry: Instant,
    recovery_intent: Option<(bool, bool)>,
    capture_missing_since: Option<Instant>,
    last_health_recovery: Option<Instant>,
    system_suspended: bool,
    capture_monitor: Option<(String, Value)>,
    // Game layer and Games only state, managed in focus.rs and sources.rs.
    game_layer_on: Option<bool>,
    game_layer_device: Option<String>,
    last_layer_check: Option<Instant>,
    last_layer_window: Option<crate::fullscreen::Window>,
    last_layer_reset: Option<Instant>,
    stitch: Option<Stitch>,
    layer_rects: HashMap<String, (i32, i32, i32, i32)>,
    layer_placed: Option<String>,
    /// OBS hooks while the layer's scene item is visible.
    layer_hooked: bool,
    /// The hiding window the hook is for.
    layer_hwnd: Option<isize>,
    /// None outside Games only.
    game_visible: Option<bool>,
    /// Games only option: the game's audio replaces system output.
    game_audio: bool,
    /// The game's audio also gets its own track (Games only option, or one track per app).
    game_track: bool,
    game_target: Option<GameTarget>,
    game_key: Option<(String, String)>,
    focused: (Option<isize>, Option<App>),
}

fn now_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn session_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    format!("{:08x}", hasher.finish() as u32)
}

/// OBS's per-track switches for a source recording to `tracks` (1-6).
pub fn track_flags(tracks: &[usize]) -> Value {
    Value::Object((1..=6).map(|i| (i.to_string(), Value::Bool(tracks.contains(&i)))).collect())
}

/// Newest registered OBS source id for prefix (e.g. game_capture or game_capture_v2).
pub fn input_kind(kinds: &[String], prefix: &str) -> Option<String> {
    kinds.iter().rev().find(|k| *k == prefix || k.starts_with(&format!("{prefix}_v"))).cloned()
}

/// Scene-item transform that fits a source into a rectangle of the canvas.
pub fn placement(x: i64, y: i64, width: i64, height: i64) -> Value {
    json!({"positionX": x, "positionY": y, "alignment": 5, "boundsType": "OBS_BOUNDS_SCALE_INNER",
           "boundsAlignment": 0, "boundsWidth": width, "boundsHeight": height})
}

/// A classic save names its file after the request: Replay_<session>-<n>_<time>.mkv.
pub fn replay_request(file_name: &str) -> Option<&str> {
    let rest = file_name.strip_prefix("Replay_")?;
    let (request, _) = rest.split_once('_')?;
    let (session, number) = request.split_once('-')?;
    let ok = !session.is_empty() && session.chars().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit());
    ok.then_some(request)
}

/// Only settings the native recorder uses need a fresh recorder (and stopped outputs).
pub fn needs_reconnect(old: &Settings, new: &Settings) -> bool {
    let keys: HashSet<&String> = old.keys().chain(new.keys()).collect();
    let window_capture = matches!(new.get("capture_target").and_then(Value::as_str), Some("window" | "game"));
    keys.into_iter().any(|key| {
        old.get(key) != new.get(key) && !LIVE_SETTINGS.contains(&key.as_str())
            // an unrefreshed window list sends "" here
            && !(key == "window_value" && !window_capture)
    })
}

impl Engine {
    /// Builds the engine and its command sender. Run it on its own thread with `run`.
    pub fn new(settings: Settings, paths: Paths, events: Sender<Event>) -> (Engine, Sender<Command>) {
        let (me, commands) = channel();
        let games: HashMap<String, String> = settings.get("games").and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect()).unwrap_or_default();
        let mut catalog = Catalog::new(games);
        catalog.guess_fullscreen = config::flag(&settings, "guess_fullscreen_games");
        let mut engine = Engine {
            paths, settings, commands, me: me.clone(), events, rpc: None, client_events: Arc::default(), retiring: Vec::new(),
            running: true, shutting_down: false, shutdown_started: None, shutdown_failures: 0, catalog,
            recording: false, replay: false, announced: HashMap::from([("record", false), ("replay", false)]),
            expected_stops: HashSet::new(), failed_outputs: HashSet::new(), record_context: None, pending_replays: Map::new(),
            session: "s0".into(), save_count: 0, processed: HashSet::new(), muted: None, meter_levels: Map::new(), last_meter: None,
            meters_shown: false, last_poll: None, continuous: None, replay_started: None, archive_retry: Vec::new(),
            next_retry: Instant::now(), recovery_intent: None, capture_missing_since: None, last_health_recovery: None,
            system_suspended: false, capture_monitor: None, game_layer_on: None, game_layer_device: None, last_layer_check: None,
            last_layer_window: None, last_layer_reset: None, stitch: None, layer_rects: HashMap::new(), layer_placed: None,
            layer_hooked: false, layer_hwnd: None, game_visible: None, game_audio: false, game_track: false, game_target: None,
            game_key: None, focused: (None, None),
        };
        engine.load_journal();
        (engine, me)
    }

    fn load_journal(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.paths.journal()) else { return };
        match serde_json::from_str::<Value>(&text) {
            Ok(data) => {
                self.record_context = data.get("record").and_then(Value::as_object).cloned();
                self.pending_replays = match (data.get("replays"), data.get("replay")) {
                    (Some(Value::Object(replays)), _) => replays.clone(),
                    (_, Some(replay)) if !replay.is_null() => Map::from_iter([("legacy".to_string(), replay.clone())]),
                    _ => Map::new(),
                };
            }
            Err(e) => eprintln!("Could not read pending-save journal: {e}"),
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn message(&self, text: impl Into<String>) {
        self.emit(Event::Message(text.into()));
    }

    fn error(&self, text: impl Into<String>) {
        self.emit(Event::Error(text.into()));
    }

    fn notify(&self, title: &str, detail: &str, tone: &str) {
        self.emit(Event::Notification { title: title.into(), detail: detail.into(), tone: tone.into() });
    }

    fn later(&self, delay: Duration, command: Command) {
        let me = self.me.clone();
        thread::spawn(move || {
            thread::sleep(delay);
            let _ = me.send(command);
        });
    }

    fn setting(&self, key: &str) -> &str {
        self.settings.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn capture_target(&self) -> &str {
        self.settings.get("capture_target").and_then(Value::as_str).unwrap_or("display")
    }

    fn int(&self, key: &str) -> i64 {
        config::int(&self.settings, key).unwrap_or(0)
    }

    /// The newest replay save still waiting for its file. Timed-out saves keep their own entry so a
    /// late file still lands in its game's folder.
    fn pending_replay(&self) -> Option<&Value> {
        self.pending_replays.values().rev().find(|c| c.get("timed_out") != Some(&Value::Bool(true)))
    }

    fn new_request(&mut self) -> String {
        self.save_count += 1;
        format!("{}-{}", self.session, self.save_count)
    }

    fn journal(&self) {
        let value = json!({"record": self.record_context, "replay": self.pending_replay(), "replays": self.pending_replays});
        if let Err(e) = atomic_json(&self.paths.journal(), &value) {
            eprintln!("Could not write the pending-save journal: {e}");
        }
    }

    fn next_wait(&self) -> Option<Duration> {
        self.rpc.as_ref()?;
        let since = |t: Option<Instant>, every: Duration| t.map_or(Duration::ZERO, |t| every.saturating_sub(t.elapsed()));
        let mut due = vec![since(self.last_poll, POLL)];
        if self.game_layer_on.is_some() || self.game_visible.is_some() || self.game_track {
            due.push(since(self.last_layer_check, FOCUS));
        }
        if !self.archive_retry.is_empty() {
            due.push(self.next_retry.saturating_duration_since(Instant::now()));
        }
        // Windows timeouts can end a little early.
        due.into_iter().min().map(|d| d + Duration::from_millis(5))
    }

    pub fn run(mut self) {
        self.catalog.discover();
        while self.running {
            if self.shutting_down {
                if let Err(e) = self.handle(Command::Shutdown) {
                    self.shutdown_failed(&e);
                }
                continue;
            }
            let command = match self.next_wait() {
                Some(wait) => self.commands.recv_timeout(wait).map_err(|e| e == RecvTimeoutError::Disconnected),
                None => self.commands.recv().map_err(|_| true),
            };
            match command {
                Err(true) => self.shutting_down = true, // every sender is gone: the app closed
                Err(false) | Ok(Command::Wake) => {}
                Ok(Command::Shutdown) => {
                    self.begin_shutdown();
                    if let Err(e) = self.handle(Command::Shutdown) {
                        self.shutdown_failed(&e);
                        continue;
                    }
                }
                Ok(command) => {
                    let name = format!("{command:?}");
                    if let Err(e) = self.handle(command) {
                        eprintln!("Command failed: {name}: {e}");
                        self.expected_stops.clear();
                        self.error(e);
                    }
                }
            }
            if self.shutting_down || !self.running {
                continue;
            }
            self.drain_continuous();
            if self.rpc.is_some() {
                if let Err(e) = self.tick() {
                    eprintln!("Recorder connection failed: {e}");
                    let active: Vec<&'static str> = [("record", self.recording), ("replay", self.replay)].into_iter()
                        .filter(|(name, active)| *active || self.announced[name]).map(|(name, _)| name).collect();
                    if active.is_empty() {
                        self.notify("Recorder disconnected", "The recorder connection was lost. Check recorder logs.", "error");
                    } else {
                        self.notify("Capture stopped unexpectedly", "Recorder connection lost. Check recorder logs.", "error");
                        self.failed_outputs.extend(active);
                        self.announced = HashMap::from([("record", false), ("replay", false)]);
                    }
                    self.drop_client();
                    self.error(format!("Native recorder connection lost: {e}. Check _Unsorted for completed files and native-engine.log for details."));
                }
            }
        }
    }

    fn tick(&mut self) -> R<()> {
        if let Some(rpc) = self.rpc.as_mut() {
            rpc.pump().map_err(|e| e.to_string())?;
        }
        self.client_events_drain();
        if self.last_poll.map_or(true, |t| t.elapsed() >= POLL) {
            self.last_poll = Some(Instant::now());
            self.poll()?;
        }
        if self.last_layer_check.map_or(true, |t| t.elapsed() >= FOCUS) {
            self.last_layer_check = Some(Instant::now());
            self.update_game_layer()?;
            self.update_game_capture()?;
        }
        if !self.archive_retry.is_empty() && Instant::now() >= self.next_retry {
            for (path, context, kind, attempts) in std::mem::take(&mut self.archive_retry) {
                self.finish_file(&path, &context, kind, attempts);
            }
            self.next_retry = Instant::now() + Duration::from_secs(1);
        }
        Ok(())
    }

    fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        let started = *self.shutdown_started.get_or_insert_with(Instant::now);
        let elapsed = started.elapsed();
        let remaining = |limit: u64| Duration::from_secs(limit).saturating_sub(elapsed).max(Duration::from_millis(10));
        for client in self.rpc.iter().chain(self.retiring.iter()) {
            client.begin_shutdown(remaining(20));
        }
        if let Some(continuous) = &self.continuous {
            continuous.begin_shutdown(remaining(25));
        }
    }

    fn finish_shutdown(&mut self) {
        for (path, context, kind, _) in std::mem::take(&mut self.archive_retry) {
            self.finish_file(&path, &context, kind, 10);
        }
        self.recording = false;
        self.replay = false;
        self.emit(Event::State(json!({"connected": false})));
        self.running = false;
        self.emit(Event::ShutdownDone(true));
    }

    /// Last-resort cleanup after bounded retries; never resume capture.
    fn abort_shutdown(&mut self) {
        for mut client in self.rpc.take().into_iter().chain(std::mem::take(&mut self.retiring)) {
            client.force_stop();
            client.disconnect();
        }
        self.client_events_drain();
        if let Some(mut continuous) = self.continuous.take() {
            continuous.abort();
            let _ = continuous.close();
            self.continuous = Some(continuous);
            self.drain_continuous();
            self.continuous = None;
        }
        self.message("Closing after a recorder timeout. Unfinished files remain in _Unsorted; check recorder logs.");
        self.finish_shutdown();
    }

    fn shutdown_failed(&mut self, error: &str) {
        eprintln!("Shutdown still finishing: {error}");
        self.shutdown_failures += 1;
        if self.shutdown_failures >= 3 || self.shutdown_started.is_some_and(|t| t.elapsed() >= Duration::from_secs(28)) {
            self.abort_shutdown();
        } else {
            self.message(format!("Still closing the recorder: {error}"));
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// Disconnects a failed recorder; one that will not exit stays tracked until shutdown.
    fn drop_client(&mut self) {
        if let Some(mut old) = self.rpc.take() {
            old.disconnect();
            if old.running() {
                self.retiring.push(old);
                self.error("The old recorder is still closing.");
            }
        }
        self.client_events_drain();
        self.emit(Event::State(json!({"connected": false})));
    }

    fn call(&mut self, method: &str, args: Value) -> Result<Value, ClientError> {
        let rpc = self.rpc.as_mut().ok_or_else(|| ClientError::Native("Click Start engine first.".into()))?;
        let result = rpc.call(method, args);
        self.client_events_drain();
        result
    }

    /// `call` for paths where any failure is just an error message.
    fn call_ok(&mut self, method: &str, args: Value) -> R<Value> {
        self.call(method, args).map_err(|e| e.to_string())
    }

    fn client_events_drain(&mut self) {
        let events = std::mem::take(&mut *self.client_events.lock().unwrap());
        for (kind, data) in events {
            self.on_event(&kind, &data);
        }
    }

    fn drain_continuous(&mut self) {
        let results: Vec<ReplayResult> = match &self.continuous {
            Some(continuous) => continuous.results.try_iter().collect(),
            None => return,
        };
        for result in results {
            match result {
                ReplayResult::Saved { path, context, gap } => {
                    let context = context.as_object().cloned().unwrap_or_default();
                    self.finish_file(&path.display().to_string(), &context, "Replay", 0);
                    if gap {
                        // only a damaged interval; normal rollover of old footage is expected
                        self.message("A replay segment failed before this save, so the footage around it is missing from this clip. The damaged part was kept in _Unsorted/_ReplayCache.");
                    }
                }
                ReplayResult::Error { message, context } | ReplayResult::Aborted { message, context } => {
                    let aborted = message.starts_with("Closing ClipNest");
                    self.error(format!("Continuous replay: {message}. Cache segments are retained under _Unsorted/_ReplayCache."));
                    if !context.is_null() && !aborted && !self.shutting_down {
                        let request = context.get("request").and_then(Value::as_str).unwrap_or("legacy").to_string();
                        self.pending_replays.remove(&request);
                        self.journal();
                    }
                }
            }
        }
    }

    fn prepare_continuous(&mut self) -> R<()> {
        if let Some(mut old) = self.continuous.take() {
            old.close()?;
        }
        let (ffmpeg, ffprobe) = crate::media::tools_path(&crate::media::chosen_folder(&self.paths.data))?;
        let me = self.me.clone();
        self.continuous = Some(ContinuousReplay::new(ffmpeg, ffprobe, &Path::new(self.setting("output")).join("_Unsorted"),
            self.int("replay_seconds") as f64, Box::new(move || { let _ = me.send(Command::Wake); }), RECOVERY_BUDGET));
        Ok(())
    }

    fn capture_app(&mut self) -> App {
        if self.capture_target() == "games" {
            if let Some(target) = &self.game_target {
                // Clips belong to the hooked game even when saved from another app.
                return target.app.clone();
            }
        }
        if matches!(self.capture_target(), "window" | "game") {
            let value = self.setting("window_value").to_string();
            return self.catalog.window_app(&value);
        }
        self.catalog.poll()
    }

    fn context(&mut self, replay: bool) -> Map<String, Value> {
        let mut app = self.capture_app();
        if replay && matches!(self.capture_target(), "display" | "displays") {
            let mut seconds = self.settings.get("replay_seconds").and_then(Value::as_f64).unwrap_or(90.0);
            if let Some(started) = self.replay_started {
                seconds = seconds.min(started.elapsed().as_secs_f64());
            }
            app = self.catalog.replay_app(seconds);
        }
        let context = json!({"output": self.setting("output"), "category": app.category, "requested": now_seconds()});
        eprintln!("Save context pid={:?} name={:?} exe={:?} category={:?} target={} replay={replay}",
                  app.pid, app.name, app.exe, app.category, self.capture_target());
        if self.game_layer_on.is_some() {
            let hook = self.game_layer_state(GAME_LAYER).unwrap_or(Value::Null);
            let window = self.last_layer_window.clone().unwrap_or_default();
            eprintln!("Save game layer drawn={:?} hooked={} hooked_exe={} foreground_fullscreen={} foreground_monitor={:?} capture_monitor={:?} affinity={}",
                      self.game_layer_on, hook["hooked"], hook["executable"], window.fullscreen, window.device, self.game_layer_device, window.affinity);
        }
        context.as_object().unwrap().clone()
    }

    fn connect_engine(&mut self) -> R<()> {
        if self.rpc.is_some() {
            return Ok(());
        }
        self.retiring.retain(|c| c.running());
        if !self.retiring.is_empty() {
            return Err("The previous native engine is still finishing. Wait before starting another session.".into());
        }
        if !self.paths.engine.join("bin/64bit/obs.dll").exists() {
            return Err("Recorder libraries are missing. Reinstall ClipNest to restore its recorder runtime.".into());
        }
        self.message("Starting ClipNest's native recording engine...");
        self.stitch = self.stitch_layout()?;
        self.session = session_id();
        let host = match &self.paths.host {
            Some(host) => host.clone(),
            None => crate::client::host_command(&self.paths.engine)?,
        };
        let queue = self.client_events.clone();
        let me = self.me.clone();
        let client = NativeClient::start(&Value::Object(self.host_settings()), &host, &self.paths.data,
            Box::new(move |kind, data| queue.lock().unwrap().push((kind.to_string(), data.clone()))),
            Arc::new(move || { let _ = me.send(Command::Wake); }))
            .map_err(|e| e.to_string())?;
        self.rpc = Some(client);
        let result = (|| -> R<()> {
            self.recording = false;
            self.replay = false;
            self.setup_sources()?;
            self.read_devices()?;
            self.call_ok("SetInputVolume", json!({"inputName": MIC, "inputVolumeMul": self.int("mic_volume") as f64 / 100.0}))?;
            self.call_ok("SetMetersShown", json!({"shown": self.meters_shown}))?;
            if !self.pending_replays.is_empty() || self.record_context.is_some() {
                self.message("An earlier session ended before sorting completed. Check _Unsorted for its files.");
            }
            self.pending_replays.clear();
            self.record_context = None;
            self.journal();
            self.message(format!("Native engine ready with {}. Start replay when you want to begin buffering.", self.setting("encoder")));
            self.poll()
        })();
        if result.is_err() {
            self.drop_client();
        }
        result
    }

    fn host_settings(&self) -> Settings {
        let mut settings = self.settings.clone();
        if let Some(stitch) = &self.stitch {
            for (key, value) in [("base_width", stitch.base.0), ("base_height", stitch.base.1), ("width", stitch.output.0), ("height", stitch.output.1)] {
                settings.insert(key.into(), value.into());
            }
        }
        settings
    }

    fn set_mic(&mut self, muted: bool) -> R<()> {
        if self.muted != Some(muted) {
            self.call_ok("SetInputMute", json!({"inputName": MIC, "inputMuted": muted}))?;
            self.muted = Some(muted);
        }
        Ok(())
    }

    fn poll(&mut self) -> R<()> {
        // Includes the replay buffer's state: one round trip per poll.
        let rec = self.call_ok("GetRecordStatus", json!({}))?;
        self.recording = rec["outputActive"].as_bool().unwrap_or(false);
        self.replay = rec["replayActive"].as_bool().unwrap_or(false);
        for (kind, active) in [("record", self.recording), ("replay", self.replay)] {
            let previous = self.announced[kind];
            if active && !previous {
                self.failed_outputs.remove(kind);
                if kind == "record" {
                    self.notify("Recording started", "Capturing your screen", "success");
                } else {
                    self.notify("Instant replay started", &format!("Keeping up to {} seconds", self.int("replay_seconds")), "success");
                }
            } else if previous && !active && !self.expected_stops.contains(kind) {
                self.output_failed(kind, "The output stopped unexpectedly. Check recorder logs.");
            } else if previous && !active && kind == "replay" {
                self.notify("Instant replay stopped", "No longer keeping footage", "success");
            }
            if !active {
                self.expected_stops.remove(kind);
            }
            self.announced.insert(kind, active);
        }
        let classic = self.setting("replay_mode") != "continuous";
        let mut timed_out = false;
        for context in self.pending_replays.values_mut() {
            let waited = now_seconds() - context["requested"].as_f64().unwrap_or(f64::MAX);
            if context.get("timed_out") != Some(&Value::Bool(true)) && classic && waited > 45.0 {
                // Stop waiting, but keep the request: a late file still belongs to its own game and folder.
                context["timed_out"] = Value::Bool(true);
                timed_out = true;
            }
        }
        if timed_out {
            self.message("Replay save is taking longer than expected. Check _Unsorted and the recorder log.");
            self.journal();
        }
        // A closed or minimized game/window legitimately has no size; restarting would throw the
        // replay buffer away. Only a display source losing its size is broken.
        let display = matches!(self.capture_target(), "display" | "displays");
        let size = rec["sourceSize"].as_array().map(|s| (s[0].as_i64().unwrap_or(0), s[1].as_i64().unwrap_or(0)));
        match size {
            Some((w, h)) if display && (self.recording || self.replay) && (w <= 0 || h <= 0) => match self.capture_missing_since {
                None => self.capture_missing_since = Some(Instant::now()),
                Some(since) if since.elapsed() >= Duration::from_secs(4)
                    && self.last_health_recovery.map_or(true, |t| t.elapsed() > Duration::from_secs(60)) && !self.shutting_down => {
                    self.capture_missing_since = None;
                    self.last_health_recovery = Some(Instant::now());
                    self.notify("Capture source lost", "Reconnecting the selected capture source; a fresh replay buffer will start.", "error");
                    return self.handle(Command::RecoverCapture("The selected capture source stopped supplying capture dimensions".into()));
                }
                Some(_) => {}
            },
            _ => self.capture_missing_since = None,
        }
        let app = self.capture_app().to_value();
        let state = json!({"connected": true, "recording": self.recording, "replay": self.replay, "timecode": rec["outputTimecode"],
            "app": app, "replay_seconds": self.int("replay_seconds"), "buffered": self.replay_started.map(|t| t.elapsed().as_secs_f64()),
            "capture_target": self.capture_target(), "capture_attached": rec["captureAttached"].as_bool().unwrap_or(false),
            "capture_method": rec.get("captureMethod").cloned().unwrap_or(json!(self.int("capture_method"))),
            "saving": self.pending_replay().is_some(), "muted": self.muted, "stats": rec.get("stats").cloned().unwrap_or(json!({})),
            "game_layer": self.game_layer_on == Some(true), "game": self.game_target.as_ref().map(|t| t.app.category.clone()),
            "game_visible": self.game_visible == Some(true), "game_audio": self.game_audio, "game_track": self.game_track});
        self.emit(Event::State(state));
        Ok(())
    }

    fn on_event(&mut self, kind: &str, data: &Value) {
        let text = |key: &str, default: &str| data.get(key).and_then(Value::as_str).unwrap_or(default).to_string();
        match kind {
            "NativeNotice" => self.message(text("message", "")),
            "NativeWarning" => {
                let output = data.get("output").and_then(Value::as_str);
                if data.get("stopped").and_then(Value::as_bool).unwrap_or(false) {
                    if let Some(output) = output.and_then(|o| ["record", "replay"].into_iter().find(|k| *k == o)) {
                        self.output_failed(output, &text("message", "Output stopped."));
                    }
                }
                self.error(text("message", "Native recorder warning"));
            }
            "InputVolumeMeters" => {
                for entry in data["inputs"].as_array().into_iter().flatten() {
                    let mut name = entry["inputName"].as_str().map(String::from);
                    if self.game_audio && matches!(name.as_deref(), Some(DESKTOP | GAME_AUDIO)) {
                        // The Desktop meter shows what the Desktop track records: the game.
                        name = (name.as_deref() == Some(GAME_AUDIO)).then(|| DESKTOP.to_string());
                    }
                    if let Some(name) = name.filter(|n| n == MIC || n == DESKTOP) {
                        let level = entry["inputLevelsMul"].as_array().into_iter().flatten()
                            .filter_map(|c| c.get(1).and_then(Value::as_f64)).fold(0.0, f64::max);
                        self.meter_levels.insert(name, json!(level));
                    }
                }
                if self.last_meter.map_or(true, |t| t.elapsed() >= Duration::from_millis(80)) {
                    self.last_meter = Some(Instant::now());
                    self.emit(Event::Meters(self.meter_levels.clone()));
                }
            }
            "ReplaySaveFailed" => {
                if !self.shutting_down {
                    for request in data["requests"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                        self.pending_replays.remove(request);
                    }
                    self.journal();
                }
                self.error(text("message", "Replay save failed."));
            }
            "ReplaySegmentClosed" => {
                let Some(continuous) = &self.continuous else { return };
                let contexts: Vec<Value> = data["save"].as_array().into_iter().flatten().filter_map(Value::as_str)
                    .filter_map(|r| self.pending_replays.get(r).cloned()).collect();
                continuous.add(&text("path", ""), data["next"].as_str(), contexts.first().cloned());
                for extra in contexts.iter().skip(1) {
                    // Saves that reach the same split share its footage; the first one files it.
                    if let Some(request) = extra["request"].as_str() {
                        self.pending_replays.remove(request);
                    }
                    self.message("Two saves arrived together, so one clip was saved for both.");
                }
                if contexts.len() > 1 {
                    self.journal();
                }
            }
            "ReplayBufferSaved" => {
                let path = text("savedReplayPath", "");
                let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let context = replay_request(&name).and_then(|r| self.pending_replays.get(r)).and_then(Value::as_object).cloned();
                match context {
                    Some(context) => self.finish_file(&path, &context, "Replay", 0),
                    // A stale or unknown callback never completes or clears another request.
                    None if !self.processed.contains(&path) => self.message("A replay this session did not request was saved in _Unsorted."),
                    None => {}
                }
            }
            "RecordStateChanged" if data["outputState"] == "STOPPED" => {
                let code = data["code"].as_i64().unwrap_or(0);
                if code != 0 || (self.announced["record"] && !self.expected_stops.contains("record")) {
                    self.output_failed("record", &format!("Recording interrupted (code {code}). Check recorder logs."));
                }
                self.recording = false;
                let path = text("outputPath", "");
                if let (false, Some(context)) = (path.is_empty(), self.record_context.clone()) {
                    self.finish_file(&path, &context, "Recording", 0);
                }
            }
            _ => {}
        }
    }

    fn output_failed(&mut self, kind: &'static str, detail: &str) {
        if kind == "record" {
            if let Some(context) = self.record_context.as_mut() {
                context.insert("interrupted".into(), true.into());
            }
        }
        if self.failed_outputs.insert(kind) {
            let title = if kind == "record" { "Recording stopped unexpectedly" } else { "Instant replay stopped unexpectedly" };
            self.notify(title, detail, "error");
        }
    }

    fn finish_file(&mut self, path: &str, context: &Map<String, Value>, kind: &'static str, attempts: u32) {
        if self.processed.contains(path) {
            return;
        }
        let output = context.get("output").and_then(Value::as_str).unwrap_or("");
        let category = context.get("category").and_then(Value::as_str).unwrap_or("Desktop");
        match archive_file(Path::new(path), Path::new(output), category) {
            Err(ArchiveError::Io(_)) if attempts < 10 => {
                self.archive_retry.push((path.to_string(), context.clone(), kind, attempts + 1));
                return;
            }
            Err(ArchiveError::Io(e)) => self.error(format!("Clip saved but could not be moved. It is still at {path}. {e}")),
            Err(ArchiveError::Refused(e)) => self.error(e),
            Ok(destination) => {
                self.emit(Event::Saved(destination.display().to_string()));
                let title = match kind {
                    "Recording" if context.get("interrupted") == Some(&Value::Bool(true)) => "Interrupted recording saved",
                    "Recording" => "Recording finished",
                    _ => "Clip saved",
                };
                // A file landed: the saved icon.
                self.notify(title, &destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "saved");
            }
        }
        self.processed.insert(path.to_string());
        if kind == "Replay" {
            let request = context.get("request").and_then(Value::as_str).unwrap_or("legacy").to_string();
            self.pending_replays.remove(&request);
        } else {
            self.record_context = None;
        }
        self.journal();
    }

    fn stop_record(&mut self) -> R<()> {
        let context = match self.record_context.clone() {
            Some(context) => context,
            None => self.context(false),
        };
        self.expected_stops.insert("record");
        let result = match self.call_ok("StopRecord", json!({})) {
            Ok(result) => result,
            Err(e) => {
                self.expected_stops.remove("record");
                return Err(e);
            }
        };
        self.recording = false;
        if let Some(path) = result["outputPath"].as_str().filter(|p| !p.is_empty()) {
            self.finish_file(path, &context, "Recording", 0);
        }
        Ok(())
    }

    /// Finalizes old files before rebuilding the D3D/WASAPI host after resume.
    fn retire_for_recovery(&mut self, reason: &str) -> R<()> {
        if self.recovery_intent.is_none() {
            if self.rpc.is_none() {
                return Ok(());
            }
            self.recovery_intent = Some((self.recording, self.replay));
        }
        if let Some(context) = self.record_context.as_mut() {
            context.insert("interrupted".into(), true.into());
            self.journal();
        }
        self.expected_stops.extend(["record", "replay"]);
        self.message(format!("{reason}. Finalizing the previous capture session..."));
        if self.rpc.is_some() {
            for (kind, status) in [("record", "GetRecordStatus"), ("replay", "GetReplayBufferStatus")] {
                let stopped = self.call_ok(status, json!({})).and_then(|s| {
                    if !s["outputActive"].as_bool().unwrap_or(false) {
                        return Ok(());
                    }
                    if kind == "record" { self.stop_record() } else { self.call_ok("StopReplayBuffer", json!({})).map(|_| ()) }
                });
                if let Err(e) = stopped {
                    eprintln!("Output stop during recovery: {kind}: {e}");
                }
            }
            let mut client = self.rpc.take().unwrap();
            if let Err(e) = client.close() {
                if client.running() {
                    // Never create a second recorder while the old process still owns files.
                    self.retiring.push(client);
                    self.client_events_drain();
                    return Err(e.to_string());
                }
                if client.finalized() {
                    eprintln!("Old recorder stalled in teardown after closing its files; replaced it");
                } else {
                    eprintln!("Old recorder exited during recovery: {e}");
                }
            }
            self.client_events_drain();
        }
        self.recording = false;
        self.replay = false;
        self.replay_started = None;
        self.announced = HashMap::from([("record", false), ("replay", false)]);
        self.emit(Event::State(json!({"connected": false})));
        if let Some(mut continuous) = self.continuous.take() {
            let closed = continuous.close();
            self.continuous = Some(continuous);
            self.drain_continuous();
            self.continuous = None;
            closed?;
        }
        if self.pending_replay().is_some() {
            self.error("A replay save was interrupted by the display/session change. Check _Unsorted and _ReplayCache for recoverable files.");
        }
        self.expected_stops.clear();
        Ok(())
    }

    /// A long GUI stall alone is not a failed recorder. Restart only if the host stops answering or an
    /// active output stops producing frames; a motionless game scene still encodes frames.
    fn check_capture_health(&mut self, reason: String, before: Option<HashMap<String, i64>>) -> R<()> {
        if self.rpc.is_none() || self.system_suspended || self.shutting_down || self.recovery_intent.is_some() {
            return Ok(());
        }
        let status = match self.call("GetRecordStatus", json!({})) {
            Ok(status) => status,
            Err(e) => {
                eprintln!("The recorder did not answer after a long pause: {e}");
                return self.handle(Command::RecoverCapture(reason));
            }
        };
        let frames: HashMap<String, i64> = status["stats"]["outputs"].as_object().into_iter().flatten()
            .map(|(name, value)| (name.clone(), value["frames"].as_i64().unwrap_or(0))).collect();
        let Some(before) = before else {
            if !frames.is_empty() {
                // nothing is recording or buffering, so nothing could be lost
                self.later(HEALTH_SAMPLE, Command::CheckCaptureHealth { reason, frames: Some(frames) });
            }
            return Ok(());
        };
        let stalled: Vec<&String> = before.iter().filter(|(name, count)| frames.get(*name).is_some_and(|now| now <= count)).map(|(n, _)| n).collect();
        if stalled.is_empty() {
            eprintln!("The recorder kept producing frames through a long pause; capture continues without a restart");
            return Ok(());
        }
        eprintln!("Outputs stopped producing frames after a long pause: {}", stalled.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
        self.handle(Command::RecoverCapture(reason))
    }

    fn recover_capture(&mut self, reason: &str, retries: Option<u32>) -> R<()> {
        let retries = match retries {
            Some(retries) => retries,
            None => {
                self.retire_for_recovery(reason)?;
                RECOVERY_RETRIES
            }
        };
        let Some(intent) = self.recovery_intent else { return Ok(()) };
        if self.shutting_down {
            return Ok(());
        }
        if self.rpc.is_some() {
            // started by hand while a retry was waiting
            self.recovery_intent = None;
            return Ok(());
        }
        if let Err(e) = self.connect_engine() {
            // A few tries per Windows event, then it stays stopped instead of retrying forever.
            if retries == 0 || self.shutting_down {
                self.recovery_intent = None;
                return Err(e);
            }
            eprintln!("Capture recovery could not start the recorder; {retries} retries left: {e}");
            self.message(format!("Recorder could not restart yet. Trying again in {} seconds.", AUTO_START_RETRY.as_secs()));
            self.later(AUTO_START_RETRY, Command::RetryRecovery(reason.into(), retries - 1));
            return Ok(());
        }
        self.recovery_intent = None;
        if self.shutting_down {
            return Ok(());
        }
        let (record, replay) = intent;
        if replay {
            self.handle(Command::ToggleReplay)?;
        }
        if record && !self.shutting_down {
            self.handle(Command::ToggleRecord)?;
        }
        let detail = if record || replay { "A fresh session started. Footage across sleep/lock/display changes is not continuous." } else { "Recorder devices reconnected." };
        self.notify("Capture recovered", detail, "success");
        Ok(())
    }

    /// Starts the engine and replay when ClipNest opens. Right after Windows sign-in the audio and
    /// display devices can still be missing, so a failed start retries.
    fn auto_start(&mut self, retries: u32) -> R<()> {
        if let Err(e) = self.connect_engine() {
            if retries == 0 || self.shutting_down {
                return Err(e);
            }
            eprintln!("Automatic engine start failed; {retries} retries left: {e}");
            self.message(format!("Recorder not ready yet. Trying again in {} seconds.", AUTO_START_RETRY.as_secs()));
            self.later(AUTO_START_RETRY, Command::AutoStart(retries - 1));
            return Ok(());
        }
        if !self.call_ok("GetReplayBufferStatus", json!({}))?["outputActive"].as_bool().unwrap_or(false) {
            self.handle(Command::ToggleReplay)?;
        }
        Ok(())
    }

    fn save_settings(&mut self, data: Settings) -> R<()> {
        atomic_json(&self.paths.settings(), &Value::Object(data.clone())).map_err(|e| e.to_string())?;
        self.settings = data;
        self.sync_catalog();
        self.emit(Event::Applied(self.settings.clone()));
        Ok(())
    }

    fn sync_catalog(&mut self) {
        self.catalog.custom = self.settings.get("games").and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect()).unwrap_or_default();
        self.catalog.guess_fullscreen = config::flag(&self.settings, "guess_fullscreen_games");
    }

    fn apply_audio_devices(&mut self, data: Option<&Settings>, only: &[&str]) -> R<()> {
        let mut proposed = Map::new();
        for key in ["desktop_device", "mic_device"] {
            let value = data.and_then(|d| d.get(key)).or_else(|| self.settings.get(key)).cloned().unwrap_or(Value::Null);
            if !value.as_str().is_some_and(|v| !v.is_empty()) {
                return Err("Choose valid audio devices.".into());
            }
            proposed.insert(key.into(), value);
        }
        if self.rpc.is_some() {
            let mut sources = Vec::new();
            let mut unavailable = Vec::new();
            let (routes, _) = self.audio_routes();
            for (key, name) in [("desktop_device", DESKTOP), ("mic_device", MIC)] {
                let mask: u32 = routes[name].iter().map(|t| 1u32 << (t - 1)).sum();
                if !only.contains(&key) {
                    continue;
                }
                let device = proposed[key].as_str().unwrap_or("").to_string();
                let devices = self.call_ok("GetInputPropertiesListPropertyItems", json!({"inputName": name, "propertyName": "device_id"}))?;
                let present = devices["propertyItems"].as_array().into_iter().flatten()
                    .any(|d| d["itemValue"] == device.as_str() && d.get("itemEnabled").and_then(Value::as_bool).unwrap_or(true));
                if device != "default" && !present {
                    let detail = format!("{name}: the selected device is disconnected. Reconnect it or choose System default in Audio settings.");
                    if data.is_some() {
                        return Err(detail);
                    }
                    unavailable.push(detail);
                    continue;
                }
                // Game-only audio, or a layout without Mix and Desktop, keeps system output out.
                let silent = name == DESKTOP && (self.game_audio || mask == 0);
                let device_id = if name == MIC { crate::audio::recording_device(&device) } else { device };
                sources.push(json!({"inputName": name, "device_id": device_id, "mixers": if silent { 0 } else { mask },
                    "volume": if name == MIC { self.int("mic_volume") as f64 / 100.0 } else { 1.0 },
                    "muted": if name == MIC { self.muted == Some(true) } else { silent }}));
            }
            if !sources.is_empty() {
                self.call_ok("ReconnectAudioSources", json!({"sources": sources}))?;
            }
            self.meter_levels.clear();
            self.emit(Event::Meters(Map::new()));
            for detail in unavailable {
                self.notify("Audio device unavailable", &detail, "error");
                self.message(detail);
            }
        }
        self.settings.extend(proposed);
        atomic_json(&self.paths.settings(), &Value::Object(self.settings.clone())).map_err(|e| e.to_string())?;
        if data.is_some() {
            self.emit(Event::Applied(self.settings.clone()));
        }
        if self.rpc.is_some() {
            self.read_devices()?;
            self.message("Available audio devices reconnected. Video capture continues; a brief audio gap during endpoint switching is expected.");
        } else {
            self.message("Audio device choices saved for the next capture session.");
        }
        Ok(())
    }

    fn handle(&mut self, command: Command) -> R<()> {
        if self.shutting_down && !matches!(command, Command::Shutdown) {
            return Ok(());
        }
        match command {
            Command::SuspendCapture(reason) => {
                self.system_suspended = true;
                self.retire_for_recovery(&reason)?;
                if self.recovery_intent.is_some_and(|(record, replay)| record || replay) {
                    self.notify("Capture paused", &format!("{reason}. Capture will restart in a fresh session after unlock/resume."), "error");
                }
                return Ok(());
            }
            Command::CheckCaptureHealth { reason, frames } => return self.check_capture_health(reason, frames),
            Command::RecoverCapture(reason) => {
                if reason == DISPLAY_CHANGED && self.rpc.is_some() && self.recovery_intent.is_none() && !self.system_suspended
                    && !matches!(self.capture_target(), "display" | "displays") {
                    // Game and window capture do not depend on the display mode, and Alt-Tab
                    // from an exclusive fullscreen game changes it. Keep the replay running.
                    eprintln!("Display configuration changed; {} capture continues without a restart", self.capture_target());
                    return Ok(());
                }
                self.system_suspended = false;
                let reason = if reason.is_empty() { "Display resumed".to_string() } else { reason };
                return self.recover_capture(&reason, None).inspect_err(|_| self.recovery_failed());
            }
            Command::RetryRecovery(reason, retries) => {
                if self.system_suspended {
                    return Ok(()); // unlock/resume restarts capture with the same intent
                }
                return self.recover_capture(&reason, Some(retries)).inspect_err(|_| self.recovery_failed());
            }
            Command::Connect | Command::ToggleReplay | Command::ToggleRecord | Command::SaveReplay if self.system_suspended => {
                self.message("Capture is paused until Windows resumes and the session is unlocked.");
                return Ok(());
            }
            _ => {}
        }
        match command {
            Command::Connect => self.connect_engine()?,
            Command::AutoStart(retries) => self.auto_start(retries)?,
            Command::ApplyAudio(data) => self.apply_audio_devices(Some(&data), &["desktop_device", "mic_device"])?,
            Command::AudioDevicesChanged { inputs, outputs } => {
                if self.rpc.is_some() && !self.system_suspended {
                    // OBS's WASAPI sources already follow the Windows default endpoint; rebuilding
                    // them only adds audio gaps. Pinned devices need a new client.
                    let keys: Vec<&str> = [("desktop_device", outputs), ("mic_device", inputs)].into_iter()
                        .filter(|(key, side)| *side && (self.setting(key) != "default" || *key == "mic_device")).map(|(k, _)| k).collect();
                    if keys.is_empty() {
                        eprintln!("Audio endpoints changed; default-device sources follow Windows without a rebuild");
                    } else {
                        self.apply_audio_devices(None, &keys)?;
                    }
                }
            }
            Command::ToggleReplay => {
                self.replay = self.call_ok("GetReplayBufferStatus", json!({}))?["outputActive"].as_bool().unwrap_or(false);
                if self.replay && self.pending_replay().is_some() {
                    return Err("Wait for the replay save to finish before stopping its buffer.".into());
                }
                if !self.replay && self.setting("replay_mode") == "continuous" {
                    self.prepare_continuous()?;
                }
                if self.replay {
                    self.expected_stops.insert("replay");
                }
                let method = if self.replay { "StopReplayBuffer" } else { "StartReplayBuffer" };
                if let Err(e) = self.call_ok(method, json!({})) {
                    self.expected_stops.remove("replay");
                    return Err(e);
                }
                self.replay_started = if self.replay { None } else { Some(Instant::now()) };
                self.replay = !self.replay;
                self.poll()?;
            }
            Command::SaveReplay => {
                if self.rpc.is_none() {
                    // e.g. recovery gave up; say so instead of failing inside the game-layer lookup
                    self.notify("Replay is not running", "Nothing was saved. Press Start engine to start replay.", "error");
                    return Ok(());
                }
                self.notify("Instant replay saving\u{2026}", "Save requested. Waiting for confirmation.", "progress");
                let mut context = self.context(true);
                let request = self.new_request();
                context.insert("request".into(), request.clone().into());
                self.pending_replays.insert(request.clone(), Value::Object(context));
                self.journal();
                if let Err(e) = self.call_ok("SaveReplayBuffer", json!({"token": request})) {
                    self.pending_replays.remove(&request);
                    self.journal();
                    return Err(e);
                }
                self.message("Saving replay...");
            }
            Command::ToggleRecord => {
                self.recording = self.call_ok("GetRecordStatus", json!({}))?["outputActive"].as_bool().unwrap_or(false);
                if self.recording {
                    self.stop_record()?;
                } else {
                    self.record_context = Some(self.context(false));
                    self.journal();
                    if let Err(e) = self.call_ok("StartRecord", json!({})) {
                        self.record_context = None;
                        self.journal();
                        return Err(e);
                    }
                    self.recording = true;
                }
                self.poll()?;
            }
            Command::Mic { mode, volume, pressed } => {
                let changed = mode != self.setting("mic_mode") || volume != self.int("mic_volume");
                self.settings.insert("mic_mode".into(), mode.clone().into());
                self.settings.insert("mic_volume".into(), volume.into());
                if self.rpc.is_some() {
                    self.set_mic(mode == "Muted" || (mode == "Push to talk" && !pressed))?;
                    if changed {
                        self.call_ok("SetInputVolume", json!({"inputName": MIC, "inputVolumeMul": volume as f64 / 100.0}))?;
                    }
                }
                if changed {
                    atomic_json(&self.paths.settings(), &Value::Object(self.settings.clone())).map_err(|e| e.to_string())?;
                }
            }
            Command::Meters(shown) => {
                self.meters_shown = shown;
                if self.rpc.is_some() {
                    self.call_ok("SetMetersShown", json!({"shown": shown}))?;
                }
                if !shown {
                    self.meter_levels.clear();
                    self.emit(Event::Meters(Map::new()));
                }
            }
            Command::Apply(data) => {
                config::validate(&data)?;
                if self.rpc.is_some() && !needs_reconnect(&self.settings, &data) {
                    // Shortcuts, notifications and appearance apply live; capture keeps running.
                    self.save_settings(data)?;
                    self.message("Settings saved.");
                    return Ok(());
                }
                if self.rpc.is_some() {
                    let status = self.call_ok("GetRecordStatus", json!({}))?;
                    if status["outputActive"].as_bool().unwrap_or(false) || status["replayActive"].as_bool().unwrap_or(false) {
                        return Err("Stop recording and replay before applying capture settings.".into());
                    }
                }
                if self.pending_replay().is_some() || !self.archive_retry.is_empty() {
                    return Err("Wait for the pending clip save before applying settings.".into());
                }
                self.save_settings(data)?;
                if let Some(mut old) = self.rpc.take() {
                    self.emit(Event::State(json!({"connected": false})));
                    if let Err(e) = old.close() {
                        if old.running() {
                            self.retiring.push(old);
                            self.client_events_drain();
                            return Err(e.to_string());
                        }
                        self.message("Settings saved. The inactive old engine exited unexpectedly; starting a fresh engine.");
                    }
                    self.client_events_drain();
                }
                self.message("Settings saved. Reconnecting the recorder...");
                self.connect_engine()?;
            }
            Command::MapGame(path, name) => {
                let games = self.settings.entry("games").or_insert_with(|| json!({}));
                if let Some(games) = games.as_object_mut() {
                    games.insert(path.to_lowercase(), name.clone().into());
                }
                self.sync_catalog();
                atomic_json(&self.paths.settings(), &Value::Object(self.settings.clone())).map_err(|e| e.to_string())?;
                self.message(format!("Future clips from this application will use {name}."));
            }
            Command::RefreshDevices => self.read_devices()?,
            Command::Shutdown => self.shutdown()?,
            _ => {}
        }
        Ok(())
    }

    fn recovery_failed(&self) {
        self.notify("Replay is not running", "ClipNest could not restart the recorder. Press Start engine to try again.", "error");
    }

    fn shutdown(&mut self) -> R<()> {
        self.begin_shutdown();
        self.expected_stops.extend(["record", "replay"]);
        if let Some(closed) = self.rpc.as_ref().map(|c| c.is_closed()) {
            if !closed {
                // A failed stop must not skip the other output or host cleanup.
                let recording = self.call_ok("GetRecordStatus", json!({})).map(|s| s["outputActive"].as_bool().unwrap_or(false));
                if let Err(e) = recording.and_then(|active| if active { self.stop_record() } else { Ok(()) }) {
                    eprintln!("Recording stop failed; continuing native shutdown: {e}");
                }
                let deadline = (Instant::now() + Duration::from_secs(12)).min(self.shutdown_started.unwrap_or_else(Instant::now) + Duration::from_secs(12));
                while self.pending_replay().is_some() && Instant::now() < deadline {
                    if self.rpc.as_mut().map(|c| c.pump()).transpose().is_err() {
                        break;
                    }
                    self.client_events_drain();
                    self.drain_continuous();
                    thread::sleep(Duration::from_millis(30));
                }
                let replay = self.call_ok("GetReplayBufferStatus", json!({})).map(|s| s["outputActive"].as_bool().unwrap_or(false));
                if let Err(e) = replay.and_then(|active| if active { self.call_ok("StopReplayBuffer", json!({})).map(|_| ()) } else { Ok(()) }) {
                    eprintln!("Replay stop failed; continuing native shutdown: {e}");
                }
            }
            let mut client = self.rpc.take().unwrap();
            if let Err(e) = client.close() {
                if client.running() {
                    self.rpc = Some(client);
                    return Err(e.to_string());
                }
                eprintln!("Native host exited without a clean shutdown reply: {e}");
            }
            self.client_events_drain();
            if client.forced() {
                if let Some(continuous) = &self.continuous {
                    continuous.abort();
                }
                self.message("The recorder stalled while closing. Unfinished files and replay cache have been retained in _Unsorted.");
            }
        }
        // Clients retired after a connection failure also belong to this app.
        for mut client in std::mem::take(&mut self.retiring) {
            client.disconnect();
        }
        self.client_events_drain();
        if let Some(mut continuous) = self.continuous.take() {
            let closed = continuous.close();
            self.continuous = Some(continuous);
            self.drain_continuous();
            self.continuous = None;
            closed?;
        }
        // Retry sorting only after native file handles and replay jobs finish.
        self.finish_shutdown();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        json!({"capture_target": "display", "window_value": "", "replay_key": "PgDn", "fps": 60}).as_object().unwrap().clone()
    }

    #[test]
    fn only_recorder_settings_restart_capture() {
        let old = settings();
        let mut new = old.clone();
        new.insert("replay_key".into(), "F9".into());
        new.insert("notification_corner".into(), "Top left".into());
        assert!(!needs_reconnect(&old, &new));
        new.insert("fps".into(), 90.into());
        assert!(needs_reconnect(&old, &new));
        // An unrefreshed window list sends "" outside window capture.
        let mut window = old.clone();
        window.insert("window_value".into(), "x:y:z.exe".into());
        assert!(!needs_reconnect(&window, &old));
    }

    #[test]
    fn classic_save_names_carry_their_request() {
        assert_eq!(replay_request("Replay_3fa9c2b1-4_2026-12-19_19-02-11_123456.mkv"), Some("3fa9c2b1-4"));
        assert_eq!(replay_request("Replay_2026-12-19_19-02-11.mkv"), None);
        assert_eq!(replay_request("Recording_2026.mkv"), None);
    }

    #[test]
    fn newest_registered_source_kind_wins() {
        let kinds: Vec<String> = ["game_capture", "monitor_capture", "game_capture_v2", "game_capturex"].iter().map(|s| s.to_string()).collect();
        assert_eq!(input_kind(&kinds, "game_capture").as_deref(), Some("game_capture_v2"));
        assert_eq!(input_kind(&kinds, "window_capture"), None);
        assert_eq!(track_flags(&[1, 3])["3"], true);
        assert_eq!(track_flags(&[1, 3])["2"], false);
    }

    #[test]
    fn journal_round_trips_and_reads_the_legacy_shape() {
        let data = std::env::temp_dir().join(format!("clipnest-journal-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("pending.json"), r#"{"record": null, "replay": {"category": "Valorant", "requested": 1}}"#).unwrap();
        let paths = Paths { data: data.clone(), engine: data.join("engine"), host: None };
        let (tx, _rx) = channel();
        let (engine, _) = Engine::new(settings(), paths.clone(), tx.clone());
        assert_eq!(engine.pending_replays["legacy"]["category"], "Valorant");
        let (mut engine, _) = Engine::new(settings(), paths.clone(), tx.clone());
        engine.pending_replays.insert("s1-1".into(), json!({"request": "s1-1", "timed_out": true}));
        engine.journal();
        let (reloaded, _) = Engine::new(settings(), paths, tx);
        assert_eq!(reloaded.pending_replays.len(), 2);
        // A timed-out save is not the one waited for.
        assert_eq!(reloaded.pending_replay().unwrap()["category"], "Valorant");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn late_and_duplicate_callbacks_leave_the_newer_save_pending() {
        let data = std::env::temp_dir().join(format!("clipnest-late-replay-{}", std::process::id()));
        let output = data.join("clips");
        let staging = output.join("_Unsorted");
        std::fs::create_dir_all(&staging).unwrap();
        let paths = Paths { data: data.clone(), engine: data.join("engine"), host: None };
        let (events, received) = channel();
        let (mut engine, _) = Engine::new(settings(), paths, events);
        engine.pending_replays.insert("s1-1".into(), json!({
            "request": "s1-1", "category": "Helldivers 2", "output": output, "timed_out": true,
        }));
        engine.pending_replays.insert("s1-2".into(), json!({
            "request": "s1-2", "category": "Desktop", "output": output,
        }));
        let late = staging.join("Replay_s1-1_2026-12-19_19-02-11_123456.mkv");
        std::fs::write(&late, b"original replay").unwrap();
        let callback = json!({"savedReplayPath": late});
        engine.on_event("ReplayBufferSaved", &callback);
        engine.on_event("ReplayBufferSaved", &callback);

        assert!(!engine.pending_replays.contains_key("s1-1"));
        assert_eq!(engine.pending_replay().unwrap()["request"], "s1-2");
        let saved: Vec<_> = received.try_iter().filter_map(|event| match event {
            Event::Saved(path) => Some(PathBuf::from(path)),
            _ => None,
        }).collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].parent(), Some(output.join("Helldivers 2").as_path()));
        assert_eq!(std::fs::read(&saved[0]).unwrap(), b"original replay");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn lock_blocks_capture_and_unlock_does_not_start_an_idle_engine() {
        let data = std::env::temp_dir().join(format!("clipnest-locked-{}", std::process::id()));
        // Even an unexpected attempt to connect could only start this missing executable.
        let paths = Paths { data: data.clone(), engine: data.join("engine"), host: Some(data.join("missing.exe")) };
        let (events, received) = channel();
        let (mut engine, _) = Engine::new(settings(), paths, events);
        engine.handle(Command::SuspendCapture("Windows locked".into())).unwrap();
        for command in [Command::Connect, Command::ToggleReplay, Command::ToggleRecord, Command::SaveReplay] {
            engine.handle(command).unwrap();
        }
        assert!(engine.system_suspended);
        assert_eq!(received.try_iter().filter(|event| matches!(event, Event::Message(message)
            if message.contains("Capture is paused"))).count(), 4);

        engine.handle(Command::RecoverCapture("Windows unlocked".into())).unwrap();
        assert!(!engine.system_suspended);
        assert!(engine.rpc.is_none());
        assert!(engine.recovery_intent.is_none());
    }
}
