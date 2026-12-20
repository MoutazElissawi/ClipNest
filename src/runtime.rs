//! The private OBS runtime the recorder loads, ported from bootstrap.py: the official OBS zip, checked against its
//! published SHA-256 and unpacked into the engine folder. Windows' own curl.exe and tar.exe do the download and the
//! unpacking, so no HTTP or zip crate is needed. Existing OBS installations are never touched.
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub const OBS_VERSION: &str = "32.2.2";
const OBS_URL: &str = "https://github.com/obsproject/obs-studio/releases/download/32.2.2/OBS-Studio-32.2.2-Windows-x64.zip";
const OBS_SHA256: &str = "4d6e40e3ab155f56b30de517380566a206d74b63cdf5ad49aa596924768f97e1";

const REQUIRED: [&str; 9] = ["bin/64bit/obs.dll", "bin/64bit/libobs-d3d11.dll", "bin/64bit/obs-ffmpeg-mux.exe",
    "bin/64bit/obs-nvenc-test.exe", "obs-plugins/64bit/win-capture.dll", "obs-plugins/64bit/win-wasapi.dll",
    "obs-plugins/64bit/obs-ffmpeg.dll", "obs-plugins/64bit/obs-nvenc.dll", "obs-plugins/64bit/obs-x264.dll"];

fn version_file(engine: &Path) -> PathBuf {
    engine.join("clipnest-engine-version.txt")
}

/// True when the engine folder holds this version's runtime with every file the recorder needs.
pub fn is_ready(engine: &Path) -> bool {
    std::fs::read_to_string(version_file(engine)).is_ok_and(|v| v.trim() == OBS_VERSION)
        && REQUIRED.iter().all(|name| engine.join(name).is_file())
}

/// Windows' own tools, by full path so a stray curl.exe or tar.exe on PATH is never run.
fn system_tool(name: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    format!(r"{root}\System32\{name}")
}

/// Downloads, checks and installs the runtime. `progress` gets one-line status updates; `cancel` stops the download.
pub fn setup(data: &Path, engine: &Path, progress: &(dyn Fn(String) + Sync), cancel: &AtomicBool) -> Result<(), String> {
    if is_ready(engine) {
        return Ok(());
    }
    std::fs::create_dir_all(data).map_err(|e| format!("Could not create {}: {e}", data.display()))?;
    let archive = data.join("obs-download.zip");
    progress(format!("Downloading the official OBS {OBS_VERSION} runtime for ClipNest. This first-time download can take several minutes."));
    let args = [system_tool("curl.exe"), "--fail".into(), "--location".into(), "--silent".into(), "--show-error".into(),
                "--connect-timeout".into(), "60".into(), "--user-agent".into(), "ClipNest-Setup/0.1".into(),
                "--output".into(), archive.display().to_string(), OBS_URL.into()];
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut last = 0;
            while !finished.load(std::sync::atomic::Ordering::SeqCst) {
                let mb = std::fs::metadata(&archive).map(|m| m.len() / (1024 * 1024)).unwrap_or(0);
                if mb != last {
                    progress(format!("Downloading the recorder runtime: {mb} MB"));
                    last = mb;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
        let result = crate::process::run(&args, Duration::from_secs(30 * 60), Some(cancel));
        finished.store(true, std::sync::atomic::Ordering::SeqCst);
        result
    });
    match result {
        Ok(output) if output.code == 0 => {}
        Ok(output) => {
            let _ = std::fs::remove_file(&archive);
            return Err(format!("The recorder download failed: {}", crate::process::tail(output.stderr.trim(), 300)));
        }
        Err(crate::process::RunError::Cancelled) => {
            let _ = std::fs::remove_file(&archive);
            return Err("Setup was cancelled.".into());
        }
        Err(error) => {
            let _ = std::fs::remove_file(&archive);
            return Err(format!("The recorder download failed: {error:?}"));
        }
    }
    progress("Verifying the download...".into());
    verify(&archive, OBS_SHA256)?;
    progress("Unpacking the recorder runtime...".into());
    install(&archive, data, engine)?;
    let _ = std::fs::remove_file(&archive);
    progress("Recorder runtime ready. ClipNest does not launch OBS Studio.".into());
    Ok(())
}

/// Checks the download against its published SHA-256; a mismatch deletes it.
fn verify(archive: &Path, expected: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(archive).map_err(|e| format!("Could not read the download: {e}"))?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).map_err(|e| format!("Could not read the download: {e}"))?;
    let actual: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        drop(file);
        let _ = std::fs::remove_file(archive);
        return Err("The recorder download did not match its published SHA-256. Please run setup again.".into());
    }
    Ok(())
}

