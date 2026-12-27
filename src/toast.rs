//! Which notification shows when, for how long and where (port of notifications.py). The app draws the window.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::Display::*;
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub title: String,
    pub detail: String,
    pub tone: String,
}

/// Notifications waiting behind the one on screen.
#[derive(Default)]
pub struct Queue {
    waiting: VecDeque<Item>,
    recent: Vec<(String, String, Instant)>,
    /// The tone on screen; None while nothing shows.
    showing: Option<String>,
}

impl Queue {
    /// The notification to show now; None when it waits its turn or repeats one from the last 3 seconds.
    pub fn push(&mut self, item: Item, now: Instant) -> Option<Item> {
        self.recent.retain(|(_, _, shown)| now.duration_since(*shown) < Duration::from_secs(3));
        if self.recent.iter().any(|(title, detail, _)| *title == item.title && *detail == item.detail) {
            return None;
        }
        self.recent.push((item.title.clone(), item.detail.clone(), now));
        // Failures take priority, and a result replaces its own "Saving" notification.
        if matches!(item.tone.as_str(), "error" | "progress") || self.showing.as_deref() == Some("progress") {
            self.waiting.clear();
        } else if self.showing.is_some() {
            if self.waiting.len() == 8 {
                self.waiting.pop_front();
            }
            self.waiting.push_back(item);
            return None;
        }
        self.showing = Some(item.tone.clone());
        Some(item)
    }

    /// The one on screen has gone; returns the next to show.
    pub fn finished(&mut self) -> Option<Item> {
        let next = self.waiting.pop_front();
        self.showing = next.as_ref().map(|item| item.tone.clone());
        next
    }
}

/// 2-10 seconds as chosen, and at least 6 for errors.
pub fn duration(seconds: i64, tone: &str) -> Duration {
    let seconds = seconds.clamp(2, 10) as u64;
    Duration::from_secs(if tone == "error" { seconds.max(6) } else { seconds })
}

/// Top-left corner for a window of `size` in `area` (left, top, right, bottom), 20 px from the edges at 100% scale.
pub fn place(area: (i32, i32, i32, i32), size: (i32, i32), corner: &str, scale: f32) -> (i32, i32) {
    let margin = (20.0 * scale) as i32;
    (if corner.contains("left") { area.0 + margin } else { area.2 - size.0 - margin },
     if corner.contains("Top") { area.1 + margin } else { area.3 - size.1 - margin })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Screen {
    /// The monitor's own name, as Python's settings store it, such as "S22F350".
    pub name: String,
    /// GDI name, such as \\.\DISPLAY1.
    pub device: String,
    /// The desktop without the taskbar, in physical pixels.
    pub area: (i32, i32, i32, i32),
    pub scale: f32,
    pub primary: bool,
}

/// The chosen screen; without one (or once unplugged) the screen of the active app, then the primary.
pub fn pick<'a>(screens: &'a [Screen], chosen: &str, active_device: Option<&str>) -> Option<&'a Screen> {
    screens.iter().find(|s| s.name == chosen)
        .or_else(|| screens.iter().find(|s| active_device.is_some_and(|d| d.eq_ignore_ascii_case(&s.device))))
        .or_else(|| screens.iter().find(|s| s.primary))
        .or_else(|| screens.first())
}

unsafe extern "system" fn visit(monitor: HMONITOR, _dc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) != 0 {
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let device = text(&info.szDevice);
        let r = info.monitorInfo.rcWork;
        (*(data as *mut Vec<Screen>)).push(Screen { name: device.clone(), device, area: (r.left, r.top, r.right, r.bottom),
            scale: dpi as f32 / 96.0, primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0 });
    }
    1
}

fn text(wide: &[u16]) -> String {
    String::from_utf16_lossy(&wide[..wide.iter().position(|&c| c == 0).unwrap_or(wide.len())])
}

