//! Local clip annotations, the clip scan and storage accounting (port of clips/library.py, exports.py
//! and scan_clips). Never edits media.
use std::collections::HashMap;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};

use crate::config::atomic_json;

pub const MEDIA: [&str; 6] = ["mkv", "mp4", "mov", "avi", "webm", "m4v"];
/// Staging and replay cache, never finished clips.
const SKIPPED_FOLDERS: [&str; 2] = ["_Unsorted", "_ReplayCache"];
const REPARSE_POINT: u32 = 0x400;

pub struct MediaFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
}

/// Each non-empty media file under root; skips hidden, staging and linked folders and files. Windows
/// lists sizes and times with the folder, so no file is opened. `skip` holds lower-case paths to leave out.
pub fn media_files(root: &Path, cancel: &AtomicBool, extensions: &[&str], skip: &[String], errors: &mut Vec<String>) -> Vec<MediaFile> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    errors.push(format!("{}: {e}", folder.display()));
                }
                continue;
            }
        };
        for entry in entries {
            if cancel.load(Ordering::SeqCst) {
                return found;
            }
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.file_type().is_symlink() || meta.file_attributes() & REPARSE_POINT != 0 {
                continue; // links and junctions
            }
            let path = entry.path();
            if skip.contains(&path.display().to_string().to_lowercase()) {
                continue;
            }
            if meta.is_dir() {
                if !SKIPPED_FOLDERS.contains(&name.as_str()) {
                    folders.push(path);
                }
            } else if meta.len() > 0 && path.extension().is_some_and(|e| extensions.contains(&e.to_string_lossy().to_lowercase().as_str())) {
                found.push(MediaFile { path, size: meta.len(), modified: meta.modified().unwrap_or(UNIX_EPOCH) });
            }
        }
    }
    found
}

/// The file's identity as Python's os.stat gives it on Windows: volume serial, 64-bit file index,
/// size and modification time in ns. It survives same-volume rename and move; size and time guard
/// against reused file ids. Cross-volume copies are intentionally new clips.
pub fn clip_key(path: &Path) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let index = (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64;
    let size = (info.nFileSizeHigh as u64) << 32 | info.nFileSizeLow as u64;
    let ticks = (info.ftLastWriteTime.dwHighDateTime as u64) << 32 | info.ftLastWriteTime.dwLowDateTime as u64;
    let mtime_ns = (ticks as i128 - 116_444_736_000_000_000) * 100;
    Ok(format!("{}:{index}:{size}:{mtime_ns}", info.dwVolumeSerialNumber))
}

/// Tags and favourites, in DATA/clips.sqlite3 (the same table the Python app uses).
pub struct Annotations {
    database: PathBuf,
}

impl Annotations {
    pub fn new(database: PathBuf) -> Annotations {
        Annotations { database }
    }

    fn connect(&self) -> rusqlite::Result<Connection> {
        if let Some(parent) = self.database.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Connection::open(&self.database)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute("CREATE TABLE IF NOT EXISTS clips (identity TEXT PRIMARY KEY, tags TEXT NOT NULL, favorite INTEGER NOT NULL)", [])?;
        Ok(db)
    }

