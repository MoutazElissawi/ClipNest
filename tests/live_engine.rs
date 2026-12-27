//! The whole recording engine against real OBS, with the user's own capture settings (encoder, display, audio
//! layout, replay mode) but throwaway clips, data and runtime folders. Run only when the user has stopped playing
//! and has closed the installed ClipNest; it records their screen and microphone for about 15 seconds.
//! Stage the runtime as tests/obs_smoke.rs describes, set CLIPNEST_ALLOW_REAL_OBS_SMOKE=1, then:
//! cargo test -j 2 --test live_engine -- --ignored --nocapture

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant, UNIX_EPOCH};

use clipnest::client::HOST_NAME;
use clipnest::engine::{Command, Engine, Event, Paths};

struct RemoveFile(PathBuf);

impl Drop for RemoveFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Waits for an event the check wants, printing every event on the way so a failure explains itself.
fn wait_for<T>(events: &Receiver<Event>, seconds: u64, what: &str, mut want: impl FnMut(&Event) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match events.recv_timeout(left) {
            Ok(event) => {
                match &event {
                    Event::Meters(_) | Event::State(_) => {}
                    other => println!("  event: {other:?}"),
                }
                if let Some(found) = want(&event) {
                    return found;
                }
            }
            Err(_) => break,
        }
    }
    panic!("Timed out waiting for {what}");
}

#[test]
#[ignore = "records the user's screen with real OBS; run only with the user's permission"]
fn replay_save_record_and_shutdown_with_the_users_settings() {
    assert_eq!(std::env::var("CLIPNEST_ALLOW_REAL_OBS_SMOKE").as_deref(), Ok("1"),
               "Set CLIPNEST_ALLOW_REAL_OBS_SMOKE only after the user gives permission.");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = workspace.join("target/obs-smoke");
    let engine = root.join("ClipNest/engine");
    assert!(engine.join("bin/64bit/obs.dll").is_file(), "Stage a disposable OBS runtime under target/obs-smoke first");

    let lock = workspace.parent().unwrap().join("obs-test.lock");
    let mut lock_handle = OpenOptions::new().write(true).create_new(true).open(&lock)
        .expect("Could not acquire obs-test.lock; wait if another agent is testing.");
    let _lock = RemoveFile(lock);
    writeln!(lock_handle, "Claude live engine check").unwrap();
    drop(lock_handle);

    // The user's settings, read before the environment points everything at throwaway folders.
    let users = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap().join("ClipNest/settings.json");
    let mut settings: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&fs::read_to_string(&users).expect("the user's settings.json")).unwrap();
    let ffmpeg_folder = clipnest::media::chosen_folder(&clipnest::config::data_dir());

    let stamp = UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let run = root.join(format!("engine-{}-{stamp}", std::process::id()));
    let (data, clips) = (run.join("data"), run.join("clips"));
    fs::create_dir_all(&data).unwrap();
    println!("Live engine check folder: {}", run.display());
    std::env::set_var("CLIPNEST_DATA", &data);
    std::env::set_var("LOCALAPPDATA", &root);
    std::env::set_var("APPDATA", run.join("roaming"));
    settings.insert("output".into(), clips.display().to_string().into());
    settings.insert("replay_seconds".into(), 15.into());
    fs::write(data.join("settings.json"), serde_json::Value::Object(settings).to_string()).unwrap();
    let settings = clipnest::config::load_settings(&data);
    println!("Settings: encoder {}, {}x{} at {} fps, capture {}, replay {}, audio {}", settings["encoder"], settings["width"],
             settings["height"], settings["fps"], settings["capture_target"], settings["replay_mode"], settings["audio_layout"]);

    let host = engine.join("bin/64bit").join(HOST_NAME);
    fs::copy(env!("CARGO_BIN_EXE_clipnest-host"), &host).unwrap();
    let _staged_host = RemoveFile(host.clone());

    let (sender, events) = channel();
    let (engine, commands) = Engine::new(settings, Paths { data: data.clone(), engine, host: Some(host) }, sender);
    let worker = std::thread::spawn(move || engine.run());

    println!("Connecting...");
    commands.send(Command::Connect).unwrap();
    wait_for(&events, 90, "the recorder to connect", |e| match e {
        Event::State(s) if s["connected"] == true => Some(()),
        Event::Error(text) => panic!("Connect failed: {text}"),
        _ => None,
    });
    println!("Starting replay...");
    commands.send(Command::ToggleReplay).unwrap();
    wait_for(&events, 60, "replay to start", |e| match e {
        Event::State(s) if s["replay"] == true => Some(()),
        Event::Error(text) => panic!("Replay failed: {text}"),
        _ => None,
    });
    std::thread::sleep(Duration::from_secs(8));
    println!("Saving the replay...");
    commands.send(Command::SaveReplay).unwrap();
    wait_for(&events, 10, "the saving notification", |e| match e {
        Event::Notification { tone, .. } if tone == "progress" => Some(()),
        Event::Error(text) => panic!("Save failed: {text}"),
        _ => None,
    });
    let replay = wait_for(&events, 90, "the replay to be saved", |e| match e {
        Event::Saved(path) => Some(PathBuf::from(path)),
        Event::Error(text) => panic!("Save failed: {text}"),
        _ => None,
    });
    println!("Recording for 5 seconds...");
    commands.send(Command::ToggleRecord).unwrap();
    wait_for(&events, 60, "recording to start", |e| match e {
        Event::State(s) if s["recording"] == true => Some(()),
        Event::Error(text) => panic!("Recording failed: {text}"),
        _ => None,
    });
    std::thread::sleep(Duration::from_secs(5));
    commands.send(Command::ToggleRecord).unwrap();
    let recording = wait_for(&events, 90, "the recording to be saved", |e| match e {
        Event::Saved(path) => Some(PathBuf::from(path)),
        Event::Error(text) => panic!("Stopping the recording failed: {text}"),
        _ => None,
    });
    println!("Shutting down...");
    commands.send(Command::Shutdown).unwrap();
    let clean = wait_for(&events, 90, "shutdown", |e| match e {
        Event::ShutdownDone(clean) => Some(*clean),
        _ => None,
    });
    worker.join().unwrap();
    assert!(clean, "The recorder did not shut down cleanly.");

    let (_, ffprobe) = clipnest::media::tools_path(&ffmpeg_folder).expect("FFmpeg to check the clips");
    for (what, path) in [("replay", &replay), ("recording", &recording)] {
        assert!(path.starts_with(&clips), "The {what} left the throwaway folder: {}", path.display());
        let info = clipnest::media::probe(path, &ffprobe, None).expect("a readable clip");
        println!("{what}: {} | {:.1} s | video {} {}x{} | {} audio tracks: {:?}", path.display(), info.duration,
                 info.video["codec_name"], info.video["width"], info.video["height"], info.audio.len(),
                 info.audio.iter().map(|a| a["tags"]["title"].as_str().unwrap_or("?").to_string()).collect::<Vec<_>>());
        assert!(info.duration > 3.0, "The {what} is too short: {:.1} s", info.duration);
        if what == "recording" {
            // ffprobe's format duration. Sharing the replay's encoder made it wait for a keyframe: 5 s became 3.3 s.
            assert!((info.duration - 5.0).abs() <= 0.3, "The 5 s recording lasts {:.2} s", info.duration);
        }
    }
}
