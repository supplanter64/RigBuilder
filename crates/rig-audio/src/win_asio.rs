//! Native synchronous full-duplex Windows ASIO 2.3 audio backend (zero external SDK required).
//!
//! Discovers installed 64-bit ASIO COM drivers from `HKLM\SOFTWARE\ASIO`, opens a single
//! synchronous `bufferSwitch` callback running `DspGraph::process()` directly between ASIO
//! input and output buffers with ZERO intermediate ring buffer (~2.7-5.3 ms round-trip at
//! 64-128 samples @ 48 kHz).

#![cfg(target_os = "windows")]

use crate::audio::{promote_audio_thread_rt, AudioDeviceInfo, AudioEngineHandle, AudioStreamConfig};
use crate::test_guitar::{CustomWavClip, TestGuitarStyle, TestGuitarSynth};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use rig_dsp::{DspCommand, DspGraph, SharedTelemetry};
use rtrb::{Producer, RingBuffer};
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

// ---- Windows Registry & COM FFI (advapi32 + ole32 + user32, always linked on MSVC) ----

type HKEY = *mut c_void;
type HWND = *mut c_void;
type HRESULT = i32;

const HKEY_CLASSES_ROOT: HKEY = 0x8000_0000usize as HKEY;
const HKEY_LOCAL_MACHINE: HKEY = 0x8000_0002usize as HKEY;
const KEY_READ: u32 = 0x0002_0019;
const ERROR_SUCCESS: i32 = 0;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const CLSCTX_INPROC_SERVER: u32 = 0x1;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const PM_REMOVE: u32 = 0x0001;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
#[derive(Default)]
struct WinMsg {
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hkey: HKEY,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut HKEY,
    ) -> i32;
    fn RegEnumKeyExW(
        hkey: HKEY,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_len: *mut u32,
        last_write: *mut c_void,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: HKEY,
        value_name: *const u16,
        reserved: *mut u32,
        reg_type: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
    fn RegCloseKey(hkey: HKEY) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> HRESULT;
    fn CoUninitialize();
    fn CLSIDFromString(lpsz: *const u16, pclsid: *mut Guid) -> HRESULT;
    fn CoCreateInstance(
        rclsid: *const Guid,
        outer: *mut c_void,
        clsctx: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> HRESULT;
}

#[link(name = "user32")]
extern "system" {
    fn GetDesktopWindow() -> HWND;
    fn PeekMessageW(
        msg: *mut WinMsg,
        hwnd: HWND,
        filter_min: u32,
        filter_max: u32,
        remove: u32,
    ) -> i32;
    fn TranslateMessage(msg: *const WinMsg) -> i32;
    fn DispatchMessageW(msg: *const WinMsg) -> isize;
}

// ---- ASIO 2.3 Binary Interface (`#pragma pack(push, 4)` on Windows) ----

const ASE_OK: i32 = 0;
const ASE_SUCCESS: i32 = 0x3f48_47a0;

// ASIOSampleType values
const ASIO_ST_INT16_MSB: i32 = 0;
const ASIO_ST_INT24_MSB: i32 = 1;
const ASIO_ST_INT32_MSB: i32 = 2;
const ASIO_ST_FLOAT32_MSB: i32 = 3;
const ASIO_ST_INT16_LSB: i32 = 16;
const ASIO_ST_INT24_LSB: i32 = 17;
const ASIO_ST_INT32_LSB: i32 = 18;
const ASIO_ST_FLOAT32_LSB: i32 = 19;
const ASIO_ST_FLOAT64_LSB: i32 = 20;
const ASIO_ST_INT32_LSB16: i32 = 21;
const ASIO_ST_INT32_LSB18: i32 = 22;
const ASIO_ST_INT32_LSB20: i32 = 23;
const ASIO_ST_INT32_LSB24: i32 = 24;

// asioMessage selectors
const K_ASIO_SELECTOR_SUPPORTED: i32 = 1;
const K_ASIO_ENGINE_VERSION: i32 = 2;
const K_ASIO_RESET_REQUEST: i32 = 3;
const K_ASIO_BUFFER_SIZE_CHANGE: i32 = 4;
const K_ASIO_RESYNC_REQUEST: i32 = 5;
const K_ASIO_LATENCIES_CHANGED: i32 = 6;
const K_ASIO_SUPPORTS_TIME_INFO: i32 = 7;

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct AsioBufferInfo {
    is_input: i32,
    channel_num: i32,
    buffers: [*mut c_void; 2],
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct AsioChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    channel_group: i32,
    sample_type: i32,
    name: [u8; 32],
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct AsioCallbacks {
    buffer_switch: extern "C" fn(double_buffer_index: i32, direct_process: i32),
    sample_rate_did_change: extern "C" fn(s_rate: f64),
    asio_message: extern "C" fn(selector: i32, value: i32, message: *mut c_void, opt: *mut f64) -> i32,
    buffer_switch_time_info: extern "C" fn(
        params: *mut c_void,
        double_buffer_index: i32,
        direct_process: i32,
    ) -> *mut c_void,
}

/// Exact 24-slot COM vtable for ASIO 2.3 `IASIO` (IUnknown + 21 IASIO methods).
/// On Win64 (`x86_64` and `aarch64`), COM/thiscall uses the unified Win64 calling convention.
#[repr(C)]
struct IAsioVtbl {
    // IUnknown (0..2)
    query_interface: unsafe extern "system" fn(*mut IAsio, *const Guid, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut IAsio) -> u32,
    release: unsafe extern "system" fn(*mut IAsio) -> u32,
    // IASIO (3..23)
    init: unsafe extern "system" fn(*mut IAsio, sys_handle: *mut c_void) -> i32,
    get_driver_name: unsafe extern "system" fn(*mut IAsio, name: *mut c_char),
    get_driver_version: unsafe extern "system" fn(*mut IAsio) -> i32,
    get_error_message: unsafe extern "system" fn(*mut IAsio, string: *mut c_char),
    start: unsafe extern "system" fn(*mut IAsio) -> i32,
    stop: unsafe extern "system" fn(*mut IAsio) -> i32,
    get_channels: unsafe extern "system" fn(*mut IAsio, num_in: *mut i32, num_out: *mut i32) -> i32,
    get_latencies: unsafe extern "system" fn(*mut IAsio, in_lat: *mut i32, out_lat: *mut i32) -> i32,
    get_buffer_size: unsafe extern "system" fn(
        *mut IAsio,
        min_size: *mut i32,
        max_size: *mut i32,
        preferred_size: *mut i32,
        granularity: *mut i32,
    ) -> i32,
    can_sample_rate: unsafe extern "system" fn(*mut IAsio, sample_rate: f64) -> i32,
    get_sample_rate: unsafe extern "system" fn(*mut IAsio, sample_rate: *mut f64) -> i32,
    set_sample_rate: unsafe extern "system" fn(*mut IAsio, sample_rate: f64) -> i32,
    get_clock_sources: unsafe extern "system" fn(*mut IAsio, clocks: *mut c_void, num_sources: *mut i32) -> i32,
    set_clock_source: unsafe extern "system" fn(*mut IAsio, reference: i32) -> i32,
    get_sample_position: unsafe extern "system" fn(*mut IAsio, s_pos: *mut i64, t_stamp: *mut i64) -> i32,
    get_channel_info: unsafe extern "system" fn(*mut IAsio, info: *mut AsioChannelInfo) -> i32,
    create_buffers: unsafe extern "system" fn(
        *mut IAsio,
        buffer_infos: *mut AsioBufferInfo,
        num_channels: i32,
        buffer_size: i32,
        callbacks: *const AsioCallbacks,
    ) -> i32,
    dispose_buffers: unsafe extern "system" fn(*mut IAsio) -> i32,
    control_panel: unsafe extern "system" fn(*mut IAsio) -> i32,
    future: unsafe extern "system" fn(*mut IAsio, selector: i32, opt: *mut c_void) -> i32,
    output_ready: unsafe extern "system" fn(*mut IAsio) -> i32,
}

#[repr(C)]
struct IAsio {
    vtbl: *const IAsioVtbl,
}

#[derive(Debug, Clone)]
pub struct AsioDriverEntry {
    pub name: String,
    pub clsid_str: String,
}

fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_reg_string(hkey: HKEY, value_name: &str) -> Option<String> {
    let wname = to_wide_z(value_name);
    let mut reg_type: u32 = 0;
    let mut data_len: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            wname.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut data_len,
        )
    };
    if rc != ERROR_SUCCESS || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ) || data_len < 2 {
        return None;
    }
    let mut buf = vec![0u16; (data_len as usize + 1) / 2];
    let mut len2 = (buf.len() * 2) as u32;
    let rc2 = unsafe {
        RegQueryValueExW(
            hkey,
            wname.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut u8,
            &mut len2,
        )
    };
    if rc2 != ERROR_SUCCESS {
        return None;
    }
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..nul]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn has_inproc_server(clsid_str: &str) -> bool {
    let sub = to_wide_z(&format!("CLSID\\{}\\InprocServer32", clsid_str));
    let mut h: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CLASSES_ROOT, sub.as_ptr(), 0, KEY_READ, &mut h) };
    if rc == ERROR_SUCCESS && !h.is_null() {
        unsafe { RegCloseKey(h) };
        true
    } else {
        false
    }
}

