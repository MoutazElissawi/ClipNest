//! Serial executor for libobs tasks that normally run on OBS's UI thread (port of native_tasks.py).
use std::sync::mpsc::{channel, sync_channel, Sender, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::Duration;

use crate::obs::{Task, P};

struct Job {
    task: Task,
    param: usize,
    done: SyncSender<()>,
}

struct Tasks {
    sender: Mutex<Option<Sender<Option<Job>>>>,
    thread: ThreadId,
    finished: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

static TASKS: OnceLock<Tasks> = OnceLock::new();

/// Starts the task thread. libobs calls `handler` for every UI task.
pub fn start() {
    TASKS.get_or_init(|| {
        let (sender, receiver) = channel::<Option<Job>>();
        let (finished_tx, finished_rx) = sync_channel(1);
        let handle = thread::Builder::new()
            .name("ClipNest OBS tasks".into())
            .spawn(move || {
                let initialized = unsafe { windows_sys::Win32::System::Com::CoInitializeEx(std::ptr::null(), 2) } >= 0;
                while let Ok(Some(job)) = receiver.recv() {
                    unsafe { (job.task)(job.param as P) };
                    let _ = job.done.send(());
                }
                if initialized {
                    unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
                }
                let _ = finished_tx.send(());
            })
            .expect("could not start the OBS task thread");
        Tasks { sender: Mutex::new(Some(sender)), thread: handle.thread().id(), finished: Mutex::new(Some(finished_rx)) }
    });
}

pub unsafe extern "C" fn handler(task: Task, param: P, wait: bool) {
    let Some(tasks) = TASKS.get() else { return task(param) };
    if thread::current().id() == tasks.thread {
        return task(param);
    }
    let (done, finished) = sync_channel(1);
    let sent = tasks.sender.lock().unwrap().as_ref().map(|s| s.send(Some(Job { task, param: param as usize, done })).is_ok());
    if sent != Some(true) {
        return task(param); // closed: run inline rather than drop libobs's work
    }
    if wait {
        let _ = finished.recv();
    }
}

unsafe extern "C" fn nothing(_: P) {}

/// A barrier keeps source-destruction tasks ahead of plugin unloading.
pub fn flush() {
    unsafe { handler(nothing, std::ptr::null_mut(), true) };
}

pub fn close() {
    let Some(tasks) = TASKS.get() else { return };
    if let Some(sender) = tasks.sender.lock().unwrap().take() {
        let _ = sender.send(None);
    }
    if let Some(finished) = tasks.finished.lock().unwrap().take() {
        let _ = finished.recv_timeout(Duration::from_secs(5));
    }
}
