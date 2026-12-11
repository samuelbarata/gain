//! Safe Rust wrappers around the Objective-C/C CoreAudio bridge (`objc/coreaudio_bridge.m`).

use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;

pub const EVENT_DEFAULT_DEVICE_CHANGED: u32 = 1;
pub const EVENT_PROCESS_LIST_CHANGED: u32 = 2;
pub const EVENT_MASTER_CHANGED: u32 = 3;
pub const EVENT_PROCESS_RUNNING_CHANGED: u32 = 4;
pub const EVENT_DEVICE_FORMAT_CHANGED: u32 = 5;

pub type EventCallback = extern "C" fn(user_data: *mut c_void, event_kind: u32, object_id: u32);

#[repr(C)]
pub struct RawProcessInfo {
    pub object_id: u32,
    pub pid: i32,
    pub owner_pid: i32,
    pub output_device_id: u32,
    pub is_running_output: u8,
    pub is_regular_app: u8,
    pub is_system_sounds: u8,
    pub bundle_id: [c_char; 256],
    pub exe_path: [c_char; 1024],
    pub app_name: [c_char; 256],
    pub window_title: [c_char; 512],
}

#[repr(C)]
pub struct GainMacWatcher {
    _private: [u8; 0],
}

#[repr(C)]
pub struct GainMacTap {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn gain_mac_get_default_output_device() -> u32;
    fn gain_mac_get_default_system_output_device() -> u32;
    fn gain_mac_get_device_name(device_id: u32, buf: *mut c_char, buf_len: usize) -> i32;
    fn gain_mac_get_device_volume(
        device_id: u32,
        out_volume: *mut f32,
        out_supported: *mut u8,
    ) -> i32;
    fn gain_mac_set_device_volume(device_id: u32, volume: f32) -> i32;
    fn gain_mac_get_device_mute(
        device_id: u32,
        out_muted: *mut u8,
        out_supported: *mut u8,
    ) -> i32;
    fn gain_mac_set_device_mute(device_id: u32, muted: u8) -> i32;

    fn gain_mac_list_processes(out_list: *mut *mut RawProcessInfo) -> usize;
    fn gain_mac_free_processes(list: *mut RawProcessInfo);
    fn gain_mac_get_window_title(pid: i32, buf: *mut c_char, buf_len: usize) -> i32;

    fn gain_mac_watcher_create(cb: EventCallback, user_data: *mut c_void) -> *mut GainMacWatcher;
    fn gain_mac_watcher_set_device(watcher: *mut GainMacWatcher, device_id: u32);
    fn gain_mac_watcher_set_processes(
        watcher: *mut GainMacWatcher,
        object_ids: *const u32,
        count: usize,
    );
    fn gain_mac_watcher_destroy(watcher: *mut GainMacWatcher);

    fn gain_mac_tap_create(
        session_id: u64,
        process_object_ids: *const u32,
        process_count: usize,
        output_device_id: u32,
        initial_gain: f32,
        tap_auto_start: u8,
        out_status: *mut i32,
    ) -> *mut GainMacTap;
    fn gain_mac_tap_update_processes(
        tap: *mut GainMacTap,
        process_object_ids: *const u32,
        process_count: usize,
    ) -> i32;
    fn gain_mac_tap_set_gain(tap: *mut GainMacTap, gain: f32);
    fn gain_mac_tap_output_device(tap: *const GainMacTap) -> u32;
    fn gain_mac_tap_aggregate_device_id(tap: *const GainMacTap) -> u32;
    fn gain_mac_tap_destroy(tap: *mut GainMacTap);

    fn gain_mac_activate_app();
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub object_id: u32,
    pub pid: u32,
    pub owner_pid: u32,
    pub output_device_id: u32,
    pub is_running_output: bool,
    pub is_regular_app: bool,
    pub is_system_sounds: bool,
    pub bundle_id: String,
    pub exe_path: String,
    pub app_name: String,
    pub window_title: String,
}

fn cbuf_to_string(buf: &[c_char]) -> String {
    // SAFETY: The C bridge always NUL-terminates fixed buffers via `strlcpy`.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub fn default_output_device() -> u32 {
    unsafe { gain_mac_get_default_output_device() }
}

pub fn default_system_output_device() -> u32 {
    unsafe { gain_mac_get_default_system_output_device() }
}

pub fn device_name(device_id: u32) -> Option<String> {
    let mut buf = [0 as c_char; 256];
    let st = unsafe { gain_mac_get_device_name(device_id, buf.as_mut_ptr(), buf.len()) };
    if st != 0 {
        return None;
    }
    let s = cbuf_to_string(&buf);
    if s.trim().is_empty() { None } else { Some(s) }
}

pub fn device_volume(device_id: u32) -> (f32, bool) {
    let mut vol = 1.0f32;
    let mut supported = 0u8;
    unsafe {
        gain_mac_get_device_volume(device_id, &mut vol, &mut supported);
    }
    (vol.clamp(0.0, 1.0), supported != 0)
}

pub fn set_device_volume(device_id: u32, volume: f32) -> bool {
    unsafe { gain_mac_set_device_volume(device_id, volume.clamp(0.0, 1.0)) == 0 }
}

