//! Game icons for the left menu (port of game_gallery.py). ClipNest keeps its own picture of each icon, so it stays
//! when a game is moved or uninstalled. The files are shared with the Python app.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

const SIZE: i32 = 48;

/// {"game folder": "path of the game's .exe", or "" when none was found}
fn list_file(data: &Path) -> PathBuf {
    data.join("game_icons.json")
}

pub fn picture(data: &Path, game: &str) -> PathBuf {
    data.join("game_icons").join(format!("{game}.png"))
}

pub fn known(data: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(list_file(data)).ok().and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok()).into_iter().flatten()
        .filter_map(|(game, exe)| Some((game, exe.as_str()?.to_string()))).collect()
}

fn remember(data: &Path, found: &[(String, String)]) -> std::io::Result<()> {
    let mut list = std::fs::read_to_string(list_file(data)).ok().and_then(|t| serde_json::from_str::<Map<String, Value>>(&t).ok()).unwrap_or_default();
    list.extend(found.iter().map(|(game, exe)| (game.clone(), Value::from(exe.as_str()))));
    crate::config::atomic_json(&list_file(data), &Value::Object(list))
}

/// The game being captured made a clip in this folder: its program supplies the icon, unless a working one is known.
pub fn remember_captured(data: &Path, game: &str, exe: &str) -> std::io::Result<()> {
    let working = known(data).get(game).is_some_and(|exe| Path::new(exe).is_file());
    if working || !exe.to_lowercase().ends_with(".exe") {
        return Ok(());
    }
    remember(data, &[(game.to_string(), exe.to_string())])
}

/// Makes the kept picture of each game that has none, looking through `folders` for games whose program is not known or
/// has moved. A game is looked for once per session (`searched`).
pub fn keep(data: &Path, games: &[String], folders: impl FnOnce() -> Vec<PathBuf>, searched: &mut BTreeSet<String>) {
    let known = known(data);
    let kept = |game: &str, exe: &str| picture(data, game).is_file() || keep_picture(exe, &picture(data, game));
    let missing: Vec<&String> = games.iter().filter(|game| !game.eq_ignore_ascii_case("desktop") && !searched.contains(*game))
        .filter(|game| !kept(game, known.get(*game).map_or("", |exe| exe))).collect();
    if missing.is_empty() {
        return;
    }
    let folders = folders();
    let found: Vec<(String, String)> = missing.iter().map(|game| (game.to_string(), find_exe(game, &folders))).collect();
    searched.extend(missing.into_iter().cloned());
    if let Err(error) = remember(data, &found) {
        eprintln!("Game icons not remembered: {error}");
    }
    for (game, exe) in &found {
        kept(game, exe);
    }
}

fn keep_picture(exe: &str, target: &Path) -> bool {
    let Some(icon) = (!exe.is_empty() && Path::new(exe).is_file()).then(|| program_icon(exe)).flatten() else { return false };
    target.parent().is_some_and(|folder| std::fs::create_dir_all(folder).is_ok()) && icon.save(target).is_ok()
}

fn program_icon(exe: &str) -> Option<image::RgbaImage> {
    use windows_sys::Win32::Graphics::Gdi::{DeleteObject, GetDC, GetDIBits, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, PrivateExtractIconsW, ICONINFO};
    let mut path: Vec<u16> = exe.encode_utf16().collect();
    path.resize(path.len().max(259) + 1, 0); // the call reads a MAX_PATH buffer
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];
    unsafe {
        let mut icon = std::ptr::null_mut();
        let mut id = 0;
        if !matches!(PrivateExtractIconsW(path.as_ptr(), 0, SIZE, SIZE, &mut icon, &mut id, 1, 0), 1) || icon.is_null() {
            return None;
        }
        let mut info: ICONINFO = std::mem::zeroed();
        let mut lines = 0;
        if GetIconInfo(icon, &mut info) != 0 {
            let mut format: BITMAPINFO = std::mem::zeroed();
            format.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: SIZE, biHeight: -SIZE,
                biPlanes: 1, biBitCount: 32, ..std::mem::zeroed() };
            let screen = GetDC(std::ptr::null_mut());
            lines = GetDIBits(screen, info.hbmColor, 0, SIZE as u32, pixels.as_mut_ptr() as *mut _, &mut format, DIB_RGB_COLORS);
            ReleaseDC(std::ptr::null_mut(), screen);
            DeleteObject(info.hbmColor);
            DeleteObject(info.hbmMask);
        }
        DestroyIcon(icon);
        if lines != SIZE {
            return None;
        }
    }
    let opaque = pixels.chunks(4).all(|p| p[3] == 0); // icons from before Windows XP carry no transparency here
    for pixel in pixels.chunks_mut(4) {
        pixel.swap(0, 2);
        if opaque {
            pixel[3] = 255;
        }
    }
    image::RgbaImage::from_raw(SIZE as u32, SIZE as u32, pixels)
}

fn compact(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

fn subfolders(folder: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| path.is_dir())
}

