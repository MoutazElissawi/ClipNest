//! Foreground fullscreen detection for the display-capture game layer (port of recorder/fullscreen.py).
//!
//! Some games are invisible to desktop composition capture (DXGI duplication and Windows Graphics
//! Capture): VALORANT recorded by 2.0.0-beta.6 showed the desktop behind the game. The game layer
//! hooks the game's own swap chain, but OBS keeps a hook attached after Alt-Tab, so ClipNest draws
//! the layer only while the hooked game is the focused fullscreen window on the captured monitor.
//! Only games that hide from capture are hooked: closing a DirectX 12 game with the hook inside it
//! hung the NVIDIA driver (2026-11-07).
use std::ffi::c_void;

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromRect, DISPLAY_DEVICEW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_STYLE,
};

const SHELL_CLASSES: [&str; 4] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];
/// VALORANT shows in display capture for its first 10-20 minutes (menus, affinity 0) and hides
/// later; hooking it from the start keeps that switch from showing the desktop in a clip.
const HIDING_CLASSES: [&str; 1] = ["VALORANTUnrealWindow"];
const WS_MAXIMIZE: u32 = 0x0100_0000;
const WS_BORDER: u32 = 0x0080_0000;
const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub device: String,
    pub fullscreen: bool,
    pub affinity: u32,
    pub exe: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub device: String,
    pub id: String,
    pub rect: (i32, i32, i32, i32),
}

pub fn wide_to_string(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// The rule OBS game capture uses for "any fullscreen application".
pub fn covers_monitor(rect: (i32, i32, i32, i32), monitor: (i32, i32, i32, i32), style: u32) -> bool {
    if style & WS_MAXIMIZE != 0 && style & WS_BORDER != 0 {
        return false;
    }
    rect == monitor
}

/// Show the game layer only for a fullscreen app on the captured monitor.
pub fn layer_wanted(window: Option<&Window>, target_device: Option<&str>) -> bool {
    let Some(window) = window.filter(|w| w.fullscreen) else { return false };
    if window.pid == std::process::id() || SHELL_CLASSES.contains(&window.class.as_str()) {
        return false;
    }
    target_device.map_or(true, |device| window.device.eq_ignore_ascii_case(device))
}

/// Does display capture miss this window (WDA_MONITOR or WDA_EXCLUDEFROMCAPTURE)?
/// An unreadable affinity counts as hidden, so a game is never lost to a failed query.
pub fn hides_from_capture(window: Option<&Window>) -> bool {
    window.is_some_and(|w| w.affinity != 0 || HIDING_CLASSES.contains(&w.class.as_str()))
}

/// Is the focused window the one OBS hooked? Window class needs no process access.
pub fn same_window_app(window: &Window, hook_class: &str, hook_executable: &str) -> bool {
    if !window.class.is_empty() && !hook_class.is_empty() {
        return window.class == hook_class;
    }
    let exe = window.exe.replace('\\', "/");
    let exe = exe.rsplit('/').next().unwrap_or("");
    !exe.is_empty() && exe.eq_ignore_ascii_case(hook_executable)
}

/// OBS 'title:class:exe' window setting, escaping # and : the way OBS does.
pub fn window_spec(title: &str, class: &str, exe: &str) -> String {
    [title, class, exe].iter().map(|p| p.replace('#', "#22").replace(':', "#3A")).collect::<Vec<_>>().join(":")
}

pub fn even(value: f64) -> i32 {
    2.max((value as i64 / 2 * 2) as i32)
}

/// Canvas for monitors recorded side by side at their desktop positions. Rects are
/// (left, top, right, bottom) in physical pixels. Returns the full-size base canvas, the encoded
/// output size (at most `height` tall and max_dim either side; NVIDIA H.264 cannot encode wider
/// than 4096) and each monitor's (x, y, w, h).
pub fn stitched_canvas(rects: &[(i32, i32, i32, i32)], height: i32, max_dim: i32) -> ((i32, i32), (i32, i32), Vec<(i32, i32, i32, i32)>) {
    let left = rects.iter().map(|r| r.0).min().unwrap_or(0);
    let top = rects.iter().map(|r| r.1).min().unwrap_or(0);
    let right = rects.iter().map(|r| r.2).max().unwrap_or(0);
    let bottom = rects.iter().map(|r| r.3).max().unwrap_or(0);
    let base = (even((right - left) as f64), even((bottom - top) as f64));
    let scale = 1f64.min(height as f64 / base.1 as f64).min(max_dim as f64 / base.0 as f64).min(max_dim as f64 / base.1 as f64);
    let output = (even(base.0 as f64 * scale), even(base.1 as f64 * scale));
    let places = rects.iter().map(|r| (r.0 - left, r.1 - top, r.2 - r.0, r.3 - r.1)).collect();
    (base, output, places)
}

/// False once the window is closed, hidden or minimized.
pub fn window_shown(hwnd: isize) -> bool {
    let hwnd = hwnd as HWND;
    !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
}

fn display_device() -> DISPLAY_DEVICEW {
    let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
    device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
    device
}

/// Map OBS's monitor_id (\\?\DISPLAY#...) to a GDI name (\\.\DISPLAY1).
pub fn monitor_device(monitor_id: &str) -> Option<String> {
    if monitor_id.is_empty() {
        return None;
    }
    let mut adapter = display_device();
    let mut i = 0;
    while unsafe { EnumDisplayDevicesW(std::ptr::null(), i, &mut adapter, 0) } != 0 {
        let mut monitor = display_device();
        let mut j = 0;
        while unsafe { EnumDisplayDevicesW(adapter.DeviceName.as_ptr(), j, &mut monitor, EDD_GET_DEVICE_INTERFACE_NAME) } != 0 {
            if wide_to_string(&monitor.DeviceID).to_lowercase() == monitor_id.to_lowercase() {
                return Some(wide_to_string(&adapter.DeviceName));
            }
            j += 1;
        }
        i += 1;
    }
    None
}

unsafe extern "system" fn visit(monitor: HMONITOR, _dc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
    let found = &mut *(data as *mut Vec<Monitor>);
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) != 0 {
        let mut device = display_device();
        let id = if EnumDisplayDevicesW(info.szDevice.as_ptr(), 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME) != 0 {
            wide_to_string(&device.DeviceID)
        } else {
            String::new()
        };
        let m = info.monitorInfo.rcMonitor;
        found.push(Monitor { device: wide_to_string(&info.szDevice), id, rect: (m.left, m.top, m.right, m.bottom) });
    }
    1
}

