//! Native AMD Radeon Anti-Lag 2.0 SDK (`ffx_antilag2_dx12.h`, MIT License) integration.
//!
//! Zero external DLLs to redistribute: on AMD GPUs (`vendor_id == 0x1002`), queries the already
//! loaded AMD Adrenalin D3D12 driver (`amdxc64.dll!AmdExtD3DCreateInterface`) for
//! `IAmdExtAntiLagApi` (`{44085fbe-e839-40c5-bf38-0ebc5ab4d0a6}`).
//!
//! Architecture rules:
//! - **Zero overhead when OFF (default)**: never calls into `amdxc64.dll` unless explicitly enabled.
//! - **Strict mutual exclusion**: automatically suppressed whenever Intel XeSS-FG (which requires
//!   Intel XeLL) or NVIDIA Streamline is active.
//! - **AMD FSR FG cooperation**: calls `MarkEndOfFrameRendering` after main GPU submit and
//!   `SetFrameGenFrameType(true/false)` before each explicit interpolated/real `Present`.

#![allow(non_snake_case)]

use crate::safety;
use parking_lot::Mutex;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::{GUID, Interface};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

pub const AMD_VENDOR_ID: u32 = 0x1002;

/// `MIDL_INTERFACE("44085fbe-e839-40c5-bf38-0ebc5ab4d0a6") IAmdExtAntiLagApi`
const IID_AMD_EXT_ANTI_LAG_API: GUID = GUID::from_values(
    0x4408_5fbe,
    0xe839,
    0x40c5,
    [0xbf, 0x38, 0x0e, 0xbc, 0x5a, 0xb4, 0xd0, 0xa6],
);

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;

const MODE_ENABLED: u32 = 1;
const MODE_DISABLED: u32 = 2;

const FLAG_SIGNAL_FG_FRAME_TYPE: u32 = 1 << 2;
const FLAG_IS_INTERPOLATED_FRAME: u32 = 1 << 3;
const FLAG_SIGNAL_END_OF_FRAME_IDX: u32 = 1 << 5;

#[repr(C)]
#[derive(Clone, Copy)]
struct ApiDataV1 {
    ui_size: u32,
    ui_version: u32,
    e_mode: u32,
    s_control_str: *const c_char,
    ui_control_str_len: u32,
    max_fps: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ApiDataV2 {
    ui_size: u32,
    ui_version: u32,
    flags: u32,
    ii_frame_idx: u64,
    uii_reserved: [u64; 19],
}

#[repr(C)]
struct IAmdExtAntiLagApiVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    update_anti_lag_state: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
}

#[repr(C)]
struct IAmdExtAntiLagApi {
    vtbl: *const IAmdExtAntiLagApiVtbl,
}

type FnAmdExtD3dCreateInterface =
    unsafe extern "C" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AntiLag2Unavail {
    None = 0,
    NotAmd = 1,
    Warp = 2,
    DriverUnsupported = 3,
}

struct AntiLag2State {
    api: *mut IAmdExtAntiLagApi,
    enabled: bool,
    max_fps: u32,
}
unsafe impl Send for AntiLag2State {}

static GPU_VENDOR_ID: AtomicU32 = AtomicU32::new(0);
static GPU_IS_WARP: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIMITING_FPS: AtomicBool = AtomicBool::new(false);
static UNAVAIL: AtomicU32 = AtomicU32::new(AntiLag2Unavail::None as u32);
static INIT_ATTEMPTED: AtomicBool = AtomicBool::new(false);

static STAT_UPDATES: AtomicU64 = AtomicU64::new(0);
static STAT_EOF_MARKS: AtomicU64 = AtomicU64::new(0);
static STAT_FG_TYPE_MARKS: AtomicU64 = AtomicU64::new(0);

static STATE: Mutex<Option<AntiLag2State>> = Mutex::new(None);

