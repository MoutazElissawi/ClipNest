//! Explicit C ABI bindings for OBS Studio 32.2.2, Windows x64 (port of recorder/libobs.py).
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;

use libloading::Library;

pub type P = *mut c_void;
pub type S = *const c_char;

#[repr(C)]
pub struct VideoInfo {
    pub graphics_module: S,
    pub fps_num: u32,
    pub fps_den: u32,
    pub base_width: u32,
    pub base_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub output_format: i32,
    pub adapter: u32,
    pub gpu_conversion: bool,
    pub colorspace: i32,
    pub range: i32,
    pub scale_type: i32,
}

#[repr(C)]
pub struct AudioInfo {
    pub samples_per_sec: u32,
    pub speakers: i32,
}

#[repr(C)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

#[repr(C)]
pub struct CallData {
    pub stack: *mut u8,
    pub size: usize,
    pub capacity: usize,
    pub fixed: bool,
}

impl CallData {
    pub fn new() -> Self {
        CallData { stack: std::ptr::null_mut(), size: 0, capacity: 0, fixed: false }
    }
}

pub type Signal = unsafe extern "C" fn(P, *mut CallData);
pub type Meter = unsafe extern "C" fn(P, *const f32, *const f32, *const f32);
pub type Task = unsafe extern "C" fn(P);
pub type UiHandler = unsafe extern "C" fn(Task, P, bool);
pub type EnumFn = unsafe extern "C" fn(usize, *mut S) -> bool;

macro_rules! obs_api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[allow(non_snake_case)]
        pub struct Api {
            _lib: Library,
            $(pub $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }
        impl Api {
            unsafe fn bind(lib: Library) -> Result<Api, String> {
                $(let $name = *lib
                    .get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(concat!(stringify!($name), "\0").as_bytes())
                    .map_err(|_| format!("Missing libobs export: {}", stringify!($name)))?;)*
                Ok(Api { _lib: lib, $($name,)* })
            }

            /// A libobs whose every function does nothing and returns zero (null, false), for tests without OBS.
            /// Tests swap in the functions they need.
            #[cfg(test)]
            pub fn fake() -> Api {
                $(unsafe extern "C" fn $name($(_: $arg),*) $(-> $ret)? { std::mem::zeroed() })*
                Api { _lib: libloading::os::windows::Library::this().unwrap().into(), $($name,)* }
            }
        }
    };
}

