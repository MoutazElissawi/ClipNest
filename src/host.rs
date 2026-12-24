//! Private libobs host (port of recorder/native_host.py). It answers the same
//! JSON-lines protocol, so the Python app can drive it unchanged.
use std::collections::HashMap;
use std::ffi::CStr;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{self, flag, int, Settings};
use crate::obs::{c, decode, obs_path, Api, AudioInfo, CallData, Signal, Vec2, VideoInfo, P};
use crate::tasks;

type R<T> = Result<T, String>;

const OBS_ORDER_MOVE_BOTTOM: i32 = 3; // enum obs_order_movement
const RECORD: usize = 0;
const REPLAY: usize = 1;
const KINDS: [&str; 2] = ["record", "replay"];
const TITLES: [&str; 2] = ["Record", "Replay"];

fn stamp(format: &str) -> String {
    chrono::Local::now().format(format).to_string()
}

/// State libobs's signal threads share with the request thread.
pub struct Shared {
    out: Mutex<Box<dyn Write + Send>>,
    stop: [(Mutex<bool>, Condvar); 2],
    record_path: Mutex<String>,
    /// Continuous replay: the segment being written and saves waiting for its split.
    segment: Mutex<(String, Vec<String>)>,
}

impl Shared {
    pub fn new(out: Box<dyn Write + Send>) -> Arc<Shared> {
        Arc::new(Shared {
            out: Mutex::new(out),
            stop: [(Mutex::new(false), Condvar::new()), (Mutex::new(false), Condvar::new())],
            record_path: Mutex::new(String::new()),
            segment: Mutex::new((String::new(), Vec::new())),
        })
    }

    pub fn send(&self, value: &Value) {
        let mut out = self.out.lock().unwrap();
        let _ = writeln!(out, "{value}").and_then(|_| out.flush());
    }

    pub fn emit(&self, event: &str, data: Value) {
        self.send(&json!({"event": event, "data": data}));
    }

    fn signal_stop(&self, kind: usize) {
        let (flag, condvar) = &self.stop[kind];
        *flag.lock().unwrap() = true;
        condvar.notify_all();
    }
}

struct OutputCtx {
    kind: usize,
    output: usize,
    api: &'static Api,
    shared: Arc<Shared>,
}

struct MeterCtx {
    name: String,
    last: Mutex<Option<Instant>>,
    shared: Arc<Shared>,
}

unsafe extern "C" fn on_stop(param: P, calldata: *mut CallData) {
    let ctx = &*(param as *const OutputCtx);
    let mut code: i64 = 0;
    (ctx.api.calldata_get_data)(calldata, c"code".as_ptr(), (&mut code as *mut i64).cast(), 8);
    if ctx.kind == RECORD {
        let path = ctx.shared.record_path.lock().unwrap().clone();
        ctx.shared.emit("RecordStateChanged", json!({"outputState": "STOPPED", "outputPath": path, "outputActive": false, "code": code}));
    }
    if ctx.kind == REPLAY {
        let requests = std::mem::take(&mut ctx.shared.segment.lock().unwrap().1);
        if !requests.is_empty() {
            ctx.shared.emit("ReplaySaveFailed", json!({"message": "Replay stopped before the requested split completed. Cached segments remain available.", "requests": requests}));
        }
    }
    if code != 0 {
        let error = decode((ctx.api.obs_output_get_last_error)(ctx.output as P));
        ctx.shared.emit("NativeWarning", json!({"message": format!("{} stopped with error {code}: {error}", TITLES[ctx.kind]),
                                               "output": KINDS[ctx.kind], "code": code, "stopped": true}));
    }
    ctx.shared.signal_stop(ctx.kind);
}

unsafe extern "C" fn on_file_changed(param: P, calldata: *mut CallData) {
    let ctx = &*(param as *const OutputCtx);
    let mut next: *const std::ffi::c_char = std::ptr::null();
    (ctx.api.calldata_get_string)(calldata, c"next_file".as_ptr(), &mut next);
    let mut segment = ctx.shared.segment.lock().unwrap();
    let previous = std::mem::replace(&mut segment.0, decode(next));
    let requested = std::mem::take(&mut segment.1);
    let next_path = segment.0.clone();
    drop(segment);
    if !previous.is_empty() {
        ctx.shared.emit("ReplaySegmentClosed", json!({"path": previous, "next": next_path, "save": requested}));
    }
}

unsafe extern "C" fn on_saved(param: P, _calldata: *mut CallData) {
    let ctx = &*(param as *const OutputCtx);
    match ctx.api.procedure(ctx.output as P, "get_last_replay", Some("path")) {
        Ok(path) => ctx.shared.emit("ReplayBufferSaved", json!({"savedReplayPath": path})),
        Err(message) => ctx.shared.emit("NativeWarning", json!({"message": message})),
    }
}

unsafe extern "C" fn on_meter(param: P, _magnitude: *const f32, peak: *const f32, _input_peak: *const f32) {
    let ctx = &*(param as *const MeterCtx);
    {
        let mut last = ctx.last.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let channels: Vec<Value> = (0..2)
        .map(|i| {
            let db = *peak.add(i);
            json!([0, if db.is_finite() { 10f64.powf(db as f64 / 20.0) } else { 0.0 }, 0])
        })
        .collect();
    ctx.shared.emit("InputVolumeMeters", json!({"inputs": [{"inputName": ctx.name, "inputLevelsMul": channels}]}));
}

struct Input {
    name: String,
    source: P,
    kind: String,
    item: P,
    settings: Settings,
}

pub struct Host {
    shared: Arc<Shared>,
    api: Option<&'static Api>,
    started: bool,
    scene: P,
    inputs: Vec<Input>,
    outputs: [P; 2],
    encoders: Vec<P>,
    callbacks: Vec<(P, &'static CStr, Signal, P)>,
    meters: Vec<(P, P)>,
    source_meters: HashMap<String, P>,
    /// Detached meters cost OBS's audio thread nothing.
    meters_shown: bool,
    screen_transform: Option<Value>,
    screen_transforms: HashMap<String, Value>,
    stopping: [bool; 2],
    record_start: Option<Instant>,
    settings: Settings,
    com_initialized: bool,
    capture_attached: bool,
    capture_method: i64,
    staging: PathBuf,
}

fn screen_name(name: &str) -> bool {
    name == "CN Screen" || name.starts_with("CN Screen ")
}

fn f32_of(value: &Value, key: &str) -> f32 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0) as f32
}

