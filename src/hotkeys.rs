//! Global shortcuts and push to talk (port of recorder/hotkeys.py). Win32 hotkeys belong to the
//! thread that registers them, so one thread owns them and runs its own message loop.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, PostThreadMessageW, MSG, WM_HOTKEY, WM_QUIT};

pub const ALT: u32 = 1;
pub const CTRL: u32 = 2;
pub const SHIFT: u32 = 4;
pub const WIN: u32 = 8;
const MOD_NOREPEAT: u32 = 0x4000;

fn named_key(key: &str) -> Option<u32> {
    if let Some(n) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=24).contains(n)) {
        return Some(0x6F + n);
    }
    Some(match key {
        "SPACE" => 0x20, "INSERT" => 0x2D, "HOME" => 0x24, "END" => 0x23, "PAUSE" => 0x13,
        "PAGEUP" | "PGUP" => 0x21, "PAGEDOWN" | "PGDOWN" | "PGDN" => 0x22,
        "LEFT" => 0x25, "UP" => 0x26, "RIGHT" => 0x27, "DOWN" => 0x28, "DELETE" => 0x2E,
        _ => return None,
    })
}

/// (modifiers, virtual key) for text such as "Ctrl+Shift+F9" or "PgDn".
pub fn parse_hotkey(text: &str) -> Result<(u32, u32), String> {
    let text = text.to_uppercase().replace(' ', "");
    let parts: Vec<&str> = text.split('+').collect();
    let mut mods = 0;
    for part in &parts[..parts.len() - 1] {
        mods |= match *part {
            "ALT" => ALT, "CTRL" => CTRL, "SHIFT" => SHIFT, "WIN" => WIN,
            other => return Err(format!("Unknown hotkey modifier: {other}")),
        };
    }
    let key = parts[parts.len() - 1];
    let vk = named_key(key).or_else(|| {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphanumeric() => Some(c as u32),
            _ => None,
        }
    });
    vk.map(|vk| (mods, vk))
        .ok_or_else(|| "Use a letter, number, F1-F24, Space, Insert, Delete, Home, End, Page Up, Page Down, arrow key, or Pause.".into())
}

fn down(get: &dyn Fn(u32) -> i16, vk: u32) -> bool {
    get(vk) as u16 & 0x8000 != 0
}

pub fn held_modifiers(get: &dyn Fn(u32) -> i16) -> u32 {
    [(ALT, &[0x12][..]), (CTRL, &[0x11][..]), (SHIFT, &[0x10][..]), (WIN, &[0x5B, 0x5C][..])]
        .iter().filter(|(_, keys)| keys.iter().any(|&k| down(get, k))).fold(0, |mods, (bit, _)| mods | bit)
}

/// vk is down with at least the modifiers in mods (push to talk keeps working while running with Shift).
pub fn combo_held(get: &dyn Fn(u32) -> i16, mods: u32, vk: u32) -> bool {
    down(get, vk) && held_modifiers(get) & mods == mods
}