obs_api! {
    obs_set_ui_task_handler: fn(UiHandler);
    obs_wait_for_destroy_queue: fn() -> bool;
    obs_get_version_string: fn() -> S;
    obs_startup: fn(S, S, P) -> bool;
    obs_shutdown: fn();
    obs_add_data_path: fn(S);
    obs_reset_video: fn(*mut VideoInfo) -> i32;
    obs_reset_audio: fn(*const AudioInfo) -> bool;
    obs_set_video_levels: fn(f32, f32);
    obs_open_module: fn(*mut P, S, S) -> i32;
    obs_init_module: fn(P) -> bool;
    obs_post_load_modules: fn();
    obs_get_video: fn() -> P;
    obs_get_audio: fn() -> P;
    obs_enum_input_types: fn(usize, *mut S) -> bool;
    obs_enum_encoder_types: fn(usize, *mut S) -> bool;
    obs_data_create_from_json: fn(S) -> P;
    obs_data_release: fn(P);
    obs_scene_create: fn(S) -> P;
    obs_scene_release: fn(P);
    obs_scene_get_source: fn(P) -> P;
    obs_scene_add: fn(P, P) -> P;
    obs_set_output_source: fn(u32, P);
    obs_sceneitem_remove: fn(P);
    obs_source_set_name: fn(P, S);
    obs_source_create: fn(S, S, P, P) -> P;
    obs_source_release: fn(P);
    obs_source_update: fn(P, P);
    obs_source_set_muted: fn(P, bool);
    obs_source_get_width: fn(P) -> u32;
    obs_source_get_height: fn(P) -> u32;
    obs_source_set_volume: fn(P, f32);
    obs_source_set_audio_mixers: fn(P, u32);
    obs_get_source_properties: fn(S) -> P;
    obs_source_properties: fn(P) -> P;
    obs_properties_destroy: fn(P);
    obs_properties_get: fn(P, S) -> P;
    obs_property_list_format: fn(P) -> i32;
    obs_property_list_item_count: fn(P) -> usize;
    obs_property_list_item_name: fn(P, usize) -> S;
    obs_property_list_item_string: fn(P, usize) -> S;
    obs_property_list_item_int: fn(P, usize) -> i64;
    obs_property_list_item_disabled: fn(P, usize) -> bool;
    obs_sceneitem_set_pos: fn(P, *const Vec2);
    obs_sceneitem_set_alignment: fn(P, u32);
    obs_sceneitem_set_bounds_type: fn(P, i32);
    obs_sceneitem_set_bounds_alignment: fn(P, u32);
    obs_sceneitem_set_bounds: fn(P, *const Vec2);
    obs_sceneitem_set_visible: fn(P, bool);
    obs_sceneitem_set_order: fn(P, i32);
    obs_source_set_enabled: fn(P, bool);
    obs_source_get_proc_handler: fn(P) -> P;
    obs_video_encoder_create: fn(S, S, P, P) -> P;
    obs_audio_encoder_create: fn(S, S, P, usize, P) -> P;
    obs_encoder_release: fn(P);
    obs_encoder_set_video: fn(P, P);
    obs_encoder_set_audio: fn(P, P);
    obs_output_create: fn(S, S, P, P) -> P;
    obs_output_release: fn(P);
    obs_output_update: fn(P, P);
    obs_output_start: fn(P) -> bool;
    obs_output_stop: fn(P);
    obs_output_force_stop: fn(P);
    obs_output_active: fn(P) -> bool;
    obs_output_get_last_error: fn(P) -> S;
    obs_output_get_total_frames: fn(P) -> i32;
    obs_output_get_frames_dropped: fn(P) -> i32;
    obs_get_active_fps: fn() -> f64;
    obs_get_average_frame_time_ns: fn() -> u64;
    obs_get_total_frames: fn() -> u32;
    obs_get_lagged_frames: fn() -> u32;
    obs_output_set_video_encoder: fn(P, P);
    obs_output_set_audio_encoder: fn(P, P, usize);
    obs_output_get_signal_handler: fn(P) -> P;
    obs_output_get_proc_handler: fn(P) -> P;
    signal_handler_connect: fn(P, S, Signal, P);
    signal_handler_disconnect: fn(P, S, Signal, P);
    proc_handler_call: fn(P, S, *mut CallData) -> bool;
    calldata_get_string: fn(*const CallData, S, *mut S) -> bool;
    calldata_get_data: fn(*const CallData, S, P, usize) -> bool;
    bfree: fn(P);
    obs_volmeter_create: fn(i32) -> P;
    obs_volmeter_destroy: fn(P);
    obs_volmeter_attach_source: fn(P, P) -> bool;
    obs_volmeter_detach_source: fn(P);
    obs_volmeter_add_callback: fn(P, Meter, P);
    obs_volmeter_remove_callback: fn(P, Meter, P);
}

// libobs objects are thread-safe handles; the host passes them between its
// request thread and libobs's signal threads exactly as the Python host did.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

/// A C string for libobs. Interior NULs cannot come from valid settings, so they are dropped.
pub fn c(value: &str) -> CString {
    CString::new(value.replace('\0', "")).unwrap()
}

/// libobs wants forward slashes in paths.
pub fn obs_path(value: &Path) -> CString {
    c(&value.to_string_lossy().replace('\\', "/"))
}

pub fn decode(value: S) -> String {
    if value.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned()
}