/// Discover installed 64-bit Windows ASIO drivers from `HKLM\SOFTWARE\ASIO` without loading DLLs.
pub fn discover_asio_drivers() -> Vec<AsioDriverEntry> {
    let mut out = Vec::new();
    let root_path = to_wide_z("SOFTWARE\\ASIO");
    let mut h_root: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, root_path.as_ptr(), 0, KEY_READ, &mut h_root) };
    if rc != ERROR_SUCCESS || h_root.is_null() {
        return out;
    }

    let mut idx: u32 = 0;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        let er = unsafe {
            RegEnumKeyExW(
                h_root,
                idx,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if er != ERROR_SUCCESS {
            break;
        }
        idx += 1;
        let subkey_name = String::from_utf16_lossy(&name_buf[..name_len as usize])
            .trim()
            .to_string();
        if subkey_name.is_empty() {
            continue;
        }
        let wsub = to_wide_z(&subkey_name);
        let mut h_sub: HKEY = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(h_root, wsub.as_ptr(), 0, KEY_READ, &mut h_sub) } == ERROR_SUCCESS
            && !h_sub.is_null()
        {
            if let Some(clsid_str) = read_reg_string(h_sub, "CLSID") {
                if has_inproc_server(&clsid_str) {
                    let desc =
                        read_reg_string(h_sub, "Description").unwrap_or_else(|| subkey_name.clone());
                    if !out.iter().any(|e: &AsioDriverEntry| e.name.eq_ignore_ascii_case(&desc)) {
                        out.push(AsioDriverEntry {
                            name: desc,
                            clsid_str,
                        });
                    }
                }
            }
            unsafe { RegCloseKey(h_sub) };
        }
    }
    unsafe { RegCloseKey(h_root) };
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