/// Unpacks into a staging folder, checks the layout, then activates it. Nothing in the engine folder changes until
/// the archive is known good. tar.exe (bsdtar) refuses entries with `..` or absolute paths, so the archive cannot
/// write outside the staging folder.
fn install(archive: &Path, data: &Path, engine: &Path) -> Result<(), String> {
    let staging = data.join("engine-installing");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| format!("Could not create {}: {e}", staging.display()))?;
    let args = [system_tool("tar.exe"), "-xf".into(), archive.display().to_string(), "-C".into(), staging.display().to_string()];
    match crate::process::run(&args, Duration::from_secs(10 * 60), None) {
        Ok(output) if output.code == 0 => {}
        Ok(output) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("The recorder archive could not be unpacked: {}", crate::process::tail(output.stderr.trim(), 300)));
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(format!("The recorder archive could not be unpacked: {error:?}"));
        }
    }
    if !staging.join("bin/64bit/obs.dll").is_file() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err("Unexpected recorder archive layout. Installation was not activated.".into());
    }
    if engine.exists() {
        // Keep anything an earlier setup left there; never remove user files.
        copy_tree(&staging, engine).map_err(|e| format!("Could not install the recorder runtime: {e}"))?;
        let _ = std::fs::remove_dir_all(&staging);
    } else {
        if let Some(parent) = engine.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // The engine may sit in the app's own folder (installed preview), on another drive than the data folder.
        if std::fs::rename(&staging, engine).is_err() {
            copy_tree(&staging, engine).map_err(|e| format!("Could not install the recorder runtime: {e}"))?;
            let _ = std::fs::remove_dir_all(&staging);
        }
    }
    std::fs::write(engine.join("portable_mode.txt"), b"").map_err(|e| e.to_string())?;
    std::fs::write(version_file(engine), OBS_VERSION).map_err(|e| e.to_string())?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipnest-runtime-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files(root: &Path, names: &[&str]) {
        for name in names {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
    }

    /// A zip of `source`, made with the same tar.exe that unpacks it.
    fn zip(source: &Path, archive: &Path) {
        let args = [system_tool("tar.exe"), "-a".into(), "-cf".into(), archive.display().to_string(), "-C".into(),
                    source.display().to_string(), ".".into()];
        let output = crate::process::run(&args, Duration::from_secs(60), None).unwrap();
        assert_eq!(output.code, 0, "{}", output.stderr);
    }

    #[test]
    fn ready_needs_this_version_and_every_required_file() {
        let engine = temp("ready").join("engine");
        files(&engine, &REQUIRED);
        assert!(!is_ready(&engine), "no version file yet");
        std::fs::write(version_file(&engine), "31.0.0").unwrap();
        assert!(!is_ready(&engine), "older version");
        std::fs::write(version_file(&engine), format!("{OBS_VERSION}\n")).unwrap();
        assert!(is_ready(&engine));
        std::fs::remove_file(engine.join(REQUIRED[4])).unwrap();
        assert!(!is_ready(&engine), "missing plugin");
    }

    #[test]
    fn install_activates_a_good_archive_and_keeps_existing_files() {
        let root = temp("install");
        let source = root.join("source");
        files(&source, &REQUIRED);
        let archive = root.join("obs.zip");
        zip(&source, &archive);
        let engine = root.join("engine");
        files(&engine, &["config/keep.txt"]);
        install(&archive, &root, &engine).unwrap();
        assert!(is_ready(&engine));
        assert!(engine.join("portable_mode.txt").is_file());
        assert!(engine.join("config/keep.txt").is_file(), "an earlier setup's files stay");
        assert!(!root.join("engine-installing").exists());
    }

    #[test]
    fn install_refuses_an_archive_without_the_recorder_and_leaves_the_engine_alone() {
        let root = temp("layout");
        let source = root.join("source");
        files(&source, &["readme.txt"]);
        let archive = root.join("obs.zip");
        zip(&source, &archive);
        let engine = root.join("engine");
        let error = install(&archive, &root, &engine).unwrap_err();
        assert!(error.contains("Unexpected recorder archive layout"), "{error}");
        assert!(!engine.exists());
        assert!(!root.join("engine-installing").exists());
    }

    /// The real download (about 160 MB) into a throwaway folder. Run when the user is not playing:
    /// cargo test --lib runtime::tests::real_download -- --ignored
    #[test]
    #[ignore]
    fn real_download_installs_a_ready_runtime() {
        let root = temp("real");
        let engine = root.join("engine");
        setup(&root, &engine, &|line| println!("{line}"), &AtomicBool::new(false)).unwrap();
        assert!(is_ready(&engine));
        assert!(!root.join("obs-download.zip").exists());
    }

    #[test]
    fn a_download_with_the_wrong_checksum_is_deleted() {
        let root = temp("checksum");
        let archive = root.join("obs.zip");
        std::fs::write(&archive, b"not the official zip").unwrap();
        let error = verify(&archive, OBS_SHA256).unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(!archive.exists());
        std::fs::write(&archive, b"abc").unwrap();
        verify(&archive, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").unwrap();
    }
}
