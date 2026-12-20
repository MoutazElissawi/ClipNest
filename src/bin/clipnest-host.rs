//! The recorder process: the only code that calls libobs. A crash here never takes the app down.
use std::fs::File;
use std::os::windows::io::FromRawHandle;

use clipnest::host::{serve, Shared};

extern "C" {
    fn _dup(fd: i32) -> i32;
    fn _dup2(from: i32, to: i32) -> i32;
    fn _get_osfhandle(fd: i32) -> isize;
}

fn hold_install_mutex() {
    // Keep the handle until process termination, so the installer waits for the recorder too.
    let name: Vec<u16> = "Local\\ClipNest.Running".encode_utf16().chain([0]).collect();
    let handle = unsafe { windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        eprintln!("Could not create the install mutex: {}", std::io::Error::last_os_error());
    }
}

fn main() {
    hold_install_mutex();
    // The pipe on stdout carries only protocol lines; libobs's own printing goes to stderr.
    let protocol = unsafe {
        let fd = _dup(1);
        assert!(fd >= 0, "stdout is not open");
        _dup2(2, 1);
        File::from_raw_handle(_get_osfhandle(fd) as _)
    };
    serve(std::io::stdin().lock(), Shared::new(Box::new(protocol)));
}