/// Connected screens; one whose monitor reports no name keeps its GDI name, as Qt does.
pub fn screens() -> Vec<Screen> {
    let mut found: Vec<Screen> = Vec::new();
    unsafe {
        // Physical pixels and true scales, whatever the caller's DPI awareness.
        let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(visit), &mut found as *mut _ as LPARAM);
        if !previous.is_null() {
            SetThreadDpiAwarenessContext(previous);
        }
        let (mut paths, mut modes) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) != 0 {
            return found;
        }
        let mut path_list: Vec<DISPLAYCONFIG_PATH_INFO> = vec![std::mem::zeroed(); paths as usize];
        let mut mode_list: Vec<DISPLAYCONFIG_MODE_INFO> = vec![std::mem::zeroed(); modes as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut paths, path_list.as_mut_ptr(), &mut modes, mode_list.as_mut_ptr(), std::ptr::null_mut()) != 0 {
            return found;
        }
        for path in &path_list[..paths as usize] {
            let mut source: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = std::mem::size_of_val(&source) as u32;
            (source.header.adapterId, source.header.id) = (path.sourceInfo.adapterId, path.sourceInfo.id);
            let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = std::mem::zeroed();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = std::mem::size_of_val(&target) as u32;
            (target.header.adapterId, target.header.id) = (path.targetInfo.adapterId, path.targetInfo.id);
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 || DisplayConfigGetDeviceInfo(&mut target.header) != 0 {
                continue;
            }
            let (device, name) = (text(&source.viewGdiDeviceName), text(&target.monitorFriendlyDeviceName));
            if let Some(screen) = found.iter_mut().find(|s| s.device == device && !name.is_empty()) {
                screen.name = name;
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, tone: &str) -> Item {
        Item { title: title.into(), detail: String::new(), tone: tone.into() }
    }

    #[test]
    fn notifications_wait_their_turn() {
        let (mut queue, now) = (Queue::default(), Instant::now());
        assert_eq!(queue.push(item("a", "saved"), now), Some(item("a", "saved")));
        assert_eq!(queue.push(item("b", "saved"), now), None);
        assert_eq!(queue.push(item("c", "success"), now), None);
        assert_eq!(queue.finished(), Some(item("b", "saved")));
        assert_eq!(queue.finished(), Some(item("c", "success")));
        assert_eq!(queue.finished(), None);
        assert_eq!(queue.push(item("d", "saved"), now), Some(item("d", "saved")));
    }

    #[test]
    fn a_repeat_within_three_seconds_is_dropped() {
        let (mut queue, now) = (Queue::default(), Instant::now());
        assert!(queue.push(item("a", "saved"), now).is_some());
        assert_eq!(queue.finished(), None);
        assert_eq!(queue.push(item("a", "saved"), now + Duration::from_secs(2)), None);
        assert!(queue.push(item("a", "saved"), now + Duration::from_secs(4)).is_some());
    }

    #[test]
    fn errors_and_progress_replace_what_is_on_screen() {
        let (mut queue, now) = (Queue::default(), Instant::now());
        queue.push(item("a", "saved"), now);
        queue.push(item("stale", "saved"), now);
        assert_eq!(queue.push(item("failed", "error"), now), Some(item("failed", "error")));
        assert_eq!(queue.finished(), None, "an error clears the queue");
        assert!(queue.push(item("Saving clip", "progress"), now).is_some());
        assert_eq!(queue.push(item("Clip saved", "saved"), now), Some(item("Clip saved", "saved")), "the result replaces its progress");
    }

    #[test]
    fn at_most_eight_wait() {
        let (mut queue, now) = (Queue::default(), Instant::now());
        for i in 0..12 {
            queue.push(item(&i.to_string(), "saved"), now);
        }
        assert_eq!(queue.finished(), Some(item("4", "saved")), "the oldest waiting ones make room");
        assert_eq!(std::iter::from_fn(|| queue.finished()).count(), 7);
    }

    #[test]
    fn time_on_screen_is_limited_and_longer_for_errors() {
        assert_eq!(duration(3, "saved"), Duration::from_secs(3));
        assert_eq!(duration(0, "saved"), Duration::from_secs(2));
        assert_eq!(duration(60, "saved"), Duration::from_secs(10));
        assert_eq!(duration(3, "error"), Duration::from_secs(6));
        assert_eq!(duration(8, "error"), Duration::from_secs(8));
    }

    #[test]
    fn corners_are_measured_from_the_screens_work_area() {
        let second = (2560, 0, 4480, 1040);
        assert_eq!(place(second, (380, 76), "Top right", 1.0), (4080, 20));
        assert_eq!(place(second, (380, 76), "Bottom left", 1.0), (2580, 944));
        assert_eq!(place(second, (570, 114), "Bottom right", 1.5), (3880, 896));
        assert_eq!(place(second, (48, 48), "Top left", 1.0), (2580, 20));
    }

    #[test]
    fn the_chosen_screen_wins_then_the_active_apps() {
        let screen = |name: &str, device: &str, primary| Screen { name: name.into(), device: device.into(), area: (0, 0, 1, 1), scale: 1.0, primary };
        let screens = [screen("MAG", r"\\.\DISPLAY1", false), screen("S22", r"\\.\DISPLAY2", true)];
        let name = |chosen: &str, active: Option<&str>| pick(&screens, chosen, active).map(|s| s.name.as_str());
        assert_eq!(name("MAG", Some(r"\\.\DISPLAY2")), Some("MAG"));
        assert_eq!(name("", Some(r"\\.\DISPLAY1")), Some("MAG"));
        assert_eq!(name("Unplugged", Some(r"\\.\display1")), Some("MAG"));
        assert_eq!(name("", None), Some("S22"));
        assert_eq!(pick(&[], "", None), None);
    }

    #[test]
    fn connected_screens_have_names_and_one_is_primary() {
        let screens = screens();
        println!("{screens:?}");
        assert_eq!(screens.iter().filter(|s| s.primary).count(), 1);
        assert!(screens.iter().all(|s| !s.name.is_empty() && s.scale >= 1.0 && s.area.2 > s.area.0));
    }
}
