//! Debounced Windows lifecycle and audio endpoint events (port of recorder/system_events.py).
//! A hidden top-level window on its own thread receives power, session and display messages; the
//! decisions live in `Lifecycle`, which tests drive directly.
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{WTSRegisterSessionNotification, WTSUnRegisterSessionNotification};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetWindowLongPtrW, PostThreadMessageW,
    RegisterClassW, SetTimer, SetWindowLongPtrW, GWLP_USERDATA, MSG, WM_QUIT, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};

use crate::engine::{Command, DISPLAY_CHANGED};

const WM_POWERBROADCAST: u32 = 0x0218;
const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
const WM_DISPLAYCHANGE: u32 = 0x007E;
const RESUME_DELAY: Duration = Duration::from_millis(1800);
const AUDIO_EVERY: Duration = Duration::from_millis(1200);
/// A gap this long between ticks means the whole machine (or this process) was suspended.
const STALL: Duration = Duration::from_secs(15);

pub type Signature = (Vec<(String, bool)>, Vec<(String, bool)>);

/// The decisions: which engine command each Windows event leads to, and when.
pub struct Lifecycle {
    pub locked: bool,
    pub asleep: bool,
    reason: String,
    resume_at: Option<Instant>,
    last_tick: Instant,
    next_audio: Instant,
    audio_snapshot: Signature,
    /// A changed signature waits one more poll, so a device that is still appearing settles first.
    audio_pending: Option<Signature>,
}

impl Lifecycle {
    pub fn new(now: Instant, audio: Signature) -> Lifecycle {
        Lifecycle { locked: false, asleep: false, reason: String::new(), resume_at: None, last_tick: now,
                    next_audio: now + AUDIO_EVERY, audio_snapshot: audio, audio_pending: None }
    }

    fn queue_resume(&mut self, reason: &str, now: Instant) {
        self.reason = reason.into();
        if !self.locked && !self.asleep {
            self.resume_at = Some(now + RESUME_DELAY);
        }
    }

    pub fn dispatch(&mut self, message: u32, value: usize, now: Instant) -> Option<Command> {
        match (message, value) {
            (WM_POWERBROADCAST, 4) => {
                // PBT_APMSUSPEND
                self.asleep = true;
                self.resume_at = None;
                Some(Command::SuspendCapture("Windows is sleeping".into()))
            }
            (WM_POWERBROADCAST, 7 | 18) => {
                // PBT_APMRESUMESUSPEND / PBT_APMRESUMEAUTOMATIC
                self.asleep = false;
                self.queue_resume("Windows resumed from sleep", now);
                None
            }
            (WM_WTSSESSION_CHANGE, 2 | 4 | 7) => {
                // console/remote disconnect or session lock
                self.locked = true;
                self.resume_at = None;
                Some(Command::SuspendCapture("Windows session locked".into()))
            }
            (WM_WTSSESSION_CHANGE, 1 | 3 | 8) => {
                // console/remote connect or session unlock
                self.locked = false;
                self.queue_resume("Windows session unlocked", now);
                None
            }
            (WM_DISPLAYCHANGE, _) => {
                self.queue_resume(DISPLAY_CHANGED, now);
                None
            }
            _ => None,
        }
    }

    /// Called every 200 ms. `audio` reads the current endpoint signature.
    pub fn tick(&mut self, now: Instant, audio: &mut dyn FnMut() -> Signature) -> Vec<Command> {
        let mut commands = Vec::new();
        let gap = now.saturating_duration_since(self.last_tick);
        self.last_tick = now;
        // Modern standby and driver changes can miss a power broadcast. This detects a suspended
        // process, not a motionless or black game frame or a silent microphone.
        if gap > STALL {
            self.asleep = false; // a running timer after the pause proves the system is awake
            if !self.locked {
                // A frozen window alone proves nothing about the recorder: the engine checks that it
                // answers and keeps producing frames before restarting anything.
                commands.push(Command::CheckCaptureHealth { reason: "Capture reconnected after a long system pause".into(), frames: None });
            }
        }
        if self.resume_at.is_some_and(|at| now >= at) {
            self.resume_at = None;
            if !self.locked && !self.asleep {
                self.audio_snapshot = audio();
                self.audio_pending = None;
                self.next_audio = now + AUDIO_EVERY;
                commands.push(Command::RecoverCapture(self.reason.clone()));
            }
        }
        if now >= self.next_audio {
            self.next_audio = now + AUDIO_EVERY;
            if !self.asleep && !self.locked {
                let signature = audio();
                if signature == self.audio_snapshot {
                    self.audio_pending = None;
                } else if self.audio_pending.as_ref() == Some(&signature) {
                    let previous = std::mem::replace(&mut self.audio_snapshot, signature);
                    self.audio_pending = None;
                    commands.push(Command::AudioDevicesChanged { inputs: self.audio_snapshot.0 != previous.0, outputs: self.audio_snapshot.1 != previous.1 });
                } else {
                    self.audio_pending = Some(signature);
                }
            }
        }
        commands
    }
}