fn u32_of(value: &Value, key: &str) -> u32 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0) as u32
}

fn str_arg<'a>(args: &'a Value, key: &str) -> R<&'a str> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("'{key}'"))
}

impl Host {
    pub fn new(shared: Arc<Shared>) -> Host {
        Host {
            shared,
            api: None,
            started: false,
            scene: std::ptr::null_mut(),
            inputs: Vec::new(),
            outputs: [std::ptr::null_mut(); 2],
            encoders: Vec::new(),
            callbacks: Vec::new(),
            meters: Vec::new(),
            source_meters: HashMap::new(),
            meters_shown: true,
            screen_transform: None,
            screen_transforms: HashMap::new(),
            stopping: [false; 2],
            record_start: None,
            settings: Settings::new(),
            com_initialized: false,
            capture_attached: false,
            capture_method: 2,
            staging: PathBuf::new(),
        }
    }

    fn lib(&self) -> &'static Api {
        self.api.expect("libobs is loaded once started")
    }

    fn emit(&self, event: &str, data: Value) {
        self.shared.emit(event, data);
    }

    fn input(&self, name: &str) -> R<&Input> {
        self.inputs.iter().find(|i| i.name == name).ok_or_else(|| format!("'{name}'"))
    }

    fn input_mut(&mut self, name: &str) -> R<&mut Input> {
        self.inputs.iter_mut().find(|i| i.name == name).ok_or_else(|| format!("'{name}'"))
    }

    fn setting_str(&self, key: &str) -> &str {
        self.settings.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn initialize(&mut self, settings: &Value) -> R<Value> {
        let s = settings.as_object().cloned().ok_or("Settings must be an object.")?;
        config::validate(&s)?;
        self.settings = s;
        let method_key = if self.setting_str("capture_target") == "window" { "window_method" } else { "capture_method" };
        self.capture_method = if self.settings.contains_key(method_key) { int(&self.settings, method_key)? } else { 2 };
        eprintln!("Capture target: {}; method: {}; window: {}",
                  self.settings.get("capture_target").and_then(Value::as_str).unwrap_or("display"),
                  self.capture_method, self.setting_str("window_value"));
        unsafe {
            use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
            if SetProcessDpiAwarenessContext(-4isize as _) == 0 {
                eprintln!("DPI awareness request returned {}", windows_sys::Win32::Foundation::GetLastError());
            }
            let result = windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2);
            if result != 0 && result != 1 {
                return Err(format!("Windows COM initialization failed: {result}"));
            }
        }
        self.com_initialized = true;
        self.staging = PathBuf::from(self.setting_str("output").replace('/', "\\")).join("_Unsorted");
        std::fs::create_dir_all(&self.staging).map_err(|e| format!("Could not create the clip folder: {e}"))?;
        let config_dir = config::data_dir().join("native-config");
        std::fs::create_dir_all(&config_dir).map_err(|e| format!("Could not create the engine config folder: {e}"))?;
        let engine = config::engine_dir();
        let l: &'static Api = Box::leak(Box::new(Api::load(&engine)?));
        self.api = Some(l);
        eprintln!("ClipNest {} host: {}; encoder: {}{}", crate::VERSION,
                  std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default(),
                  self.setting_str("encoder"), if flag(&self.settings, "hdr") { " (HDR)" } else { "" });
        unsafe {
            if !(l.obs_startup)(c"en-US".as_ptr(), obs_path(&config_dir).as_ptr(), std::ptr::null_mut()) {
                return Err("libobs initialization failed. See native-engine.log.".into());
            }
            self.started = true;
            tasks::start();
            (l.obs_set_ui_task_handler)(tasks::handler);
            (l.obs_add_data_path)(obs_path(&engine.join("data/libobs")).as_ptr());
            let graphics = obs_path(&engine.join("bin/64bit/libobs-d3d11.dll"));
            let hdr = flag(&self.settings, "hdr");
            let (width, height) = (int(&self.settings, "width")? as u32, int(&self.settings, "height")? as u32);
            let base_width = if self.settings.contains_key("base_width") { int(&self.settings, "base_width")? as u32 } else { width };
            let base_height = if self.settings.contains_key("base_height") { int(&self.settings, "base_height")? as u32 } else { height };
            // Stitched displays render on a full-size base canvas and encode a scaled output.
            // HDR is 10-bit P010 in Rec. 2100 PQ; SDR is 8-bit NV12 in Rec. 709. Both use limited range.
            let mut video = VideoInfo {
                graphics_module: graphics.as_ptr(), fps_num: int(&self.settings, "fps")? as u32, fps_den: 1,
                base_width, base_height, output_width: width, output_height: height,
                output_format: if hdr { 18 } else { 2 }, adapter: 0, gpu_conversion: true,
                colorspace: if hdr { 4 } else { 2 }, range: 1, scale_type: 2,
            };
            let result = (l.obs_reset_video)(&mut video);
            if result != 0 {
                return Err(format!("Direct3D initialization failed (libobs code {result}). Check graphics drivers and native-engine.log."));
            }
            // The OBS app sets these from its settings; left unset, HDR output is black.
            (l.obs_set_video_levels)(300.0, 1000.0);
            if !(l.obs_reset_audio)(&AudioInfo { samples_per_sec: 48000, speakers: 2 }) {
                return Err("Could not initialize 48 kHz stereo audio.".into());
            }
            for name in ["win-capture", "win-wasapi", "obs-ffmpeg", "obs-x264", "obs-nvenc"] {
                let mut module: P = std::ptr::null_mut();
                let binary = obs_path(&engine.join("obs-plugins/64bit").join(format!("{name}.dll")));
                let data = obs_path(&engine.join("data/obs-plugins").join(name));
                let result = (l.obs_open_module)(&mut module, binary.as_ptr(), data.as_ptr());
                if result != 0 || !(l.obs_init_module)(module) {
                    if name == "obs-nvenc" {
                        self.emit("NativeWarning", json!({"message": "NVIDIA encoder initialization failed. See native-engine.log for the helper or driver error."}));
                        continue;
                    }
                    return Err(format!("Could not load {name} (code {result}). See native-engine.log."));
                }
            }
            (l.obs_post_load_modules)();
            Ok(json!({"version": decode((l.obs_get_version_string)()), "encoders": l.enumerate(l.obs_enum_encoder_types)}))
        }
    }

    fn active(&self, kind: usize) -> bool {
        !self.outputs[kind].is_null() && unsafe { (self.lib().obs_output_active)(self.outputs[kind]) }
    }

    fn release_idle_capture(&mut self) {
        if self.capture_attached && !self.active(RECORD) && !self.active(REPLAY) {
            unsafe { (self.lib().obs_set_output_source)(0, std::ptr::null_mut()) };
            self.capture_attached = false;
        }
    }

    fn capture_ready(&self, timeout: f64) -> R<bool> {
        let screen = self.input("CN Screen").map_err(|_| "Screen source is missing. Reconnect the engine.".to_string())?.source;
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            let l = self.lib();
            if unsafe { (l.obs_source_get_width)(screen) > 0 && (l.obs_source_get_height)(screen) > 0 } {
                return Ok(true);
            }
            sleep(Duration::from_millis(50));
        }
        Ok(false)
    }

    /// New capture clients for a new session; never disturb shared live output.
    fn refresh_idle_screen(&mut self) -> R<()> {
        if self.capture_attached || self.active(RECORD) || self.active(REPLAY) {
            return Ok(());
        }
        if self.setting_str("capture_target") == "games" {
            // A game hook is not a display client, and a fresh source would lose its shown/black state.
            return Ok(());
        }
        let names: Vec<String> = self.inputs.iter().map(|i| i.name.clone()).filter(|n| screen_name(n)).collect();
        for name in names {
            self.refresh_screen(&name)?;
        }
        Ok(())
    }

    fn refresh_screen(&mut self, name: &str) -> R<()> {
        let l = self.lib();
        let (old, kind, settings, old_item) = {
            let input = self.input(name)?;
            (input.source, input.kind.clone(), Value::Object(input.settings.clone()), input.item)
        };
        let data = l.data(&settings)?;
        let source = unsafe { (l.obs_source_create)(c(&kind).as_ptr(), c(&format!("{name} reconnecting")).as_ptr(), data.pointer, std::ptr::null_mut()) };
        drop(data);
        if source.is_null() {
            return Err("Could not reconnect the screen source; recording was not started.".into());
        }
        unsafe {
            let item = (l.obs_scene_add)(self.scene, source);
            if item.is_null() {
                (l.obs_source_release)(source);
                return Err("Could not attach the reconnected screen source.".into());
            }
            // obs_scene_add puts the new item on top. Displays must stay underneath
            // the game layer, or they cover the hooked game (VALORANT, beta.7-beta.9).
            (l.obs_sceneitem_set_order)(item, OBS_ORDER_MOVE_BOTTOM);
            (l.obs_sceneitem_remove)(old_item);
            (l.obs_source_release)(old);
            (l.obs_source_set_name)(source, c(name).as_ptr());
            let input = self.input_mut(name)?;
            input.source = source;
            input.item = item;
        }
        let transform = self.screen_transforms.get(name).cloned()
            .or_else(|| if name == "CN Screen" { self.screen_transform.clone() } else { None });
        if let Some(t) = transform {
            self.set_transform(name, &t)?;
        }
        Ok(())
    }

    fn prepare_capture(&mut self) -> R<()> {
        let target = self.setting_str("capture_target").to_string();
        if (target == "window" || target == "game") && self.setting_str("window_value").is_empty() {
            return Err("Select a capture window in Settings before starting replay or recording.".into());
        }
        // Games only records black until a game has focus, so no game is not an error.
        let games = target == "games";
        if self.capture_attached {
            if !games && !self.capture_ready(4.0)? {
                return Err("The active capture source is unavailable. Reconnect capture before starting another output.".into());
            }
            return Ok(());
        }
        if self.scene.is_null() {
            return Err("Capture scene is missing. Reconnect the engine.".into());
        }
        self.refresh_idle_screen()?;
        let l = self.lib();
        unsafe { (l.obs_set_output_source)(0, (l.obs_scene_get_source)(self.scene)) };
        self.capture_attached = true;
        if games {
            return Ok(());
        }
        // Let the graphics thread activate the source before checking its size.
        sleep(Duration::from_millis(100));
        if self.capture_ready(if target == "game" { 10.0 } else { 4.0 })? {
            return Ok(());
        }
        if target == "window" || target == "game" {
            return Err("The selected game/window did not produce video. Restore the game and check that ClipNest and the game use the same privileges. For osu!, try Game capture or Window capture with BitBlt and osu! compatibility mode. Check native-engine.log for hook/capture errors. Recording was not started.".into());
        }
        if self.settings.get("capture_method").and_then(Value::as_i64) == Some(1) {
            unsafe { (l.obs_set_output_source)(0, std::ptr::null_mut()) };
            self.capture_attached = false;
            return Err("DXGI Desktop Duplication is unavailable after the display change. Wait for the desktop to settle and restart replay. Your DXGI selection was preserved; Windows Graphics Capture was not enabled.".into());
        }
        if self.capture_method != 2 {
            self.emit("NativeNotice", json!({"message": "Desktop Duplication did not initialize. Trying Windows Graphics Capture; Windows 10 may show a yellow border."}));
            let data = l.data(&json!({"method": 2}))?;
            unsafe { (l.obs_source_update)(self.input("CN Screen")?.source, data.pointer) };
            drop(data);
            self.capture_method = 2;
            sleep(Duration::from_millis(100));
            if self.capture_ready(4.0)? {
                return Ok(());
            }
        }
        Err("Screen capture did not initialize. Recording was not started. Check the selected monitor and native-engine.log.".into())
    }

    fn connect(&mut self, kind: usize, output: P, signal: &'static CStr, callback: Signal) {
        let l = self.lib();
        // shortcut: contexts live until process exit (the host exits right after shutdown).
        let ctx: P = Box::into_raw(Box::new(OutputCtx { kind, output: output as usize, api: l, shared: self.shared.clone() })).cast();
        unsafe {
            let handler = (l.obs_output_get_signal_handler)(output);
            (l.signal_handler_connect)(handler, signal.as_ptr(), callback, ctx);
            self.callbacks.push((handler, signal, callback, ctx));
        }
    }

    fn make_outputs(&mut self) -> R<()> {
        if !self.outputs[RECORD].is_null() && !self.outputs[REPLAY].is_null() {
            return Ok(());
        }
        if !self.encoders.is_empty() || self.outputs.iter().any(|o| !o.is_null()) {
            return Err("Output initialization was incomplete. Stop and reconnect the engine before retrying.".into());
        }
        let l = self.lib();
        let s = self.settings.clone();
        let label = s.get("encoder").and_then(Value::as_str).unwrap_or("");
        let encoder_id = config::encoder_id(label).ok_or("Choose a supported encoder.")?;
        if !l.enumerate(l.obs_enum_encoder_types).iter().any(|e| e == encoder_id) {
            return Err(format!("{label} is unavailable. Stop replay and select another encoder in Settings."));
        }
        let video_settings = config::video_encoder_settings(&s);
        eprintln!("Video encoder settings: {video_settings}; one video encoder each for recording and replay");
        // libobs gives an output that joins an encoder already running no video until that encoder's next
        // keyframe (keyint_sec 2), so a recording sharing the replay's encoder lost up to 2 s at its start.
        let mut videos: [P; 2] = [std::ptr::null_mut(); 2];
        for kind in [RECORD, REPLAY] {
            let data = l.data(&video_settings)?;
            let video = unsafe { (l.obs_video_encoder_create)(c(encoder_id).as_ptr(), c(&format!("ClipNest {} video", KINDS[kind])).as_ptr(), data.pointer, std::ptr::null_mut()) };
            drop(data);
            if video.is_null() {
                return Err("Video encoder creation failed.".into());
            }
            self.encoders.push(video);
            unsafe { (l.obs_encoder_set_video)(video, (l.obs_get_video)()) };
            videos[kind] = video;
        }
        let games = s.get("capture_target").and_then(Value::as_str) == Some("games");
        let (names, mixers): (Vec<String>, Vec<usize>) = match config::track_layout(&s) {
            // One track per app: the chosen sources in order, each on its own mixer.
            Some(layout) => (layout.iter().map(|(title, _, _)| title.clone()).collect(), (0..layout.len()).collect()),
            None => {
                let mut names = vec!["Mix".to_string(), if games && flag(&s, "game_audio_only") { "Game" } else { "Desktop" }.to_string(), "Microphone".to_string()];
                let mut mixers = vec![0, 1, 2];
                let app = s.get("app_audio").and_then(Value::as_str).unwrap_or("");
                if !app.is_empty() {
                    let title = config::app_track_name(app);
                    names.push(if title.is_empty() { "Application".into() } else { title });
                    mixers.push(3);
                }
                if games && flag(&s, "game_audio_track") {
                    // Stays silent when the engine cannot add the game's audio source (older Windows).
                    names.push("Game".into());
                    mixers.push(config::GAME_TRACK - 1);
                }
                (names, mixers)
            }
        };
        let mut audio = Vec::new();
        for (name, mixer) in names.iter().zip(mixers) {
            let key = if name == "Microphone" { "mic_bitrate" } else { "audio_bitrate" };
            let data = l.data(&json!({"bitrate": s.get(key).cloned().unwrap_or(json!(192))}))?;
            let encoder = unsafe { (l.obs_audio_encoder_create)(c"ffmpeg_aac".as_ptr(), c(name).as_ptr(), data.pointer, mixer, std::ptr::null_mut()) };
            drop(data);
            if encoder.is_null() {
                return Err(format!("Could not create AAC encoder for {name}."));
            }
            self.encoders.push(encoder);
            audio.push(encoder);
            unsafe { (l.obs_encoder_set_audio)(encoder, (l.obs_get_audio)()) };
        }
        let continuous = s.get("replay_mode").and_then(Value::as_str) == Some("continuous");
        let seconds = int(&s, "replay_seconds")?;
        let max_size_mb = 512.max((int(&s, "bitrate")? as f64 * seconds as f64 / 8000.0 * 1.5) as i64);
        for (kind, output_id) in [(RECORD, "ffmpeg_muxer"), (REPLAY, if continuous { "ffmpeg_muxer" } else { "replay_buffer" })] {
            let data = l.data(&json!({"directory": self.staging.display().to_string(), "format": "Replay_%CCYY-%MM-%DD_%hh-%mm-%ss",
                                      "extension": "mkv", "allow_spaces": false, "max_time_sec": s.get("replay_seconds").cloned().unwrap_or(json!(seconds)),
                                      "max_size_mb": max_size_mb}))?;
            let output = unsafe { (l.obs_output_create)(c(output_id).as_ptr(), c(&format!("ClipNest {}", KINDS[kind])).as_ptr(), data.pointer, std::ptr::null_mut()) };
            drop(data);
            if output.is_null() {
                return Err(format!("Could not create {} output.", KINDS[kind]));
            }
            self.outputs[kind] = output;
            unsafe {
                (l.obs_output_set_video_encoder)(output, videos[kind]);
                for (index, encoder) in audio.iter().enumerate() {
                    (l.obs_output_set_audio_encoder)(output, *encoder, index);
                }
            }
            self.connect(kind, output, c"stop", on_stop);
        }
        if continuous {
            self.connect(REPLAY, self.outputs[REPLAY], c"file_changed", on_file_changed);
        } else {
            self.connect(REPLAY, self.outputs[REPLAY], c"saved", on_saved);
        }
        Ok(())
    }

    fn stop(&mut self, kind: usize) -> R<()> {
        if !self.active(kind) && !self.stopping[kind] {
            self.release_idle_capture();
            return Ok(());
        }
        // start() clears the event. A stop libobs already signalled, from an earlier
        // request or an output error, is never signalled again, so never clear it here.
        if !self.stopping[kind] {
            self.stopping[kind] = true;
            unsafe { (self.lib().obs_output_stop)(self.outputs[kind]) };
        }
        if !self.stopped(kind, 8.0) {
            self.emit("NativeNotice", json!({"message": format!("{} is slow to stop; asking the recorder to finish immediately.", TITLES[kind])}));
            // libobs still finalizes the muxer and emits its completion signal.
            // This is not process termination; queued tail frames may be omitted.
            unsafe { (self.lib().obs_output_force_stop)(self.outputs[kind]) };
            if !self.stopped(kind, 3.0) {
                return Err(format!("{} has not finished closing. Check native-engine.log.", TITLES[kind]));
            }
        }
        self.stopping[kind] = false;
        if kind == REPLAY && self.setting_str("replay_mode") == "continuous" {
            let path = std::mem::take(&mut self.shared.segment.lock().unwrap().0);
            if !path.is_empty() {
                self.emit("ReplaySegmentClosed", json!({"path": path, "next": null, "save": false}));
            }
        }
        self.release_idle_capture();
        Ok(())
    }

    /// libobs signals "stop" before its end_data_capture_thread detaches the
    /// encoders and clears active. A stop request in that gap is ignored and
    /// never signals again, so wait for both (every quit stalled, beta.9-2.1.0).
    fn stopped(&self, kind: usize, timeout: f64) -> bool {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        let (flag, condvar) = &self.shared.stop[kind];
        let guard = flag.lock().unwrap();
        let (guard, result) = condvar.wait_timeout_while(guard, Duration::from_secs_f64(timeout), |signalled| !*signalled).unwrap();
        drop(guard);
        if result.timed_out() {
            return false;
        }
        while self.active(kind) {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(10));
        }
        true
    }

    fn start(&mut self, kind: usize) -> R<()> {
        self.make_outputs()?;
        if self.active(kind) {
            return Err(format!("{} is already active.", TITLES[kind]));
        }
        let l = self.lib();
        if kind == RECORD {
            let path = self.staging.join(format!("Recording_{}.mkv", stamp("%Y-%m-%d_%H-%M-%S_%6f"))).display().to_string();
            *self.shared.record_path.lock().unwrap() = path.clone();
            let data = l.data(&json!({"path": path}))?;
            unsafe { (l.obs_output_update)(self.outputs[kind], data.pointer) };
        }
        if kind == REPLAY && self.setting_str("replay_mode") == "continuous" {
            let folder = self.staging.join("_ReplayCache").join(stamp("%Y%m%d_%H%M%S_%6f"));
            std::fs::create_dir_all(folder.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::create_dir(&folder).map_err(|e| e.to_string())?;
            let segment = folder.join("Segment_initial.mkv").display().to_string();
            *self.shared.segment.lock().unwrap() = (segment.clone(), Vec::new());
            let data = l.data(&json!({"path": segment, "directory": folder.display().to_string(), "format": "Segment_%CCYY-%MM-%DD_%hh-%mm-%ss",
                                      "extension": "mkv", "split_file": true, "allow_overwrite": false, "max_time_sec": 2, "max_size_mb": 0}))?;
            unsafe { (l.obs_output_update)(self.outputs[kind], data.pointer) };
        }
        *self.shared.stop[kind].0.lock().unwrap() = false;
        let started = self.prepare_capture().and_then(|_| {
            if unsafe { (l.obs_output_start)(self.outputs[kind]) } {
                return Ok(());
            }
            let reason = decode(unsafe { (l.obs_output_get_last_error)(self.outputs[kind]) });
            Err(format!("Could not start {}: {}", KINDS[kind], if reason.is_empty() { "check native-engine.log for the encoder error".into() } else { reason }))
        });
        if let Err(error) = started {
            self.release_idle_capture();
            return Err(error);
        }
        if kind == RECORD {
            self.record_start = Some(Instant::now());
        }
        Ok(())
    }

    fn properties(&self, name: &str, prop_name: &str, kind: Option<&str>) -> R<Value> {
        let l = self.lib();
        unsafe {
            let properties = match kind {
                Some(kind) => (l.obs_get_source_properties)(c(kind).as_ptr()),
                None => (l.obs_source_properties)(self.input(name)?.source),
            };
            if properties.is_null() {
                return Err(format!("No properties for {name}."));
            }
            let result = (|| {
                let prop = (l.obs_properties_get)(properties, c(prop_name).as_ptr());
                if prop.is_null() {
                    return Err(format!("No property {prop_name} on {name}."));
                }
                let format = (l.obs_property_list_format)(prop);
                if format != 1 && format != 3 {
                    return Err("Unsupported device-list value format.".to_string());
                }
                let values: Vec<Value> = (0..(l.obs_property_list_item_count)(prop))
                    .map(|i| {
                        let value = if format == 3 { json!(decode((l.obs_property_list_item_string)(prop, i))) } else { json!((l.obs_property_list_item_int)(prop, i)) };
                        json!({"itemName": decode((l.obs_property_list_item_name)(prop, i)), "itemValue": value,
                               "itemEnabled": !(l.obs_property_list_item_disabled)(prop, i)})
                    })
                    .collect();
                Ok(json!({"propertyItems": values}))
            })();
            (l.obs_properties_destroy)(properties);
            result
        }
    }

    fn attach_meter(&mut self, source: P, name: &str) {
        let l = self.lib();
        unsafe {
            let meter = (l.obs_volmeter_create)(0);
            if meter.is_null() {
                return;
            }
            let ctx: P = Box::into_raw(Box::new(MeterCtx { name: name.into(), last: Mutex::new(None), shared: self.shared.clone() })).cast();
            (l.obs_volmeter_add_callback)(meter, on_meter, ctx);
            if self.meters_shown {
                (l.obs_volmeter_attach_source)(meter, source);
            }
            self.meters.push((meter, ctx));
            self.source_meters.insert(name.into(), meter);
        }
    }

    /// OBS measures a source only while its meter is attached; nobody sees the meters behind a game.
    fn show_meters(&mut self, shown: bool) -> R<()> {
        self.meters_shown = shown;
        let l = self.lib();
        for (name, meter) in &self.source_meters {
            unsafe {
                if shown {
                    (l.obs_volmeter_attach_source)(*meter, self.input(name)?.source);
                } else {
                    (l.obs_volmeter_detach_source)(*meter);
                }
            }
        }
        Ok(())
    }

    /// Replace endpoint clients, keeping video and the encoded tracks alive.
    /// Updating an unchanged WASAPI device ID does not restart OBS's audio client.
    /// Stage muted sources first, so allocation failure leaves old routing intact.
    fn reconnect_audio(&mut self, sources: &[Value]) -> R<()> {
        let l = self.lib();
        let mut prepared: Vec<(Value, P, P, P)> = Vec::new();
        let staged = (|| -> R<()> {
            for spec in sources {
                let name = str_arg(spec, "inputName")?;
                let input = self.input(name)?;
                if !input.kind.starts_with("wasapi_") {
                    return Err("Only WASAPI sources can be reconnected as audio.".into());
                }
                let data = l.data(&json!({"device_id": spec.get("device_id").cloned().unwrap_or(Value::Null), "use_device_timing": false}))?;
                unsafe {
                    let source = (l.obs_source_create)(c(&input.kind).as_ptr(), c(&format!("{name} reconnecting")).as_ptr(), data.pointer, std::ptr::null_mut());
                    if source.is_null() {
                        return Err(format!("Could not reconnect {name}. Existing audio routing is unchanged."));
                    }
                    (l.obs_source_set_muted)(source, true);
                    (l.obs_source_set_audio_mixers)(source, 0);
                    let item = (l.obs_scene_add)(self.scene, source);
                    if item.is_null() {
                        (l.obs_source_release)(source);
                        return Err(format!("Could not attach {name}."));
                    }
                    prepared.push((spec.clone(), source, item, input.source));
                }
            }
            Ok(())
        })();
        if let Err(error) = staged {
            for (_, source, item, _) in &prepared {
                unsafe {
                    (l.obs_sceneitem_remove)(*item);
                    (l.obs_source_release)(*source);
                }
            }
            return Err(error);
        }
        for (spec, source, item, old) in prepared {
            let name = str_arg(&spec, "inputName")?.to_string();
            unsafe {
                (l.obs_source_set_muted)(old, true);
                (l.obs_source_set_audio_mixers)(old, 0);
                (l.obs_source_set_volume)(source, spec.get("volume").and_then(Value::as_f64).unwrap_or(1.0) as f32);
                match self.source_meters.get(&name) {
                    None => self.attach_meter(source, &name),
                    Some(meter) if self.meters_shown => {
                        (l.obs_volmeter_attach_source)(*meter, source);
                    }
                    Some(_) => {}
                }
                (l.obs_sceneitem_remove)(self.input(&name)?.item);
                (l.obs_source_release)(old);
                (l.obs_source_set_name)(source, c(&name).as_ptr());
                let input = self.input_mut(&name)?;
                input.source = source;
                input.item = item;
                (l.obs_source_set_audio_mixers)(source, spec.get("mixers").and_then(Value::as_u64).unwrap_or(0) as u32);
                (l.obs_source_set_muted)(source, spec.get("muted").and_then(Value::as_bool).unwrap_or(false));
            }
            eprintln!("Reconnected {name}: {}", spec.get("device_id").map(|v| v.to_string()).unwrap_or_default());
        }
        Ok(())
    }

    fn capture_stats(&self) -> Value {
        let l = self.lib();
        unsafe {
            let mut outputs = serde_json::Map::new();
            for kind in [RECORD, REPLAY] {
                if self.active(kind) {
                    outputs.insert(KINDS[kind].into(), json!({"frames": (l.obs_output_get_total_frames)(self.outputs[kind]),
                                                              "dropped": (l.obs_output_get_frames_dropped)(self.outputs[kind])}));
                }
            }
            json!({"fps": ((l.obs_get_active_fps)() * 10.0).round() / 10.0,
                   "render_ms": ((l.obs_get_average_frame_time_ns)() as f64 / 1e4).round() / 100.0,
                   "total": (l.obs_get_total_frames)(), "lagged": (l.obs_get_lagged_frames)(), "outputs": outputs})
        }
    }

    fn set_transform(&mut self, name: &str, t: &Value) -> R<()> {
        let item = self.input(name)?.item;
        if name == "CN Screen" {
            self.screen_transform = Some(t.clone());
        }
        if screen_name(name) {
            self.screen_transforms.insert(name.into(), t.clone());
        }
        let l = self.lib();
        unsafe {
            (l.obs_sceneitem_set_pos)(item, &Vec2 { x: f32_of(t, "positionX"), y: f32_of(t, "positionY") });
            (l.obs_sceneitem_set_alignment)(item, u32_of(t, "alignment"));
            (l.obs_sceneitem_set_bounds_type)(item, 2);
            (l.obs_sceneitem_set_bounds_alignment)(item, u32_of(t, "boundsAlignment"));
            (l.obs_sceneitem_set_bounds)(item, &Vec2 { x: f32_of(t, "boundsWidth"), y: f32_of(t, "boundsHeight") });
        }
        Ok(())
    }

    pub fn call(&mut self, method: &str, a: &Value) -> R<Value> {
        if method == "Initialize" {
            return self.initialize(a.get("settings").unwrap_or(&Value::Null));
        }
        if !self.started {
            return Err("Native recorder is not initialized.".into());
        }
        let l = self.lib();
        unsafe {
            match method {
                "ReconnectAudioSources" => {
                    let sources = a.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
                    self.reconnect_audio(&sources)?;
                }
                "GetSceneList" => return Ok(json!({"scenes": if self.scene.is_null() { json!([]) } else { json!([{"sceneName": "Capture"}]) }})),
                "CreateScene" => {
                    self.scene = (l.obs_scene_create)(c"Capture".as_ptr());
                    if self.scene.is_null() {
                        return Err("Could not create capture scene.".into());
                    }
                }
                "SetCurrentProgramScene" => {} // Attach only when an output starts.
                "GetInputKindList" => return Ok(json!({"inputKinds": l.enumerate(l.obs_enum_input_types)})),
                "GetInputList" => return Ok(json!({"inputs": self.inputs.iter().map(|i| json!({"inputName": i.name})).collect::<Vec<_>>()})),
                "CreateInput" => {
                    let name = str_arg(a, "inputName")?.to_string();
                    let kind = str_arg(a, "inputKind")?.to_string();
                    let settings = a.get("inputSettings").and_then(Value::as_object).cloned().unwrap_or_default();
                    let data = l.data(&Value::Object(settings.clone()))?;
                    let source = (l.obs_source_create)(c(&kind).as_ptr(), c(&name).as_ptr(), data.pointer, std::ptr::null_mut());
                    drop(data);
                    if source.is_null() {
                        return Err(format!("Could not create {name}."));
                    }
                    self.inputs.retain(|i| i.name != name);
                    self.inputs.push(Input { name: name.clone(), source, kind: kind.clone(), item: std::ptr::null_mut(), settings });
                    let item = (l.obs_scene_add)(self.scene, source);
                    if item.is_null() {
                        return Err("Could not add input to scene.".into());
                    }
                    self.input_mut(&name)?.item = item;
                    if a.get("sceneItemEnabled") == Some(&Value::Bool(false)) {
                        (l.obs_sceneitem_set_visible)(item, false);
                    }
                    if kind.starts_with("wasapi") {
                        (l.obs_source_set_muted)(source, true);
                        if a.get("meter").and_then(Value::as_bool).unwrap_or(false) {
                            // only sources the window shows a meter for
                            self.attach_meter(source, &name);
                        }
                    }
                }
                "GetInputPropertiesListPropertyItems" => {
                    let kind = a.get("inputKind").and_then(Value::as_str);
                    let name = a.get("inputName").and_then(Value::as_str).or(kind).unwrap_or("");
                    return self.properties(name, str_arg(a, "propertyName")?, kind);
                }
                "SetInputSettings" => {
                    let name = str_arg(a, "inputName")?.to_string();
                    let update = a.get("inputSettings").and_then(Value::as_object).cloned().unwrap_or_default();
                    let data = l.data(&Value::Object(update.clone()))?;
                    let input = self.input_mut(&name)?;
                    input.settings.extend(update);
                    (l.obs_source_update)(input.source, data.pointer);
                }
                "SetInputMute" => (l.obs_source_set_muted)(self.input(str_arg(a, "inputName")?)?.source, a.get("inputMuted").and_then(Value::as_bool).unwrap_or(false)),
                "SetInputVolume" => (l.obs_source_set_volume)(self.input(str_arg(a, "inputName")?)?.source, a.get("inputVolumeMul").and_then(Value::as_f64).unwrap_or(1.0) as f32),
                "SetInputAudioTracks" => {
                    let mut mask = 0u32;
                    if let Some(tracks) = a.get("inputAudioTracks").and_then(Value::as_object) {
                        for (track, enabled) in tracks {
                            if enabled.as_bool().unwrap_or(false) {
                                let index: u32 = track.parse().map_err(|_| format!("Invalid audio track {track}."))?;
                                mask |= 1 << (index - 1);
                            }
                        }
                    }
                    (l.obs_source_set_audio_mixers)(self.input(str_arg(a, "inputName")?)?.source, mask);
                }
                "SetMetersShown" => self.show_meters(a.get("shown").and_then(Value::as_bool).unwrap_or(false))?,
                "GetSceneItemId" => return Ok(json!({"sceneItemId": a.get("sourceName").cloned().unwrap_or(Value::Null)})),
                // Disabled sources are not drawn but keep ticking, so a game hook stays attached.
                "SetInputEnabled" => (l.obs_source_set_enabled)(self.input(str_arg(a, "inputName")?)?.source, a.get("inputEnabled").and_then(Value::as_bool).unwrap_or(false)),
                "GetGameLayerState" => {
                    let source = self.input(str_arg(a, "inputName")?)?.source;
                    let mut state = l.game_hook(source);
                    state.insert("size".into(), json!([(l.obs_source_get_width)(source), (l.obs_source_get_height)(source)]));
                    return Ok(Value::Object(state));
                }
                // A hidden game_capture source stops showing, so OBS releases its hook.
                "SetSceneItemEnabled" => (l.obs_sceneitem_set_visible)(self.input(str_arg(a, "sceneItemId")?)?.item, a.get("sceneItemEnabled").and_then(Value::as_bool).unwrap_or(false)),
                "SetSceneItemTransform" => {
                    let transform = a.get("sceneItemTransform").cloned().unwrap_or(Value::Null);
                    self.set_transform(str_arg(a, "sceneItemId")?, &transform)?;
                }
                "GetRecordStatus" => {
                    self.release_idle_capture();
                    let elapsed = match self.record_start { Some(t) if self.active(RECORD) => t.elapsed().as_secs(), _ => 0 };
                    let screen = self.input("CN Screen")?.source;
                    return Ok(json!({"outputActive": self.active(RECORD), "replayActive": self.active(REPLAY),
                                     "outputTimecode": format!("{:02}:{:02}:{:02}", elapsed / 3600, elapsed % 3600 / 60, elapsed % 60),
                                     "captureAttached": self.capture_attached, "captureMethod": self.capture_method,
                                     "sourceSize": [(l.obs_source_get_width)(screen), (l.obs_source_get_height)(screen)],
                                     "stats": self.capture_stats()}));
                }
                "GetReplayBufferStatus" => return Ok(json!({"outputActive": self.active(REPLAY)})),
                "StartRecord" => self.start(RECORD)?,
                "StartReplayBuffer" => self.start(REPLAY)?,
                "StopRecord" => {
                    self.stop(RECORD)?;
                    return Ok(json!({"outputPath": self.shared.record_path.lock().unwrap().clone()}));
                }
                "StopReplayBuffer" => self.stop(REPLAY)?,
                "SaveReplayBuffer" => {
                    if !self.active(REPLAY) {
                        return Err("Start replay before saving a clip.".into());
                    }
                    // The request id travels with the save so its completion finds the right request.
                    let token: String = a.get("token").map(|t| match t { Value::String(s) => s.clone(), other => other.to_string() })
                        .unwrap_or_default().to_lowercase().chars().filter(|ch| ch.is_ascii_digit() || ch.is_ascii_lowercase() || *ch == '-').collect();
                    if self.setting_str("replay_mode") == "continuous" {
                        self.shared.segment.lock().unwrap().1.push(token);
                        l.procedure(self.outputs[REPLAY], "split_file", None)?;
                        return Ok(json!({}));
                    }
                    // Archiving removes the previous staging filename. Supply a fresh name
                    // even for two saves within the same second so duplicate guards stay valid.
                    let prefix = if token.is_empty() { String::new() } else { format!("{token}_") };
                    let data = l.data(&json!({"format": format!("Replay_{prefix}{}", stamp("%Y-%m-%d_%H-%M-%S_%6f"))}))?;
                    (l.obs_output_update)(self.outputs[REPLAY], data.pointer);
                    drop(data);
                    l.procedure(self.outputs[REPLAY], "save", None)?;
                }
                _ => return Err(format!("Unknown native-engine method: {method}")),
            }
        }
        Ok(json!({}))
    }

    pub fn shutdown(&mut self) -> R<()> {
        if !self.started {
            if self.com_initialized {
                unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
                self.com_initialized = false;
            }
            return Ok(());
        }
        let errors: Vec<String> = [RECORD, REPLAY].into_iter().filter_map(|kind| self.stop(kind).err()).collect();
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        // Files are closed. The controller now allows only a short teardown.
        // shortcut: no stack dump on a hung teardown (Python used faulthandler); the client kills us after its deadline.
        self.emit("OutputsFinalized", json!({}));
        self.release_native();
        Ok(())
    }

    fn release_native(&mut self) {
        let l = self.lib();
        unsafe {
            for (handler, name, callback, param) in self.callbacks.drain(..) {
                (l.signal_handler_disconnect)(handler, name.as_ptr(), callback, param);
            }
            for output in self.outputs {
                if !output.is_null() {
                    (l.obs_output_release)(output);
                }
            }
            for encoder in self.encoders.drain(..) {
                (l.obs_encoder_release)(encoder);
            }
            for (meter, ctx) in self.meters.drain(..) {
                (l.obs_volmeter_remove_callback)(meter, on_meter, ctx);
                (l.obs_volmeter_destroy)(meter);
            }
            (l.obs_set_output_source)(0, std::ptr::null_mut());
            for input in &self.inputs {
                if !input.item.is_null() {
                    (l.obs_sceneitem_remove)(input.item);
                }
            }
            if !self.scene.is_null() {
                (l.obs_scene_release)(self.scene);
                self.scene = std::ptr::null_mut();
            }
            for input in self.inputs.drain(..) {
                (l.obs_source_release)(input.source);
            }
            // Source destructors must finish while plugin globals still exist.
            (l.obs_wait_for_destroy_queue)();
            tasks::flush();
            (l.obs_shutdown)();
            tasks::close();
        }
        self.outputs = [std::ptr::null_mut(); 2];
        self.source_meters.clear();
        self.started = false;
        if self.com_initialized {
            unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
            self.com_initialized = false;
        }
    }
}

