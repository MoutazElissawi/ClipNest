//! Names games and files clips (port of recorder/catalog.py).
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use regex_lite::Regex;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId};

use crate::fullscreen::{wide_to_string, Window};

/// A saved clip is named <game>_<day-month-year>_<hours-minutes-seconds>_<number>.
/// Clips saved before 2.2.4 put the year first, and are read the same way.
pub const CLIP_STAMP: &str = "%d-%m-%Y_%H-%M-%S_%6f";

fn clip_name() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<game>.+?)_(?:(?P<year>\d{4})-(?P<month>\d\d)-(?P<day>\d\d)|(?P<day2>\d\d)-(?P<month2>\d\d)-(?P<year2>\d{4}))_(?P<hour>\d\d)-(?P<minute>\d\d)-(?P<second>\d\d)(?:_(?P<number>\d+))?").unwrap()
    })
}

/// (game, time saved, number) from a ClipNest clip name, or None for any other name. number may be "".
pub fn parse_clip_name(name: &str) -> Option<(String, NaiveDateTime, String)> {
    let stem = Path::new(name).file_stem()?.to_string_lossy().into_owned();
    let m = clip_name().captures(&stem)?;
    let get = |a: &str, b: &str| m.name(a).or_else(|| m.name(b)).and_then(|v| v.as_str().parse::<u32>().ok());
    let num = |a: &str| m.name(a).and_then(|v| v.as_str().parse::<u32>().ok());
    let date = chrono::NaiveDate::from_ymd_opt(get("year", "year2")? as i32, get("month", "month2")?, get("day", "day2")?)?;
    let saved = date.and_hms_opt(num("hour")?, num("minute")?, num("second")?)?;
    Some((m["game"].to_string(), saved, m.name("number").map_or("", |v| v.as_str()).to_string()))
}

pub const KNOWN_GAMES: [(&str, &str); 8] = [
    ("valorant-win64-shipping.exe", "Valorant"), ("valorant.exe", "Valorant"), ("osu!.exe", "osu!"),
    ("helldivers2.exe", "Helldivers 2"), ("rocketleague.exe", "Rocket League"), ("marvel-win64-shipping.exe", "Marvel Rivals"),
    ("chivalry2-win64-shipping.exe", "Chivalry 2"), ("geometrydash.exe", "Geometry Dash"),
];
/// Exact window titles for protected games that deny both process name and path.
const KNOWN_TITLES: [(&str, &str); 4] = [("helldivers 2", "Helldivers 2"), ("valorant", "Valorant"), ("rocket league", "Rocket League"), ("osu!", "osu!")];
/// Fullscreen windows that are never games: browsers, players, overlays and shell.
const NOT_GAMES: [&str; 37] = [
    "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "opera_gx.exe", "brave.exe", "vivaldi.exe", "arc.exe",
    "iexplore.exe", "vlc.exe", "mpc-hc64.exe", "mpc-be64.exe", "potplayermini64.exe", "mpv.exe", "wmplayer.exe",
    "video.ui.exe", "applicationframehost.exe", "discord.exe", "spotify.exe", "obs64.exe", "steamwebhelper.exe",
    "steam.exe", "epicgameslauncher.exe", "gameoverlayui.exe", "nvidia overlay.exe", "nvsphelper64.exe", "gamebar.exe",
    "gamebarftserver.exe", "explorer.exe", "searchhost.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe",
    "lockapp.exe", "textinputhost.exe", "powerpnt.exe", "teams.exe", "ms-teams.exe",
];
const OVERLAYS: [&str; 4] = ["gameoverlayui.exe", "nvidia overlay.exe", "nvsphelper64.exe", "obs64.exe"];

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn known_title(title: &str) -> &'static str {
    lookup(&KNOWN_TITLES, title.to_lowercase().replace('™', "").trim()).unwrap_or("Desktop")
}

pub fn safe_folder(name: &str) -> String {
    let cleaned: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || (c as u32) < 0x20 { '_' } else { c }).collect();
    let name: String = cleaned.trim_matches(|c| c == ' ' || c == '.').chars().take(100).collect();
    if name.is_empty() {
        return "Desktop".into();
    }
    let head = name.split('.').next().unwrap_or("").to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&head.as_str())
        || (head.len() == 4 && (head.starts_with("COM") || head.starts_with("LPT")) && matches!(head.as_bytes()[3], b'1'..=b'9'));
    if reserved || name.to_lowercase() == "_unsorted" {
        return format!("Game_{name}");
    }
    name
}