pub fn enumerate_asio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let drivers = discover_asio_drivers();
    let mut inputs = Vec::with_capacity(drivers.len());
    let mut outputs = Vec::with_capacity(drivers.len());
    for (i, d) in drivers.into_iter().enumerate() {
        let tagged = format!("ASIO: {}", d.name);
        inputs.push(AudioDeviceInfo {
            name: tagged.clone(),
            channels: 2,
            is_default: i == 0,
            supported_sample_rates: vec![44100, 48000, 88200, 96000],
        });
        outputs.push(AudioDeviceInfo {
            name: tagged,
            channels: 2,
            is_default: i == 0,
            supported_sample_rates: vec![44100, 48000, 88200, 96000],
        });
    }
    (inputs, outputs)
}

pub fn extract_asio_driver_name(device_name: &str) -> Option<&str> {
    device_name.strip_prefix("ASIO: ").map(|s| s.trim()).filter(|s| !s.is_empty())
}

// ---- Sample format conversion (zero-alloc on RT callback) ----

#[inline]
unsafe fn read_asio_channel(src: *const c_void, sample_type: i32, dst: &mut [f32]) {
    if src.is_null() {
        dst.fill(0.0);
        return;
    }
    let n = dst.len();
    match sample_type {
        ASIO_ST_INT32_LSB => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 2_147_483_648.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_FLOAT32_LSB => {
            let s = std::slice::from_raw_parts(src as *const f32, n);
            dst.copy_from_slice(s);
        }
        ASIO_ST_INT24_LSB => {
            let b = std::slice::from_raw_parts(src as *const u8, n * 3);
            const SCALE: f32 = 1.0 / 8_388_608.0;
            for i in 0..n {
                let o = i * 3;
                let v = ((b[o] as i32) | ((b[o + 1] as i32) << 8) | ((b[o + 2] as i32) << 16))
                    << 8
                    >> 8;
                dst[i] = v as f32 * SCALE;
            }
        }
        ASIO_ST_INT16_LSB => {
            let s = std::slice::from_raw_parts(src as *const i16, n);
            const SCALE: f32 = 1.0 / 32_768.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_FLOAT64_LSB => {
            let s = std::slice::from_raw_parts(src as *const f64, n);
            for i in 0..n {
                dst[i] = s[i] as f32;
            }
        }
        ASIO_ST_INT32_LSB16 => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 32_768.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_INT32_LSB18 => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 131_072.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_INT32_LSB20 => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 524_288.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_INT32_LSB24 => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 8_388_608.0;
            for i in 0..n {
                dst[i] = s[i] as f32 * SCALE;
            }
        }
        ASIO_ST_INT32_MSB => {
            let s = std::slice::from_raw_parts(src as *const i32, n);
            const SCALE: f32 = 1.0 / 2_147_483_648.0;
            for i in 0..n {
                dst[i] = i32::from_be(s[i]) as f32 * SCALE;
            }
        }
        ASIO_ST_INT24_MSB => {
            let b = std::slice::from_raw_parts(src as *const u8, n * 3);
            const SCALE: f32 = 1.0 / 8_388_608.0;
            for i in 0..n {
                let o = i * 3;
                let v = (((b[o] as i32) << 16) | ((b[o + 1] as i32) << 8) | (b[o + 2] as i32))
                    << 8
                    >> 8;
                dst[i] = v as f32 * SCALE;
            }
        }
        ASIO_ST_INT16_MSB => {
            let s = std::slice::from_raw_parts(src as *const i16, n);
            const SCALE: f32 = 1.0 / 32_768.0;
            for i in 0..n {
                dst[i] = i16::from_be(s[i]) as f32 * SCALE;
            }
        }
        ASIO_ST_FLOAT32_MSB => {
            let s = std::slice::from_raw_parts(src as *const u32, n);
            for i in 0..n {
                dst[i] = f32::from_bits(u32::from_be(s[i]));
            }
        }
        _ => dst.fill(0.0),
    }
}

#[inline]
unsafe fn write_asio_channel(dst: *mut c_void, sample_type: i32, src: &[f32]) {
    if dst.is_null() {
        return;
    }
    let n = src.len();
    match sample_type {
        ASIO_ST_INT32_LSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            const SCALE: f32 = 2_147_483_520.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * SCALE) as i32;
            }
        }
        ASIO_ST_FLOAT32_LSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut f32, n);
            for i in 0..n {
                d[i] = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
            }
        }
        ASIO_ST_INT24_LSB => {
            let b = std::slice::from_raw_parts_mut(dst as *mut u8, n * 3);
            const SCALE: f32 = 8_388_607.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                let v = (x * SCALE) as i32;
                let o = i * 3;
                b[o] = (v & 0xff) as u8;
                b[o + 1] = ((v >> 8) & 0xff) as u8;
                b[o + 2] = ((v >> 16) & 0xff) as u8;
            }
        }
        ASIO_ST_INT16_LSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i16, n);
            const SCALE: f32 = 32_767.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * SCALE) as i16;
            }
        }
        ASIO_ST_FLOAT64_LSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut f64, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = x as f64;
            }
        }
        ASIO_ST_INT32_LSB16 => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * 32_767.0) as i32;
            }
        }
        ASIO_ST_INT32_LSB18 => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * 131_071.0) as i32;
            }
        }
        ASIO_ST_INT32_LSB20 => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * 524_287.0) as i32;
            }
        }
        ASIO_ST_INT32_LSB24 => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = (x * 8_388_607.0) as i32;
            }
        }
        ASIO_ST_INT32_MSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i32, n);
            const SCALE: f32 = 2_147_483_520.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = ((x * SCALE) as i32).to_be();
            }
        }
        ASIO_ST_INT24_MSB => {
            let b = std::slice::from_raw_parts_mut(dst as *mut u8, n * 3);
            const SCALE: f32 = 8_388_607.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                let v = (x * SCALE) as i32;
                let o = i * 3;
                b[o] = ((v >> 16) & 0xff) as u8;
                b[o + 1] = ((v >> 8) & 0xff) as u8;
                b[o + 2] = (v & 0xff) as u8;
            }
        }
        ASIO_ST_INT16_MSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut i16, n);
            const SCALE: f32 = 32_767.0;
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = ((x * SCALE) as i16).to_be();
            }
        }
        ASIO_ST_FLOAT32_MSB => {
            let d = std::slice::from_raw_parts_mut(dst as *mut u32, n);
            for i in 0..n {
                let x = if src[i].is_finite() { src[i].clamp(-1.0, 1.0) } else { 0.0 };
                d[i] = x.to_bits().to_be();
            }
        }
        _ => {}
    }
}