/// Connected monitors: GDI device name, OBS monitor_id and desktop rectangle, in physical pixels.
pub fn monitor_layout() -> Vec<Monitor> {
    let mut found: Vec<Monitor> = Vec::new();
    unsafe {
        // Physical pixels regardless of the caller's DPI awareness (OBS captures physical pixels).
        let previous = SetThreadDpiAwarenessContext(-4isize as *mut c_void);
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(visit), &mut found as *mut _ as LPARAM);
        if !previous.is_null() {
            SetThreadDpiAwarenessContext(previous);
        }
    }
    found
}

/// Foreground window geometry, monitor and capture affinity, or None.
pub fn foreground_window() -> Option<Window> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return None;
        }
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() || GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) == 0 {
            return None;
        }
        let mut class = [0u16; 256];
        GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let mut affinity = 0u32;
        if GetWindowDisplayAffinity(hwnd, &mut affinity) == 0 {
            affinity = 0xFFFF_FFFF;
        }
        let style = (GetWindowLongPtrW(hwnd, GWL_STYLE) & 0xFFFF_FFFF) as u32;
        let m = info.monitorInfo.rcMonitor;
        Some(Window {
            hwnd: hwnd as isize,
            pid,
            class: wide_to_string(&class),
            device: wide_to_string(&info.szDevice),
            fullscreen: covers_monitor((rect.left, rect.top, rect.right, rect.bottom), (m.left, m.top, m.right, m.bottom), style),
            affinity,
            exe: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(device: &str) -> Window {
        Window { pid: 4242, class: "UnrealWindow".into(), device: device.into(), fullscreen: true, ..Window::default() }
    }

    #[test]
    fn borderless_covers_but_maximized_bordered_does_not() {
        let screen = (0, 0, 2560, 1440);
        assert!(covers_monitor(screen, screen, 0));
        assert!(!covers_monitor(screen, screen, WS_MAXIMIZE | WS_BORDER));
        assert!(!covers_monitor((0, 0, 1280, 720), screen, 0));
    }

    #[test]
    fn layer_only_on_the_captured_monitor() {
        assert!(layer_wanted(Some(&game("\\\\.\\DISPLAY1")), Some("\\\\.\\display1")));
        assert!(!layer_wanted(Some(&game("\\\\.\\DISPLAY2")), Some("\\\\.\\DISPLAY1")));
        let mut shell = game("\\\\.\\DISPLAY1");
        shell.class = "WorkerW".into();
        assert!(!layer_wanted(Some(&shell), None));
        assert!(!layer_wanted(None, None));
    }

    #[test]
    fn valorant_counts_as_hiding_even_with_affinity_zero() {
        let mut window = game("");
        assert!(!hides_from_capture(Some(&window)));
        window.class = "VALORANTUnrealWindow".into();
        assert!(hides_from_capture(Some(&window)));
    }

    #[test]
    fn window_spec_escapes_like_obs() {
        assert_eq!(window_spec("A:B#", "Cls", "x.exe"), "A#3AB#22:Cls:x.exe");
    }

    #[test]
    fn two_monitors_stitch_and_scale_to_4096() {
        let (base, output, places) = stitched_canvas(&[(0, 0, 2560, 1440), (2560, 0, 4480, 1080)], 1440, 4096);
        assert_eq!(base, (4480, 1440));
        assert_eq!(output, (4096, 1316));
        assert_eq!(places[1], (2560, 0, 1920, 1080));
    }
}
