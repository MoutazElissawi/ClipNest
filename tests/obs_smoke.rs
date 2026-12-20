//! Run only after the user says they are done playing and recording.
//! Copy a disposable OBS 32.2.2 runtime into target/obs-smoke/ClipNest/engine
//! (bin/64bit, data and obs-plugins). Keep it separate from the installed copy.
//! Set CLIPNEST_ALLOW_REAL_OBS_SMOKE=1, then use the repository's Idle build
//! command with arguments: test -j 2 --test obs_smoke -- --ignored --nocapture.
//! Each run keeps its logs and smoke clip under target/obs-smoke/run-*.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use clipnest::client::{NativeClient, HOST_NAME};
use serde_json::{json, Value};

struct RemoveFile(PathBuf);

impl Drop for RemoveFile {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0) {
            eprintln!("Could not remove {}: {error}", self.0.display());
        }
    }
}

fn save_replay(client: &mut NativeClient, saved: Receiver<PathBuf>) -> Result<PathBuf, String> {
    let call = |client: &mut NativeClient, method, args| {
        client.call(method, args).map_err(|error| format!("{method}: {error}"))
    };
    // An empty Games only scene renders black and requires no capture inputs.
    call(client, "CreateScene", json!({"sceneName": "Capture"}))?;
    call(client, "StartReplayBuffer", json!({}))?;
    if call(client, "GetReplayBufferStatus", json!({}))?["outputActive"] != true {
        return Err("Replay did not become active.".into());
    }

    // Let the replay collect a few seconds of frames before issuing the save.
    thread::sleep(Duration::from_secs(4));
    call(client, "SaveReplayBuffer", json!({"token": "obs-smoke"}))?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        client.pump().map_err(|error| error.to_string())?;
        if let Ok(path) = saved.try_recv() {
            call(client, "StopReplayBuffer", json!({}))?;
            if call(client, "GetReplayBufferStatus", json!({}))?["outputActive"] != false {
                return Err("Replay did not stop.".into());
            }
            return Ok(path);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err("The recorder did not send ReplayBufferSaved.".into())
}

#[test]
#[ignore = "starts real OBS; run only when the user has stopped playing and recording"]
fn initialize_save_replay_and_shutdown() {
    assert_eq!(std::env::var("CLIPNEST_ALLOW_REAL_OBS_SMOKE").as_deref(), Ok("1"),
               "Set CLIPNEST_ALLOW_REAL_OBS_SMOKE only after the user gives permission.");

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = workspace.join("target/obs-smoke");
    let engine_bin = root.join("ClipNest/engine/bin/64bit");
    let canonical_workspace = workspace.canonicalize().unwrap();
    let canonical_bin = engine_bin.canonicalize().expect("Stage a disposable OBS runtime under target/obs-smoke");
    assert_eq!(canonical_bin, canonical_workspace.join("target/obs-smoke/ClipNest/engine/bin/64bit"),
               "The OBS runtime must be inside the test's workspace.");
    assert!(engine_bin.join("obs.dll").is_file(), "The test runtime is missing obs.dll");

    let lock = workspace.parent().unwrap().join("obs-test.lock");
    let mut lock_handle = OpenOptions::new().write(true).create_new(true).open(&lock)
        .expect("Could not acquire obs-test.lock; wait if another agent is testing.");
    let _lock = RemoveFile(lock);
    writeln!(lock_handle, "Codex").unwrap();
    drop(lock_handle);

    let stamp = UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let run = root.join(format!("run-{}-{stamp}", std::process::id()));
    fs::create_dir(&run).unwrap();
    let output = run.join("clips");
    eprintln!("OBS smoke-check logs and clips: {}", run.display());

    let host = engine_bin.join(HOST_NAME);
    let mut target = OpenOptions::new().write(true).create_new(true).open(&host)
        .expect("The disposable runtime already contains a Rust recorder.");
    let _staged_host = RemoveFile(host.clone());
    std::io::copy(&mut fs::File::open(env!("CARGO_BIN_EXE_clipnest-host")).unwrap(), &mut target).unwrap();
    drop(target);

    // This integration test has its own process. The host inherits its throwaway
    // data and runtime directories without any changes to user settings.
    std::env::set_var("CLIPNEST_DATA", run.join("data"));
    std::env::set_var("LOCALAPPDATA", &root);
    std::env::set_var("APPDATA", run.join("roaming"));

    let settings = json!({
        "replay_seconds": 5, "encoder": "CPU H.264 (fallback)", "width": 640,
        "height": 360, "fps": 30, "bitrate": 2000, "output": output,
        "capture_target": "games", "replay_mode": "classic"
    });
    let (save_event, saved) = channel();
    let mut client = NativeClient::start(&settings, &host, &run, Box::new(move |event, data: &Value| {
        if event == "ReplayBufferSaved" {
            if let Some(path) = data["savedReplayPath"].as_str() {
                let _ = save_event.send(PathBuf::from(path));
            }
        }
    }), Arc::new(|| {})).expect("Initialize failed; see the smoke-check native-engine.log");

    let replay = save_replay(&mut client, saved);
    let shutdown = client.close();
    let clip = replay.expect("Replay smoke check failed; see the smoke-check native-engine.log");
    shutdown.expect("Shutdown failed; see the smoke-check native-engine.log");
    assert!(!client.running() && !client.forced(), "Recorder did not shut down cleanly.");

    let clip = clip.canonicalize().expect("The replay event did not name an existing file.");
    let staging = output.join("_Unsorted").canonicalize().unwrap();
    assert!(clip.starts_with(staging), "Replay escaped the throwaway clip directory.");
    assert!(clip.metadata().unwrap().len() > 0, "The saved replay is empty.");
}
