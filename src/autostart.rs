//! Start ClipNest when the user signs in to Windows (per-user Run key, no admin rights). Port of autostart.py.
use std::path::{Path, PathBuf};

use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
    RRF_RT_REG_SZ,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE: &str = "ClipNest";
/// Opens in the tray instead of showing the window.
pub const STARTUP_FLAG: &str = "--startup";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The installed copy lives under %LOCALAPPDATA%\Programs\ClipNest. A development build must never
/// replace the installed app's sign-in entry, so only the installed copy registers itself.
pub fn installed(exe: &Path) -> bool {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else { return false };
    let install = PathBuf::from(base).join("Programs").join("ClipNest");
    exe.to_string_lossy().to_lowercase().starts_with(&install.to_string_lossy().to_lowercase())
}

/// The command Windows runs at sign-in.
pub fn command(exe: &Path) -> String {
    format!("\"{}\" {STARTUP_FLAG}", exe.display())
}

pub fn registered() -> Option<String> {
    let mut buffer = vec![0u16; 2048];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(VALUE).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buffer.as_mut_ptr().cast(), &mut size)
    };
    (status == 0).then(|| crate::fullscreen::wide_to_string(&buffer))
}

/// Adds or removes the sign-in entry. Re-adding refreshes a path that moved after a reinstall.
/// Returns false, changing nothing, when this is not the installed copy.
pub fn sync(enabled: bool) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if !installed(&exe) {
        return Ok(false);
    }
    unsafe {
        if enabled {
            let mut key: HKEY = std::ptr::null_mut();
            let status = RegCreateKeyExW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut key, std::ptr::null_mut());
            if status != 0 {
                return Err(format!("Could not open the Windows startup list (error {status})."));
            }
            let value = wide(&command(&exe));
            let status = RegSetValueExW(key, wide(VALUE).as_ptr(), 0, REG_SZ, value.as_ptr().cast(), (value.len() * 2) as u32);
            RegCloseKey(key);
            if status != 0 {
                return Err(format!("Could not add ClipNest to the Windows startup list (error {status})."));
            }
        } else if registered().is_some() {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(VALUE).as_ptr());
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_installed_copy_registers() {
        let base = std::env::var("LOCALAPPDATA").unwrap();
        assert!(installed(Path::new(&format!("{base}\\Programs\\ClipNest\\ClipNest.exe"))));
        assert!(!installed(Path::new("C:\\Users\\x\\Documents\\ClipNest-dev\\clipnest-rs\\target\\debug\\clipnest.exe")));
        assert_eq!(command(Path::new("C:\\A B\\ClipNest.exe")), "\"C:\\A B\\ClipNest.exe\" --startup");
    }
}
