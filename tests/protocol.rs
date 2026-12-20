use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};

use clipnest::host::{serve, Shared};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run(requests: &[Value]) -> Vec<Value> {
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let out = Buffer::default();
    serve(Cursor::new(input), Shared::new(Box::new(out.clone())));
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn calls_before_initialize_fail_like_the_python_host() {
    let replies = run(&[json!({"id": 1, "method": "GetSceneList"}), json!({"id": 2, "method": "StartReplayBuffer"})]);
    assert_eq!(replies, [json!({"id": 1, "error": "Native recorder is not initialized."}),
                         json!({"id": 2, "error": "Native recorder is not initialized."})]);
}

#[test]
fn shutdown_answers_and_ends_the_session() {
    let replies = run(&[json!({"id": 7, "method": "Shutdown"}), json!({"id": 8, "method": "GetSceneList"})]);
    assert_eq!(replies, [json!({"id": 7, "result": {}})]);
}

#[test]
fn invalid_settings_are_refused_before_libobs_loads() {
    let settings = json!({"replay_seconds": 2, "encoder": "NVIDIA AV1", "width": 1920, "height": 1080,
                          "fps": 90, "bitrate": 15000, "output": "D:\\Clips"});
    let replies = run(&[json!({"id": 3, "method": "Initialize", "args": {"settings": settings}})]);
    assert_eq!(replies, [json!({"id": 3, "error": "Replay length must be 5 to 1800 seconds."})]);
}

#[test]
fn a_malformed_line_gets_an_error_without_an_id() {
    let out = Buffer::default();
    serve(Cursor::new("not json\n"), Shared::new(Box::new(out.clone())));
    let reply: Value = serde_json::from_slice(&out.0.lock().unwrap()).unwrap();
    assert_eq!(reply, json!({"id": null, "error": "Invalid request."}));
}