// ---- Active synchronous ASIO callback context ----

struct AsioCallbackCtx {
    iasio: *mut IAsio,
    frames: usize,
    has_input: bool,
    in_bufs: [[*mut c_void; 2]; 2],
    in_types: [i32; 2],
    in_stereo: bool,
    out_bufs: [[*mut c_void; 2]; 2],
    out_types: [i32; 2],
    out_stereo: bool,
    supports_output_ready: bool,
    rt_promoted: bool,
    il: Vec<f32>,
    ir: Vec<f32>,
    ol: Vec<f32>,
    or_: Vec<f32>,
    graph: DspGraph,
    test_guitar: TestGuitarSynth,
    cached_wav: Option<Arc<CustomWavClip>>,
    cached_wav_gen: u64,
    rec_pl: Producer<f32>,
    rec_pr: Producer<f32>,
    handle: Arc<AudioEngineHandle>,
    in_callback: AtomicU32,
}

static ACTIVE_ASIO_CTX: AtomicPtr<AsioCallbackCtx> = AtomicPtr::new(std::ptr::null_mut());
static ASIO_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
static ASIO_OPEN_CP_REQ: AtomicBool = AtomicBool::new(false);
static ACTIVE_ASIO_DRIVER: Mutex<Option<String>> = Mutex::new(None);

extern "C" fn asio_buffer_switch(double_buffer_index: i32, _direct_process: i32) {
    let ptr = ACTIVE_ASIO_CTX.load(Ordering::Acquire);
    if ptr.is_null() {
        return;
    }
    let idx = (double_buffer_index & 1) as usize;
    unsafe {
        let ctx = &mut *ptr;
        ctx.in_callback.fetch_add(1, Ordering::AcqRel);

        if !ctx.rt_promoted {
            ctx.rt_promoted = true;
            promote_audio_thread_rt("asio", 85);
        }

        let n = ctx.frames;
        let test_on = ctx.handle.test_tone_enabled();
        if test_on {
            let style = ctx.handle.test_style();
            if style == TestGuitarStyle::CustomWav {
                let gen_now = ctx.handle.custom_wav_gen();
                if gen_now != ctx.cached_wav_gen {
                    if let Some(next_clip) = ctx.handle.try_get_custom_wav() {
                        ctx.cached_wav = next_clip;
                        ctx.cached_wav_gen = gen_now;
                        ctx.test_guitar.reset_wav_pos();
                    }
                }
                if let Some(ref clip) = ctx.cached_wav {
                    ctx.test_guitar
                        .render_wav(clip, &mut ctx.il[..n], &mut ctx.ir[..n]);
                } else {
                    ctx.il[..n].fill(0.0);
                    ctx.ir[..n].fill(0.0);
                }
            } else {
                ctx.test_guitar
                    .render(style, &mut ctx.il[..n], &mut ctx.ir[..n]);
            }
        } else {
            ctx.test_guitar.mark_stopped();
            if ctx.has_input {
                read_asio_channel(ctx.in_bufs[0][idx], ctx.in_types[0], &mut ctx.il[..n]);
                if ctx.in_stereo {
                    read_asio_channel(ctx.in_bufs[1][idx], ctx.in_types[1], &mut ctx.ir[..n]);
                } else {
                    ctx.ir[..n].copy_from_slice(&ctx.il[..n]);
                }
            } else {
                ctx.il[..n].fill(0.0);
                ctx.ir[..n].fill(0.0);
            }

            if ctx.handle.is_di_recording() {
                for i in 0..n {
                    let _ = ctx.rec_pl.push(ctx.il[i]);
                    let _ = ctx.rec_pr.push(ctx.ir[i]);
                }
            }
        }

        ctx.graph
            .process(&ctx.il[..n], &ctx.ir[..n], &mut ctx.ol[..n], &mut ctx.or_[..n]);

        write_asio_channel(ctx.out_bufs[0][idx], ctx.out_types[0], &ctx.ol[..n]);
        if ctx.out_stereo {
            write_asio_channel(ctx.out_bufs[1][idx], ctx.out_types[1], &ctx.or_[..n]);
        }

        if ctx.supports_output_ready && !ctx.iasio.is_null() {
            let vtbl = (*ctx.iasio).vtbl;
            let _ = ((*vtbl).output_ready)(ctx.iasio);
        }

        ctx.in_callback.fetch_sub(1, Ordering::Release);
    }
}

