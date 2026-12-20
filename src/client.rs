//! Request/reply transport to our own libobs process over anonymous pipes (port of native_client.py).
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// The Python app keeps its own host at clipnest-host.exe in the same folder; the two must never
/// overwrite each other while one of them is recording.
pub const HOST_NAME: &str = "clipnest3-host.exe";

#[derive(Debug, PartialEq)]
pub enum ClientError {
    /// The recorder answered with an error.
    Native(String),
    /// The recorder process is gone.
    Connection(String),
    Timeout(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Native(m) | ClientError::Connection(m) | ClientError::Timeout(m) => f.write_str(m),
        }
    }
}

/// Copies only when size or modification time differ, and keeps the source's time, so an
/// unchanged install is never rewritten. A host that was just terminated can keep its own image
/// locked for seconds, and rewriting it then fails.
pub fn copy_if_changed(source: &Path, target: &Path) -> std::io::Result<()> {
    let stamp = |p: &Path| p.metadata().map(|m| (m.len(), m.modified().ok()));
    if let (Ok(a), Ok(b)) = (stamp(source), stamp(target)) {
        if a == b {
            return Ok(());
        }
    }
    std::fs::copy(source, target)?;
    let modified = source.metadata()?.modified()?;
    File::options().write(true).open(target)?.set_modified(modified)
}

/// OBS resolves its helper EXEs beside the host's own module file, so the host runs from the engine folder.
pub fn host_command(engine: &Path) -> Result<PathBuf, String> {
    let built = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("clipnest-host.exe");
    if !built.is_file() {
        return Err(format!("The recorder is missing: {}. Reinstall ClipNest.", built.display()));
    }
    let target = engine.join("bin/64bit");
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    let host = target.join(HOST_NAME);
    copy_if_changed(&built, &host).map_err(|e| format!("Could not update the recorder in the engine folder: {e}"))?;
    Ok(host)
}

struct Shutdown {
    deadline: Option<Instant>,
    finalized: bool,
    timer: Option<Sender<()>>,
}

pub struct NativeClient {
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    ids: AtomicU64,
    closed: bool,
    shutdown: Arc<Mutex<Shutdown>>,
    forced: Arc<Mutex<bool>>,
    reader: Option<JoinHandle<()>>,
    events: Box<dyn FnMut(&str, &Value) + Send>,
    pub info: Value,
}

