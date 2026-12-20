use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime};

use clipnest::client::{copy_if_changed, ClientError, NativeClient};
use serde_json::json;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clipnest-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn refused_settings_come_back_as_a_native_error_and_the_host_exits() {
    let logs = temp("client-logs");
    let settings = json!({"replay_seconds": 90, "encoder": "Imaginary GPU", "width": 1920, "height": 1080,
                          "fps": 90, "bitrate": 15000, "output": "D:\\Clips"});
    let host = Path::new(env!("CARGO_BIN_EXE_clipnest-host"));
    let result = NativeClient::start(&settings, host, &logs, Box::new(|_, _| {}), Arc::new(|| {}));
    assert_eq!(result.err(), Some(ClientError::Native("Choose a supported encoder.".into())));
    // The host writes nothing but protocol lines to stdout; its log file exists for stderr.
    assert!(logs.join("native-engine.log").is_file());
    std::fs::remove_dir_all(&logs).unwrap();
}

#[test]
fn copy_if_changed_keeps_the_source_time_and_skips_unchanged_files() {
    let dir = temp("copy");
    let (source, target) = (dir.join("a.exe"), dir.join("b.exe"));
    std::fs::write(&source, b"host v1").unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::options().write(true).open(&source).unwrap().set_modified(old).unwrap();
    copy_if_changed(&source, &target).unwrap();
    assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), old);
    // A locked (read-only here) unchanged target is never rewritten.
    let mut permissions = std::fs::metadata(&target).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&target, permissions.clone()).unwrap();
    copy_if_changed(&source, &target).unwrap();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&target, permissions).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn pipe_events_and_native_errors_do_not_break_the_next_request() {
    let dir = temp("pipe-fixture");
    let host = dir.join("protocol-fixture.cmd");
    std::fs::write(&host, concat!(
        "@echo off\r\n",
        "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" ",
        "-NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File \"%~dp0rpc.ps1\"\r\n",
    )).unwrap();
    std::fs::write(dir.join("rpc.ps1"), r#"
$ErrorActionPreference = 'Stop'
function Send($Message) {
    [Console]::WriteLine(($Message | ConvertTo-Json -Compress))
}
while ($null -ne ($line = [Console]::ReadLine())) {
    $request = ConvertFrom-Json $line
    $reply = @{ id = $request.id; result = @{} }
    switch ($request.method) {
        'Initialize' { $reply.result = @{ version = 'fixture' } }
        'Fail' {
            Send @{ event = 'ReplayBufferSaved'; data = @{ savedReplayPath = 'replay.mkv' } }
            $reply = @{ id = $request.id; error = 'fixture error' }
        }
        'Echo' { $reply.result = $request.args }
        'Shutdown' { Send $reply; exit 0 }
    }
    Send $reply
}
"#).unwrap();
    let (events, received) = mpsc::channel();
    let mut client = NativeClient::start(&json!({}), &host, &dir, Box::new(move |event, data| {
        let _ = events.send((event.to_string(), data.clone()));
    }), Arc::new(|| {})).unwrap();

    let version = client.info["version"].clone();
    let failure = client.call("Fail", json!({}));
    let event = received.try_recv();
    let echo = client.call("Echo", json!({"value": 42}));
    let shutdown = client.close();
    assert!(!client.running() && !client.forced());
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(version, "fixture");
    assert_eq!(failure, Err(ClientError::Native("fixture error".into())));
    assert_eq!(event.unwrap(), ("ReplayBufferSaved".into(), json!({"savedReplayPath": "replay.mkv"})));
    assert_eq!(echo.unwrap(), json!({"value": 42}));
    shutdown.unwrap();
}