fn comparable(value: &str) -> String {
    value.replace(['™', '®'], "").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

#[derive(Debug, PartialEq)]
pub enum ArchiveError {
    /// Never retried: the file is not ClipNest's, or there is nothing to move.
    Refused(String),
    /// A file system error, such as a player or antivirus holding the file; worth retrying.
    Io(String),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::Refused(m) | ArchiveError::Io(m) => f.write_str(m),
        }
    }
}

/// Moves a staged recording into its game folder. Only files in ClipNest's own staging folder move.
pub fn archive_file(source: &Path, output: &Path, category: &str) -> Result<PathBuf, ArchiveError> {
    let io = |e: std::io::Error| ArchiveError::Io(e.to_string());
    let outside = || ArchiveError::Refused(format!("File is outside ClipNest's staging folder; left untouched: {}", source.display()));
    let staging = std::fs::canonicalize(output.join("_Unsorted")).map_err(|_| outside())?;
    let parent = source.parent().and_then(|p| std::fs::canonicalize(p).ok());
    if parent.as_deref() != Some(staging.as_path()) {
        return Err(outside());
    }
    if std::fs::metadata(source).map(|m| !m.is_file() || m.len() == 0).unwrap_or(true) {
        return Err(ArchiveError::Refused(format!("Recording is missing or empty: {}", source.display())));
    }
    let safe = safe_folder(category);
    let mut folder = output.join(&safe);
    if !folder.exists() {
        // Steam titles may add trademark marks; reuse a unique existing spelling
        // instead of creating a second folder for the same game.
        let aliases: Vec<PathBuf> = std::fs::read_dir(output).map_err(io)?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|p| comparable(&p.file_name().unwrap_or_default().to_string_lossy()) == comparable(&safe))
            .collect();
        if aliases.len() == 1 {
            folder = aliases[0].clone();
        }
    }
    std::fs::create_dir_all(&folder).map_err(io)?;
    let suffix = source.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut stem = format!("{safe}_{}", chrono::Local::now().format(CLIP_STAMP));
    // Same-volume move, never replace an existing clip.
    while folder.join(format!("{stem}{suffix}")).exists() {
        stem.push_str("_copy");
    }
    let target = folder.join(format!("{stem}{suffix}"));
    std::fs::rename(source, &target).map_err(io)?;
    Ok(target)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct App {
    pub pid: Option<u32>,
    pub exe: String,
    pub name: String,
    pub title: String,
    pub hwnd: isize,
    pub category: String,
}

impl App {
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::json!({"pid": self.pid, "exe": self.exe, "name": self.name, "title": self.title,
                           "hwnd": self.hwnd, "category": self.category})
    }
}

/// (name, exe) of a process. Elevated/protected games may expose their name but deny the full path.
pub fn process_names(pid: u32) -> (String, String) {
    let mut exe = String::new();
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !handle.is_null() {
            let mut buffer = vec![0u16; 32768];
            let mut size = buffer.len() as u32;
            if QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) != 0 {
                exe = String::from_utf16_lossy(&buffer[..size as usize]);
            }
            CloseHandle(handle);
        }
    }
    let mut name = exe.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string();
    if name.is_empty() {
        name = snapshot_name(pid);
    }
    (name, exe)
}

fn snapshot_name(pid: u32) -> String {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return String::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut name = String::new();
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            if entry.th32ProcessID == pid {
                name = wide_to_string(&entry.szExeFile);
                break;
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        name
    }
}

