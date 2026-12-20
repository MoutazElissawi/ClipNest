//! Following the focused game: Games only capture, the game track, and the display game layer.
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{placement, Engine, GameTarget, GAME_AUDIO, GAME_LAYER, R, SCENE, SCREEN};
use crate::catalog::App;
use crate::client::ClientError;
use crate::fullscreen::{self, Window};

impl Engine {
    /// Points the hook at the game; the same game with a new title keeps its hook.
    pub(super) fn target_game(&mut self, target: GameTarget) -> R<()> {
        let key = (target.class.clone(), target.exe.to_lowercase());
        let window = json!({"window": target.window, "priority": if target.exe.is_empty() { 0 } else { 2 }});
        let following = target.app.category.clone();
        let (exe, class) = (target.exe.clone(), target.class.clone());
        self.game_target = Some(target);
        if self.game_key.as_ref() == Some(&key) {
            return Ok(());
        }
        if self.game_visible.is_some() {
            // Games only video; other capture modes follow the game for audio only.
            self.call_ok("SetInputSettings", json!({"inputName": SCREEN, "inputSettings": window}))?;
        }
        if self.game_audio || self.game_track {
            self.call_ok("SetInputSettings", json!({"inputName": GAME_AUDIO, "inputSettings": window}))?;
        }
        self.game_key = Some(key);
        eprintln!("{} {following:?} (exe={exe:?} class={class:?})", if self.game_visible.is_some() { "Games only: following" } else { "Game track: following" });
        Ok(())
    }

    /// Follows the focused game. Other apps never replace it: an unfocused game keeps showing its own
    /// frames (frozen if it stops drawing), a minimized one is black. Nothing here stops or restarts an
    /// output. Outside Games only, the Game track follows the focused game the same way.
    pub(super) fn update_game_capture(&mut self) -> R<()> {
        if self.game_visible.is_none() && !self.game_track {
            return Ok(());
        }
        if let Some(window) = fullscreen::foreground_window() {
            if Some(window.hwnd) != self.focused.0 {
                // Resolve the process once per focused window, not five times a second.
                let app = self.catalog.foreground();
                self.focused = (Some(window.hwnd), app);
            }
            if let Some(app) = self.focused.1.clone() {
                if let Some(category) = self.catalog.game_category(Some(&app), Some(&window)) {
                    if app.hwnd == window.hwnd {
                        let exe = if app.name.is_empty() { app.exe.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string() } else { app.name.clone() };
                        let spec = fullscreen::window_spec(&app.title, &window.class, &exe);
                        self.target_game(GameTarget { hwnd: window.hwnd, exe, class: window.class.clone(), window: spec, app: App { category, ..app } })?;
                    }
                }
            }
        }
        let Some(visible) = self.game_visible else { return Ok(()) };
        let shown = self.game_target.as_ref().is_some_and(|t| fullscreen::window_shown(t.hwnd));
        if shown != visible {
            self.call_ok("SetInputEnabled", json!({"inputName": SCREEN, "inputEnabled": shown}))?;
            self.game_visible = Some(shown);
            let game = self.game_target.as_ref().map_or("no game".to_string(), |t| t.app.category.clone());
            eprintln!("Games only: {game} {}", if shown { "shown" } else { "minimized or closed; recording black" });
        }
        Ok(())
    }

    pub(super) fn game_layer_state(&mut self, name: &str) -> Option<Value> {
        match self.call("GetGameLayerState", json!({"inputName": name})) {
            Ok(state) => Some(state),
            Err(ClientError::Native(_)) => None,
            Err(_) => None,
        }
    }

    /// Hooks only games that hide from display capture, and draws the hooked game only while it is the
    /// focused fullscreen window on the captured monitor. Every other game is already in the display
    /// capture, and closing a DirectX 12 game with the hook inside it hung the GPU. The hook stays
    /// attached while the layer is not drawn, so returning from Alt-Tab is immediate.
    pub(super) fn update_game_layer(&mut self) -> R<()> {
        let Some(drawn) = self.game_layer_on else { return Ok(()) };
        let window = fullscreen::foreground_window();
        self.last_layer_window = window.clone();
        let mut draw = false;
        if fullscreen::layer_wanted(window.as_ref(), self.game_layer_device.as_deref()) {
            let focused = window.as_ref().unwrap();
            if fullscreen::hides_from_capture(Some(focused)) || self.layer_hwnd == Some(focused.hwnd) {
                self.layer_hwnd = Some(focused.hwnd); // keeps its hook if it stops hiding
                self.hook_game_layer(true, window.as_ref())?;
                let hook = self.game_layer_state(GAME_LAYER).unwrap_or(Value::Null);
                let hooked = hook["hooked"].as_bool().unwrap_or(false);
                if hooked && !fullscreen::same_window_app(focused, hook["class"].as_str().unwrap_or(""), hook["executable"].as_str().unwrap_or("")) {
                    // OBS keeps its first hook in "any fullscreen" mode; re-hook the focused game.
                    if self.last_layer_reset.map_or(true, |t| t.elapsed() > Duration::from_secs(3)) {
                        self.last_layer_reset = Some(Instant::now());
                        eprintln!("Game layer re-hooking: hooked {}, focused class={:?}", hook["executable"], focused.class);
                        for enabled in [false, true] {
                            self.call_ok("SetSceneItemEnabled", json!({"sceneName": SCENE, "sceneItemId": GAME_LAYER, "sceneItemEnabled": enabled}))?;
                        }
                    }
                } else {
                    draw = hooked && hook["size"][0].as_i64().unwrap_or(0) > 0;
                }
            } else {
                self.hook_game_layer(false, window.as_ref())?;
            }
        } else if self.layer_hooked && !self.game_layer_state(GAME_LAYER).is_some_and(|h| h["hooked"].as_bool().unwrap_or(false)) {
            self.hook_game_layer(false, window.as_ref())?; // the hooked game closed while another window had focus
        }
        if draw && !self.layer_rects.is_empty() {
            let device = window.as_ref().map(|w| w.device.to_lowercase()).unwrap_or_default();
            if let Some(&(x, y, w, h)) = self.layer_rects.get(&device) {
                if self.layer_placed.as_ref() != Some(&device) {
                    self.call_ok("SetSceneItemTransform", json!({"sceneName": SCENE, "sceneItemId": GAME_LAYER,
                        "sceneItemTransform": placement(x as i64, y as i64, w as i64, h as i64)}))?;
                    self.layer_placed = Some(device);
                }
            }
        }
        if draw == drawn {
            return Ok(());
        }
        self.call_ok("SetInputEnabled", json!({"inputName": GAME_LAYER, "inputEnabled": draw}))?;
        self.game_layer_on = Some(draw);
        let w = window.unwrap_or_default();
        eprintln!("Game layer {} (foreground class={:?} monitor={:?} affinity={})", if draw { "drawn" } else { "not drawn" }, w.class, w.device, w.affinity);
        Ok(())
    }

    /// OBS hooks the focused fullscreen game while the layer's scene item is visible.
    fn hook_game_layer(&mut self, on: bool, window: Option<&Window>) -> R<()> {
        if on == self.layer_hooked {
            return Ok(());
        }
        self.call_ok("SetSceneItemEnabled", json!({"sceneName": SCENE, "sceneItemId": GAME_LAYER, "sceneItemEnabled": on}))?;
        self.layer_hooked = on;
        if !on {
            self.layer_hwnd = None;
        }
        let w = window.cloned().unwrap_or_default();
        eprintln!("Game layer hook {} (foreground class={:?} affinity={})", if on { "on" } else { "released" }, w.class, w.affinity);
        Ok(())
    }
}