struct WindowState {
    lifecycle: Lifecycle,
    submit: Sender<Command>,
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
    if let Some(state) = state.as_mut() {
        let now = Instant::now();
        if message == WM_TIMER {
            for command in state.lifecycle.tick(now, &mut crate::audio::signature) {
                let _ = state.submit.send(command);
            }
            return 0;
        }
        if let Some(command) = state.lifecycle.dispatch(message, wparam, now) {
            let _ = state.submit.send(command);
        }
        if message == WM_POWERBROADCAST {
            return 1; // TRUE: grant the request
        }
    }
    DefWindowProcW(hwnd, message, wparam, lparam)
}

pub struct SystemEvents {
    thread: Option<JoinHandle<()>>,
    thread_id: u32,
}

impl SystemEvents {
    pub fn start(submit: Sender<Command>) -> Result<SystemEvents, String> {
        let (ready_tx, ready) = std::sync::mpsc::channel();
        let thread = thread::Builder::new().name("ClipNest system events".into()).spawn(move || unsafe {
            let class: Vec<u16> = "ClipNestSystemEvents".encode_utf16().chain([0]).collect();
            let instance = GetModuleHandleW(std::ptr::null());
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(window_proc);
            wc.hInstance = instance;
            wc.lpszClassName = class.as_ptr();
            RegisterClassW(&wc);
            // A hidden top-level window: power and display broadcasts skip message-only windows.
            let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), WS_OVERLAPPED, 0, 0, 0, 0,
                                       std::ptr::null_mut(), std::ptr::null_mut(), instance, std::ptr::null());
            if hwnd.is_null() {
                let _ = ready_tx.send(Err(format!("Could not create the system events window: {}", std::io::Error::last_os_error())));
                return;
            }
            let state = Box::into_raw(Box::new(WindowState { lifecycle: Lifecycle::new(Instant::now(), crate::audio::signature()), submit }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            if WTSRegisterSessionNotification(hwnd, 0) == 0 {
                eprintln!("Session notification registration failed: {}", std::io::Error::last_os_error());
            }
            SetTimer(hwnd, 1, 200, None);
            let _ = ready_tx.send(Ok(GetCurrentThreadId()));
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
            WTSUnRegisterSessionNotification(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
            drop(Box::from_raw(state));
        }).map_err(|e| e.to_string())?;
        let thread_id = ready.recv().map_err(|_| "The system events thread stopped.".to_string())??;
        Ok(SystemEvents { thread: Some(thread), thread_id })
    }

    pub fn close(&mut self) {
        if let Some(thread) = self.thread.take() {
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
            let _ = thread.join();
        }
    }
}

impl Drop for SystemEvents {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> Signature {
        (vec![("{0.0.1}.{fifine}".into(), true)], vec![("{0.0.0}.{speakers}".into(), true)])
    }

    #[test]
    fn unlock_waits_for_the_desktop_to_settle_before_recovering() {
        let t0 = Instant::now();
        let mut life = Lifecycle::new(t0, quiet());
        assert!(matches!(life.dispatch(WM_WTSSESSION_CHANGE, 7, t0), Some(Command::SuspendCapture(_))));
        assert!(life.dispatch(WM_WTSSESSION_CHANGE, 8, t0).is_none());
        assert!(life.tick(t0 + Duration::from_millis(1000), &mut quiet).is_empty());
        let commands = life.tick(t0 + Duration::from_millis(1900), &mut quiet);
        assert!(matches!(&commands[..], [Command::RecoverCapture(r)] if r == "Windows session unlocked"));
    }

    #[test]
    fn a_display_change_while_locked_waits_for_unlock() {
        let t0 = Instant::now();
        let mut life = Lifecycle::new(t0, quiet());
        life.dispatch(WM_WTSSESSION_CHANGE, 7, t0);
        life.dispatch(WM_DISPLAYCHANGE, 0, t0);
        assert!(life.tick(t0 + Duration::from_secs(3), &mut quiet).is_empty());
    }

    #[test]
    fn a_long_stall_asks_for_a_health_check_not_a_restart() {
        let t0 = Instant::now();
        let mut life = Lifecycle::new(t0, quiet());
        let commands = life.tick(t0 + Duration::from_secs(20), &mut quiet);
        assert!(matches!(&commands[..], [Command::CheckCaptureHealth { frames: None, .. }]));
    }

    #[test]
    fn a_new_microphone_is_reported_once_it_settles() {
        let t0 = Instant::now();
        let mut life = Lifecycle::new(t0, quiet());
        let mut changed = || { let mut s = quiet(); s.0.push(("{0.0.1}.{airpods}".into(), false)); s };
        assert!(life.tick(t0 + Duration::from_millis(1300), &mut changed).is_empty());
        let commands = life.tick(t0 + Duration::from_millis(2600), &mut changed);
        assert!(matches!(&commands[..], [Command::AudioDevicesChanged { inputs: true, outputs: false }]));
        assert!(life.tick(t0 + Duration::from_millis(3900), &mut changed).is_empty());
    }
}