impl Api {
    /// Loads obs.dll from `<root>/bin/64bit`, with plugins in `<root>/obs-plugins/64bit`.
    pub fn load(root: &Path) -> Result<Api, String> {
        let bins = [root.join("bin/64bit"), root.join("obs-plugins/64bit")];
        for dir in &bins {
            let wide: Vec<u16> = dir.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
            unsafe { windows_sys::Win32::System::LibraryLoader::AddDllDirectory(wide.as_ptr()) };
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let prefix: Vec<String> = bins.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        std::env::set_var("PATH", format!("{};{}", prefix.join(";"), path));
        std::env::set_current_dir(&bins[0]).map_err(|e| format!("Engine folder is missing: {e}"))?;
        let lib = unsafe { Library::new(bins[0].join("obs.dll")) }
            .map_err(|e| format!("Could not load obs.dll: {e}. Repair the runtime."))?;
        let api = unsafe { Api::bind(lib)? };
        let version = decode(unsafe { (api.obs_get_version_string)() });
        if !version.starts_with("32.2.2") {
            return Err(format!("Expected OBS libraries 32.2.2, found {version}. Repair the runtime."));
        }
        Ok(api)
    }

    /// OBS settings from JSON, released when the guard drops.
    pub fn data(&self, value: &serde_json::Value) -> Result<Data<'_>, String> {
        let text = c(&value.to_string());
        let pointer = unsafe { (self.obs_data_create_from_json)(text.as_ptr()) };
        if pointer.is_null() {
            return Err("Could not allocate OBS settings.".into());
        }
        Ok(Data { api: self, pointer })
    }

    pub fn enumerate(&self, function: EnumFn) -> Vec<String> {
        let mut values = Vec::new();
        let mut result: S = std::ptr::null();
        let mut index = 0;
        while unsafe { function(index, &mut result) } {
            values.push(decode(result));
            index += 1;
        }
        values
    }

    /// OBS game_capture's get_hooked procedure: hooked flag plus window identity.
    pub fn game_hook(&self, source: P) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        let mut data = CallData::new();
        unsafe {
            if !(self.proc_handler_call)((self.obs_source_get_proc_handler)(source), c"get_hooked".as_ptr(), &mut data) {
                (self.bfree)(data.stack.cast());
                for (key, value) in [("hooked", false.into()), ("title", "".into()), ("class", "".into()), ("executable", "".into())] {
                    map.insert(key.into(), value);
                }
                return map;
            }
            let mut hooked = false;
            (self.calldata_get_data)(&data, c"hooked".as_ptr(), (&mut hooked as *mut bool).cast(), 1);
            map.insert("hooked".into(), hooked.into());
            for key in ["title", "class", "executable"] {
                let mut value: S = std::ptr::null();
                (self.calldata_get_string)(&data, c(key).as_ptr(), &mut value);
                map.insert(key.into(), decode(value).into());
            }
            (self.bfree)(data.stack.cast());
        }
        map
    }

    /// Calls an output procedure, optionally reading one string result.
    pub fn procedure(&self, output: P, name: &str, result_key: Option<&str>) -> Result<String, String> {
        let mut data = CallData::new();
        unsafe {
            let called = (self.proc_handler_call)((self.obs_output_get_proc_handler)(output), c(name).as_ptr(), &mut data);
            let mut result = String::new();
            if called {
                if let Some(key) = result_key {
                    let mut value: S = std::ptr::null();
                    (self.calldata_get_string)(&data, c(key).as_ptr(), &mut value);
                    result = decode(value);
                }
            }
            (self.bfree)(data.stack.cast());
            if !called {
                return Err(format!("Output does not support procedure {name}."));
            }
            Ok(result)
        }
    }
}

pub struct Data<'a> {
    api: &'a Api,
    pub pointer: P,
}

impl Drop for Data<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.obs_data_release)(self.pointer) };
    }
}