extern "C" fn asio_buffer_switch_time_info(
    params: *mut c_void,
    double_buffer_index: i32,
    direct_process: i32,
) -> *mut c_void {
    asio_buffer_switch(double_buffer_index, direct_process);
    params
}

extern "C" fn asio_sample_rate_changed(new_rate: f64) {
    warn!("ASIO driver changed sample rate to {:.0} Hz", new_rate);
    let ptr = ACTIVE_ASIO_CTX.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe {
            (*ptr).handle.mark_faulted();
        }
    }
}

extern "C" fn asio_message(
    selector: i32,
    value: i32,
    _message: *mut c_void,
    _opt: *mut f64,
) -> i32 {
    match selector {
        K_ASIO_SELECTOR_SUPPORTED => match value {
            K_ASIO_ENGINE_VERSION
            | K_ASIO_RESET_REQUEST
            | K_ASIO_BUFFER_SIZE_CHANGE
            | K_ASIO_RESYNC_REQUEST
            | K_ASIO_LATENCIES_CHANGED
            | K_ASIO_SUPPORTS_TIME_INFO => 1,
            _ => 0,
        },
        K_ASIO_ENGINE_VERSION => 2,
        K_ASIO_SUPPORTS_TIME_INFO => 1,
        K_ASIO_RESET_REQUEST | K_ASIO_BUFFER_SIZE_CHANGE => {
            warn!("ASIO driver requested reset / buffer size change (selector={})", selector);
            let ptr = ACTIVE_ASIO_CTX.load(Ordering::Acquire);
            if !ptr.is_null() {
                unsafe {
                    (*ptr).handle.mark_faulted();
                }
            }
            1
        }
        K_ASIO_RESYNC_REQUEST | K_ASIO_LATENCIES_CHANGED => 1,
        _ => 0,
    }
}

fn pick_asio_buffer_size(desired: i32, min_sz: i32, max_sz: i32, pref_sz: i32, gran: i32) -> i32 {
    if min_sz <= 0 || max_sz <= 0 {
        return pref_sz.max(32);
    }
    if min_sz == max_sz {
        return min_sz;
    }
    let clamped = desired.clamp(min_sz, max_sz);
    if gran == -1 {
        // Power-of-two buffer sizes only: pick nearest power of two in [min_sz, max_sz].
        let mut p = min_sz.max(16);
        let mut best = p;
        let mut best_diff = (p - clamped).abs();
        while p <= max_sz {
            let d = (p - clamped).abs();
            if d < best_diff {
                best = p;
                best_diff = d;
            }
            if p > max_sz / 2 {
                break;
            }
            p *= 2;
        }
        best
    } else if gran > 0 {
        let steps = ((clamped - min_sz) + gran / 2) / gran;
        (min_sz + steps * gran).clamp(min_sz, max_sz)
    } else {
        pref_sz.clamp(min_sz, max_sz)
    }
}

