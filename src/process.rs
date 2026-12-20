//! Child processes for ffmpeg and ffprobe: no console window, a deadline, and cancellation.
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, PartialEq)]
pub enum RunError {
    Cancelled,
    TimedOut,
    Failed(String),
}

pub struct Output<T = String> {
    pub code: i32,
    pub stdout: T,
    pub stderr: String,
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

/// Runs `args[0]` with the rest as arguments. Both pipes are read on their own threads,
/// so a large ffprobe listing cannot fill a pipe and stall the child.
pub fn run(args: &[String], timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Output, RunError> {
    let Output { code, stdout, stderr } = run_bytes(args, timeout, cancel)?;
    Ok(Output { code, stdout: String::from_utf8_lossy(&stdout).into_owned(), stderr })
}

pub(crate) fn run_bytes(args: &[String], timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Output<Vec<u8>>, RunError> {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    if cancelled() {
        return Err(RunError::Cancelled);
    }
    let (program, rest) = args.split_first().ok_or(RunError::Failed("No program to run.".into()))?;
    let mut child = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| RunError::Failed(format!("Could not start {program}: {e}")))?;
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout.join().unwrap_or_default();
                let stderr = String::from_utf8_lossy(&stderr.join().unwrap_or_default()).into_owned();
                return Ok(Output { code: status.code().unwrap_or(-1), stdout, stderr });
            }
            Ok(None) => {}
            Err(e) => return Err(RunError::Failed(e.to_string())),
        }
        let stop = if cancelled() { Some(RunError::Cancelled) } else if Instant::now() >= deadline { Some(RunError::TimedOut) } else { None };
        if let Some(error) = stop {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The last `limit` characters of a message, as the Python code's `[-limit:]`.
pub fn tail(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(limit)).collect()
}