/// Reads one JSON request per line from `input` and answers on `shared` until Shutdown or EOF.
pub fn serve(input: impl std::io::BufRead, shared: Arc<Shared>) {
    let mut host = Host::new(shared.clone());
    for line in input.lines() {
        let Ok(line) = line else { break };
        let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let args = request.get("args").cloned().unwrap_or(json!({}));
        let result = if request.is_null() {
            Err("Invalid request.".to_string())
        } else if method == "Shutdown" {
            let result = host.shutdown().map(|_| json!({}));
            match result {
                Ok(value) => {
                    shared.send(&json!({"id": id, "result": value}));
                    return;
                }
                Err(error) => Err(error),
            }
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.call(&method, &args)))
                .unwrap_or_else(|_| Err(format!("{method} failed inside the recorder. See native-engine.log.")))
        };
        match result {
            Ok(value) => shared.send(&json!({"id": id, "result": value})),
            Err(error) => {
                eprintln!("{method}: {error}");
                shared.send(&json!({"id": id, "error": error}));
            }
        }
    }
    let _ = host.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obs::S;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static HANDLES: AtomicUsize = AtomicUsize::new(1);
    /// (output, video encoder) pairs as the host wired them.
    static WIRED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    unsafe extern "C" fn handle(_: S, _: S, _: P, _: P) -> P {
        HANDLES.fetch_add(1, Ordering::SeqCst) as P
    }

    unsafe extern "C" fn audio_handle(_: S, _: S, _: P, _: usize, _: P) -> P {
        HANDLES.fetch_add(1, Ordering::SeqCst) as P
    }

    unsafe extern "C" fn data(_: S) -> P {
        HANDLES.fetch_add(1, Ordering::SeqCst) as P
    }

    unsafe extern "C" fn encoder_types(index: usize, id: *mut S) -> bool {
        *id = c"obs_nvenc_h264_tex".as_ptr();
        index == 0
    }

    unsafe extern "C" fn set_video_encoder(output: P, encoder: P) {
        WIRED.lock().unwrap().push((output as usize, encoder as usize));
    }

    /// libobs gives an output that joins an encoder already running for another output no video until that
    /// encoder's next keyframe (keyint_sec 2), so a recording started during replay lost up to 2 s (5 s -> 3.3 s).
    #[test]
    fn recording_and_replay_have_their_own_video_encoders() {
        let mut api = Api::fake();
        api.obs_video_encoder_create = handle;
        api.obs_output_create = handle;
        api.obs_audio_encoder_create = audio_handle;
        api.obs_data_create_from_json = data;
        api.obs_enum_encoder_types = encoder_types;
        api.obs_output_set_video_encoder = set_video_encoder;
        let mut host = Host::new(Shared::new(Box::new(std::io::sink())));
        host.api = Some(Box::leak(Box::new(api)));
        host.settings = config::defaults();
        host.make_outputs().unwrap();
        let wired = WIRED.lock().unwrap();
        let video = |kind: usize| wired.iter().find(|(output, _)| *output == host.outputs[kind] as usize).map(|(_, e)| *e);
        assert!(video(RECORD).is_some() && video(REPLAY).is_some(), "both outputs get a video encoder: {wired:?}");
        assert_ne!(video(RECORD), video(REPLAY), "the recording shares the replay's video encoder");
    }
}