pub fn start_asio_duplex(
    cfg: AudioStreamConfig,
    driver_name: String,
    want_input: bool,
) -> Result<(Arc<AudioEngineHandle>, Arc<AtomicBool>, std::thread::JoinHandle<()>)> {
    let drivers = discover_asio_drivers();
    let entry = drivers
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(&driver_name))
        .ok_or_else(|| anyhow!("ASIO driver '{}' not found in Windows Registry", driver_name))?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_thread = stop_flag.clone();
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<Arc<AudioEngineHandle>>>();

    let jh = std::thread::Builder::new()
        .name("rigbuilder-win-asio".into())
        .spawn(move || {
            let _guard = ASIO_LIFECYCLE_LOCK.lock();

            let co_hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
            let co_need_uninit = co_hr >= 0;

            let mut clsid = Guid::default();
            let wclsid = to_wide_z(&entry.clsid_str);
            if unsafe { CLSIDFromString(wclsid.as_ptr(), &mut clsid) } < 0 {
                let _ = init_tx.send(Err(anyhow!(
                    "Invalid ASIO CLSID '{}' for '{}'",
                    entry.clsid_str,
                    entry.name
                )));
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                return;
            }

            let mut raw_ptr: *mut c_void = std::ptr::null_mut();
            let create_hr = unsafe {
                CoCreateInstance(
                    &clsid,
                    std::ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &clsid,
                    &mut raw_ptr,
                )
            };
            if create_hr < 0 || raw_ptr.is_null() {
                let _ = init_tx.send(Err(anyhow!(
                    "Failed to create ASIO driver '{}' (HRESULT=0x{:08X}). Is it a 64-bit ASIO driver?",
                    entry.name,
                    create_hr as u32
                )));
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                return;
            }

            let iasio = raw_ptr as *mut IAsio;
            let vtbl = unsafe { (*iasio).vtbl };

            let hwnd = unsafe { GetDesktopWindow() };
            let init_ok = unsafe { ((*vtbl).init)(iasio, hwnd) };
            if init_ok == 0 {
                let mut err_buf = [0u8; 128];
                unsafe { ((*vtbl).get_error_message)(iasio, err_buf.as_mut_ptr() as *mut c_char) };
                let nul = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
                let msg = String::from_utf8_lossy(&err_buf[..nul]).trim().to_string();
                unsafe { ((*vtbl).release)(iasio) };
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                let _ = init_tx.send(Err(anyhow!(
                    "ASIO driver '{}' init failed: {}",
                    entry.name,
                    if msg.is_empty() { "device busy or disconnected" } else { &msg }
                )));
                return;
            }

            let (mut num_in, mut num_out) = (0i32, 0i32);
            let ch_rc = unsafe { ((*vtbl).get_channels)(iasio, &mut num_in, &mut num_out) };
            if ch_rc != ASE_OK || num_out <= 0 {
                unsafe { ((*vtbl).release)(iasio) };
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                let _ = init_tx.send(Err(anyhow!(
                    "ASIO driver '{}' reported no output channels (rc={}, in={}, out={})",
                    entry.name, ch_rc, num_in, num_out
                )));
                return;
            }

            // Configure sample rate (prefer requested, fall back to driver's active rate).
            let req_sr = cfg.sample_rate.max(44100) as f64;
            if unsafe { ((*vtbl).can_sample_rate)(iasio, req_sr) } == ASE_OK {
                let _ = unsafe { ((*vtbl).set_sample_rate)(iasio, req_sr) };
            }
            let mut active_sr = req_sr;
            if unsafe { ((*vtbl).get_sample_rate)(iasio, &mut active_sr) } != ASE_OK
                || !active_sr.is_finite()
                || active_sr < 8000.0
            {
                active_sr = req_sr;
            }
            let sample_rate = active_sr.round() as u32;

            // Choose buffer size (prefer user's requested size within driver constraints, fallback to preferred).
            let (mut min_sz, mut max_sz, mut pref_sz, mut gran) = (0i32, 0i32, 128i32, 0i32);
            let _ = unsafe {
                ((*vtbl).get_buffer_size)(iasio, &mut min_sz, &mut max_sz, &mut pref_sz, &mut gran)
            };
            let chosen_sz =
                pick_asio_buffer_size(cfg.buffer_size.clamp(32, 1024) as i32, min_sz, max_sz, pref_sz, gran);

            let has_input = want_input && num_in > 0;
            let in_ch_l = (cfg.input_channel as i32).min(num_in.saturating_sub(1)).max(0);
            let in_stereo = has_input && (in_ch_l + 1) < num_in;
            let out_stereo = num_out >= 2;

            let mut buf_infos: Vec<AsioBufferInfo> = Vec::with_capacity(4);
            let mut in_idx_l = None;
            let mut in_idx_r = None;
            if has_input {
                in_idx_l = Some(buf_infos.len());
                buf_infos.push(AsioBufferInfo {
                    is_input: 1,
                    channel_num: in_ch_l,
                    buffers: [std::ptr::null_mut(); 2],
                });
                if in_stereo {
                    in_idx_r = Some(buf_infos.len());
                    buf_infos.push(AsioBufferInfo {
                        is_input: 1,
                        channel_num: in_ch_l + 1,
                        buffers: [std::ptr::null_mut(); 2],
                    });
                }
            }
            let out_idx_l = buf_infos.len();
            buf_infos.push(AsioBufferInfo {
                is_input: 0,
                channel_num: 0,
                buffers: [std::ptr::null_mut(); 2],
            });
            let out_idx_r = if out_stereo {
                let idx = buf_infos.len();
                buf_infos.push(AsioBufferInfo {
                    is_input: 0,
                    channel_num: 1,
                    buffers: [std::ptr::null_mut(); 2],
                });
                Some(idx)
            } else {
                None
            };

            let callbacks = AsioCallbacks {
                buffer_switch: asio_buffer_switch,
                sample_rate_did_change: asio_sample_rate_changed,
                asio_message,
                buffer_switch_time_info: asio_buffer_switch_time_info,
            };

            let mut active_buf_size = chosen_sz;
            let mut cb_rc = unsafe {
                ((*vtbl).create_buffers)(
                    iasio,
                    buf_infos.as_mut_ptr(),
                    buf_infos.len() as i32,
                    active_buf_size,
                    &callbacks,
                )
            };
            if cb_rc != ASE_OK && pref_sz > 0 && pref_sz != active_buf_size {
                warn!(
                    "ASIO '{}' rejected buffer size {} (rc={}); retrying driver preferred size {}",
                    entry.name, active_buf_size, cb_rc, pref_sz
                );
                active_buf_size = pref_sz;
                cb_rc = unsafe {
                    ((*vtbl).create_buffers)(
                        iasio,
                        buf_infos.as_mut_ptr(),
                        buf_infos.len() as i32,
                        active_buf_size,
                        &callbacks,
                    )
                };
            }
            if cb_rc != ASE_OK {
                unsafe { ((*vtbl).release)(iasio) };
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                let _ = init_tx.send(Err(anyhow!(
                    "ASIO '{}' createBuffers({}) failed (rc={})",
                    entry.name, active_buf_size, cb_rc
                )));
                return;
            }

            let query_sample_type = |is_input: bool, ch: i32| -> i32 {
                let mut info = AsioChannelInfo {
                    channel: ch,
                    is_input: if is_input { 1 } else { 0 },
                    is_active: 0,
                    channel_group: 0,
                    sample_type: ASIO_ST_INT32_LSB,
                    name: [0u8; 32],
                };
                if unsafe { ((*vtbl).get_channel_info)(iasio, &mut info) } == ASE_OK {
                    info.sample_type
                } else {
                    ASIO_ST_INT32_LSB
                }
            };

            let in_types = [
                if has_input { query_sample_type(true, in_ch_l) } else { ASIO_ST_INT32_LSB },
                if in_stereo { query_sample_type(true, in_ch_l + 1) } else { ASIO_ST_INT32_LSB },
            ];
            let out_types = [
                query_sample_type(false, 0),
                if out_stereo { query_sample_type(false, 1) } else { ASIO_ST_INT32_LSB },
            ];

            let (mut in_lat, mut out_lat) = (active_buf_size, active_buf_size);
            let _ = unsafe { ((*vtbl).get_latencies)(iasio, &mut in_lat, &mut out_lat) };
            let total_lat_frames = (in_lat.max(0) + out_lat.max(0)).max(active_buf_size * 2);
            let approx_periods = ((total_lat_frames as f32) / (active_buf_size.max(1) as f32))
                .round()
                .clamp(2.0, 8.0) as u32;

            let or_rc = unsafe { ((*vtbl).output_ready)(iasio) };
            let supports_output_ready = or_rc == ASE_OK || or_rc == ASE_SUCCESS;

            let frames = active_buf_size.max(16) as usize;
            let (cmd_tx, cmd_rx) = RingBuffer::<DspCommand>::new(256);
            let (rec_pl, rec_cl) = RingBuffer::<f32>::new(32768);
            let (rec_pr, rec_cr) = RingBuffer::<f32>::new(32768);
            let telemetry = Arc::new(SharedTelemetry::default());
            let handle = Arc::new(AudioEngineHandle::new_with(
                cmd_tx,
                telemetry.clone(),
                sample_rate,
                frames as u32,
                approx_periods,
                true,
                (rec_cl, rec_cr),
            ));
            handle.set_latency_frames(total_lat_frames as u32);

            let mut in_bufs = [[std::ptr::null_mut(); 2]; 2];
            if let Some(i) = in_idx_l {
                in_bufs[0] = buf_infos[i].buffers;
            }
            if let Some(i) = in_idx_r {
                in_bufs[1] = buf_infos[i].buffers;
            }
            let mut out_bufs = [[std::ptr::null_mut(); 2]; 2];
            out_bufs[0] = buf_infos[out_idx_l].buffers;
            if let Some(i) = out_idx_r {
                out_bufs[1] = buf_infos[i].buffers;
            }

            let graph = DspGraph::new(sample_rate as f32, frames.max(2048), cmd_rx, telemetry);
            let ctx = Box::new(AsioCallbackCtx {
                iasio,
                frames,
                has_input,
                in_bufs,
                in_types,
                in_stereo,
                out_bufs,
                out_types,
                out_stereo,
                supports_output_ready,
                rt_promoted: false,
                il: vec![0.0; frames],
                ir: vec![0.0; frames],
                ol: vec![0.0; frames],
                or_: vec![0.0; frames],
                graph,
                test_guitar: TestGuitarSynth::new(sample_rate as f32),
                cached_wav: None,
                cached_wav_gen: 0,
                rec_pl,
                rec_pr,
                handle: handle.clone(),
                in_callback: AtomicU32::new(0),
            });
            let ctx_ptr = Box::into_raw(ctx);
            ACTIVE_ASIO_CTX.store(ctx_ptr, Ordering::Release);

            let start_rc = unsafe { ((*vtbl).start)(iasio) };
            if start_rc != ASE_OK {
                ACTIVE_ASIO_CTX.store(std::ptr::null_mut(), Ordering::SeqCst);
                unsafe {
                    let _ = ((*vtbl).dispose_buffers)(iasio);
                    let _ = ((*vtbl).release)(iasio);
                    drop(Box::from_raw(ctx_ptr));
                }
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                let _ = init_tx.send(Err(anyhow!(
                    "ASIO '{}' start() failed (rc={})",
                    entry.name, start_rc
                )));
                return;
            }

            info!(
                "Native Windows ASIO started: '{}' ({} in / {} out @ {} Hz, {} smp, hw latency {}+{} smp = {:.1} ms, fmt in={}/out={})",
                entry.name,
                num_in,
                num_out,
                sample_rate,
                frames,
                in_lat,
                out_lat,
                (total_lat_frames as f32 / sample_rate as f32) * 1000.0,
                in_types[0],
                out_types[0],
            );

            let _ = init_tx.send(Ok(handle.clone()));
            *ACTIVE_ASIO_DRIVER.lock() = Some(entry.name.clone());
            ASIO_OPEN_CP_REQ.store(false, Ordering::Release);

            // Pump STA Win32 messages cleanly while streaming (required by some ASIO drivers).
            while !stop_thread.load(Ordering::Acquire) && !handle.is_faulted() {
                if ASIO_OPEN_CP_REQ.swap(false, Ordering::AcqRel) {
                    let cp_rc = unsafe { ((*vtbl).control_panel)(iasio) };
                    info!("ASIO '{}' controlPanel() returned rc={}", entry.name, cp_rc);
                }
                let mut msg = WinMsg::default();
                while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            *ACTIVE_ASIO_DRIVER.lock() = None;

            // Clean, race-free shutdown: stop driver, detach callback pointer, wait for any in-flight callback, dispose & release.
            unsafe {
                let _ = ((*vtbl).stop)(iasio);
            }
            ACTIVE_ASIO_CTX.store(std::ptr::null_mut(), Ordering::SeqCst);
            let wait_deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while unsafe { (*ctx_ptr).in_callback.load(Ordering::Acquire) } > 0
                && std::time::Instant::now() < wait_deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            unsafe {
                let _ = ((*vtbl).dispose_buffers)(iasio);
                let _ = ((*vtbl).release)(iasio);
                drop(Box::from_raw(ctx_ptr));
            }
            handle.set_stopped();
            if co_need_uninit {
                unsafe { CoUninitialize() };
            }
            info!("Native Windows ASIO stopped cleanly: '{}'", entry.name);
        })?;

    let handle = match init_rx.recv_timeout(std::time::Duration::from_secs(8)) {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            stop_flag.store(true, Ordering::Release);
            let _ = jh.join();
            return Err(e);
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            return Err(anyhow!("Timed out starting ASIO driver '{}'", driver_name));
        }
    };

    Ok((handle, stop_flag, jh))
}

