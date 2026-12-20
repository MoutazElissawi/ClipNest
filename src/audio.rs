//! Windows audio endpoints through IMMDeviceEnumerator, called through its vtable.
//! Replaces Qt's QMediaDevices: the default recording device, and a signature that changes when
//! endpoints are added, removed or a default changes.
use std::ffi::c_void;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL};

const CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xBCDE0395_E52F_467C_8E3D_C4579291692E);
const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xA95664D2_9614_4F35_A746_DE8DB63617E6);
const DEVICE_STATE_ACTIVE: u32 = 1;
const E_CONSOLE: i32 = 0;

#[derive(Clone, Copy)]
pub enum Flow {
    Render = 0,
    Capture = 1,
}

type Release = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
struct EnumeratorVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: Release,
    enum_audio_endpoints: unsafe extern "system" fn(*mut c_void, i32, u32, *mut *mut c_void) -> HRESULT,
    get_default_audio_endpoint: unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct CollectionVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: Release,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct DeviceVtbl {
    query_interface: *const c_void,
    add_ref: *const c_void,
    release: Release,
    activate: *const c_void,
    open_property_store: *const c_void,
    get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HRESULT,
}

unsafe fn vtbl<T>(object: *mut c_void) -> &'static T {
    &**(object as *mut *const T)
}

/// Runs `f` with an IMMDeviceEnumerator; COM is initialized for the call if this thread has not done so.
fn with_enumerator<T>(f: impl FnOnce(*mut c_void) -> Option<T>) -> Option<T> {
    unsafe {
        let initialized = CoInitializeEx(std::ptr::null(), 0) >= 0;
        let mut enumerator: *mut c_void = std::ptr::null_mut();
        let result = if CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, std::ptr::null_mut(), CLSCTX_ALL, &IID_IMM_DEVICE_ENUMERATOR, &mut enumerator) >= 0 {
            let value = f(enumerator);
            (vtbl::<EnumeratorVtbl>(enumerator).release)(enumerator);
            value
        } else {
            None
        };
        if initialized {
            CoUninitialize();
        }
        result
    }
}

unsafe fn device_id(device: *mut c_void) -> Option<String> {
    let mut id: *mut u16 = std::ptr::null_mut();
    if (vtbl::<DeviceVtbl>(device).get_id)(device, &mut id) < 0 || id.is_null() {
        return None;
    }
    let length = (0..).take_while(|&i| *id.add(i) != 0).count();
    let text = String::from_utf16_lossy(std::slice::from_raw_parts(id, length));
    CoTaskMemFree(id.cast());
    Some(text)
}

/// The id of Windows' default device for `flow` ("{0.0.1.00000000}.{...}" for a microphone).
pub fn default_endpoint(flow: Flow) -> Option<String> {
    with_enumerator(|enumerator| unsafe {
        let mut device: *mut c_void = std::ptr::null_mut();
        if (vtbl::<EnumeratorVtbl>(enumerator).get_default_audio_endpoint)(enumerator, flow as i32, E_CONSOLE, &mut device) < 0 {
            return None;
        }
        let id = device_id(device);
        (vtbl::<DeviceVtbl>(device).release)(device);
        id
    })
}

/// Ids of the active endpoints for `flow`.
pub fn endpoints(flow: Flow) -> Vec<String> {
    with_enumerator(|enumerator| unsafe {
        let mut collection: *mut c_void = std::ptr::null_mut();
        if (vtbl::<EnumeratorVtbl>(enumerator).enum_audio_endpoints)(enumerator, flow as i32, DEVICE_STATE_ACTIVE, &mut collection) < 0 {
            return None;
        }
        let table = vtbl::<CollectionVtbl>(collection);
        let mut count = 0u32;
        (table.get_count)(collection, &mut count);
        let mut ids = Vec::new();
        for i in 0..count {
            let mut device: *mut c_void = std::ptr::null_mut();
            if (table.item)(collection, i, &mut device) >= 0 {
                ids.extend(device_id(device));
                (vtbl::<DeviceVtbl>(device).release)(device);
            }
        }
        (table.release)(collection);
        Some(ids)
    })
    .unwrap_or_default()
}

/// Endpoints as (id, is default), sorted, for inputs then outputs. Compared to notice device changes.
pub fn signature() -> (Vec<(String, bool)>, Vec<(String, bool)>) {
    let side = |flow| {
        let default = default_endpoint(flow);
        let mut ids: Vec<(String, bool)> = endpoints(flow).into_iter().map(|id| { let d = Some(&id) == default.as_ref(); (id, d) }).collect();
        ids.sort();
        ids
    };
    (side(Flow::Capture), side(Flow::Render))
}

/// OBS's "default" mic follows Windows' communications device, which Windows hands to a Bluetooth
/// headset's hands-free mic. Opening that drops the headset to call audio, so use the default recording device.
pub fn recording_device(device: &str) -> String {
    if device == "default" {
        return default_endpoint(Flow::Capture).unwrap_or_else(|| device.to_string());
    }
    device.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_recording_device_is_listed_among_active_inputs() {
        // Reads this PC's devices only; a machine with no microphone has neither.
        if let Some(default) = default_endpoint(Flow::Capture) {
            assert!(default.starts_with("{0.0.1."), "{default}");
            assert!(endpoints(Flow::Capture).contains(&default));
            assert_eq!(recording_device("default"), default);
        }
        assert_eq!(recording_device("{0.0.1.00000000}.{abc}"), "{0.0.1.00000000}.{abc}");
    }
}