fn force_stop(child: &Arc<Mutex<Child>>, forced: &Arc<Mutex<bool>>, finalized: bool) {
    let mut child = child.lock().unwrap();
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    *forced.lock().unwrap() = true;
    if finalized {
        eprintln!("Native recorder teardown stalled after its files were closed; terminating owned child PID {}.", child.id());
    } else {
        eprintln!("Native recorder did not finish in time; terminating owned child PID {}. Staging files are retained.", child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl NativeClient {
    /// Starts the recorder with `command`, logs its stderr into `log_dir/native-engine.log`, and initializes it.
    pub fn start(settings: &Value, command: &Path, log_dir: &Path, events: Box<dyn FnMut(&str, &Value) + Send>,
                 wake: Arc<dyn Fn() + Send + Sync>) -> Result<NativeClient, ClientError> {
        std::fs::create_dir_all(log_dir).map_err(|e| ClientError::Connection(e.to_string()))?;
        let log_path = log_dir.join("native-engine.log");
        if log_path.metadata().is_ok_and(|m| m.len() > 5_000_000) {
            let _ = std::fs::rename(&log_path, log_dir.join("native-engine.previous.log"));
        }
        let log = File::options().create(true).append(true).open(&log_path).map_err(|e| ClientError::Connection(e.to_string()))?;
        let mut child = Command::new(command)
            .current_dir(command.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| ClientError::Connection(format!("Could not start the recorder: {e}")))?;
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take();
        let (sender, messages) = channel();
        let reader = thread::Builder::new().name("ClipNest recorder pipe".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Value>(&line) {
                    Ok(message) => {
                        let _ = sender.send(message);
                        wake();
                    }
                    Err(_) => eprintln!("recorder: {line}"),
                }
            }
            let _ = sender.send(json!({"disconnected": true}));
            wake();
        }).ok();
        let mut client = NativeClient {
            child: Arc::new(Mutex::new(child)), stdin, messages, ids: AtomicU64::new(1), closed: false,
            shutdown: Arc::new(Mutex::new(Shutdown { deadline: None, finalized: false, timer: None })),
            forced: Arc::new(Mutex::new(false)), reader, events, info: Value::Null,
        };
        match client.call("Initialize", json!({"settings": settings})) {
            Ok(info) => {
                client.info = info;
                Ok(client)
            }
            Err(error) => {
                // EOF tells a partly initialized host to release its native resources.
                client.disconnect();
                Err(error)
            }
        }
    }

    pub fn forced(&self) -> bool {
        *self.forced.lock().unwrap()
    }

    pub fn running(&self) -> bool {
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Recordings were closed before teardown stalled.
    pub fn finalized(&self) -> bool {
        self.shutdown.lock().unwrap().finalized
    }

    pub fn force_stop(&self) {
        force_stop(&self.child, &self.forced, self.finalized());
    }

    fn dispatch(&mut self, message: Value) -> Result<(), ClientError> {
        if message.get("disconnected").is_some() {
            let code = {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match self.child.lock().unwrap().try_wait() {
                        Ok(Some(status)) => break status.code().map_or("unknown".to_string(), |c| c.to_string()),
                        _ if Instant::now() > deadline => break "stdout closed while process is still running".to_string(),
                        _ => {}
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            };
            return Err(ClientError::Connection(format!("Native engine exited (code {code}). Open File → Open recorder logs.")));
        }
        if let Some(event) = message.get("event").and_then(Value::as_str) {
            (self.events)(event, message.get("data").unwrap_or(&json!({})));
        }
        Ok(())
    }

    pub fn call(&mut self, method: &str, args: Value) -> Result<Value, ClientError> {
        if self.closed || !self.running() {
            return Err(ClientError::Connection("Native recorder is not running. Start the engine again.".into()));
        }
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        let line = json!({"id": id, "method": method, "args": args}).to_string() + "\n";
        let stdin = self.stdin.as_mut().ok_or_else(|| ClientError::Connection("Native recorder is not running. Start the engine again.".into()))?;
        stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush())
            .map_err(|_| ClientError::Connection("Native recorder is not running. Start the engine again.".into()))?;
        let limit = match method { "Shutdown" => 75, "Initialize" => 45, _ => 30 };
        let deadline = Instant::now() + Duration::from_secs(limit);
        while Instant::now() < deadline {
            if self.shutdown.lock().unwrap().deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(ClientError::Timeout(format!("Native recorder shutdown deadline reached during {method}.")));
            }
            let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)).max(Duration::from_millis(10));
            let message = match self.messages.recv_timeout(wait) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => json!({"disconnected": true}),
            };
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(ClientError::Native(error.as_str().map_or_else(|| error.to_string(), String::from)));
                }
                return Ok(message.get("result").cloned().unwrap_or(json!({})));
            }
            if message.get("event").and_then(Value::as_str) == Some("OutputsFinalized") {
                self.outputs_finalized(Duration::from_secs(5));
            }
            self.dispatch(message)?;
        }
        Err(ClientError::Timeout(format!("Native engine timed out during {method}. Check native-engine.log.")))
    }

    /// Delivers events that arrived between calls.
    pub fn pump(&mut self) -> Result<(), ClientError> {
        for _ in 0..30 {
            match self.messages.try_recv() {
                Ok(message) => self.dispatch(message)?,
                Err(_) => return Ok(()),
            }
        }
        Ok(())
    }

    fn arm(&self, state: &mut Shutdown, after: Duration) {
        if let Some(old) = state.timer.take() {
            let _ = old.send(());
        }
        let (stop, wait) = channel::<()>();
        let (child, forced, finalized) = (self.child.clone(), self.forced.clone(), state.finalized);
        thread::spawn(move || {
            if wait.recv_timeout(after) == Err(RecvTimeoutError::Timeout) {
                force_stop(&child, &forced, finalized);
            }
        });
        state.deadline = Some(Instant::now() + after);
        state.timer = Some(stop);
    }

    /// Arms once, even while the engine is blocked in an earlier call. A retry never extends the grace period.
    pub fn begin_shutdown(&self, timeout: Duration) {
        let mut state = self.shutdown.lock().unwrap();
        if state.deadline.is_none() {
            self.arm(&mut state, timeout);
        }
    }

    /// Recordings are closed; native teardown gets a short grace instead of the full deadline.
    pub fn outputs_finalized(&self, grace: Duration) {
        let mut state = self.shutdown.lock().unwrap();
        state.finalized = true;
        if state.deadline.is_some_and(|d| d <= Instant::now() + grace) {
            return;
        }
        self.arm(&mut state, grace);
    }

    pub fn disconnect(&mut self) {
        self.closed = true;
        self.stdin = None; // EOF
        let remaining = self.shutdown.lock().unwrap().deadline
            .map_or(Duration::from_secs(25), |d| d.saturating_duration_since(Instant::now()).max(Duration::from_millis(10)));
        let deadline = Instant::now() + remaining;
        while self.running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if self.running() {
            let finalized = self.shutdown.lock().unwrap().finalized;
            force_stop(&self.child, &self.forced, finalized);
        }
        if let Some(stop) = self.shutdown.lock().unwrap().timer.take() {
            let _ = stop.send(());
        }
        if let Some(reader) = self.reader.take() {
            let started = SystemTime::now();
            while !reader.is_finished() && started.elapsed().unwrap_or_default() < Duration::from_secs(2) {
                thread::sleep(Duration::from_millis(10));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        // EOF cleanup can emit final recording/replay paths after the Shutdown reply was lost.
        // Deliver these before archiving ends.
        while let Ok(message) = self.messages.try_recv() {
            if message.get("event").is_some() {
                let _ = self.dispatch(message);
            }
        }
    }

    pub fn close(&mut self) -> Result<(), ClientError> {
        self.begin_shutdown(Duration::from_secs(20));
        let result = if !self.closed && self.running() { self.call("Shutdown", json!({})).map(|_| ()) } else { Ok(()) };
        self.disconnect();
        result
    }
}