pub fn device_mute(device_id: u32) -> (bool, bool) {
    let mut muted = 0u8;
    let mut supported = 0u8;
    unsafe {
        gain_mac_get_device_mute(device_id, &mut muted, &mut supported);
    }
    (muted != 0, supported != 0)
}

pub fn set_device_mute(device_id: u32, muted: bool) -> bool {
    unsafe { gain_mac_set_device_mute(device_id, u8::from(muted)) == 0 }
}

pub fn list_processes() -> Vec<ProcessInfo> {
    let mut ptr: *mut RawProcessInfo = std::ptr::null_mut();
    let count = unsafe { gain_mac_list_processes(&mut ptr) };
    if ptr.is_null() || count == 0 {
        if !ptr.is_null() {
            unsafe { gain_mac_free_processes(ptr) };
        }
        return Vec::new();
    }

    let slice = unsafe { std::slice::from_raw_parts(ptr, count) };
    let out = slice
        .iter()
        .filter(|raw| raw.pid > 0)
        .map(|raw| ProcessInfo {
            object_id: raw.object_id,
            pid: raw.pid as u32,
            owner_pid: if raw.owner_pid > 0 {
                raw.owner_pid as u32
            } else {
                raw.pid as u32
            },
            output_device_id: raw.output_device_id,
            is_running_output: raw.is_running_output != 0,
            is_regular_app: raw.is_regular_app != 0,
            is_system_sounds: raw.is_system_sounds != 0,
            bundle_id: cbuf_to_string(&raw.bundle_id),
            exe_path: cbuf_to_string(&raw.exe_path),
            app_name: cbuf_to_string(&raw.app_name),
            window_title: cbuf_to_string(&raw.window_title),
        })
        .collect();

    unsafe { gain_mac_free_processes(ptr) };
    out
}

pub fn window_title(pid: u32) -> Option<String> {
    let mut buf = [0 as c_char; 512];
    let st = unsafe { gain_mac_get_window_title(pid as i32, buf.as_mut_ptr(), buf.len()) };
    if st != 0 {
        return None;
    }
    let s = cbuf_to_string(&buf);
    if s.trim().is_empty() { None } else { Some(s) }
}

pub fn activate_app() {
    unsafe { gain_mac_activate_app() };
}

pub struct WatcherHandle {
    ptr: NonNull<GainMacWatcher>,
}

impl WatcherHandle {
    pub unsafe fn new(cb: EventCallback, user_data: *mut c_void) -> Option<Self> {
        let ptr = unsafe { gain_mac_watcher_create(cb, user_data) };
        NonNull::new(ptr).map(|ptr| Self { ptr })
    }

    pub fn set_device(&mut self, device_id: u32) {
        unsafe { gain_mac_watcher_set_device(self.ptr.as_ptr(), device_id) };
    }

    pub fn set_processes(&mut self, object_ids: &[u32]) {
        unsafe {
            gain_mac_watcher_set_processes(self.ptr.as_ptr(), object_ids.as_ptr(), object_ids.len())
        };
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        unsafe { gain_mac_watcher_destroy(self.ptr.as_ptr()) };
    }
}

pub struct TapHandle {
    ptr: NonNull<GainMacTap>,
}

impl TapHandle {
    pub fn create(
        session_id: u64,
        process_object_ids: &[u32],
        output_device_id: u32,
        initial_gain: f32,
        tap_auto_start: bool,
    ) -> Result<Self, i32> {
        let mut status = 0i32;
        let ptr = unsafe {
            gain_mac_tap_create(
                session_id,
                process_object_ids.as_ptr(),
                process_object_ids.len(),
                output_device_id,
                initial_gain.clamp(0.0, 1.0),
                u8::from(tap_auto_start),
                &mut status,
            )
        };
        match NonNull::new(ptr) {
            Some(ptr) => Ok(Self { ptr }),
            None => Err(status),
        }
    }

    pub fn update_processes(&mut self, process_object_ids: &[u32]) -> Result<(), i32> {
        let st = unsafe {
            gain_mac_tap_update_processes(
                self.ptr.as_ptr(),
                process_object_ids.as_ptr(),
                process_object_ids.len(),
            )
        };
        if st == 0 { Ok(()) } else { Err(st) }
    }

    pub fn set_gain(&mut self, gain: f32) {
        unsafe { gain_mac_tap_set_gain(self.ptr.as_ptr(), gain.clamp(0.0, 1.0)) };
    }

    pub fn output_device_id(&self) -> u32 {
        unsafe { gain_mac_tap_output_device(self.ptr.as_ptr()) }
    }

    pub fn aggregate_device_id(&self) -> u32 {
        unsafe { gain_mac_tap_aggregate_device_id(self.ptr.as_ptr()) }
    }
}

impl Drop for TapHandle {
    fn drop(&mut self) {
        unsafe { gain_mac_tap_destroy(self.ptr.as_ptr()) };
    }
}

/// Formats a CoreAudio `OSStatus` as a FourCC string when printable, or signed integer otherwise.
pub fn format_osstatus(status: i32) -> String {
    let bytes = status.to_be_bytes();
    if bytes.iter().all(|b| (0x20..=0x7e).contains(b)) {
        format!(
            "'{}' ({status})",
            std::str::from_utf8(&bytes).unwrap_or("????")
        )
    } else {
        status.to_string()
    }
}