/// Folders games are installed in: Steam libraries, Epic installs and Riot games.
pub fn install_folders() -> Vec<PathBuf> {
    let variable = |name: &str, usual: &str| PathBuf::from(std::env::var_os(name).unwrap_or_else(|| usual.into()));
    let mut folders = Vec::new();
    let steam = variable("ProgramFiles(x86)", r"C:\Program Files (x86)").join(r"Steam\steamapps\libraryfolders.vdf");
    let libraries = String::from_utf8_lossy(&std::fs::read(steam).unwrap_or_default()).into_owned();
    for library in regex_lite::Regex::new(r#""path"\s+"([^"]+)""#).unwrap().captures_iter(&libraries) {
        folders.extend(subfolders(&Path::new(&library[1].replace(r"\\", r"\")).join(r"steamapps\common")));
    }
    let manifests = variable("ProgramData", r"C:\ProgramData").join(r"Epic\EpicGamesLauncher\Data\Manifests");
    for item in std::fs::read_dir(manifests).into_iter().flatten().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "item")) {
        let manifest: Value = std::fs::read_to_string(item.path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        folders.extend(manifest["InstallLocation"].as_str().map(PathBuf::from).filter(|p| p.is_dir()));
    }
    for drive in 'C'..='H' {
        folders.extend(subfolders(&PathBuf::from(format!(r"{drive}:\Riot Games"))));
    }
    folders
}

/// The .exe of the installed game named like the clips folder, or "" when none is found.
fn find_exe(game: &str, folders: &[PathBuf]) -> String {
    let wanted = compact(game);
    if wanted.len() < 3 {
        return String::new();
    }
    let start = &wanted[..wanted.len().min(8)];
    for folder in folders {
        let here = compact(&folder.file_name().unwrap_or_default().to_string_lossy());
        if here != wanted && (here.len() < 4 || !(wanted.contains(&here) || here.contains(&wanted))) {
            continue;
        }
        let (mut candidates, mut seen, mut pending) = (Vec::new(), 0, vec![(folder.clone(), 0)]);
        while let Some((current, depth)) = pending.pop() {
            for entry in std::fs::read_dir(&current).into_iter().flatten().flatten() {
                let (path, name) = (entry.path(), entry.file_name().to_string_lossy().to_lowercase());
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    if depth < 6 {
                        pending.push((path, depth + 1));
                    }
                    continue;
                }
                seen += 1;
                let Some(stem) = name.strip_suffix(".exe").map(compact) else { continue };
                if ["crash", "unins", "setup", "redist", "launcher", "helper"].iter().any(|word| name.contains(word)) {
                    continue;
                }
                let known = crate::catalog::KNOWN_GAMES.iter().any(|(exe, title)| *exe == name && *title == game);
                if known || stem == wanted || stem.starts_with(start) {
                    candidates.push((!known, stem != wanted, !name.contains("shipping"), depth, path));
                }
            }
            if seen > 20_000 {
                break;
            }
        }
        if let Some(best) = candidates.into_iter().min() {
            return best.4.display().to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("clipnest-icons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// A program with a real icon.
    fn program(path: &Path) -> String {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(r"C:\Windows\explorer.exe", path).unwrap();
        path.display().to_string()
    }

    #[test]
    fn a_game_keeps_its_icon_after_it_is_uninstalled() {
        let data = folder("kept");
        let exe = program(&data.join(r"games\RocketLeague.exe"));
        remember_captured(&data, "Rocket League", &exe).unwrap();
        keep(&data, &["Rocket League".into(), "Desktop".into()], Vec::new, &mut BTreeSet::new());
        std::fs::remove_file(&exe).unwrap();
        keep(&data, &["Rocket League".into()], || panic!("a kept icon needs no search"), &mut BTreeSet::new());
        let icon = image::open(picture(&data, "Rocket League")).unwrap().to_rgba8();
        assert_eq!(icon.dimensions(), (48, 48));
        assert!(icon.pixels().any(|p| p[3] == 0) && icon.pixels().any(|p| p[3] == 255 && p[0] != p[2]), "a coloured icon on nothing");
        assert!(!picture(&data, "Desktop").exists());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_game_that_moved_is_found_again_and_searched_once() {
        let data = folder("moved");
        let install = data.join("rocketleague");
        let exe = program(&install.join(r"Binaries\Win64\RocketLeague.exe"));
        remember(&data, &[("Rocket League".into(), r"E:\gone\RocketLeague.exe".into()), ("Unknown Game".into(), String::new())]).unwrap();
        let (games, mut searched) = (["Rocket League".to_string(), "Unknown Game".to_string()], BTreeSet::new());
        keep(&data, &games, || vec![install], &mut searched);
        assert_eq!(known(&data)["Rocket League"], exe);
        assert!(picture(&data, "Rocket League").is_file() && !picture(&data, "Unknown Game").exists());
        keep(&data, &games, || panic!("searched already"), &mut searched);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_saved_clip_replaces_only_a_path_that_stopped_working() {
        let data = folder("saved");
        let (old, new) = (program(&data.join("old.exe")), program(&data.join("new.exe")));
        remember_captured(&data, "Game", &old).unwrap();
        remember_captured(&data, "Game", &new).unwrap();
        assert_eq!(known(&data)["Game"], old);
        std::fs::remove_file(&old).unwrap();
        remember_captured(&data, "Game", "not a program").unwrap();
        remember_captured(&data, "Game", &new).unwrap();
        assert_eq!(known(&data)["Game"], new);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn the_game_program_is_found_from_the_folder_name() {
        let root = folder("find");
        let binaries = root.join(r"Crab Champions\CrabChampions\Binaries\Win64");
        std::fs::create_dir_all(&binaries).unwrap();
        for name in ["CrabChampions-Win64-Shipping.exe", "CrashReportClient.exe", "UnrealCEFSubProcess.exe"] {
            std::fs::write(binaries.join(name), "MZ").unwrap();
        }
        let exact = root.join(r"Crab Champions\CrabChampions.exe");
        std::fs::write(&exact, "MZ").unwrap();
        let folders = [root.join("Crab Champions"), root.join("Other Game")];
        assert_eq!(find_exe("Crab Champions", &folders), exact.display().to_string());
        std::fs::remove_file(&exact).unwrap();
        assert!(find_exe("Crab Champions", &folders).ends_with("CrabChampions-Win64-Shipping.exe"));
        assert_eq!(find_exe("Rocket League", &folders), "");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