pub fn normalized_path(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

pub struct Catalog {
    /// Registered games: executable path (or name) -> game name.
    pub custom: HashMap<String, String>,
    /// Opt-in: an unknown fullscreen program also counts as a game.
    pub guess_fullscreen: bool,
    pub roots: Vec<(String, String)>,
    last_seen: Option<Instant>,
    last: App,
    history: VecDeque<(Instant, App)>,
    processes: HashMap<(isize, u32), (String, String)>,
    window_apps: HashMap<String, App>,
}

fn desktop() -> App {
    App { name: "Desktop".into(), category: "Desktop".into(), ..App::default() }
}

impl Catalog {
    pub fn new(custom: HashMap<String, String>) -> Catalog {
        Catalog { custom, guess_fullscreen: false, roots: Vec::new(), last_seen: None, last: desktop(),
                  history: VecDeque::new(), processes: HashMap::new(), window_apps: HashMap::new() }
    }

    /// Steam libraries and Epic installs, so their games name clips without registering.
    pub fn discover(&mut self) {
        self.roots.clear();
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(steam) = registry_string("Software\\Valve\\Steam", "SteamPath") {
            roots.push(PathBuf::from(steam));
        }
        let path_re = Regex::new(r#""path"\s+"([^"]+)""#).unwrap();
        for root in roots.clone() {
            if let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
                for cap in path_re.captures_iter(text.trim_start_matches('\u{feff}')) {
                    roots.push(PathBuf::from(cap[1].replace("\\\\", "\\")));
                }
            }
        }
        let field_re = Regex::new(r#""([^"\n]+)"\s+"([^"\n]+)""#).unwrap();
        for root in roots {
            let Ok(entries) = std::fs::read_dir(root.join("steamapps")) else { continue };
            for entry in entries.filter_map(Result::ok) {
                let file = entry.file_name().to_string_lossy().into_owned();
                if !(file.starts_with("appmanifest_") && file.ends_with(".acf")) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
                let fields: HashMap<String, String> = field_re.captures_iter(&text).map(|c| (c[1].to_string(), c[2].to_string())).collect();
                let (Some(title), Some(dir)) = (fields.get("name"), fields.get("installdir")) else { continue };
                let plain = title.replace(['™', '®'], "").trim().to_lowercase();
                let title = KNOWN_GAMES.iter().map(|(_, n)| *n).find(|n| n.to_lowercase() == plain).map(String::from).unwrap_or_else(|| title.clone());
                self.roots.push((root.join("steamapps/common").join(dir).display().to_string().to_lowercase(), title));
            }
        }
        let program_data = std::env::var("PROGRAMDATA").unwrap_or_else(|_| "C:/ProgramData".into());
        if let Ok(entries) = std::fs::read_dir(Path::new(&program_data).join("Epic/EpicGamesLauncher/Data/Manifests")) {
            for entry in entries.filter_map(Result::ok).filter(|e| e.path().extension().is_some_and(|x| x == "item")) {
                let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
                let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                if let (Some(location), Some(name)) = (data["InstallLocation"].as_str(), data["DisplayName"].as_str()) {
                    if !location.is_empty() && !name.is_empty() {
                        self.roots.push((location.to_lowercase(), name.to_string()));
                    }
                }
            }
        }
    }

    pub fn classify(&self, path: &str, name: &str) -> String {
        let path = normalized_path(if path.is_empty() { name } else { path });
        let basename = path.rsplit('/').next().unwrap_or("").to_string();
        let custom: HashMap<String, &String> = self.custom.iter().map(|(k, v)| (normalized_path(k), v)).collect();
        if let Some(game) = custom.get(&path) {
            return (*game).clone();
        }
        if !path.contains('/') {
            let mut aliases: Vec<&String> = custom.iter().filter(|(k, _)| k.rsplit('/').next() == Some(&basename)).map(|(_, v)| *v).collect();
            aliases.sort();
            aliases.dedup();
            if aliases.len() == 1 {
                return aliases[0].clone();
            }
        }
        if let Some(game) = lookup(&KNOWN_GAMES, &basename) {
            return game.into();
        }
        let mut roots = self.roots.clone();
        roots.sort_by_key(|(root, _)| std::cmp::Reverse(root.len()));
        for (root, game) in roots {
            if path.starts_with(&(normalized_path(&root) + "/")) {
                return game;
            }
        }
        "Desktop".into()
    }

    /// The focused window's app, without classifying it.
    pub fn foreground(&mut self) -> Option<App> {
        unsafe {
            let hwnd = GetForegroundWindow();
            let mut title = vec![0u16; (GetWindowTextLengthW(hwnd) + 1).clamp(1, 4096) as usize];
            GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let title = wide_to_string(&title);
            if pid == 0 && title.is_empty() {
                return None;
            }
            let mut app = App { pid: (pid != 0).then_some(pid), title, hwnd: hwnd as isize, ..App::default() };
            if pid != 0 {
                // A window keeps its process, so focus polling skips the lookups.
                if self.processes.len() > 64 {
                    self.processes.clear();
                }
                let (name, exe) = self.processes.entry((app.hwnd, pid)).or_insert_with(|| process_names(pid)).clone();
                app.name = name;
                app.exe = exe;
            }
            Some(app)
        }
    }

    /// Name clips for the selected source even when another app has focus.
    pub fn window_app(&mut self, value: &str) -> App {
        let parts: Vec<String> = value.split(':').map(|p| p.replace("#3A", ":").replace("#22", "#")).collect();
        if parts.len() != 3 {
            return App { category: "Window".into(), name: "Window".into(), ..App::default() };
        }
        let (title, name) = (&parts[0], &parts[2]);
        let current = self.poll();
        let mut app = if current.name.to_lowercase() == name.to_lowercase() { current } else { self.window_apps.get(value).cloned().unwrap_or_default() };
        if app.name.is_empty() {
            app.name = name.clone();
        }
        let mut category = self.classify(&app.exe, name);
        if category == "Desktop" {
            let mut aliases: Vec<&String> = self.custom.iter()
                .filter(|(k, _)| normalized_path(k).rsplit('/').next() == Some(&name.to_lowercase())).map(|(_, v)| v).collect();
            aliases.sort();
            aliases.dedup();
            category = if aliases.len() == 1 {
                aliases[0].clone()
            } else {
                Some(Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default())
                    .filter(|s| !s.is_empty()).or_else(|| Some(title.clone()).filter(|t| !t.is_empty())).unwrap_or_else(|| "Window".into())
            };
        }
        app.category = category;
        self.window_apps = HashMap::from([(value.to_string(), app.clone())]);
        app
    }

    pub fn poll(&mut self) -> App {
        let app = self.foreground();
        self.observe(app, Instant::now())
    }

    /// Records one focus sample. Clicking ClipNest must preserve the last observed external app.
    /// Known game overlays are transient; Explorer/browser focus is genuine Desktop.
    pub fn observe(&mut self, app: Option<App>, now: Instant) -> App {
        let own = app.as_ref().is_some_and(|a| a.pid == Some(std::process::id()));
        let overlay = app.as_ref().is_some_and(|a| OVERLAYS.contains(&a.name.to_lowercase().as_str()));
        match app {
            _ if own => {}
            Some(app) if (!app.exe.is_empty() || !app.name.is_empty() || !app.title.is_empty()) && !overlay => {
                let mut category = self.classify(&app.exe, &app.name);
                // Protected processes can deny both path and name. Only accept exact
                // game titles then, never browser/document titles containing game names.
                if category == "Desktop" && app.name.is_empty() && app.exe.is_empty() {
                    category = known_title(&app.title).into();
                }
                self.last = App { category, ..app };
                self.last_seen = Some(now);
            }
            other => {
                if self.last_seen.map_or(true, |seen| now.duration_since(seen) > Duration::from_secs(3)) {
                    self.last = App { pid: other.and_then(|a| a.pid), ..desktop() };
                }
            }
        }
        self.history.push_back((now, self.last.clone()));
        if self.history.len() > 20000 {
            self.history.pop_front();
        }
        while self.history.len() > 1 && self.history[1].0 + Duration::from_secs(3600) < now {
            self.history.pop_front();
        }
        self.last.clone()
    }

    /// Game name for the focused window, or None for the desktop and other apps. Known, registered
    /// and Steam/Epic games count. An unknown program counts only with the fullscreen opt-in, while
    /// it covers its monitor and is not a browser, player or overlay.
    pub fn game_category(&self, app: Option<&App>, window: Option<&Window>) -> Option<String> {
        let app = app?;
        if window.is_some_and(|w| w.pid == std::process::id()) {
            return None;
        }
        let mut category = self.classify(&app.exe, &app.name);
        if category == "Desktop" && app.name.is_empty() && app.exe.is_empty() {
            category = known_title(&app.title).into();
        }
        if category != "Desktop" {
            return Some(category);
        }
        let basename = if app.name.is_empty() { app.exe.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string() } else { app.name.clone() };
        if self.guess_fullscreen && !basename.is_empty() && window.is_some_and(|w| w.fullscreen)
            && !NOT_GAMES.contains(&basename.to_lowercase().as_str()) {
            return Path::new(&basename).file_stem().map(|s| s.to_string_lossy().into_owned());
        }
        None
    }

    /// Uses foreground time within the requested footage, not just save-time focus.
    pub fn replay_app(&mut self, seconds: f64) -> App {
        let current = self.poll();
        self.replay_app_at(current, Instant::now(), seconds)
    }

    pub fn replay_app_at(&self, current: App, now: Instant, seconds: f64) -> App {
        if current.category != "Desktop" {
            return current;
        }
        let start = now.checked_sub(Duration::from_secs_f64(seconds.max(0.0))).unwrap_or(now);
        let mut scores: Vec<(String, f64, App)> = Vec::new();
        let samples: Vec<&(Instant, App)> = self.history.iter().collect();
        for (i, (stamp, app)) in samples.iter().enumerate() {
            let end = samples.get(i + 1).map_or(now, |next| next.0);
            // Do not attribute sleep or a stalled polling thread to one application.
            let until = end.min(*stamp + Duration::from_secs(3)).min(now);
            let from = (*stamp).max(start);
            let duration = until.checked_duration_since(from).map_or(0.0, |d| d.as_secs_f64());
            match scores.iter_mut().find(|(c, _, _)| *c == app.category) {
                Some(entry) => {
                    entry.1 += duration;
                    entry.2 = app.clone();
                }
                None => scores.push((app.category.clone(), duration, app.clone())),
            }
        }
        let best = scores.iter().map(|(_, s, _)| *s).fold(0.0, f64::max);
        if best <= 0.0 {
            return current;
        }
        scores.into_iter()
            .max_by(|a, b| (a.1, a.0 == current.category).partial_cmp(&(b.1, b.0 == current.category)).unwrap())
            .map(|(_, _, app)| app)
            .unwrap_or(current)
    }
}

fn registry_string(key: &str, value: &str) -> Option<String> {
    let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
    let value: Vec<u16> = value.encode_utf16().chain([0]).collect();
    let mut buffer = vec![0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buffer.as_mut_ptr().cast(), &mut size)
    };
    (status == 0).then(|| wide_to_string(&buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_new_and_old_clip_names() {
        let (game, saved, number) = parse_clip_name("Crab Champions_14-12-2026_14-28-42_123456.mp4").unwrap();
        assert_eq!((game.as_str(), number.as_str()), ("Crab Champions", "123456"));
        assert_eq!(saved.to_string(), "2026-12-14 14:28:42");
        assert_eq!(parse_clip_name("Valorant_2025-01-02_03-04-05.mkv").unwrap().1.to_string(), "2025-01-02 03:04:05");
        assert_eq!(parse_clip_name("Valorant_31-02-2026_03-04-05.mkv"), None);
        assert_eq!(parse_clip_name("holiday.mp4"), None);
    }

    #[test]
    fn folder_names_are_safe_on_windows() {
        assert_eq!(safe_folder("Halo: Infinite"), "Halo_ Infinite");
        assert_eq!(safe_folder(" .. "), "Desktop");
        assert_eq!(safe_folder("con"), "Game_con");
        assert_eq!(safe_folder("COM3.game"), "Game_COM3.game");
        assert_eq!(safe_folder("_Unsorted"), "Game__Unsorted");
        assert_eq!(safe_folder("Company"), "Company");
    }

    #[test]
    fn classify_prefers_custom_then_known_then_steam_roots() {
        let mut catalog = Catalog::new(HashMap::from([("D:\\Games\\Crab\\CrabChampions.exe".to_string(), "Crab Champions".to_string())]));
        catalog.roots = vec![("c:/steam/steamapps/common/fortnite".into(), "Fortnite".into())];
        assert_eq!(catalog.classify("d:/games/crab/crabchampions.exe", ""), "Crab Champions");
        assert_eq!(catalog.classify("", "CrabChampions.exe"), "Crab Champions");
        assert_eq!(catalog.classify("C:\\x\\Chivalry2-Win64-Shipping.exe", ""), "Chivalry 2");
        assert_eq!(catalog.classify("C:\\Steam\\steamapps\\common\\Fortnite\\bin\\f.exe", ""), "Fortnite");
        assert_eq!(catalog.classify("C:\\Steam\\steamapps\\common\\Fortnite2\\bin\\f.exe", ""), "Desktop");
        assert_eq!(catalog.classify("C:\\Windows\\explorer.exe", ""), "Desktop");
    }

    #[test]
    fn replay_goes_to_the_app_that_filled_most_of_the_window() {
        let mut catalog = Catalog::new(HashMap::new());
        let t0 = Instant::now();
        let game = App { exe: "C:\\x\\valorant.exe".into(), name: "valorant.exe".into(), ..App::default() };
        let browser = App { exe: "C:\\x\\chrome.exe".into(), name: "chrome.exe".into(), ..App::default() };
        for second in 0..60 {
            let app = if second < 50 { game.clone() } else { browser.clone() };
            catalog.observe(Some(app), t0 + Duration::from_secs(second));
        }
        let now = t0 + Duration::from_secs(60);
        let current = catalog.last.clone();
        assert_eq!(current.category, "Desktop");
        assert_eq!(catalog.replay_app_at(current, now, 60.0).category, "Valorant");
    }

    #[test]
    fn unknown_fullscreen_counts_only_with_the_opt_in() {
        let mut catalog = Catalog::new(HashMap::new());
        let app = App { name: "Indie.exe".into(), ..App::default() };
        let window = Window { fullscreen: true, pid: 1, ..Window::default() };
        assert_eq!(catalog.game_category(Some(&app), Some(&window)), None);
        catalog.guess_fullscreen = true;
        assert_eq!(catalog.game_category(Some(&app), Some(&window)).as_deref(), Some("Indie"));
        let browser = App { name: "chrome.exe".into(), ..App::default() };
        assert_eq!(catalog.game_category(Some(&browser), Some(&window)), None);
    }
}