    /// identity -> (tags, favourite), read once so a library scan can filter every file.
    pub fn load_all(&self) -> Result<HashMap<String, (Vec<String>, bool)>, String> {
        let db = self.connect().map_err(|e| e.to_string())?;
        let mut statement = db.prepare("SELECT identity, tags, favorite FROM clips").map_err(|e| e.to_string())?;
        let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?)))
            .map_err(|e| e.to_string())?;
        Ok(rows.filter_map(Result::ok)
            .map(|(identity, tags, favorite)| (identity, (serde_json::from_str(&tags).unwrap_or_default(), favorite != 0)))
            .collect())
    }

    pub fn get(&self, path: &Path) -> (Vec<String>, bool) {
        let found = (|| -> Option<(Vec<String>, bool)> {
            let key = clip_key(path).ok()?;
            let db = self.connect().ok()?;
            let row: Option<(String, i64)> = db.query_row("SELECT tags, favorite FROM clips WHERE identity=?1", params![key], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional().ok()?;
            row.map(|(tags, favorite)| (serde_json::from_str(&tags).unwrap_or_default(), favorite != 0))
        })();
        found.unwrap_or_default()
    }

    /// Sets tags (trimmed, unique, at most 30 of 80 characters) and/or the favourite flag; None keeps the old value.
    pub fn set(&self, path: &Path, tags: Option<&[String]>, favorite: Option<bool>) -> Result<(), String> {
        let key = clip_key(path).map_err(|e| e.to_string())?;
        let db = self.connect().map_err(|e| e.to_string())?;
        let old: (String, i64) = db.query_row("SELECT tags, favorite FROM clips WHERE identity=?1", params![key], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional().map_err(|e| e.to_string())?.unwrap_or(("[]".into(), 0));
        let tags = match tags {
            Some(tags) => {
                let mut unique: Vec<String> = Vec::new();
                for tag in tags.iter().map(|t| t.trim().chars().take(80).collect::<String>()).filter(|t| !t.is_empty()) {
                    if !unique.contains(&tag) {
                        unique.push(tag);
                    }
                }
                unique.truncate(30);
                json!(unique).to_string()
            }
            None => old.0,
        };
        db.execute("INSERT OR REPLACE INTO clips VALUES (?1, ?2, ?3)", params![key, tags, favorite.map_or(old.1, i64::from)])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub path: PathBuf,
    pub name: String,
    pub folder: String,
    pub modified: SystemTime,
    pub size: u64,
    pub tags: Vec<String>,
    pub favorite: bool,
}

/// Every clip under root, newest first is the caller's choice; stops at `limit` and says so.
pub fn scan_clips(root: &Path, cancel: &AtomicBool, limit: usize) -> (Vec<Clip>, bool, Vec<String>) {
    let mut errors = Vec::new();
    let files = media_files(root, cancel, &MEDIA, &[], &mut errors);
    if cancel.load(Ordering::SeqCst) {
        return (Vec::new(), false, errors);
    }
    let truncated = files.len() > limit;
    let clips = files.into_iter().take(limit).map(|f| {
        let folder = f.path.parent().and_then(|p| p.strip_prefix(root).ok()).map(|p| p.display().to_string()).unwrap_or_default();
        let folder = if folder.is_empty() { ".".into() } else { folder };
        Clip { name: f.path.file_name().unwrap_or_default().to_string_lossy().into_owned(), folder, modified: f.modified, size: f.size,
               path: f.path, tags: Vec::new(), favorite: false }
    }).collect();
    (clips, truncated, errors)
}

/// Every word of the query appears in the name, folder, date or tags; favourites only if asked.
pub fn matches(clip: &Clip, query: &str, favorites: bool) -> bool {
    let date = chrono::DateTime::<chrono::Local>::from(clip.modified).format("%Y-%m-%d").to_string();
    let words = format!("{} {} {date} {}", clip.name, clip.folder, clip.tags.join(" ")).to_lowercase();
    (!favorites || clip.favorite) && query.to_lowercase().split_whitespace().all(|word| words.contains(word))
}

/// Fills tags and favourites from `annotations` (from `load_all`) and keeps the matching clips.
pub fn filter_library(clips: Vec<Clip>, query: &str, favorites: bool, annotations: &HashMap<String, (Vec<String>, bool)>) -> Vec<Clip> {
    if query.trim().is_empty() && !favorites {
        return clips;
    }
    clips.into_iter().filter_map(|mut clip| {
        let (tags, favorite) = clip_key(&clip.path).ok().and_then(|key| annotations.get(&key).cloned()).unwrap_or_default();
        clip.tags = tags;
        clip.favorite = favorite;
        matches(&clip, query, favorites).then_some(clip)
    }).collect()
}

#[derive(Debug, PartialEq)]
pub struct Storage {
    pub bytes: u64,
    pub count: usize,
    pub free: Option<u64>,
    pub capacity: Option<u64>,
    pub errors: Vec<String>,
    pub cache: u64,
}

impl Storage {
    /// The advisory limit counts completed clips, separately from the available disk space.
    pub fn warning(&self, limit_gb: f64) -> String {
        const GB: u64 = 1_000_000_000;
        [
            self.free.is_some_and(|free| free < 10 * GB).then_some("Low disk space: less than 10 GB free."),
            (limit_gb > 0.0 && self.bytes as f64 >= limit_gb * GB as f64)
                .then_some("Library limit reached. Move or delete clips to free space; recording remains enabled."),
            (!self.errors.is_empty()).then_some("Some folders could not be read; usage may be incomplete."),
        ].into_iter().flatten().collect::<Vec<_>>().join(" ")
    }
}

pub fn storage_usage(root: &Path, cancel: &AtomicBool) -> Option<Storage> {
    let mut errors = Vec::new();
    let files = media_files(root, cancel, &MEDIA, &[], &mut errors);
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let mut volume = root.to_path_buf();
    while !volume.exists() {
        match volume.parent() {
            Some(parent) => volume = parent.to_path_buf(),
            None => break,
        }
    }
    let wide: Vec<u16> = volume.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
    let (mut free, mut total) = (0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) } != 0;
    if !ok {
        errors.push(std::io::Error::last_os_error().to_string());
    }
    Some(Storage { bytes: files.iter().map(|f| f.size).sum(), count: files.len(), free: ok.then_some(free), capacity: ok.then_some(total),
                   errors, cache: crate::replay::cache_usage(root) })
}

/// Successful exports, newest first (DATA/exports.json).
pub fn export_paths(data: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(data.join("exports.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().filter_map(|p| p.as_str().map(PathBuf::from)).collect()
}

pub fn register_export(data: &Path, path: &Path) -> std::io::Result<()> {
    let path = std::path::absolute(path)?;
    let mut paths = vec![path.display().to_string()];
    paths.extend(export_paths(data).into_iter().filter(|p| *p != path).map(|p| p.display().to_string()));
    atomic_json(&data.join("exports.json"), &json!(paths))
}

/// The chosen export folder (DATA/editor.json), else <clips>/Exports.
pub fn export_folder(data: &Path, clips_root: &Path) -> PathBuf {
    std::fs::read_to_string(data.join("editor.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["export_folder"].as_str().filter(|f| !f.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| clips_root.join("Exports"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipnest-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_skips_staging_hidden_empty_and_non_media() {
        let root = temp("scan");
        for (path, bytes) in [("Valorant/a.mp4", 3), ("Valorant/b.txt", 3), ("Valorant/empty.mkv", 0), ("_Unsorted/c.mkv", 3),
                              ("_Unsorted/_ReplayCache/s/d.mkv", 3), (".hidden/e.mkv", 3), ("Fortnite/f.MKV", 3)] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, vec![0u8; bytes]).unwrap();
        }
        let (clips, truncated, _) = scan_clips(&root, &AtomicBool::new(false), 100);
        let mut names: Vec<String> = clips.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!((names, truncated), (vec!["a.mp4".to_string(), "f.MKV".to_string()], false));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn tags_and_favourites_follow_the_file_and_filter_the_library() {
        let root = temp("annotate");
        let clip = root.join("Valorant_19-12-2026_19-02-11_1.mp4");
        std::fs::write(&clip, b"clip").unwrap();
        let annotations = Annotations::new(root.join("clips.sqlite3"));
        annotations.set(&clip, Some(&[" ace ".into(), "ace".into(), "clutch".into()]), Some(true)).unwrap();
        annotations.set(&clip, None, Some(false)).unwrap(); // keeps the tags
        assert_eq!(annotations.get(&clip), (vec!["ace".to_string(), "clutch".to_string()], false));
        // A same-volume move keeps them.
        let moved = root.join("moved.mp4");
        std::fs::rename(&clip, &moved).unwrap();
        assert_eq!(annotations.get(&moved).0, vec!["ace", "clutch"]);
        let (clips, _, _) = scan_clips(&root, &AtomicBool::new(false), 100);
        let all = annotations.load_all().unwrap();
        assert_eq!(filter_library(clips.clone(), "clutch", false, &all).len(), 1);
        assert_eq!(filter_library(clips, "", true, &all).len(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn exports_are_remembered_newest_first_without_duplicates() {
        let data = temp("exports");
        register_export(&data, Path::new("C:\\x\\a.mp4")).unwrap();
        register_export(&data, Path::new("C:\\x\\b.mp4")).unwrap();
        register_export(&data, Path::new("C:\\x\\a.mp4")).unwrap();
        assert_eq!(export_paths(&data), vec![PathBuf::from("C:\\x\\a.mp4"), PathBuf::from("C:\\x\\b.mp4")]);
        assert_eq!(export_folder(&data, Path::new("D:\\Clips")), PathBuf::from("D:\\Clips\\Exports"));
        std::fs::remove_dir_all(&data).unwrap();
    }
}
