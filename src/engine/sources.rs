//! Building the capture scene: video source, audio tracks, stitched displays and the game layer.
use std::collections::HashMap;

use serde_json::{json, Value};

use super::{input_kind, placement, track_flags, Engine, Stitch, DESKTOP, GAME_AUDIO, GAME_LAYER, MIC, R, SCENE, SCREEN, APP_AUDIO};
use crate::client::ClientError;
use crate::config::{self, GAME_TRACK};
use crate::fullscreen;

fn game_layer_settings() -> Value {
    json!({"capture_mode": "any_fullscreen", "capture_cursor": true, "anti_cheat_hook": true, "capture_audio": false, "allow_transparency": false})
}

/// Games only: one hook that follows the focused game and never shows another window.
fn game_capture_settings() -> Value {
    json!({"capture_mode": "window", "window": "", "priority": 2, "capture_cursor": true, "anti_cheat_hook": true,
           "capture_audio": false, "allow_transparency": false})
}

type Routes = (HashMap<&'static str, Vec<usize>>, Vec<(usize, String)>);

impl Engine {
    fn kinds(&mut self) -> R<Vec<String>> {
        let kinds = self.call_ok("GetInputKindList", json!({"unversioned": false}))?;
        Ok(kinds["inputKinds"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(String::from)).collect())
    }

    fn items(&mut self, args: Value) -> Result<Vec<Value>, ClientError> {
        Ok(self.call("GetInputPropertiesListPropertyItems", args)?["propertyItems"].as_array().cloned().unwrap_or_default())
    }

    pub(super) fn setup_sources(&mut self) -> R<()> {
        let scenes = self.call_ok("GetSceneList", json!({}))?;
        if !scenes["scenes"].as_array().into_iter().flatten().any(|s| s["sceneName"] == SCENE) {
            self.call_ok("CreateScene", json!({"sceneName": SCENE}))?;
        }
        let kinds = self.kinds()?;
        let inputs: Vec<String> = self.call_ok("GetInputList", json!({}))?["inputs"].as_array().into_iter().flatten()
            .filter_map(|i| i["inputName"].as_str().map(String::from)).collect();
        self.call_ok("SetCurrentProgramScene", json!({"sceneName": SCENE}))?;
        let target = self.capture_target().to_string();
        let window_capture = matches!(target.as_str(), "window" | "game" | "games");
        let video_kind = match target.as_str() {
            "game" | "games" => "game_capture",
            _ if window_capture => "window_capture",
            _ => "monitor_capture",
        };
        let video_settings = match target.as_str() {
            "game" => json!({"capture_mode": "window", "window": self.setting("window_value"), "priority": 2,
                             "capture_cursor": true, "anti_cheat_hook": true, "capture_audio": false}),
            "games" => game_capture_settings(),
            _ if window_capture => json!({"window": self.setting("window_value"), "method": self.settings.get("window_method").cloned().unwrap_or(json!(2)),
                                         "priority": 2, "cursor": true, "client_area": true, "capture_audio": false, "force_sdr": true}),
            _ => json!({"capture_cursor": true, "method": self.settings.get("capture_method").cloned().unwrap_or(json!(2))}),
        };
        let mic = crate::audio::recording_device(self.setting("mic_device"));
        for (name, prefix, settings) in [
            (SCREEN, video_kind, video_settings),
            (DESKTOP, "wasapi_output_capture", json!({"device_id": self.setting("desktop_device"), "use_device_timing": false})),
            (MIC, "wasapi_input_capture", json!({"device_id": mic, "use_device_timing": false})),
        ] {
            if !inputs.iter().any(|i| i == name) {
                let kind = input_kind(&kinds, prefix).ok_or_else(|| format!("The native engine is missing its Windows capture component: {prefix}"))?;
                self.call_ok("CreateInput", json!({"sceneName": SCENE, "inputName": name, "inputKind": kind,
                                                   "inputSettings": settings, "sceneItemEnabled": true, "meter": name != SCREEN}))?;
            } else if name != SCREEN {
                self.call_ok("SetInputSettings", json!({"inputName": name, "inputSettings": settings}))?;
            }
        }
        if !window_capture {
            let property = self.setting("monitor_property").to_string();
            let monitors: Vec<Value> = self.items(json!({"inputName": SCREEN, "propertyName": property})).map_err(|e| e.to_string())?
                .into_iter().filter(|m| m.get("itemEnabled").and_then(Value::as_bool).unwrap_or(true)).collect();
            let first = monitors.first().ok_or("OBS could not find a capture monitor. Check its display-capture source.")?["itemValue"].clone();
            let saved = self.settings.get("monitor_value").cloned().unwrap_or(Value::Null);
            let selected = if saved.is_null() {
                first
            } else if !monitors.iter().any(|m| m["itemValue"] == saved) {
                self.message("The saved monitor is disconnected. Using the first available monitor; check Settings before capturing.");
                first
            } else {
                saved
            };
            self.capture_monitor = Some((property.clone(), selected.clone()));
            let method = self.settings.get("capture_method").cloned().unwrap_or(json!(2));
            self.call_ok("SetInputSettings", json!({"inputName": SCREEN, "inputSettings": {property: selected, "force_sdr": true, "method": method}}))?;
        }
        let (routes, apps) = self.audio_routes();
        for name in [DESKTOP, MIC] {
            self.call_ok("SetInputAudioTracks", json!({"inputName": name, "inputAudioTracks": track_flags(&routes[name])}))?;
        }
        self.call_ok("SetInputMute", json!({"inputName": DESKTOP, "inputMuted": routes[DESKTOP].is_empty()}))?;
        if config::track_layout(&self.settings).is_none() {
            self.setup_app_audio(&kinds)?;
            self.setup_game_audio(&kinds)?;
        } else {
            self.setup_app_tracks(&kinds, &routes[GAME_AUDIO], &apps)?;
        }
        self.muted = None;
        let muted = self.setting("mic_mode") != "Always on";
        self.set_mic(muted)?;
        let item = self.call_ok("GetSceneItemId", json!({"sceneName": SCENE, "sourceName": SCREEN}))?["sceneItemId"].clone();
        self.call_ok("SetSceneItemTransform", json!({"sceneName": SCENE, "sceneItemId": item,
                                                     "sceneItemTransform": placement(0, 0, self.int("width"), self.int("height"))}))?;
        if self.stitch.is_some() {
            self.setup_stitched_screens(&kinds)?;
        }
        self.setup_game_layer(&kinds)?;
        self.setup_game_capture()
    }

    /// Monitor placement for "All displays", read before the host sizes its canvas.
    pub(super) fn stitch_layout(&self) -> R<Option<Stitch>> {
        if self.capture_target() != "displays" {
            return Ok(None);
        }
        let mut monitors: Vec<fullscreen::Monitor> = fullscreen::monitor_layout().into_iter().filter(|m| !m.id.is_empty()).collect();
        if monitors.is_empty() {
            return Err("No displays were found for stitched capture. Check Windows display settings.".into());
        }
        monitors.sort_by_key(|m| (m.rect.0, m.rect.1));
        let rects: Vec<(i32, i32, i32, i32)> = monitors.iter().map(|m| m.rect).collect();
        let (base, output, places) = fullscreen::stitched_canvas(&rects, self.int("height") as i32, 4096);
        eprintln!("Stitched capture: {} monitors, canvas {}x{}, output {}x{}", monitors.len(), base.0, base.1, output.0, output.1);
        Ok(Some(Stitch { base, output, monitors: monitors.into_iter().zip(places).collect() }))
    }

    /// One display source per monitor, placed at its desktop position on the canvas.
    fn setup_stitched_screens(&mut self, kinds: &[String]) -> R<()> {
        let available: Vec<Value> = self.items(json!({"inputName": SCREEN, "propertyName": "monitor_id"})).map_err(|e| e.to_string())?
            .into_iter().map(|m| m["itemValue"].clone()).collect();
        let mut stitch = self.stitch.take().unwrap();
        stitch.monitors.retain(|(m, _)| available.contains(&json!(m.id)));
        if stitch.monitors.is_empty() {
            return Err("OBS could not match any display for stitched capture. Use Refresh displays, then Apply.".into());
        }
        let kind = input_kind(kinds, "monitor_capture").unwrap_or_else(|| "monitor_capture".into());
        let method = self.settings.get("capture_method").cloned().unwrap_or(json!(2));
        for (i, (monitor, place)) in stitch.monitors.iter().enumerate() {
            let name = if i == 0 { SCREEN.to_string() } else { format!("{SCREEN} {}", i + 1) };
            let settings = json!({"monitor_id": monitor.id, "force_sdr": true, "capture_cursor": true, "method": method});
            if i == 0 {
                self.call_ok("SetInputSettings", json!({"inputName": name, "inputSettings": settings}))?;
            } else {
                self.call_ok("CreateInput", json!({"sceneName": SCENE, "inputName": name, "inputKind": kind, "inputSettings": settings, "sceneItemEnabled": true}))?;
            }
            let (x, y, w, h) = *place;
            self.call_ok("SetSceneItemTransform", json!({"sceneName": SCENE, "sceneItemId": name,
                                                         "sceneItemTransform": placement(x as i64, y as i64, w as i64, h as i64)}))?;
        }
        self.stitch = Some(stitch);
        Ok(())
    }

    /// OBS tracks (1-6) the Desktop, Microphone and game sources record to, and the (track, window)
    /// of each chosen app in the "one track per app" layout.
    pub(super) fn audio_routes(&self) -> Routes {
        let Some(layout) = config::track_layout(&self.settings) else {
            return (HashMap::from([(DESKTOP, vec![1, 2]), (MIC, vec![1, 3]), (GAME_AUDIO, vec![])]), Vec::new());
        };
        let tracks = |kinds: &[&str]| -> Vec<usize> {
            layout.iter().enumerate().filter(|(_, (_, kind, _))| kinds.contains(&kind.as_str())).map(|(i, _)| i + 1).collect()
        };
        let apps = layout.iter().enumerate().filter(|(_, (_, kind, _))| kind == "app").map(|(i, (_, _, window))| (i + 1, window.clone())).collect();
        (HashMap::from([(DESKTOP, tracks(&["mix", "desktop"])), (MIC, tracks(&["mix", "mic"])), (GAME_AUDIO, tracks(&["game"]))]), apps)
    }

    /// "One track per app": the game and each chosen app record on their own tracks (Windows 10
    /// 2004+). Mix and Desktop, when chosen, still contain every app, because system output capture
    /// cannot exclude a process.
    fn setup_app_tracks(&mut self, kinds: &[String], game_tracks: &[usize], apps: &[(usize, String)]) -> R<()> {
        self.game_audio = false;
        self.game_track = false;
        if game_tracks.is_empty() && apps.is_empty() {
            return Ok(());
        }
        let Some(kind) = input_kind(kinds, "wasapi_process_output_capture") else {
            self.message("Separate app tracks need Windows 10 version 2004 or newer. Those tracks stay silent.");
            return Ok(());
        };
        let mut sources: Vec<(String, String, Vec<usize>)> = apps.iter().map(|(track, window)| (format!("CN App Track {track}"), window.clone(), vec![*track])).collect();
        if !game_tracks.is_empty() {
            sources.push((GAME_AUDIO.into(), String::new(), game_tracks.to_vec())); // target_game points it at the focused game
            self.game_track = true;
        }
        for (name, window, tracks) in sources {
            self.add_process_audio(&name, &kind, &window, &tracks, false)?;
        }
        Ok(())
    }

    /// One application's (or the followed game's) audio, recorded only on `tracks`.
    fn add_process_audio(&mut self, name: &str, kind: &str, window: &str, tracks: &[usize], meter: bool) -> R<()> {
        self.call_ok("CreateInput", json!({"sceneName": SCENE, "inputName": name, "inputKind": kind,
                                           "inputSettings": {"window": window, "priority": 2}, "sceneItemEnabled": true, "meter": meter}))?;
        self.call_ok("SetInputAudioTracks", json!({"inputName": name, "inputAudioTracks": track_flags(tracks)}))?;
        self.call_ok("SetInputMute", json!({"inputName": name, "inputMuted": false}))?;
        Ok(())
    }

    /// Optional fourth track with one application's audio (Windows 10 2004+). The Desktop and Mix
    /// tracks still contain that application, because system output capture cannot exclude a process.
    fn setup_app_audio(&mut self, kinds: &[String]) -> R<()> {
        let app = self.setting("app_audio").to_string();
        if app.is_empty() {
            return Ok(());
        }
        let Some(kind) = input_kind(kinds, "wasapi_process_output_capture") else {
            self.message("Application audio capture needs Windows 10 version 2004 or newer. Recording continues with three tracks.");
            self.settings.insert("app_audio".into(), "".into());
            return Ok(());
        };
        self.add_process_audio(APP_AUDIO, &kind, &app, &[4], false)
    }

    /// Games only options (both off by default). game_audio_only: Mix and Desktop carry the followed
    /// game's audio instead of the whole system output. game_audio_track: Mix and Desktop still record
    /// everything; the game alone goes on track 5, so the editor can leave music out later.
    fn setup_game_audio(&mut self, kinds: &[String]) -> R<()> {
        self.game_audio = false;
        self.game_track = false;
        let (only, separate) = (config::flag(&self.settings, "game_audio_only"), config::flag(&self.settings, "game_audio_track"));
        if self.capture_target() != "games" || !(only || separate) {
            return Ok(());
        }
        let Some(kind) = input_kind(kinds, "wasapi_process_output_capture") else {
            self.message(if only { "Game-only audio needs Windows 10 version 2004 or newer. Recording the whole system audio instead." }
                         else { "A separate game audio track needs Windows 10 version 2004 or newer. Recording without it." });
            return Ok(());
        };
        // With game-only audio the Desktop meter shows the game, so only then is it measured.
        let tracks: Vec<usize> = if only { vec![1, 2] } else { vec![GAME_TRACK] };
        self.add_process_audio(GAME_AUDIO, &kind, "", &tracks, !separate)?;
        if separate {
            self.game_track = true;
            return Ok(());
        }
        // The system output source stays for device lists and reconnects but records nothing.
        self.call_ok("SetInputAudioTracks", json!({"inputName": DESKTOP, "inputAudioTracks": track_flags(&[])}))?;
        self.call_ok("SetInputMute", json!({"inputName": DESKTOP, "inputMuted": true}))?;
        self.game_audio = true;
        Ok(())
    }

    /// Game capture above display capture for games that hide from it; the display source stays as
    /// configured. The scene item starts hidden, so nothing is hooked until such a game has focus.
    fn setup_game_layer(&mut self, kinds: &[String]) -> R<()> {
        self.game_layer_on = None;
        self.layer_hooked = false;
        self.layer_hwnd = None;
        let layer = self.settings.get("game_layer").and_then(Value::as_bool).unwrap_or(true);
        if !matches!(self.capture_target(), "display" | "displays") || !layer {
            return Ok(());
        }
        let Some(kind) = input_kind(kinds, "game_capture") else {
            eprintln!("Game layer unavailable: the native engine has no game_capture source");
            return Ok(());
        };
        self.call_ok("CreateInput", json!({"sceneName": SCENE, "inputName": GAME_LAYER, "inputKind": kind,
                                           "inputSettings": game_layer_settings(), "sceneItemEnabled": false}))?;
        self.call_ok("SetInputEnabled", json!({"inputName": GAME_LAYER, "inputEnabled": false}))?;
        self.call_ok("SetSceneItemTransform", json!({"sceneName": SCENE, "sceneItemId": GAME_LAYER,
                                                     "sceneItemTransform": placement(0, 0, self.int("width"), self.int("height"))}))?;
        let (property, monitor) = self.capture_monitor.clone()
            .unwrap_or_else(|| (self.setting("monitor_property").to_string(), self.settings.get("monitor_value").cloned().unwrap_or(Value::Null)));
        self.game_layer_device = if property == "monitor_id" { monitor.as_str().and_then(fullscreen::monitor_device) } else { None };
        if let Some(stitch) = &self.stitch {
            // Every display is recorded; the layer moves to the monitor the game is on.
            self.game_layer_device = None;
            self.layer_rects = stitch.monitors.iter().map(|(m, place)| (m.device.to_lowercase(), *place)).collect();
            self.layer_placed = None;
        }
        self.game_layer_on = Some(false);
        eprintln!("Game layer ready for display {:?}", self.game_layer_device.as_deref().unwrap_or("any monitor"));
        Ok(())
    }

    /// Games only: start black and keep the last game, so a reconnect keeps following it.
    fn setup_game_capture(&mut self) -> R<()> {
        if self.capture_target() != "games" {
            self.game_visible = None;
            self.game_key = None;
            match self.game_target.clone() {
                Some(target) if self.game_track => self.target_game(target)?, // the rebuilt Game track keeps the last game
                _ => self.game_target = None,
            }
            return Ok(());
        }
        self.game_visible = Some(false);
        self.game_key = None;
        self.focused = (None, None);
        self.call_ok("SetInputEnabled", json!({"inputName": SCREEN, "inputEnabled": false}))?;
        if let Some(target) = self.game_target.clone() {
            self.target_game(target)?;
        }
        Ok(())
    }

    pub(super) fn read_devices(&mut self) -> R<()> {
        let mut result = serde_json::Map::new();
        for (key, name) in [("microphones", MIC), ("outputs", DESKTOP)] {
            let items = self.items(json!({"inputName": name, "propertyName": "device_id"})).map_err(|e| e.to_string())?;
            result.insert(key.into(), json!(items));
        }
        let kinds = self.kinds()?;
        let kind = |prefix: &str| input_kind(&kinds, prefix).unwrap_or_else(|| prefix.to_string());
        result.insert("monitors".into(), json!([]));
        for property in ["monitor_id", "monitor"] {
            match self.items(json!({"inputKind": kind("monitor_capture"), "propertyName": property})) {
                Ok(items) if !items.is_empty() => {
                    result.insert("monitors".into(), json!(items));
                    result.insert("monitor_property".into(), json!(property));
                    break;
                }
                Ok(_) | Err(ClientError::Native(_)) => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        let mut windows = self.items(json!({"inputKind": kind("window_capture"), "propertyName": "window"})).map_err(|e| e.to_string())?;
        let apps = match self.items(json!({"inputKind": kind("wasapi_process_output_capture"), "propertyName": "window"})) {
            Ok(items) => items,
            Err(ClientError::Native(_)) => Vec::new(),
            Err(e) => return Err(e.to_string()),
        };
        result.insert("audio_apps".into(), json!(apps));
        // Game capture includes minimized game windows omitted by Window capture.
        match self.items(json!({"inputKind": kind("game_capture"), "propertyName": "window"})) {
            Ok(extra) => {
                let known: Vec<Value> = windows.iter().map(|w| w["itemValue"].clone()).collect();
                windows.extend(extra.into_iter().filter(|item| !known.contains(&item["itemValue"])));
            }
            Err(ClientError::Native(_)) => {}
            Err(e) => return Err(e.to_string()),
        }
        result.insert("windows".into(), json!(windows));
        self.emit(super::Event::Devices(Value::Object(result)));
        Ok(())
    }
}