/// Open the native Windows ASIO Control Panel (`IASIO::controlPanel()`) for the currently
/// running ASIO driver (dispatched onto its active COM STA thread) or, if no ASIO stream is
/// running, temporarily instantiate the requested ASIO driver to open its panel.
pub fn open_asio_control_panel(driver_name: Option<&str>) -> Result<()> {
    let clean_req = driver_name
        .and_then(|s| extract_asio_driver_name(s).or_else(|| {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t) }
        }));

    if !ACTIVE_ASIO_CTX.load(Ordering::Acquire).is_null() {
        let active_name = ACTIVE_ASIO_DRIVER.lock().clone();
        if clean_req.is_none()
            || active_name
                .as_deref()
                .zip(clean_req)
                .map(|(a, b)| a.eq_ignore_ascii_case(b))
                .unwrap_or(false)
        {
            ASIO_OPEN_CP_REQ.store(true, Ordering::Release);
            return Ok(());
        }
    }

    let target = clean_req
        .map(String::from)
        .or_else(|| discover_asio_drivers().into_iter().next().map(|d| d.name))
        .ok_or_else(|| anyhow!("No 64-bit Windows ASIO driver found"))?;

    let entry = discover_asio_drivers()
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(&target))
        .ok_or_else(|| anyhow!("ASIO driver '{}' not found in Windows Registry", target))?;

    let (tx, rx) = std::sync::mpsc::channel::<Result<()>>();
    std::thread::Builder::new()
        .name("rigbuilder-asio-panel".into())
        .spawn(move || {
            let _guard = ASIO_LIFECYCLE_LOCK.lock();
            let co_hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
            let co_need_uninit = co_hr >= 0;

            let mut clsid = Guid::default();
            let wclsid = to_wide_z(&entry.clsid_str);
            if unsafe { CLSIDFromString(wclsid.as_ptr(), &mut clsid) } < 0 {
                let _ = tx.send(Err(anyhow!("Invalid ASIO CLSID for '{}'", entry.name)));
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                return;
            }

            let mut raw_ptr: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                CoCreateInstance(
                    &clsid,
                    std::ptr::null_mut(),
                    CLSCTX_INPROC_SERVER,
                    &clsid,
                    &mut raw_ptr,
                )
            };
            if hr < 0 || raw_ptr.is_null() {
                let _ = tx.send(Err(anyhow!(
                    "Failed to open ASIO driver '{}' (HRESULT=0x{:08X})",
                    entry.name,
                    hr as u32
                )));
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                return;
            }

            let iasio = raw_ptr as *mut IAsio;
            let vtbl = unsafe { (*iasio).vtbl };
            let hwnd = unsafe { GetDesktopWindow() };
            if unsafe { ((*vtbl).init)(iasio, hwnd) } == 0 {
                unsafe { ((*vtbl).release)(iasio) };
                if co_need_uninit {
                    unsafe { CoUninitialize() };
                }
                let _ = tx.send(Err(anyhow!(
                    "ASIO driver '{}' init failed (device busy or disconnected)",
                    entry.name
                )));
                return;
            }

            let _ = tx.send(Ok(()));
            let cp_rc = unsafe { ((*vtbl).control_panel)(iasio) };
            info!("Standalone ASIO '{}' controlPanel() returned rc={}", entry.name, cp_rc);
            // Pump briefly in case the driver spawned a modeless dialog on this thread.
            for _ in 0..20 {
                let mut msg = WinMsg::default();
                while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            unsafe { ((*vtbl).release)(iasio) };
            if co_need_uninit {
                unsafe { CoUninitialize() };
            }
        })?;

    rx.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or_else(|_| Err(anyhow!("Timed out opening ASIO Control Panel")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asio_abi_struct_sizes() {
        assert_eq!(std::mem::size_of::<AsioBufferInfo>(), 24);
        assert_eq!(std::mem::size_of::<AsioChannelInfo>(), 52);
        assert_eq!(std::mem::size_of::<AsioCallbacks>(), 32);
    }

    #[test]
    fn buffer_size_selection_rules() {
        // Power-of-two driver (granularity == -1)
        assert_eq!(pick_asio_buffer_size(128, 32, 2048, 256, -1), 128);
        assert_eq!(pick_asio_buffer_size(100, 32, 2048, 256, -1), 128);
        assert_eq!(pick_asio_buffer_size(16, 32, 2048, 256, -1), 32);
        // Linear granularity driver (steps of 32)
        assert_eq!(pick_asio_buffer_size(128, 32, 1024, 256, 32), 128);
        assert_eq!(pick_asio_buffer_size(140, 32, 1024, 256, 32), 128);
        assert_eq!(pick_asio_buffer_size(150, 32, 1024, 256, 32), 160);
        // Fixed buffer driver (min == max)
        assert_eq!(pick_asio_buffer_size(64, 128, 128, 128, 0), 128);
        // Driver controlled via control panel (gran == 0)
        assert_eq!(pick_asio_buffer_size(64, 32, 1024, 256, 0), 256);
    }

    #[test]
    fn extract_asio_name_helper() {
        assert_eq!(extract_asio_driver_name("ASIO: Focusrite USB ASIO"), Some("Focusrite USB ASIO"));
        assert_eq!(extract_asio_driver_name("ASIO:   "), None);
        assert_eq!(extract_asio_driver_name("Speakers (Realtek)"), None);
    }
}