pub fn boot(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    GPU_VENDOR_ID.store(vendor_id, Ordering::Release);
    GPU_IS_WARP.store(is_warp, Ordering::Release);
    if is_warp {
        UNAVAIL.store(AntiLag2Unavail::Warp as u32, Ordering::Release);
        return;
    }
    if vendor_id != AMD_VENDOR_ID {
        UNAVAIL.store(AntiLag2Unavail::NotAmd as u32, Ordering::Release);
        return;
    }
    if crate::blackbox::is_prewarm_mode() {
        return;
    }
    let env_al2 = std::env::var("GTA6_ANTILAG2")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
        || std::env::var("GTA6_LOW_LATENCY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "antilag2" | "al2" | "anti_lag_2"));
    let cfg_al2 = crate::pc_settings::low_latency_mode_from_settings() == Some(3);
    if env_al2 || cfg_al2 {
        REQUESTED.store(true, Ordering::Release);
    }
    if REQUESTED.load(Ordering::Acquire) {
        let _ = ensure_initialized(device);
    }
}

#[inline]
pub fn is_amd_gpu() -> bool {
    GPU_VENDOR_ID.load(Ordering::Acquire) == AMD_VENDOR_ID
}

#[inline]
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

#[inline]
pub fn limits_fps() -> bool {
    LIMITING_FPS.load(Ordering::Acquire)
}

pub fn selectable() -> (bool, AntiLag2Unavail) {
    if GPU_IS_WARP.load(Ordering::Acquire) || safety::adapter_is_warp() {
        return (false, AntiLag2Unavail::Warp);
    }
    if !is_amd_gpu() {
        return (false, AntiLag2Unavail::NotAmd);
    }
    let u = UNAVAIL.load(Ordering::Acquire);
    if u != AntiLag2Unavail::None as u32 {
        return (false, unavail_from_u32(u));
    }
    let h = unsafe { GetModuleHandleA(b"amdxc64.dll\0".as_ptr()) };
    if h.is_null() {
        return (false, AntiLag2Unavail::DriverUnsupported);
    }
    (true, AntiLag2Unavail::None)
}

fn unavail_from_u32(v: u32) -> AntiLag2Unavail {
    match v {
        1 => AntiLag2Unavail::NotAmd,
        2 => AntiLag2Unavail::Warp,
        3 => AntiLag2Unavail::DriverUnsupported,
        _ => AntiLag2Unavail::None,
    }
}

pub fn set_live_enabled(enabled: bool) {
    let prev = REQUESTED.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        safety::log_line(&format!(
            "[AntiLag2] requested -> {}",
            if enabled { "ON" } else { "OFF" }
        ));
    }
    if enabled && selectable().0 {
        if let Some(g) = crate::device::try_gpu() {
            let _ = ensure_initialized(&g.device);
        }
    }
    if !enabled {
        sync_state_only(false, 0);
    }
}

fn ensure_initialized(device: &ID3D12Device) -> bool {
    if STATE.lock().is_some() {
        return true;
    }
    if INIT_ATTEMPTED.swap(true, Ordering::AcqRel) {
        return STATE.lock().is_some();
    }
    if !is_amd_gpu() || GPU_IS_WARP.load(Ordering::Acquire) {
        return false;
    }
    let h = unsafe { GetModuleHandleA(b"amdxc64.dll\0".as_ptr()) };
    if h.is_null() {
        UNAVAIL.store(AntiLag2Unavail::DriverUnsupported as u32, Ordering::Release);
        safety::log_line("[AntiLag2] amdxc64.dll not loaded; Anti-Lag 2 unavailable");
        return false;
    }
    let Some(p) = (unsafe { GetProcAddress(h, b"AmdExtD3DCreateInterface\0".as_ptr()) }) else {
        UNAVAIL.store(AntiLag2Unavail::DriverUnsupported as u32, Ordering::Release);
        safety::log_line("[AntiLag2] amdxc64.dll missing AmdExtD3DCreateInterface");
        return false;
    };
    let create_iface: FnAmdExtD3dCreateInterface = unsafe { std::mem::transmute(p) };
    let mut raw_api: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { create_iface(device.as_raw(), &IID_AMD_EXT_ANTI_LAG_API, &mut raw_api) };
    if hr != S_OK || raw_api.is_null() {
        UNAVAIL.store(AntiLag2Unavail::DriverUnsupported as u32, Ordering::Release);
        safety::log_line(&format!(
            "[AntiLag2] AmdExtD3DCreateInterface(IAmdExtAntiLagApi) returned {hr:#010x}; requires Adrenalin 24.7.1+"
        ));
        return false;
    }
    let api = raw_api.cast::<IAmdExtAntiLagApi>();
    let mut init_data = ApiDataV1 {
        ui_size: std::mem::size_of::<ApiDataV1>() as u32,
        ui_version: 1,
        e_mode: MODE_DISABLED,
        s_control_str: std::ptr::null(),
        ui_control_str_len: 0,
        max_fps: 0,
    };
    let hr2 = unsafe { ((*(*api).vtbl).update_anti_lag_state)(raw_api, (&raw mut init_data).cast()) };
    if hr2 != S_OK {
        unsafe {
            let _ = ((*(*api).vtbl).release)(raw_api);
        }
        UNAVAIL.store(AntiLag2Unavail::DriverUnsupported as u32, Ordering::Release);
        safety::log_line(&format!(
            "[AntiLag2] initial UpdateAntiLagState returned {hr2:#010x}; disabled"
        ));
        return false;
    }
    *STATE.lock() = Some(AntiLag2State {
        api,
        enabled: false,
        max_fps: 0,
    });
    safety::log_line("[AntiLag2] IAmdExtAntiLagApi initialized OK (AMD Adrenalin DX12)");
    true
}

#[inline]
fn effective_enabled() -> bool {
    REQUESTED.load(Ordering::Acquire)
        && !crate::framegen::requested_mode().is_xefg()
        && !crate::xess::xefg_swapchain_active()
        && !crate::streamline::session_live()
}