/// The command for vk pressed while `held` modifiers are down that Windows will not deliver itself.
/// Windows only sends a registered hotkey when exactly its modifiers are held, so PageDown did nothing
/// while Shift was held to run. The most specific shortcut wins: with PageDown and Shift+PageDown both
/// set, Shift belongs to the second one, which Windows delivers.
pub fn extra_modifier_match(combos: &[(&'static str, u32, u32)], vk: u32, held: u32) -> Option<&'static str> {
    let (mods, command) = combos.iter().filter(|(_, mods, key)| *key == vk && mods & held == *mods)
        .map(|(command, mods, _)| (*mods, *command)).max_by_key(|(mods, _)| mods.count_ones())?;
    (mods != held).then_some(command)
}

pub type Deliver = Arc<dyn Fn(&'static str) + Send + Sync>;
pub type PttChanged = Arc<dyn Fn(bool) + Send + Sync>;

struct Running {
    thread: JoinHandle<()>,
    thread_id: u32,
    watch_stop: Arc<AtomicBool>,
    watch: JoinHandle<bool>,
}

/// Thread-bound Win32 hotkeys, plus one watch for presses with extra modifiers held and for push to talk.
pub struct Hotkeys {
    deliver: Deliver,
    ptt_changed: PttChanged,
    ptt: Arc<Mutex<Option<(u32, u32)>>>,
    running: Option<Running>,
}

impl Hotkeys {
    pub fn new(deliver: Deliver, ptt_changed: PttChanged) -> Hotkeys {
        Hotkeys { deliver, ptt_changed, ptt: Arc::new(Mutex::new(None)), running: None }
    }

    pub fn configure(&mut self, replay: &str, record: &str, ptt: Option<&str>) -> Result<(), String> {
        let combinations = [parse_hotkey(replay)?, parse_hotkey(record)?];
        if combinations[0] == combinations[1] {
            return Err("Replay and record shortcuts must be different.".into());
        }
        self.close();
        self.set_ptt(ptt);
        let (ready_tx, ready) = channel::<(u32, bool)>();
        let deliver = self.deliver.clone();
        let thread = thread::Builder::new().name("ClipNest shortcuts".into()).spawn(move || {
            let mut registered = Vec::new();
            let mut taken = false;
            for (id, (mods, vk)) in [101, 102].into_iter().zip(combinations) {
                if unsafe { RegisterHotKey(std::ptr::null_mut(), id, mods | MOD_NOREPEAT, vk) } == 0 {
                    taken = true;
                    break;
                }
                registered.push(id);
            }
            if taken {
                for id in registered.drain(..) {
                    unsafe { UnregisterHotKey(std::ptr::null_mut(), id) };
                }
            }
            let _ = ready_tx.send((unsafe { GetCurrentThreadId() }, taken));
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                if msg.message == WM_HOTKEY {
                    deliver(if msg.wParam == 101 { "save_replay" } else { "toggle_record" });
                }
            }
            for id in registered {
                unsafe { UnregisterHotKey(std::ptr::null_mut(), id) };
            }
        }).map_err(|e| e.to_string())?;
        let (thread_id, taken) = ready.recv().map_err(|_| "The shortcut thread stopped.".to_string())?;
        // Push to talk keeps working even when another app owns a shortcut.
        let combos: Vec<(&'static str, u32, u32)> = if taken { Vec::new() } else {
            vec![("save_replay", combinations[0].0, combinations[0].1), ("toggle_record", combinations[1].0, combinations[1].1)]
        };
        let watch_stop = Arc::new(AtomicBool::new(false));
        let watch = spawn_watch(combos, self.deliver.clone(), self.ptt.clone(), self.ptt_changed.clone(), watch_stop.clone());
        self.running = Some(Running { thread, thread_id, watch_stop, watch });
        if taken {
            return Err("A shortcut is already in use. Choose another in Settings and apply it.".into());
        }
        Ok(())
    }

    /// Watch the push-to-talk key, or stop watching it with None.
    pub fn set_ptt(&self, text: Option<&str>) {
        *self.ptt.lock().unwrap() = text.and_then(|t| parse_hotkey(t).ok());
    }

    pub fn close(&mut self) {
        if let Some(running) = self.running.take() {
            running.watch_stop.store(true, Ordering::SeqCst);
            if running.watch.join().unwrap_or(false) {
                (self.ptt_changed)(false); // a stopped watch never reports the release
            }
            unsafe { PostThreadMessageW(running.thread_id, WM_QUIT, 0, 0) };
            let _ = running.thread.join();
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        self.close();
    }
}

/// Watches the shortcut keys and the push-to-talk key only; it never blocks them from games or other apps.
/// Returns whether push to talk was still held when it stopped.
fn spawn_watch(combos: Vec<(&'static str, u32, u32)>, deliver: Deliver, ptt: Arc<Mutex<Option<(u32, u32)>>>,
               ptt_changed: PttChanged, stop: Arc<AtomicBool>) -> JoinHandle<bool> {
    thread::spawn(move || {
        let get = |vk: u32| unsafe { GetAsyncKeyState(vk as i32) };
        let keys: Vec<u32> = combos.iter().map(|c| c.2).collect();
        let mut held: Vec<u32> = keys.iter().copied().filter(|&vk| down(&get, vk)).collect(); // a key already held is not a new press
        let mut talking = false;
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(10));
            for &vk in &keys {
                let pressed = down(&get, vk);
                if pressed && !held.contains(&vk) {
                    if let Some(command) = extra_modifier_match(&combos, vk, held_modifiers(&get)) {
                        deliver(command);
                    }
                }
                if pressed { if !held.contains(&vk) { held.push(vk) } } else { held.retain(|&k| k != vk) }
            }
            let now = ptt.lock().unwrap().is_some_and(|(mods, vk)| combo_held(&get, mods, vk));
            if now != talking {
                talking = now;
                ptt_changed(talking);
            }
        }
        talking
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_shortcuts_users_type() {
        assert_eq!(parse_hotkey("PgDn"), Ok((0, 0x22)));
        assert_eq!(parse_hotkey("ctrl + shift + f9"), Ok((CTRL | SHIFT, 0x78)));
        assert_eq!(parse_hotkey("Alt+7"), Ok((ALT, '7' as u32)));
        assert!(parse_hotkey("Hyper+F1").unwrap_err().contains("Unknown hotkey modifier"));
        assert!(parse_hotkey("Ctrl+Tab").is_err());
    }

    #[test]
    fn pagedown_still_saves_while_shift_is_held_to_run() {
        let combos = [("save_replay", 0, 0x22), ("toggle_record", CTRL, 0x78)];
        assert_eq!(extra_modifier_match(&combos, 0x22, SHIFT), Some("save_replay"));
        // Exactly the registered modifiers: Windows delivers it itself.
        assert_eq!(extra_modifier_match(&combos, 0x22, 0), None);
        assert_eq!(extra_modifier_match(&combos, 0x78, SHIFT), None);
    }

    #[test]
    fn the_most_specific_shortcut_owns_its_modifier() {
        let combos = [("save_replay", 0, 0x22), ("toggle_record", SHIFT, 0x22)];
        assert_eq!(extra_modifier_match(&combos, 0x22, SHIFT), None);
        assert_eq!(extra_modifier_match(&combos, 0x22, SHIFT | CTRL), Some("toggle_record"));
    }

    #[test]
    fn push_to_talk_ignores_extra_modifiers() {
        let keys = |held: &'static [u32]| move |vk: u32| if held.contains(&vk) { i16::MIN } else { 0 };
        assert!(combo_held(&keys(&[0x05, 0x10]), 0, 0x05));
        assert!(!combo_held(&keys(&[0x05]), CTRL, 0x05));
        assert_eq!(held_modifiers(&keys(&[0x5C, 0x11])), WIN | CTRL);
    }
}