fn sync_state_only(enabled: bool, max_fps: u32) -> Option<*mut IAmdExtAntiLagApi> {
    let mut guard = STATE.lock();
    let st = guard.as_mut()?;
    if st.enabled != enabled || st.max_fps != max_fps {
        let mut data = ApiDataV1 {
            ui_size: std::mem::size_of::<ApiDataV1>() as u32,
            ui_version: 1,
            e_mode: if enabled { MODE_ENABLED } else { MODE_DISABLED },
            s_control_str: std::ptr::null(),
            ui_control_str_len: 0,
            max_fps,
        };
        let hr = unsafe {
            ((*(*st.api).vtbl).update_anti_lag_state)(st.api.cast(), (&raw mut data).cast())
        };
        if hr == S_OK || hr == S_FALSE {
            st.enabled = enabled;
            st.max_fps = max_fps;
            ACTIVE.store(enabled, Ordering::Release);
            LIMITING_FPS.store(enabled && max_fps > 0, Ordering::Release);
        }
    }
    Some(st.api)
}

/// Main-thread simulation start hook (`gta6_native_diag_main_sync`): updates Anti-Lag 2 state and
/// inserts the pre-input latency reduction sleep outside any lock.
pub fn on_simulation_start() {
    let want = effective_enabled();
    if !want && !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if want && STATE.lock().is_none() {
        if let Some(g) = crate::device::try_gpu() {
            if !ensure_initialized(&g.device) {
                return;
            }
        } else {
            return;
        }
    }
    let fg_active = crate::framegen::requested_mode() == crate::framegen::FrameGenMode::Fsr3Fg;
    let max_fps = if want && !fg_active {
        crate::present::active_fps_cap()
            .filter(|&c| c >= 1.0)
            .map_or(0, |c| c.round() as u32)
    } else {
        0
    };
    let Some(api) = sync_state_only(want, max_fps) else {
        return;
    };
    if want {
        // Passing null inserts the optimal pre-input sleep (never hold mutex across sleep).
        let hr = unsafe {
            ((*(*api).vtbl).update_anti_lag_state)(api.cast(), std::ptr::null_mut())
        };
        if hr == S_OK || hr == S_FALSE {
            STAT_UPDATES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn send_v2_flags(flags: u32) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let api = STATE.lock().as_ref().map(|s| s.api);
    let Some(api) = api else { return };
    let mut data = ApiDataV2 {
        ui_size: std::mem::size_of::<ApiDataV2>() as u32,
        ui_version: 2,
        flags,
        ii_frame_idx: 0,
        uii_reserved: [0; 19],
    };
    unsafe {
        let _ = ((*(*api).vtbl).update_anti_lag_state)(api.cast(), (&raw mut data).cast());
    }
}

/// Call after main rendering workload is submitted and before FSR FG `Present`.
pub fn mark_end_of_frame_rendering() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    send_v2_flags(FLAG_SIGNAL_END_OF_FRAME_IDX);
    STAT_EOF_MARKS.fetch_add(1, Ordering::Relaxed);
}

/// Call just before each `Present` while AMD FSR FG explicit dispatch is active.
pub fn set_frame_gen_frame_type(interpolated: bool) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let flags = FLAG_SIGNAL_FG_FRAME_TYPE
        | if interpolated {
            FLAG_IS_INTERPOLATED_FRAME
        } else {
            0
        };
    send_v2_flags(flags);
    STAT_FG_TYPE_MARKS.fetch_add(1, Ordering::Relaxed);
}

pub fn log_summary() {
    let u = STAT_UPDATES.load(Ordering::Relaxed);
    let eof = STAT_EOF_MARKS.load(Ordering::Relaxed);
    let fg = STAT_FG_TYPE_MARKS.load(Ordering::Relaxed);
    if u == 0 && eof == 0 && fg == 0 {
        return;
    }
    safety::log_line(&format!(
        "[AntiLag2] summary: updates={u} eof_marks={eof} fg_frame_type_marks={fg}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn abi_layout_matches_ffx_antilag2_dx12_header() {
        // Exact static_asserts from official AMD `ffx_antilag2_dx12.h` lines 91 & 114.
        assert_eq!(size_of::<ApiDataV1>(), 32);
        assert_eq!(offset_of!(ApiDataV1, ui_size), 0);
        assert_eq!(offset_of!(ApiDataV1, ui_version), 4);
        assert_eq!(offset_of!(ApiDataV1, e_mode), 8);
        assert_eq!(offset_of!(ApiDataV1, s_control_str), 16);
        assert_eq!(offset_of!(ApiDataV1, ui_control_str_len), 24);
        assert_eq!(offset_of!(ApiDataV1, max_fps), 28);

        assert_eq!(size_of::<ApiDataV2>(), 176);
        assert_eq!(offset_of!(ApiDataV2, ui_size), 0);
        assert_eq!(offset_of!(ApiDataV2, ui_version), 4);
        assert_eq!(offset_of!(ApiDataV2, flags), 8);
        assert_eq!(offset_of!(ApiDataV2, ii_frame_idx), 16);
        assert_eq!(offset_of!(ApiDataV2, uii_reserved), 24);
    }
}
