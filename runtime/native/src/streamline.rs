//! NVIDIA Streamline (SDK 2.14.x) integration: DLSS Super Resolution / DLAA, Reflex and
//! DLSS Frame Generation, using the SDK's *manual hooking* mode.
//!
//! Rules of this module:
//! - Nothing is loaded unless the user supplied the Streamline DLLs AND the adapter is a hardware
//!   NVIDIA GPU. Without the files a run performs zero DLL loads and keeps the native DXGI
//!   swapchain; with them the session starts at boot so that every feature can be toggled live.
//! - The DLSS-G plugin stays unloaded until it is selected: loaded, it renders off-screen and
//!   copies even while switched off. `apply_dlssg_switch` loads/unloads it between two swapchains.
//! - Only the objects NVIDIA documents as mandatory go through a Streamline proxy: the creation of
//!   the presenting queue and the swapchain (`docs/native/BRIDGE_DEBT.md` BD-018). The engine keeps
//!   the native queue; every other D3D12 object stays native.
//! - Any failure is reported in the log and falls back to native TAA2 / no generated frames.
//! - Generated frames never count toward native frame metrics.
//!
//! FFI layouts mirror the MIT-licensed public headers (`sl_core_types.h`, `sl_consts.h`,
//! `sl_dlss.h`, `sl_dlss_g.h`, `sl_reflex.h`); `abi_layout_matches_sdk_headers` pins them.
//! The NVIDIA DLLs are proprietary, are not part of this repository and must be user-supplied.

use crate::framegen::CameraBasis;
use crate::safety;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_QUEUE_DESC, ID3D12CommandQueue, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC1, IDXGIFactory4, IDXGISwapChain1};
use windows::core::Interface;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};

// =============================================================================
// SDK ABI
// =============================================================================

const SL_SDK_VERSION: u64 = (2 << 48) | (14 << 32) | (16 << 16) | 0xfedc;
const SL_OK: i32 = 0;
const FEATURE_DLSS: u32 = 0;
const FEATURE_REFLEX: u32 = 3;
const FEATURE_PCL: u32 = 4;
const FEATURE_DLSS_G: u32 = 1000;

const PREF_DISABLE_CL_STATE_TRACKING: u64 = 1 << 0;
const PREF_USE_MANUAL_HOOKING: u64 = 1 << 2;
const PREF_USE_FRAME_BASED_RESOURCE_TAGGING: u64 = 1 << 7;
const RENDER_API_D3D12: u32 = 1;

const BUFFER_DEPTH: u32 = 0;
const BUFFER_MOTION_VECTORS: u32 = 1;
const BUFFER_HUDLESS_COLOR: u32 = 2;
const BUFFER_SCALING_INPUT_COLOR: u32 = 3;
const BUFFER_SCALING_OUTPUT_COLOR: u32 = 4;
const BUFFER_EXPOSURE: u32 = 13;
const BUFFER_UI_COLOR_AND_ALPHA: u32 = 23;

const LIFECYCLE_ONLY_VALID_NOW: u32 = 0;
const LIFECYCLE_VALID_UNTIL_PRESENT: u32 = 1;
const LIFECYCLE_VALID_UNTIL_EVALUATE: u32 = 2;

const DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF: u32 = 1 << 3;

const SL_FALSE: u8 = 0;
const SL_TRUE: u8 = 1;
const INVALID_FLOAT: f32 = f32::MAX;

const PCL_SIMULATION_START: u32 = 0;
const PCL_SIMULATION_END: u32 = 1;
const PCL_RENDER_SUBMIT_START: u32 = 2;
const PCL_RENDER_SUBMIT_END: u32 = 3;
const PCL_PRESENT_START: u32 = 4;
const PCL_PRESENT_END: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy)]
struct StructType(u32, u16, u16, [u8; 8]);

#[repr(C)]
#[derive(Clone, Copy)]
struct Base {
    next: *mut c_void,
    ty: StructType,
    version: usize,
}

impl Base {
    const fn new(ty: StructType, version: usize) -> Self {
        Self {
            next: std::ptr::null_mut(),
            ty,
            version,
        }
    }
}

const T_PREFERENCES: StructType =
    StructType(0x1ca1_0965, 0xbf8e, 0x432b, [0x8d, 0xa1, 0x67, 0x16, 0xd8, 0x79, 0xfb, 0x14]);
const T_ADAPTER_INFO: StructType =
    StructType(0x0677_315f, 0xa746, 0x4492, [0x9f, 0x42, 0xcb, 0x61, 0x42, 0xc9, 0xc3, 0xd4]);
const T_RESOURCE: StructType =
    StructType(0x3a9d_70cf, 0x2418, 0x4b72, [0x83, 0x91, 0x13, 0xf8, 0x72, 0x1c, 0x72, 0x61]);
const T_RESOURCE_TAG: StructType =
    StructType(0x4c6a_5aad, 0xb445, 0x496c, [0x87, 0xff, 0x1a, 0xf3, 0x84, 0x5b, 0xe6, 0x53]);
const T_VIEWPORT: StructType =
    StructType(0x171b_6435, 0x9b3c, 0x4fc8, [0x99, 0x94, 0xfb, 0xe5, 0x25, 0x69, 0xaa, 0xa4]);
const T_CONSTANTS: StructType =
    StructType(0xdcd3_5ad7, 0x4e4a, 0x4bad, [0xa9, 0x0c, 0xe0, 0xc4, 0x9e, 0xb2, 0x3a, 0xfe]);
const T_DLSS_OPTIONS: StructType =
    StructType(0x6ac8_26e4, 0x4c61, 0x4101, [0xa9, 0x2d, 0x63, 0x8d, 0x42, 0x10, 0x57, 0xb8]);
const T_DLSS_OPTIMAL: StructType =
    StructType(0xef1d_0957, 0xfd58, 0x4df7, [0xb5, 0x04, 0x8b, 0x69, 0xd8, 0xaa, 0x6b, 0x76]);
const T_DLSSG_OPTIONS: StructType =
    StructType(0xfac5_f1cb, 0x2dfd, 0x4f36, [0xa1, 0xe6, 0x3a, 0x9e, 0x86, 0x52, 0x56, 0xc5]);
const T_DLSSG_STATE: StructType =
    StructType(0xcc8a_c8e1, 0xa179, 0x44f5, [0x97, 0xfa, 0xe7, 0x41, 0x12, 0xf9, 0xbc, 0x61]);
const T_REFLEX_OPTIONS: StructType =
    StructType(0xf03a_f81a, 0x6d0b, 0x4902, [0xa6, 0x51, 0xc4, 0x96, 0x5e, 0x21, 0x54, 0x34]);

type LogCallback = unsafe extern "C" fn(u32, *const c_char);

#[repr(C)]
struct Preferences {
    base: Base,
    show_console: u8,
    log_level: u32,
    paths_to_plugins: *const *const u16,
    num_paths_to_plugins: u32,
    path_to_logs_and_data: *const u16,
    allocate_callback: *const c_void,
    release_callback: *const c_void,
    log_message_callback: Option<LogCallback>,
    flags: u64,
    features_to_load: *const u32,
    num_features_to_load: u32,
    application_id: u32,
    engine: u32,
    engine_version: *const c_char,
    project_id: *const c_char,
    render_api: u32,
}

#[repr(C)]
struct AdapterInfo {
    base: Base,
    device_luid: *const u8,
    device_luid_size: u32,
    vk_physical_device: *mut c_void,
}

#[repr(C)]
struct SlResource {
    base: Base,
    ty: u32,
    native: *mut c_void,
    memory: *mut c_void,
    view: *mut c_void,
    state: u32,
    width: u32,
    height: u32,
    native_format: u32,
    mip_levels: u32,
    array_layers: u32,
    gpu_virtual_address: u64,
    flags: u32,
    usage: u32,
    internal_flags: u16,
    reserved: u16,
}

impl SlResource {
    fn texture(native: *mut c_void, state: u32) -> Self {
        Self {
            base: Base::new(T_RESOURCE, 1),
            ty: 0,
            native,
            memory: std::ptr::null_mut(),
            view: std::ptr::null_mut(),
            state,
            width: 0,
            height: 0,
            native_format: 0,
            mip_levels: 0,
            array_layers: 0,
            gpu_virtual_address: 0,
            flags: 0,
            usage: 0,
            internal_flags: 0,
            reserved: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

impl Extent {
    fn wh((width, height): (u32, u32)) -> Self {
        Self {
            top: 0,
            left: 0,
            width,
            height,
        }
    }
}

#[repr(C)]
struct ResourceTag {
    base: Base,
    resource: *const SlResource,
    ty: u32,
    lifecycle: u32,
    extent: Extent,
}

impl ResourceTag {
    fn new(resource: &SlResource, ty: u32, lifecycle: u32, extent: Extent) -> Self {
        Self {
            base: Base::new(T_RESOURCE_TAG, 1),
            resource,
            ty,
            lifecycle,
            extent,
        }
    }
}

#[repr(C)]
struct ViewportHandle {
    base: Base,
    value: u32,
}

impl ViewportHandle {
    const MAIN: Self = Self {
        base: Base::new(T_VIEWPORT, 1),
        value: 0,
    };
}

type Mat4 = [[f32; 4]; 4];

#[repr(C)]
#[derive(Clone, Copy)]
struct Constants {
    base: Base,
    camera_view_to_clip: Mat4,
    clip_to_camera_view: Mat4,
    clip_to_lens_clip: Mat4,
    clip_to_prev_clip: Mat4,
    prev_clip_to_clip: Mat4,
    jitter_offset: [f32; 2],
    mvec_scale: [f32; 2],
    camera_pinhole_offset: [f32; 2],
    camera_pos: [f32; 3],
    camera_up: [f32; 3],
    camera_right: [f32; 3],
    camera_fwd: [f32; 3],
    camera_near: f32,
    camera_far: f32,
    camera_fov: f32,
    camera_aspect_ratio: f32,
    motion_vectors_invalid_value: f32,
    depth_inverted: u8,
    camera_motion_included: u8,
    motion_vectors_3d: u8,
    reset: u8,
    orthographic_projection: u8,
    motion_vectors_dilated: u8,
    motion_vectors_jittered: u8,
    min_relative_linear_depth_object_separation: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DlssOptions {
    base: Base,
    mode: u32,
    output_width: u32,
    output_height: u32,
    sharpness: f32,
    pre_exposure: f32,
    exposure_scale: f32,
    color_buffers_hdr: u8,
    indicator_invert_axis_x: u8,
    indicator_invert_axis_y: u8,
    /// DLAA, Quality, Balanced, Performance, UltraPerformance, UltraQuality (0 = NVIDIA default).
    presets: [u32; 6],
    use_auto_exposure: u8,
    alpha_upscaling_enabled: u8,
}

#[repr(C)]
struct DlssOptimalSettings {
    base: Base,
    optimal_render_width: u32,
    optimal_render_height: u32,
    optimal_sharpness: f32,
    render_width_min: u32,
    render_height_min: u32,
    render_width_max: u32,
    render_height_max: u32,
}

#[repr(C)]
struct DlssgOptions {
    base: Base,
    mode: u32,
    num_frames_to_generate: u32,
    flags: u32,
    dynamic_res_width: u32,
    dynamic_res_height: u32,
    num_back_buffers: u32,
    mvec_depth_width: u32,
    mvec_depth_height: u32,
    color_width: u32,
    color_height: u32,
    color_buffer_format: u32,
    mvec_buffer_format: u32,
    depth_buffer_format: u32,
    hud_less_buffer_format: u32,
    ui_buffer_format: u32,
    on_error_callback: *const c_void,
    b_reserved15: u8,
    queue_parallelism_mode: u32,
    enable_user_interface_recomposition: u8,
    dynamic_target_frame_rate: f32,
}

#[repr(C)]
struct DlssgState {
    base: Base,
    estimated_vram_usage_in_bytes: u64,
    status: u32,
    min_width_or_height: u32,
    num_frames_actually_presented: u32,
    num_frames_to_generate_max: u32,
    b_reserved4: u8,
    b_is_vsync_support_available: u8,
    inputs_processing_completion_fence: *mut c_void,
    last_present_inputs_processing_completion_fence_value: u64,
    b_is_dynamic_mfg_supported: u8,
}

#[repr(C)]
struct ReflexOptions {
    base: Base,
    mode: i32,
    frame_limit_us: u32,
    use_markers_to_optimize: u8,
    virtual_key: u16,
    id_thread: u32,
}

/// `sl::FrameToken*`, opaque and owned by Streamline.
type Token = *mut c_void;

type FnInit = unsafe extern "C" fn(*const Preferences, u64) -> i32;
type FnShutdown = unsafe extern "C" fn() -> i32;
type FnIsFeatureSupported = unsafe extern "C" fn(u32, *const AdapterInfo) -> i32;
type FnSetTagForFrame =
    unsafe extern "C" fn(Token, *const ViewportHandle, *const ResourceTag, u32, *mut c_void) -> i32;
type FnSetConstants = unsafe extern "C" fn(*const Constants, Token, *const ViewportHandle) -> i32;
type FnEvaluate =
    unsafe extern "C" fn(u32, Token, *const *const Base, u32, *mut c_void) -> i32;
type FnUpgradeInterface = unsafe extern "C" fn(*mut *mut c_void) -> i32;
type FnGetNativeInterface = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnGetFeatureFunction = unsafe extern "C" fn(u32, *const c_char, *mut *mut c_void) -> i32;
type FnGetNewFrameToken = unsafe extern "C" fn(*mut Token, *const u32) -> i32;
type FnSetFeatureLoaded = unsafe extern "C" fn(u32, bool) -> i32;
type FnSetD3dDevice = unsafe extern "C" fn(*mut c_void) -> i32;

type FnDlssSetOptions = unsafe extern "C" fn(*const ViewportHandle, *const DlssOptions) -> i32;
type FnDlssGetOptimal =
    unsafe extern "C" fn(*const DlssOptions, *mut DlssOptimalSettings) -> i32;
type FnDlssgSetOptions = unsafe extern "C" fn(*const ViewportHandle, *const DlssgOptions) -> i32;
type FnDlssgGetState =
    unsafe extern "C" fn(*const ViewportHandle, *mut DlssgState, *const DlssgOptions) -> i32;
type FnReflexSleep = unsafe extern "C" fn(Token) -> i32;
type FnReflexSetOptions = unsafe extern "C" fn(*const ReflexOptions) -> i32;
type FnPclSetMarker = unsafe extern "C" fn(u32, Token) -> i32;

struct CoreApi {
    init: FnInit,
    shutdown: FnShutdown,
    is_feature_supported: FnIsFeatureSupported,
    set_tag_for_frame: FnSetTagForFrame,
    set_constants: FnSetConstants,
    evaluate: FnEvaluate,
    upgrade_interface: FnUpgradeInterface,
    get_native_interface: FnGetNativeInterface,
    get_feature_function: FnGetFeatureFunction,
    get_new_frame_token: FnGetNewFrameToken,
    set_d3d_device: FnSetD3dDevice,
    set_feature_loaded: FnSetFeatureLoaded,
}

struct DlssApi {
    set_options: FnDlssSetOptions,
    get_optimal: FnDlssGetOptimal,
}

struct DlssgApi {
    set_options: FnDlssgSetOptions,
    get_state: FnDlssgGetState,
}

struct ReflexApi {
    sleep: FnReflexSleep,
    set_options: FnReflexSetOptions,
    set_marker: FnPclSetMarker,
}

struct Session {
    api: CoreApi,
    dlss: Option<DlssApi>,
    dlssg: Option<DlssgApi>,
    reflex: Option<ReflexApi>,
    proxy_device: ID3D12Device,
    proxy_queue: OnceLock<ID3D12CommandQueue>,
}
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

static SESSION: OnceLock<Option<Session>> = OnceLock::new();
/// `true` only while the session exists and the swapchain is (or will be) the Streamline proxy.
static SESSION_LIVE: AtomicBool = AtomicBool::new(false);
static DLSS_FAILED: AtomicBool = AtomicBool::new(false);
static DLSSG_FAILED: AtomicBool = AtomicBool::new(false);
static DLSSG_MAX_GENERATED: AtomicU32 = AtomicU32::new(1);
static DLSSG_ON: AtomicBool = AtomicBool::new(false);
/// Generated-frame count last accepted by `slDLSSGSetOptions` (`u32::MAX` = never set).
static DLSSG_APPLIED: AtomicU32 = AtomicU32::new(u32::MAX);
static DLSSG_LAST_PRESENTED: AtomicU32 = AtomicU32::new(1);
/// Load state of the DLSS-G plugin; changes only on the present thread, without a swapchain.
static DLSSG_LOADED: AtomicBool = AtomicBool::new(false);
/// The SDK refused to unload DLSS-G: keep it loaded (and off) instead of retrying every frame.
static DLSSG_UNLOAD_FAILED: AtomicBool = AtomicBool::new(false);
static DLSSG_STATUS: AtomicU32 = AtomicU32::new(0);
static DLSSG_RATE: Mutex<ShownRate> = Mutex::new(ShownRate::new());
static UNAVAIL_REASON: AtomicU32 = AtomicU32::new(0);
static REFLEX_MODE: AtomicU32 = AtomicU32::new(u32::MAX);
static DLSS_PRESET: AtomicU32 = AtomicU32::new(u32::MAX);
static MFG_UNLOCKER_LOADED: AtomicBool = AtomicBool::new(false);
/// Mode last accepted by `slReflexSetOptions`.
static REFLEX_APPLIED: AtomicU32 = AtomicU32::new(ReflexMode::Off as u32);

static STAT_DLSS_OK: AtomicU64 = AtomicU64::new(0);
static STAT_DLSS_ERR: AtomicU64 = AtomicU64::new(0);
static STAT_DLSSG_ON_FRAMES: AtomicU64 = AtomicU64::new(0);
static STAT_DLSSG_GENERATED: AtomicU64 = AtomicU64::new(0);
static STAT_SLEEP_CALLS: AtomicU64 = AtomicU64::new(0);

fn session() -> Option<&'static Session> {
    if !SESSION_LIVE.load(Ordering::Acquire) {
        return None;
    }
    SESSION.get().and_then(Option::as_ref)
}

#[inline]
pub fn session_live() -> bool {
    SESSION_LIVE.load(Ordering::Relaxed)
}

/// Logs a failed SDK call, at most 32 times per process.
fn check(res: i32, what: &str) -> bool {
    if res == SL_OK {
        return true;
    }
    static N: AtomicU32 = AtomicU32::new(0);
    if N.fetch_add(1, Ordering::Relaxed) < 32 {
        safety::log_line(&format!("[Streamline] WARN: {what} failed: sl::Result={res}"));
    }
    false
}

unsafe extern "C" fn sl_log_callback(ty: u32, msg: *const c_char) {
    static N: AtomicU32 = AtomicU32::new(0);
    // LogType: 0 = info, 1 = warn, 2 = error.
    if ty == 0 || msg.is_null() || N.fetch_add(1, Ordering::Relaxed) >= 64 {
        return;
    }
    let text = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    safety::log_line(&format!(
        "[Streamline][sdk {}] {}",
        if ty == 1 { "warn" } else { "error" },
        text.trim_end()
    ));
}

// =============================================================================
// Requested configuration & availability (no DLL loads here)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ReflexMode {
    Off = 0,
    On = 1,
    Boost = 2,
}

impl ReflexMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "off" | "0" | "false" => Some(Self::Off),
            "on" | "1" | "true" | "low_latency" => Some(Self::On),
            "boost" | "2" | "on_boost" | "on+boost" => Some(Self::Boost),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Boost => "boost",
        }
    }

    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::On,
            2 => Self::Boost,
            _ => Self::Off,
        }
    }
}

/// Reflex mode chosen by the user (env `GTA6_REFLEX` first, then settings.json; default Off).
pub fn requested_reflex_mode() -> ReflexMode {
    let v = REFLEX_MODE.load(Ordering::Acquire);
    if v != u32::MAX {
        return ReflexMode::from_u32(v);
    }
    let mode = match std::env::var("GTA6_REFLEX") {
        Ok(s) if !s.trim().is_empty() => ReflexMode::parse(&s).unwrap_or_else(|| {
            safety::log_line(&format!(
                "[Streamline] WARNING: invalid GTA6_REFLEX='{}'; Reflex stays Off",
                s.trim()
            ));
            ReflexMode::Off
        }),
        _ => crate::pc_settings::reflex_mode_from_settings().unwrap_or(ReflexMode::Off),
    };
    let _ = REFLEX_MODE.compare_exchange(
        u32::MAX,
        mode as u32,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    ReflexMode::from_u32(REFLEX_MODE.load(Ordering::Acquire))
}

pub fn set_live_reflex_mode(mode: ReflexMode) {
    let _ = requested_reflex_mode();
    REFLEX_MODE.store(mode as u32, Ordering::Release);
}

/// DLSS Super Resolution model. Only the presets NVIDIA still documents as usable are offered:
/// A-D were removed, E/F are deprecated, G-I, N and O fall back to the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DlssPreset {
    /// NVIDIA's choice for each quality mode.
    Default = 0,
    J = 1,
    K = 2,
    L = 3,
    M = 4,
}

impl DlssPreset {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "default" => Some(Self::Default),
            "j" => Some(Self::J),
            "k" => Some(Self::K),
            "l" => Some(Self::L),
            "m" => Some(Self::M),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::J => "j",
            Self::K => "k",
            Self::L => "l",
            Self::M => "m",
        }
    }

    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::J,
            2 => Self::K,
            3 => Self::L,
            4 => Self::M,
            _ => Self::Default,
        }
    }

    /// `sl::DLSSPreset`.
    fn sl_value(self) -> u32 {
        match self {
            Self::Default => 0,
            Self::J => 10,
            Self::K => 11,
            Self::L => 12,
            Self::M => 13,
        }
    }
}

/// DLSS preset chosen by the user (env `GTA6_DLSS_PRESET` first, then settings.json).
pub fn requested_dlss_preset() -> DlssPreset {
    let v = DLSS_PRESET.load(Ordering::Acquire);
    if v != u32::MAX {
        return DlssPreset::from_u32(v);
    }
    let preset = std::env::var("GTA6_DLSS_PRESET")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| {
            let p = DlssPreset::parse(&s);
            if p.is_none() {
                safety::log_line(&format!(
                    "[Streamline] WARNING: invalid GTA6_DLSS_PRESET='{}' (default, j, k, l, m)",
                    s.trim()
                ));
            }
            p
        })
        .or_else(crate::pc_settings::dlss_preset_from_settings)
        .unwrap_or(DlssPreset::Default);
    let _ = DLSS_PRESET.compare_exchange(
        u32::MAX,
        preset as u32,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    DlssPreset::from_u32(DLSS_PRESET.load(Ordering::Acquire))
}

/// Takes effect on the next DLSS frame: the SDK then recreates the feature with a history reset.
pub fn set_live_dlss_preset(preset: DlssPreset) {
    DLSS_PRESET.store(preset as u32, Ordering::Release);
}

/// DLSS Frame Generation requires Reflex, so it raises Off to On.
fn effective_reflex_mode(requested: ReflexMode, dlssg_loaded: bool, dlssg_requested: bool) -> ReflexMode {
    if dlssg_loaded && dlssg_requested && requested == ReflexMode::Off {
        ReflexMode::On
    } else {
        requested
    }
}

/// True when Reflex paces the frame rate, so the present-side limiter must stay out of the way.
pub fn reflex_limits_fps() -> bool {
    session().is_some_and(|s| {
        s.reflex.is_some()
            && effective_reflex_mode(
                requested_reflex_mode(),
                dlssg_loaded(),
                crate::framegen::requested_mode().is_dlssg(),
            ) != ReflexMode::Off
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Unavail {
    None = 0,
    NotNvidia = 1,
    MissingFiles = 2,
    Warp = 3,
    Unsupported = 4,
    InitFailed = 5,
}

const CORE_DLLS: &[&str] = &["sl.interposer.dll", "sl.common.dll", "sl.pcl.dll"];
const DLSS_DLLS: &[&str] = &["sl.dlss.dll", "nvngx_dlss.dll"];
const DLSSG_DLLS: &[&str] = &["sl.dlss_g.dll", "nvngx_dlssg.dll", "sl.reflex.dll"];
const REFLEX_DLLS: &[&str] = &["sl.reflex.dll"];
/// Optional third-party add-on (github.com/dashdogy/MFG-Unlocker), never shipped with the project.
const MFG_UNLOCKER_DLL: &str = "MFGUnlocker.dll";

fn search_dirs() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("GTA6_STREAMLINE_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            return match t.to_ascii_lowercase().as_str() {
                "none" | "off" | "0" | "disabled" => Vec::new(),
                _ => vec![PathBuf::from(t)],
            };
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    let build = safety::build_dir();
    push(build.join("streamline"));
    push(build);
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        push(exe_dir.join("streamline"));
        push(exe_dir);
    }
    dirs
}

fn has_all(dir: &Path, names: &[&str]) -> bool {
    names.iter().all(|n| dir.join(n).is_file())
}

/// First directory holding the Streamline core DLLs. Cached: files are not expected to change
/// while the game runs.
fn sdk_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| search_dirs().into_iter().find(|d| has_all(d, CORE_DLLS)))
        .as_ref()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvFeature {
    Dlss,
    DlssFrameGen,
    Reflex,
}

/// `None` when this is an NVIDIA GPU and the DLLs of `f` are there, whatever the driver supports.
fn missing_for(f: NvFeature) -> Unavail {
    let Some(g) = crate::device::try_gpu() else {
        return Unavail::InitFailed;
    };
    if g.caps.is_warp {
        return Unavail::Warp;
    }
    if g.caps.vendor_id != 0x10de {
        return Unavail::NotNvidia;
    }
    let Some(dir) = sdk_dir() else {
        return Unavail::MissingFiles;
    };
    let files = match f {
        NvFeature::Dlss => DLSS_DLLS,
        NvFeature::DlssFrameGen => DLSSG_DLLS,
        NvFeature::Reflex => REFLEX_DLLS,
    };
    if has_all(dir, files) {
        Unavail::None
    } else {
        Unavail::MissingFiles
    }
}

/// Whether the user may select `f` in the settings. With a live session this is what the driver
/// reported.
pub fn selectable(f: NvFeature) -> (bool, Unavail) {
    let missing = missing_for(f);
    if missing != Unavail::None {
        return (false, missing);
    }
    if let Some(s) = session() {
        let ok = match f {
            NvFeature::Dlss => s.dlss.is_some() && !DLSS_FAILED.load(Ordering::Acquire),
            NvFeature::Reflex => s.reflex.is_some(),
            NvFeature::DlssFrameGen => s.dlssg.is_some() && !DLSSG_FAILED.load(Ordering::Acquire),
        };
        return (ok, if ok { Unavail::None } else { Unavail::Unsupported });
    }
    match UNAVAIL_REASON.load(Ordering::Acquire) {
        0 => (true, Unavail::None),
        4 => (false, Unavail::Unsupported),
        _ => (false, Unavail::InitFailed),
    }
}

/// DLSS Super Resolution can run right now.
pub fn dlss_ready() -> bool {
    session().is_some_and(|s| s.dlss.is_some()) && !DLSS_FAILED.load(Ordering::Acquire)
}

/// The DLSS Frame Generation plugin is loaded, whether or not it is currently generating.
pub fn dlssg_loaded() -> bool {
    session().is_some() && DLSSG_LOADED.load(Ordering::Acquire)
}

/// Highest number of generated frames per rendered frame the GPU supports (1 = x2 ... 3 = x4).
pub fn dlssg_max_generated() -> u32 {
    DLSSG_MAX_GENERATED.load(Ordering::Relaxed)
}

/// `(actively generating, frames shown per rendered frame)`.
pub fn dlssg_live() -> (bool, u32) {
    (
        DLSSG_ON.load(Ordering::Relaxed),
        DLSSG_LAST_PRESENTED.load(Ordering::Relaxed),
    )
}

/// What `slDLSSGGetState` reported, for the OSD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DlssgStats {
    /// Frames shown for the last rendered frame.
    pub shown: u32,
    pub generated_total: u64,
    /// Shown frames per second and per rendered frame over the last window (>= 0.5 s).
    pub rate: Option<(f64, f64)>,
    /// `sl::DLSSGStatus` bits, 0 = OK.
    pub status: u32,
}

/// `None` while no frame is being generated.
pub fn dlssg_stats() -> Option<DlssgStats> {
    let (on, shown) = dlssg_live();
    on.then(|| DlssgStats {
        shown,
        generated_total: STAT_DLSSG_GENERATED.load(Ordering::Relaxed),
        rate: DLSSG_RATE.lock().last,
        status: DLSSG_STATUS.load(Ordering::Relaxed),
    })
}

/// Frames really shown, counted by the driver, over a sliding half-second window.
struct ShownRate {
    since: Option<Instant>,
    shown: u32,
    rendered: u32,
    last: Option<(f64, f64)>,
}

impl ShownRate {
    const fn new() -> Self {
        Self {
            since: None,
            shown: 0,
            rendered: 0,
            last: None,
        }
    }

    fn add(&mut self, now: Instant, shown: u32) {
        let Some(since) = self.since else {
            // The first report only opens the window: its frames were shown before `now`.
            self.since = Some(now);
            return;
        };
        self.shown += shown;
        self.rendered += 1;
        let secs = now.duration_since(since).as_secs_f64();
        if secs >= 0.5 {
            self.last = Some((
                f64::from(self.shown) / secs,
                f64::from(self.shown) / f64::from(self.rendered),
            ));
            (self.since, self.shown, self.rendered) = (Some(now), 0, 0);
        }
    }
}

// =============================================================================
// Boot
// =============================================================================

/// Checks the Authenticode chain and that the signer is NVIDIA, as the SDK guide requires before
/// loading `sl.interposer.dll` (production plugins are then verified by the interposer itself).
fn is_signed_by_nvidia(wide_path: &[u16]) -> bool {
    use windows_sys::Win32::Security::Cryptography::{
        CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW,
    };
    use windows_sys::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
        WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY,
        WTD_UI_NONE, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
        WinVerifyTrust,
    };
    unsafe {
        let mut file: WINTRUST_FILE_INFO = std::mem::zeroed();
        file.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
        file.pcwszFilePath = wide_path.as_ptr();
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_NONE;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous = WINTRUST_DATA_0 { pFile: &mut file };
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let trusted = WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&raw mut data).cast(),
        ) == 0;
        let mut nvidia = false;
        if trusted {
            let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
            let signer = if prov.is_null() {
                std::ptr::null_mut()
            } else {
                WTHelperGetProvSignerFromChain(prov, 0, 0, 0)
            };
            if !signer.is_null() && (*signer).csCertChain > 0 && !(*signer).pasCertChain.is_null() {
                let cert = (*(*signer).pasCertChain).pCert;
                let mut name = [0u16; 128];
                let n = CertGetNameStringW(
                    cert,
                    CERT_NAME_SIMPLE_DISPLAY_TYPE,
                    0,
                    std::ptr::null(),
                    name.as_mut_ptr(),
                    name.len() as u32,
                );
                let len = (n as usize).saturating_sub(1).min(name.len());
                nvidia = String::from_utf16_lossy(&name[..len])
                    .to_ascii_lowercase()
                    .starts_with("nvidia");
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&raw mut data).cast(),
        );
        trusted && nvidia
    }
}

fn wide(p: &Path) -> Vec<u16> {
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    s.strip_prefix(r"\\?\")
        .unwrap_or(&s)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

unsafe fn load_core(dir: &Path) -> Option<CoreApi> {
    let w = wide(&dir.join("sl.interposer.dll"));
    if !is_signed_by_nvidia(&w) {
        safety::log_line(&format!(
            "[Streamline] refusing {}\\sl.interposer.dll: no valid NVIDIA signature (use the production DLLs of the official SDK release)",
            dir.display()
        ));
        return None;
    }
    let h = unsafe {
        LoadLibraryExW(
            w.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if h.is_null() {
        safety::log_line("[Streamline] LoadLibraryExW(sl.interposer.dll) failed");
        return None;
    }
    macro_rules! sym {
        ($name:literal) => {
            match unsafe { GetProcAddress(h, concat!($name, "\0").as_ptr()) } {
                Some(p) => unsafe { std::mem::transmute(p) },
                None => {
                    safety::log_line(concat!("[Streamline] missing export ", $name));
                    return None;
                }
            }
        };
    }
    Some(CoreApi {
        init: sym!("slInit"),
        shutdown: sym!("slShutdown"),
        is_feature_supported: sym!("slIsFeatureSupported"),
        set_tag_for_frame: sym!("slSetTagForFrame"),
        set_constants: sym!("slSetConstants"),
        evaluate: sym!("slEvaluateFeature"),
        upgrade_interface: sym!("slUpgradeInterface"),
        get_native_interface: sym!("slGetNativeInterface"),
        get_feature_function: sym!("slGetFeatureFunction"),
        get_new_frame_token: sym!("slGetNewFrameToken"),
        set_d3d_device: sym!("slSetD3DDevice"),
        set_feature_loaded: sym!("slSetFeatureLoaded"),
    })
}

/// `mfg\MFGUnlocker.dll` next to the game EXE, i.e. inside `assets`.
fn mfg_unlocker_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("mfg").join(MFG_UNLOCKER_DLL))
}

/// `(can be selected, loaded in this run)` for the third-party MFG Unlocker. It must not depend on
/// `selectable`: RTX 30 and 20 cards only report DLSS Frame Generation once it is loaded.
pub fn mfg_unlocker_state() -> (bool, bool) {
    let present = missing_for(NvFeature::DlssFrameGen) == Unavail::None
        && mfg_unlocker_path().is_some_and(|p| p.is_file());
    (present, MFG_UNLOCKER_LOADED.load(Ordering::Acquire))
}

/// Off unless the user turned it on (env `GTA6_MFG_UNLOCKER` first, then settings.json).
fn mfg_unlocker_requested() -> bool {
    match std::env::var("GTA6_MFG_UNLOCKER") {
        Ok(s) if !s.trim().is_empty() => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true")
        }
        _ => crate::pc_settings::mfg_unlocker_from_settings(),
    }
}

/// Loads the user's MFG Unlocker (BD-019). It patches NVIDIA's DLLs as they are loaded, so it has
/// to come before `sl.interposer.dll`, and it pins itself: it cannot be unloaded during a run.
fn load_mfg_unlocker() {
    if !mfg_unlocker_requested() {
        return;
    }
    let Some(path) = mfg_unlocker_path() else {
        return;
    };
    if !path.is_file() {
        safety::log_line(&format!(
            "[Streamline] MFG Unlocker is enabled but {} does not exist; continuing without it",
            path.display()
        ));
        return;
    }
    safety::log_line(&format!(
        "[Streamline] loading third-party {} (it patches NVIDIA code in memory; not covered by any project validation)",
        path.display()
    ));
    let w = wide(&path);
    let h = unsafe {
        LoadLibraryExW(
            w.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    MFG_UNLOCKER_LOADED.store(!h.is_null(), Ordering::Release);
    safety::log_line(if h.is_null() {
        "[Streamline] LoadLibraryExW(MFGUnlocker.dll) failed; continuing without it"
    } else {
        "[Streamline] MFG Unlocker loaded; the driver-reported multiplier limit still applies"
    });
}

/// Starts the Streamline session when the GPU is NVIDIA and the user supplied the DLLs, whether or
/// not a feature is selected yet: `slInit` and the proxy queue cannot be added to a running game.
/// Must run after device creation and before the presenting queue and the swapchain exist.
pub fn boot(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    let want_dlss = crate::fsr::requested_upscale_mode() == crate::fsr::UpscaleMode::Dlss;
    let want_dlssg = crate::framegen::requested_mode().is_dlssg();
    let want_reflex = requested_reflex_mode() != ReflexMode::Off;
    if crate::blackbox::is_prewarm_mode() {
        return;
    }
    let supported = !is_warp && vendor_id == 0x10de;
    if !(want_dlss || want_dlssg || want_reflex) && !(supported && sdk_dir().is_some()) {
        return;
    }
    SESSION.get_or_init(|| {
        if !supported {
            safety::log_line(&format!(
                "[Streamline] NVIDIA features requested on a non-NVIDIA adapter (vendor={vendor_id:#06x}, warp={is_warp}); staying native"
            ));
            return None;
        }
        match unsafe { start_session(device) } {
            Ok(s) => {
                // `slInit` loads every requested plugin; see `create_present_queue`.
                DLSSG_LOADED.store(s.dlssg.is_some(), Ordering::Release);
                SESSION_LIVE.store(true, Ordering::Release);
                Some(s)
            }
            Err(reason) => {
                UNAVAIL_REASON.store(reason as u32, Ordering::Release);
                safety::log_line(&format!(
                    "[Streamline] session not started ({reason:?}); staying on native TAA2 / native swapchain"
                ));
                None
            }
        }
    });
}

unsafe fn start_session(device: &ID3D12Device) -> Result<Session, Unavail> {
    let dir = sdk_dir().ok_or(Unavail::MissingFiles)?;
    load_mfg_unlocker();
    let api = unsafe { load_core(dir) }.ok_or(Unavail::InitFailed)?;

    // Only features whose files exist are requested. DLSS-G must be among them: a feature missing
    // from `slInit` can never be loaded later.
    let mut features = vec![FEATURE_PCL];
    if has_all(dir, REFLEX_DLLS) {
        features.push(FEATURE_REFLEX);
    }
    if has_all(dir, DLSS_DLLS) {
        features.push(FEATURE_DLSS);
    }
    if has_all(dir, DLSSG_DLLS) {
        features.push(FEATURE_DLSS_G);
    }

    let dir_w = wide(dir);
    let paths = [dir_w.as_ptr()];
    let logs_w = wide(&safety::build_dir());
    let prefs = Preferences {
        base: Base::new(T_PREFERENCES, 1),
        show_console: 0,
        log_level: 1,
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: 1,
        path_to_logs_and_data: logs_w.as_ptr(),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(sl_log_callback),
        // OTA stays off on purpose: no download without the user asking for one.
        flags: PREF_DISABLE_CL_STATE_TRACKING
            | PREF_USE_MANUAL_HOOKING
            | PREF_USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: 0,
        engine_version: c"1.0".as_ptr(),
        project_id: c"6f0a5e0e-3b1c-4c7e-9a42-5d1f7c2b8e90".as_ptr(),
        render_api: RENDER_API_D3D12,
    };
    if !check(unsafe { (api.init)(&prefs, SL_SDK_VERSION) }, "slInit") {
        return Err(Unavail::InitFailed);
    }
    let fail = |api: &CoreApi, reason| {
        unsafe { (api.shutdown)() };
        Err(reason)
    };
    if !check(unsafe { (api.set_d3d_device)(device.as_raw()) }, "slSetD3DDevice") {
        return fail(&api, Unavail::InitFailed);
    }

    let luid = unsafe { device.GetAdapterLuid() };
    let adapter = AdapterInfo {
        base: Base::new(T_ADAPTER_INFO, 1),
        device_luid: (&raw const luid).cast(),
        device_luid_size: std::mem::size_of_val(&luid) as u32,
        vk_physical_device: std::ptr::null_mut(),
    };
    let supported = |f: u32| {
        if !features.contains(&f) {
            return false;
        }
        let r = unsafe { (api.is_feature_supported)(f, &adapter) };
        if r != SL_OK {
            safety::log_line(&format!(
                "[Streamline] feature {f} not supported by this GPU/driver/OS (sl::Result={r})"
            ));
        }
        r == SL_OK
    };
    let func = |f: u32, name: &CStr| -> Option<*mut c_void> {
        let mut p = std::ptr::null_mut();
        let r = unsafe { (api.get_feature_function)(f, name.as_ptr(), &mut p) };
        (check(r, &name.to_string_lossy()) && !p.is_null()).then_some(p)
    };
    macro_rules! ffn {
        ($f:expr, $name:literal) => {
            func($f, $name).map(|p| unsafe { std::mem::transmute(p) })
        };
    }

    let dlss = supported(FEATURE_DLSS)
        .then(|| {
            Some(DlssApi {
                set_options: ffn!(FEATURE_DLSS, c"slDLSSSetOptions")?,
                get_optimal: ffn!(FEATURE_DLSS, c"slDLSSGetOptimalSettings")?,
            })
        })
        .flatten();
    let reflex = (supported(FEATURE_REFLEX) && supported(FEATURE_PCL))
        .then(|| {
            Some(ReflexApi {
                sleep: ffn!(FEATURE_REFLEX, c"slReflexSleep")?,
                set_options: ffn!(FEATURE_REFLEX, c"slReflexSetOptions")?,
                set_marker: ffn!(FEATURE_PCL, c"slPCLSetMarker")?,
            })
        })
        .flatten();
    let dlssg = (reflex.is_some() && supported(FEATURE_DLSS_G))
        .then(|| {
            Some(DlssgApi {
                set_options: ffn!(FEATURE_DLSS_G, c"slDLSSGSetOptions")?,
                get_state: ffn!(FEATURE_DLSS_G, c"slDLSSGGetState")?,
            })
        })
        .flatten();
    if dlss.is_none() && dlssg.is_none() && reflex.is_none() {
        return fail(&api, Unavail::Unsupported);
    }

    let Some(proxy_device) = (unsafe { upgrade(&api, device) }) else {
        return fail(&api, Unavail::InitFailed);
    };
    safety::log_line(&format!(
        "[Streamline] session started from {}: DLSS={} DLSS-G={} Reflex={}",
        dir.display(),
        dlss.is_some(),
        dlssg.is_some(),
        reflex.is_some()
    ));
    Ok(Session {
        api,
        dlss,
        dlssg,
        reflex,
        proxy_device,
        proxy_queue: OnceLock::new(),
    })
}

/// `slUpgradeInterface` on a new reference; the caller's native interface is left untouched.
unsafe fn upgrade<T: Interface + Clone>(api: &CoreApi, native: &T) -> Option<T> {
    let raw = native.clone().into_raw();
    let mut p = raw;
    let ok = check(unsafe { (api.upgrade_interface)(&mut p) }, "slUpgradeInterface");
    if !ok || p.is_null() {
        drop(unsafe { T::from_raw(raw) });
        return None;
    }
    Some(unsafe { T::from_raw(p) })
}

/// Creates the presenting queue through the proxy device (mandatory
/// `eID3D12Device_CreateCommandQueue` hook) and returns the *native* queue for the engine.
/// `None` = no session, the caller creates the queue natively.
pub fn create_present_queue(desc: &D3D12_COMMAND_QUEUE_DESC) -> Option<ID3D12CommandQueue> {
    let s = session()?;
    let proxy: ID3D12CommandQueue = match unsafe { s.proxy_device.CreateCommandQueue(desc) } {
        Ok(q) => q,
        Err(e) => {
            deactivate(&format!("proxy CreateCommandQueue failed: {e}"));
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    if !check(
        unsafe { (s.api.get_native_interface)(proxy.as_raw(), &mut native) },
        "slGetNativeInterface(queue)",
    ) || native.is_null()
    {
        deactivate("native presenting queue unavailable");
        return None;
    }
    let _ = s.proxy_queue.set(proxy);
    if let Some(d) = &s.dlssg {
        // Multi-frame support, so that the menu can offer x3/x4 before the plugin is in use.
        if let Some(st) = dlssg_state(d) {
            DLSSG_MAX_GENERATED.store(st.num_frames_to_generate_max.max(1), Ordering::Relaxed);
        }
        // DLSS-G has seen the presenting queue; without a swapchain yet it can be unloaded.
        if dlssg_switch_pending() {
            apply_dlssg_switch();
        }
    }
    Some(unsafe { ID3D12CommandQueue::from_raw(native) })
}

/// Creates the swapchain through the proxy factory. `None` = the caller creates it natively.
pub fn create_swap_chain(
    factory: &IDXGIFactory4,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> Option<IDXGISwapChain1> {
    let s = session()?;
    let queue = s.proxy_queue.get()?;
    let Some(proxy_factory) = (unsafe { upgrade(&s.api, factory) }) else {
        deactivate("proxy factory unavailable");
        return None;
    };
    let create =
        || unsafe { proxy_factory.CreateSwapChainForHwnd(queue, hwnd, desc, None, None) };
    let mut res = create();
    if let (Err(e), true) = (&res, dlssg_loaded()) {
        safety::log_line(&format!(
            "[Streamline] swapchain with DLSS-G failed ({e}); frame generation turned off"
        ));
        DLSSG_FAILED.store(true, Ordering::Release);
        apply_dlssg_switch();
        res = create();
    }
    match res {
        Ok(sc) => {
            safety::log_line(&format!(
                "[Streamline] swapchain created through the SDK proxy (BD-018), DLSS-G loaded={}",
                dlssg_loaded()
            ));
            Some(sc)
        }
        Err(e) => {
            deactivate(&format!("proxy CreateSwapChainForHwnd failed: {e}"));
            None
        }
    }
}

/// Whether the DLSS-G plugin must be loaded for the current settings.
fn dlssg_wanted(available: bool, requested: bool, failed: bool, unload_failed: bool) -> bool {
    unload_failed || (available && requested && !failed)
}

/// The DLSS-G plugin has to be loaded or unloaded, which needs a new swapchain.
pub fn dlssg_switch_pending() -> bool {
    let Some(s) = session() else { return false };
    dlssg_loaded()
        != dlssg_wanted(
            s.dlssg.is_some(),
            crate::framegen::requested_mode().is_dlssg(),
            DLSSG_FAILED.load(Ordering::Acquire),
            DLSSG_UNLOAD_FAILED.load(Ordering::Acquire),
        )
}

/// Loads or unloads DLSS-G to match the settings. Present thread only, with the GPU idle and no
/// swapchain alive (SDK DLSS-G guide §18). Afterwards `dlssg_switch_pending` is false.
pub fn apply_dlssg_switch() {
    let Some(s) = session() else { return };
    let load = !dlssg_loaded();
    let r = unsafe { (s.api.set_feature_loaded)(FEATURE_DLSS_G, load) };
    if check(r, "slSetFeatureLoaded(DLSS-G)") {
        DLSSG_LOADED.store(load, Ordering::Release);
        safety::log_line(&format!(
            "[Streamline] DLSS-G plugin {}",
            if load { "loaded" } else { "unloaded" }
        ));
    } else if load {
        DLSSG_FAILED.store(true, Ordering::Release);
    } else {
        DLSSG_UNLOAD_FAILED.store(true, Ordering::Release);
    }
    // Options are sent again to a freshly loaded plugin.
    DLSSG_APPLIED.store(u32::MAX, Ordering::Release);
}

/// Permanently stops using Streamline in this process (only while no proxy swapchain exists).
fn deactivate(why: &str) {
    SESSION_LIVE.store(false, Ordering::Release);
    UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
    safety::log_line(&format!("[Streamline] session disabled: {why}"));
}

// =============================================================================
// Frame identity: simulation -> render -> present
// =============================================================================

/// Furthest the presented frame may trail the newest simulated one before ids are resynced.
/// Streamline keeps 6 frame tokens alive, so this must stay below that.
const MAX_LAG: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rendered {
    id: u32,
    /// Constants, depth and motion vectors were provided and interpolation makes sense.
    fg_ready: bool,
}

/// RAGE's main, render and submission threads each see frames in order but share no frame number,
/// so the id is carried through in-order queues. Render -> present is exact (it matters for frame
/// generation); simulation -> render is resynced within `MAX_LAG` (it only affects Reflex pacing).
#[derive(Default)]
struct FramePairing {
    sim_latest: u32,
    render_last: u32,
    present_last: u32,
    rendered: VecDeque<Rendered>,
}

impl FramePairing {
    fn sim_start(&mut self) -> u32 {
        self.sim_latest += 1;
        self.sim_latest
    }

    fn next_after(&mut self, last: u32) -> u32 {
        let id = (last + 1).max(self.sim_latest.saturating_sub(MAX_LAG));
        self.sim_latest = self.sim_latest.max(id);
        id
    }

    fn render_begin(&mut self) -> u32 {
        let id = self.next_after(self.render_last.max(self.present_last));
        self.render_last = id;
        id
    }

    fn render_done(&mut self, r: Rendered) {
        self.rendered.push_back(r);
        while self.rendered.len() > MAX_LAG as usize {
            self.rendered.pop_front();
        }
    }

    /// Id the next present will most likely use.
    fn submit_id(&mut self) -> u32 {
        let last = self.present_last;
        match self.rendered.iter().find(|r| r.id > last) {
            Some(r) => r.id,
            None => self.next_after(last),
        }
    }

    fn present_take(&mut self) -> Rendered {
        while let Some(r) = self.rendered.pop_front() {
            if r.id > self.present_last {
                self.present_last = r.id;
                return r;
            }
        }
        let id = self.next_after(self.present_last.max(self.render_last));
        self.present_last = id;
        Rendered {
            id,
            fg_ready: false,
        }
    }
}

struct TokenCache([(u32, Token); 8]);
unsafe impl Send for TokenCache {}

struct FrameState {
    pairing: FramePairing,
    tokens: TokenCache,
    render: Option<RenderFrame>,
    prev_camera: Option<Camera>,
}

static FRAMES: Mutex<FrameState> = Mutex::new(FrameState {
    pairing: FramePairing {
        sim_latest: 0,
        render_last: 0,
        present_last: 0,
        rendered: VecDeque::new(),
    },
    tokens: TokenCache([(0, std::ptr::null_mut()); 8]),
    render: None,
    prev_camera: None,
});

impl FrameState {
    /// The SDK returns a *new* token when asked for any id but the latest, so each id is asked
    /// once and remembered.
    fn token(&mut self, s: &Session, id: u32) -> Option<Token> {
        let slot = &mut self.tokens.0[(id % 8) as usize];
        if slot.0 != id || slot.1.is_null() {
            let mut t = std::ptr::null_mut();
            let r = unsafe { (s.api.get_new_frame_token)(&mut t, &id) };
            if !check(r, "slGetNewFrameToken") || t.is_null() {
                return None;
            }
            *slot = (id, t);
        }
        Some(slot.1)
    }
}

// =============================================================================
// Reflex
// =============================================================================

fn marker(s: &Session, m: u32, token: Token) {
    if let Some(r) = &s.reflex {
        check(unsafe { (r.set_marker)(m, token) }, "slPCLSetMarker");
    }
}

/// Start of a main-loop update, right before input is sampled: Reflex sleep + SimulationStart.
pub fn on_simulation_start() {
    let Some(s) = session() else { return };
    let Some(r) = &s.reflex else { return };
    let token = {
        let mut f = FRAMES.lock();
        let id = f.pairing.sim_start();
        f.token(s, id)
    };
    let Some(token) = token else { return };
    // `slReflexSleep` may block for most of a frame: no lock is held here.
    if check(unsafe { (r.sleep)(token) }, "slReflexSleep") {
        STAT_SLEEP_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    marker(s, PCL_SIMULATION_START, token);
}

static SUBMIT_MARKED: AtomicBool = AtomicBool::new(false);

/// First Direct submission after a present: SimulationEnd + RenderSubmitStart.
#[inline]
pub fn note_render_submit() {
    if !session_live() || SUBMIT_MARKED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(s) = session() else { return };
    let token = {
        let mut f = FRAMES.lock();
        let id = f.pairing.submit_id();
        f.token(s, id)
    };
    if let Some(t) = token {
        marker(s, PCL_SIMULATION_END, t);
        marker(s, PCL_RENDER_SUBMIT_START, t);
    }
}

fn fps_cap_to_us(cap: Option<f64>) -> u32 {
    match cap {
        Some(c) if c >= 1.0 => (1_000_000.0 / c).round() as u32,
        _ => 0,
    }
}

/// Reflex mode in force, for the OSD: what the SDK accepted, not what was requested.
pub fn active_reflex_mode() -> ReflexMode {
    if session_live() {
        ReflexMode::from_u32(REFLEX_APPLIED.load(Ordering::Acquire))
    } else {
        ReflexMode::Off
    }
}

fn apply_reflex_options(s: &Session) {
    let Some(r) = &s.reflex else { return };
    let mode = effective_reflex_mode(
        requested_reflex_mode(),
        dlssg_loaded(),
        crate::framegen::requested_mode().is_dlssg(),
    );
    let limit = if mode == ReflexMode::Off {
        0
    } else {
        fps_cap_to_us(crate::present::active_fps_cap())
    };
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    let sig = ((mode as u64) << 32) | u64::from(limit);
    if LAST.swap(sig, Ordering::AcqRel) == sig {
        return;
    }
    let o = ReflexOptions {
        base: Base::new(T_REFLEX_OPTIONS, 1),
        mode: mode as i32,
        frame_limit_us: limit,
        use_markers_to_optimize: 0,
        virtual_key: 0,
        id_thread: 0,
    };
    if check(unsafe { (r.set_options)(&o) }, "slReflexSetOptions") {
        REFLEX_APPLIED.store(mode as u32, Ordering::Release);
        safety::log_line(&format!(
            "[Streamline] Reflex mode={} frame_limit_us={limit}",
            mode.as_str()
        ));
    }
}

// =============================================================================
// Camera constants
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub basis: CameraBasis,
    pub near: f32,
    pub far: f32,
    /// Vertical field of view in radians.
    pub fov_y: f32,
    pub aspect: f32,
}

fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut o = [[0.0; 4]; 4];
    for (r, row) in o.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = (0..4)
                .map(|k| f64::from(a[r][k]) * f64::from(b[k][c]))
                .sum::<f64>() as f32;
        }
    }
    o
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl Camera {
    /// `(sx, sy, A, B)`: clip = (x*sx, y*sy, z*A + B, z), reversed depth (near -> 1, far -> 0).
    fn projection_terms(&self) -> (f32, f32, f32, f32) {
        let sy = 1.0 / (self.fov_y * 0.5).tan();
        let d = self.far - self.near;
        (sy / self.aspect, sy, -self.near / d, self.far * self.near / d)
    }

    /// Row-vector, unjittered view -> clip (view: +x right, +y up, +z forward).
    fn view_to_clip(&self) -> Mat4 {
        let (sx, sy, a, b) = self.projection_terms();
        [
            [sx, 0.0, 0.0, 0.0],
            [0.0, sy, 0.0, 0.0],
            [0.0, 0.0, a, 1.0],
            [0.0, 0.0, b, 0.0],
        ]
    }

    fn clip_to_view(&self) -> Mat4 {
        let (sx, sy, a, b) = self.projection_terms();
        [
            [1.0 / sx, 0.0, 0.0, 0.0],
            [0.0, 1.0 / sy, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0 / b],
            [0.0, 0.0, 1.0, -a / b],
        ]
    }

    /// View space of `self` -> view space of `to`, without going through large world coordinates.
    fn view_to_view(&self, to: &Camera) -> Mat4 {
        let (f, t) = (&self.basis, &to.basis);
        let d = [
            f.pos[0] - t.pos[0],
            f.pos[1] - t.pos[1],
            f.pos[2] - t.pos[2],
        ];
        let row = |v: [f32; 3], w: f32| [dot(v, t.right), dot(v, t.up), dot(v, t.forward), w];
        [
            row(f.right, 0.0),
            row(f.up, 0.0),
            row(f.forward, 0.0),
            row(d, 1.0),
        ]
    }

    fn clip_to_clip(&self, to: &Camera) -> Mat4 {
        mul(
            &mul(&self.clip_to_view(), &self.view_to_view(to)),
            &to.view_to_clip(),
        )
    }
}

const IDENTITY: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn build_constants(
    cam: &Camera,
    prev: &Camera,
    jitter: (f32, f32),
    mvec_scale: (f32, f32),
    mvec_jittered: bool,
    reset: bool,
) -> Constants {
    Constants {
        base: Base::new(T_CONSTANTS, 2),
        camera_view_to_clip: cam.view_to_clip(),
        clip_to_camera_view: cam.clip_to_view(),
        clip_to_lens_clip: IDENTITY,
        clip_to_prev_clip: cam.clip_to_clip(prev),
        prev_clip_to_clip: prev.clip_to_clip(cam),
        jitter_offset: [jitter.0, jitter.1],
        mvec_scale: [mvec_scale.0, mvec_scale.1],
        camera_pinhole_offset: [0.0; 2],
        camera_pos: cam.basis.pos,
        camera_up: cam.basis.up,
        camera_right: cam.basis.right,
        camera_fwd: cam.basis.forward,
        camera_near: cam.near,
        camera_far: cam.far,
        camera_fov: cam.fov_y,
        camera_aspect_ratio: cam.aspect,
        motion_vectors_invalid_value: INVALID_FLOAT,
        depth_inverted: SL_TRUE,
        camera_motion_included: SL_TRUE,
        motion_vectors_3d: SL_FALSE,
        reset: u8::from(reset),
        orthographic_projection: SL_FALSE,
        motion_vectors_dilated: SL_FALSE,
        motion_vectors_jittered: u8::from(mvec_jittered),
        min_relative_linear_depth_object_separation: 40.0,
    }
}

// =============================================================================
// Render thread: one upscaler dispatch per 3D frame
// =============================================================================

#[derive(Clone, Copy)]
struct RenderFrame {
    id: u32,
    camera: Camera,
    prev: Camera,
    reset: bool,
    constants_set: bool,
}

/// Opens the render-side frame before RAGE's upscaler runs.
pub fn begin_render_frame(camera: Camera, reset: bool) {
    let mut f = FRAMES.lock();
    let id = f.pairing.render_begin();
    let prev = f.prev_camera.replace(camera).unwrap_or(camera);
    f.render = Some(RenderFrame {
        id,
        camera,
        prev: if reset { camera } else { prev },
        reset,
        constants_set: false,
    });
}

/// Sets the per-frame constants once (the SDK rejects a second call for the same frame).
/// Returns the frame token.
fn ensure_constants(
    s: &Session,
    jitter: (f32, f32),
    mvec_scale: (f32, f32),
    mvec_jittered: bool,
    extra_reset: bool,
) -> Option<Token> {
    let mut f = FRAMES.lock();
    let rf = f.render?;
    let token = f.token(s, rf.id)?;
    if !rf.constants_set {
        let c = build_constants(
            &rf.camera,
            &rf.prev,
            jitter,
            mvec_scale,
            mvec_jittered,
            rf.reset || extra_reset,
        );
        let r = unsafe { (s.api.set_constants)(&c, token, &ViewportHandle::MAIN) };
        if !check(r, "slSetConstants") {
            return None;
        }
        if let Some(rf) = &mut f.render {
            rf.constants_set = true;
        }
    }
    Some(token)
}

/// Inputs DLSS Frame Generation needs from the render thread.
pub struct FrameGenInputs {
    pub command_list: *mut c_void,
    pub depth: *mut c_void,
    pub motion_vectors: *mut c_void,
    /// Current D3D12 state of both resources.
    pub state: u32,
    pub render: (u32, u32),
    pub jitter: (f32, f32),
    /// False on pause and fades: the frame is presented without generated ones.
    pub interpolate: bool,
}

/// Closes the render-side frame and queues it for the presenting thread.
pub fn end_render_frame(inputs: Option<FrameGenInputs>) {
    let Some(s) = session() else { return };
    let mut fg_ready = false;
    if let (Some(i), Some(_)) = (inputs, &s.dlssg) {
        let scale = (1.0 / i.render.0 as f32, 1.0 / i.render.1 as f32);
        if let Some(token) = ensure_constants(s, i.jitter, scale, false, false) {
            let depth = SlResource::texture(i.depth, i.state);
            let mvec = SlResource::texture(i.motion_vectors, i.state);
            let e = Extent::wh(i.render);
            // RAGE reuses both targets before the frame is presented, hence "only valid now":
            // the SDK records its own copy on this command list.
            let tags = [
                ResourceTag::new(&depth, BUFFER_DEPTH, LIFECYCLE_ONLY_VALID_NOW, e),
                ResourceTag::new(&mvec, BUFFER_MOTION_VECTORS, LIFECYCLE_ONLY_VALID_NOW, e),
            ];
            let r = unsafe {
                (s.api.set_tag_for_frame)(
                    token,
                    &ViewportHandle::MAIN,
                    tags.as_ptr(),
                    tags.len() as u32,
                    i.command_list,
                )
            };
            fg_ready = check(r, "slSetTagForFrame(depth, mvec)") && i.interpolate;
        }
    }
    let mut f = FRAMES.lock();
    if let Some(rf) = f.render.take() {
        f.pairing.render_done(Rendered { id: rf.id, fg_ready });
    }
}

// =============================================================================
// DLSS Super Resolution / DLAA
// =============================================================================

const DLSS_MAX_PERFORMANCE: u32 = 1;
const DLSS_BALANCED: u32 = 2;
const DLSS_MAX_QUALITY: u32 = 3;
const DLSS_DLAA: u32 = 6;

/// DLSS quality mode closest to the render scale chosen by the user.
fn dlss_mode_for(render: (u32, u32), output: (u32, u32)) -> u32 {
    let scale = render.0 as f32 / output.0.max(1) as f32;
    if render == output {
        DLSS_DLAA
    } else if scale >= 0.625 {
        DLSS_MAX_QUALITY
    } else if scale >= 0.54 {
        DLSS_BALANCED
    } else {
        DLSS_MAX_PERFORMANCE
    }
}

/// Number of jitter phases NVIDIA recommends: 8 * (output / render)^2.
pub fn jitter_phase_count(render_w: u32, output_w: u32) -> i32 {
    let r = f64::from(output_w) / f64::from(render_w.max(1));
    ((8.0 * r * r).ceil() as i32).max(8)
}

fn halton(mut i: u32, base: u32) -> f32 {
    let (mut f, mut r) = (1.0f32, 0.0f32);
    while i > 0 {
        f /= base as f32;
        r += f * (i % base) as f32;
        i /= base;
    }
    r
}

/// Halton(2,3) sub-pixel offset in [-0.5, 0.5).
pub fn jitter_offset(index: i32, phases: i32) -> (f32, f32) {
    let i = index.rem_euclid(phases.max(1)) as u32 + 1;
    (halton(i, 2) - 0.5, halton(i, 3) - 0.5)
}

#[derive(Clone, Copy)]
pub struct Texture {
    pub resource: *mut c_void,
    /// `D3D12_RESOURCE_STATES` the texture is in when DLSS runs.
    pub state: u32,
}

pub struct DlssInputs {
    pub command_list: *mut c_void,
    pub color: Texture,
    pub depth: Texture,
    pub motion_vectors: Texture,
    pub exposure: Option<Texture>,
    pub output: Texture,
    pub render: (u32, u32),
    pub upscale: (u32, u32),
    pub jitter: (f32, f32),
    pub mv_scale: (f32, f32),
    pub mv_jittered: bool,
    pub pre_exposure: f32,
    pub hdr: bool,
    pub reset: bool,
}

fn dlss_options(mode: u32, preset: DlssPreset, i: &DlssInputs) -> DlssOptions {
    DlssOptions {
        base: Base::new(T_DLSS_OPTIONS, 3),
        mode,
        output_width: i.upscale.0,
        output_height: i.upscale.1,
        sharpness: 0.0,
        pre_exposure: if i.pre_exposure.is_finite() && i.pre_exposure > 0.0 {
            i.pre_exposure
        } else {
            1.0
        },
        exposure_scale: 1.0,
        color_buffers_hdr: u8::from(i.hdr),
        indicator_invert_axis_x: SL_FALSE,
        indicator_invert_axis_y: SL_FALSE,
        presets: [preset.sl_value(); 6],
        use_auto_exposure: u8::from(i.exposure.is_none()),
        alpha_upscaling_enabled: SL_FALSE,
    }
}

/// Logs once per resolution and preset what DLSS will run with, including the SDK's range.
fn log_dlss_setup(d: &DlssApi, o: &DlssOptions, i: &DlssInputs) {
    type Setup = ((u32, u32), (u32, u32), u32);
    static LAST: Mutex<Option<Setup>> = Mutex::new(None);
    let setup = (i.render, i.upscale, o.presets[0]);
    if LAST.lock().replace(setup) == Some(setup) {
        return;
    }
    let mut opt: DlssOptimalSettings = unsafe { std::mem::zeroed() };
    opt.base = Base::new(T_DLSS_OPTIMAL, 1);
    check(unsafe { (d.get_optimal)(o, &mut opt) }, "slDLSSGetOptimalSettings");
    safety::log_line(&format!(
        "[Streamline] DLSS mode={} preset={} render={}x{} output={}x{} sdk_range={}x{}..{}x{} hdr={} auto_exposure={} mv_scale=({:.4},{:.4})",
        o.mode,
        requested_dlss_preset().as_str(),
        i.render.0,
        i.render.1,
        i.upscale.0,
        i.upscale.1,
        opt.render_width_min,
        opt.render_height_min,
        opt.render_width_max,
        opt.render_height_max,
        i.hdr,
        i.exposure.is_none(),
        i.mv_scale.0,
        i.mv_scale.1,
    ));
}

/// Records DLSS on the engine's open Direct command list. The caller restores its own command
/// list state afterwards (RAGE's FSR backend already does).
pub fn evaluate_dlss(i: &DlssInputs) -> bool {
    let ok = try_evaluate_dlss(i).is_some();
    if ok {
        STAT_DLSS_OK.fetch_add(1, Ordering::Relaxed);
    } else {
        let n = STAT_DLSS_ERR.fetch_add(1, Ordering::Relaxed) + 1;
        // A few consecutive-in-practice failures: give up and let the selector return to TAA2.
        if n == 3 && !DLSS_FAILED.swap(true, Ordering::AcqRel) {
            safety::log_line("[Streamline] DLSS failed 3 times; falling back to native TAA2");
        }
    }
    ok
}

fn try_evaluate_dlss(i: &DlssInputs) -> Option<()> {
    let s = session()?;
    let d = s.dlss.as_ref()?;
    if i.render.0 == 0 || i.render.1 == 0 || i.color.resource.is_null() || i.output.resource.is_null()
    {
        return None;
    }
    let scale = (
        i.mv_scale.0 / i.render.0 as f32,
        i.mv_scale.1 / i.render.1 as f32,
    );
    let token = ensure_constants(s, i.jitter, scale, i.mv_jittered, i.reset)?;
    let o = dlss_options(dlss_mode_for(i.render, i.upscale), requested_dlss_preset(), i);
    log_dlss_setup(d, &o, i);
    if !check(
        unsafe { (d.set_options)(&ViewportHandle::MAIN, &o) },
        "slDLSSSetOptions",
    ) {
        return None;
    }

    let res = |t: Texture| SlResource::texture(t.resource, t.state);
    let (color, depth, mvec, output) =
        (res(i.color), res(i.depth), res(i.motion_vectors), res(i.output));
    let exposure = i.exposure.map(res);
    let (re, oe) = (Extent::wh(i.render), Extent::wh(i.upscale));
    let l = LIFECYCLE_VALID_UNTIL_EVALUATE;
    let mut tags = vec![
        ResourceTag::new(&color, BUFFER_SCALING_INPUT_COLOR, l, re),
        ResourceTag::new(&output, BUFFER_SCALING_OUTPUT_COLOR, l, oe),
        ResourceTag::new(&depth, BUFFER_DEPTH, l, re),
        ResourceTag::new(&mvec, BUFFER_MOTION_VECTORS, l, re),
    ];
    if let Some(e) = &exposure {
        tags.push(ResourceTag::new(e, BUFFER_EXPOSURE, l, Extent::default()));
    }
    let viewport = ViewportHandle::MAIN;
    let mut inputs: Vec<*const Base> = vec![&viewport.base];
    inputs.extend(tags.iter().map(|t| &raw const t.base));
    let r = unsafe {
        (s.api.evaluate)(
            FEATURE_DLSS,
            token,
            inputs.as_ptr(),
            inputs.len() as u32,
            i.command_list,
        )
    };
    check(r, "slEvaluateFeature(DLSS)").then_some(())
}

// =============================================================================
// Presenting thread
// =============================================================================

/// One present through the proxy swapchain.
pub struct PresentFrame {
    token: Token,
    fg_ready: bool,
}

/// Picks the frame about to be presented. `None` = no session.
pub fn begin_present() -> Option<PresentFrame> {
    let s = session()?;
    apply_reflex_options(s);
    let mut f = FRAMES.lock();
    let r = f.pairing.present_take();
    let token = f.token(s, r.id)?;
    Some(PresentFrame {
        token,
        fg_ready: r.fg_ready,
    })
}

fn set_dlssg_mode(d: &DlssgApi, generate: u32, retain_when_off: bool) -> bool {
    let o = DlssgOptions {
        base: Base::new(T_DLSSG_OPTIONS, 5),
        mode: u32::from(generate > 0),
        num_frames_to_generate: generate.max(1),
        flags: if retain_when_off {
            DLSSG_FLAG_RETAIN_RESOURCES_WHEN_OFF
        } else {
            0
        },
        dynamic_res_width: 0,
        dynamic_res_height: 0,
        num_back_buffers: 0,
        mvec_depth_width: 0,
        mvec_depth_height: 0,
        color_width: 0,
        color_height: 0,
        color_buffer_format: 0,
        mvec_buffer_format: 0,
        depth_buffer_format: 0,
        hud_less_buffer_format: 0,
        ui_buffer_format: 0,
        on_error_callback: std::ptr::null(),
        b_reserved15: 2, // sl::Boolean::eInvalid, the header default
        queue_parallelism_mode: 0,
        enable_user_interface_recomposition: SL_FALSE,
        dynamic_target_frame_rate: 0.0,
    };
    check(
        unsafe { (d.set_options)(&ViewportHandle::MAIN, &o) },
        "slDLSSGSetOptions",
    )
}

/// Generated frames per rendered frame for the current settings, bounded by the GPU.
fn frames_to_generate(requested: u32, gpu_max: u32) -> u32 {
    requested.min(gpu_max.max(1))
}

impl PresentFrame {
    /// Whether this present should carry generated frames, before any resource is prepared.
    pub fn wants_generation(&self, inputs_ok: bool) -> bool {
        self.fg_ready
            && inputs_ok
            && crate::framegen::requested_mode().is_dlssg()
            && !DLSSG_FAILED.load(Ordering::Acquire)
            && dlssg_loaded()
    }

    /// Tags the HUD-less image (and the UI layer) and switches generation on or off.
    /// Both textures must be in `COMMON` and stay unchanged until the present.
    pub fn configure_generation(
        &self,
        on: bool,
        hudless: Option<&ID3D12Resource>,
        ui: Option<&ID3D12Resource>,
        output: (u32, u32),
    ) {
        let Some(s) = session() else { return };
        let Some(d) = loaded_dlssg(s) else { return };
        let mut gen_n = 0;
        if let (true, Some(h)) = (on, hudless) {
            let h = SlResource::texture(h.as_raw(), 0);
            let u = ui.map(|u| SlResource::texture(u.as_raw(), 0));
            let e = Extent::wh(output);
            let l = LIFECYCLE_VALID_UNTIL_PRESENT;
            let mut tags = vec![ResourceTag::new(&h, BUFFER_HUDLESS_COLOR, l, e)];
            if let Some(u) = &u {
                tags.push(ResourceTag::new(u, BUFFER_UI_COLOR_AND_ALPHA, l, e));
            }
            let r = unsafe {
                (s.api.set_tag_for_frame)(
                    self.token,
                    &ViewportHandle::MAIN,
                    tags.as_ptr(),
                    tags.len() as u32,
                    std::ptr::null_mut(),
                )
            };
            if check(r, "slSetTagForFrame(hudless, ui)") {
                gen_n = frames_to_generate(
                    crate::framegen::requested_mode().dlssg_generated_frames(),
                    dlssg_max_generated(),
                );
            }
        }
        if DLSSG_APPLIED.load(Ordering::Acquire) != gen_n {
            if set_dlssg_mode(d, gen_n, true) {
                DLSSG_APPLIED.store(gen_n, Ordering::Release);
            } else {
                gen_n = 0;
            }
        }
        DLSSG_ON.store(gen_n > 0, Ordering::Release);
    }

    pub fn mark_present_start(&self) {
        if let Some(s) = session() {
            marker(s, PCL_RENDER_SUBMIT_END, self.token);
            marker(s, PCL_PRESENT_START, self.token);
        }
    }

    pub fn mark_present_end(&self) {
        let Some(s) = session() else { return };
        marker(s, PCL_PRESENT_END, self.token);
        SUBMIT_MARKED.store(false, Ordering::Release);
        if let Some(d) = loaded_dlssg(s) {
            poll_dlssg_state(d);
        }
    }
}

/// The plugin's functions, only while it is loaded.
fn loaded_dlssg(s: &Session) -> Option<&DlssgApi> {
    s.dlssg.as_ref().filter(|_| dlssg_loaded())
}

fn dlssg_state(d: &DlssgApi) -> Option<DlssgState> {
    let mut st: DlssgState = unsafe { std::mem::zeroed() };
    st.base = Base::new(T_DLSSG_STATE, 4);
    check(
        unsafe { (d.get_state)(&ViewportHandle::MAIN, &mut st, std::ptr::null()) },
        "slDLSSGGetState",
    )
    .then_some(st)
}

fn poll_dlssg_state(d: &DlssgApi) {
    let Some(st) = dlssg_state(d) else { return };
    DLSSG_MAX_GENERATED.store(st.num_frames_to_generate_max.max(1), Ordering::Relaxed);
    let shown = st.num_frames_actually_presented.max(1);
    DLSSG_LAST_PRESENTED.store(shown, Ordering::Relaxed);
    if !DLSSG_ON.load(Ordering::Relaxed) {
        *DLSSG_RATE.lock() = ShownRate::new();
        return;
    }
    DLSSG_STATUS.store(st.status, Ordering::Relaxed);
    DLSSG_RATE
        .lock()
        .add(Instant::now(), st.num_frames_actually_presented);
    STAT_DLSSG_ON_FRAMES.fetch_add(1, Ordering::Relaxed);
    STAT_DLSSG_GENERATED.fetch_add(u64::from(shown - 1), Ordering::Relaxed);
    static BAD: AtomicU32 = AtomicU32::new(0);
    if st.status == 0 {
        BAD.store(0, Ordering::Relaxed);
    } else if BAD.fetch_add(1, Ordering::Relaxed) == 120
        && !DLSSG_FAILED.swap(true, Ordering::AcqRel)
    {
        safety::log_line(&format!(
            "[Streamline] DLSS-G reported status={:#x} for 120 frames (1=resolution too low, 2=Reflex markers, 4=HDR format, 8=constants, 0x10=back buffer index); frame generation turned off",
            st.status
        ));
    }
}

/// Generation must be off, with the queue idle, while the swapchain buffers are replaced
/// (`keep_resources`) or the swapchain itself is released.
pub fn stop_generation(keep_resources: bool) {
    if let Some(d) = session().and_then(loaded_dlssg) {
        set_dlssg_mode(d, 0, keep_resources);
        DLSSG_APPLIED.store(0, Ordering::Release);
        DLSSG_ON.store(false, Ordering::Release);
        *DLSSG_RATE.lock() = ShownRate::new();
    }
}

/// Exit summary. `slShutdown` is deliberately not called: the process ends with
/// `TerminateProcess` while other threads may still be inside the SDK.
pub fn log_summary() {
    if SESSION.get().and_then(Option::as_ref).is_none() {
        return;
    }
    safety::log_line(&format!(
        "[Streamline] summary: live={} dlss_ok={} dlss_err={} dlssg_on_frames={} dlssg_generated={} reflex_sleeps={}",
        session_live(),
        STAT_DLSS_OK.load(Ordering::Relaxed),
        STAT_DLSS_ERR.load(Ordering::Relaxed),
        STAT_DLSSG_ON_FRAMES.load(Ordering::Relaxed),
        STAT_DLSSG_GENERATED.load(Ordering::Relaxed),
        STAT_SLEEP_CALLS.load(Ordering::Relaxed),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// Numbers printed by a C++ program compiled against the official 2.14.16 headers.
    #[test]
    fn abi_layout_matches_sdk_headers() {
        assert_eq!(size_of::<Base>(), 32);
        assert_eq!(size_of::<Preferences>(), 144);
        assert_eq!(offset_of!(Preferences, log_message_callback), 80);
        assert_eq!(offset_of!(Preferences, flags), 88);
        assert_eq!(offset_of!(Preferences, project_id), 128);
        assert_eq!(size_of::<AdapterInfo>(), 56);
        assert_eq!(size_of::<SlResource>(), 112);
        assert_eq!(offset_of!(SlResource, state), 64);
        assert_eq!(size_of::<ResourceTag>(), 64);
        assert_eq!(offset_of!(ResourceTag, extent), 48);
        assert_eq!(size_of::<ViewportHandle>(), 40);
        assert_eq!(size_of::<Constants>(), 456);
        assert_eq!(offset_of!(Constants, jitter_offset), 352);
        assert_eq!(offset_of!(Constants, depth_inverted), 444);
        assert_eq!(size_of::<DlssOptions>(), 88);
        assert_eq!(offset_of!(DlssOptions, presets), 60);
        assert_eq!(offset_of!(DlssOptions, use_auto_exposure), 84);
        assert_eq!(size_of::<DlssOptimalSettings>(), 64);
        assert_eq!(size_of::<DlssgOptions>(), 120);
        assert_eq!(offset_of!(DlssgOptions, on_error_callback), 96);
        assert_eq!(size_of::<DlssgState>(), 88);
        assert_eq!(offset_of!(DlssgState, num_frames_to_generate_max), 52);
        assert_eq!(size_of::<ReflexOptions>(), 48);
        assert_eq!(offset_of!(ReflexOptions, id_thread), 44);
    }

    #[test]
    fn frame_ids_follow_each_frame_through_the_three_threads() {
        let mut p = FramePairing::default();
        // Loading screen: presents without 3D still get unique, increasing ids.
        for _ in 0..5 {
            p.sim_start();
            assert!(!p.present_take().fg_ready);
        }
        // Pipeline two frames deep: the presented id is exactly the rendered one.
        let mut rendered = Vec::new();
        for _ in 0..2 {
            p.sim_start();
            let id = p.render_begin();
            p.render_done(Rendered { id, fg_ready: true });
            rendered.push(id);
        }
        for n in 0..50 {
            p.sim_start();
            let id = p.render_begin();
            p.render_done(Rendered { id, fg_ready: true });
            rendered.push(id);
            assert_eq!(p.submit_id(), rendered[n]);
            let r = p.present_take();
            assert_eq!((r.id, r.fg_ready), (rendered[n], true));
        }
        assert!(rendered.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn frame_ids_resync_when_a_thread_runs_ahead() {
        let mut p = FramePairing::default();
        for _ in 0..500 {
            p.sim_start();
        }
        let id = p.render_begin();
        assert_eq!(id, 500 - MAX_LAG);
        // Presents without any simulation tick never repeat an id.
        let mut last = 0;
        for _ in 0..10 {
            let r = p.present_take();
            assert!(r.id > last);
            last = r.id;
        }
        // Rendered frames that were never presented cannot pile up.
        for _ in 0..20 {
            let id = p.render_begin();
            p.render_done(Rendered { id, fg_ready: true });
        }
        assert_eq!(p.rendered.len(), MAX_LAG as usize);
    }

    fn camera(pos: [f32; 3], yaw: f32) -> Camera {
        let (s, c) = yaw.sin_cos();
        Camera {
            basis: CameraBasis {
                pos,
                right: [c, -s, 0.0],
                up: [0.0, 0.0, 1.0],
                forward: [s, c, 0.0],
            },
            near: 0.15,
            far: 10_000.0,
            fov_y: 0.9,
            aspect: 16.0 / 9.0,
        }
    }

    fn xf(v: [f32; 4], m: &Mat4) -> [f32; 4] {
        std::array::from_fn(|c| (0..4).map(|r| v[r] * m[r][c]).sum())
    }

    fn project(cam: &Camera, p: [f32; 3]) -> [f32; 4] {
        let b = &cam.basis;
        let d = [p[0] - b.pos[0], p[1] - b.pos[1], p[2] - b.pos[2]];
        let v = [dot(d, b.right), dot(d, b.up), dot(d, b.forward), 1.0];
        let c = xf(v, &cam.view_to_clip());
        [c[0] / c[3], c[1] / c[3], c[2] / c[3], 1.0]
    }

    #[test]
    fn projection_is_reversed_and_invertible() {
        let c = camera([0.0; 3], 0.0);
        let near = xf([0.0, 0.0, c.near, 1.0], &c.view_to_clip());
        let far = xf([0.0, 0.0, c.far, 1.0], &c.view_to_clip());
        assert!((near[2] / near[3] - 1.0).abs() < 1e-4);
        assert!((far[2] / far[3]).abs() < 1e-4);
        let id = mul(&c.view_to_clip(), &c.clip_to_view());
        for (r, row) in id.iter().enumerate() {
            for (k, v) in row.iter().enumerate() {
                assert!((v - f32::from(u8::from(r == k))).abs() < 1e-4, "{id:?}");
            }
        }
    }

    #[test]
    fn clip_to_prev_clip_reprojects_a_world_point() {
        // World coordinates of the size the game uses, to catch precision loss.
        let prev = camera([5000.0, -3000.0, 40.0], 0.30);
        let cur = camera([5000.4, -2999.7, 40.1], 0.33);
        let k = build_constants(&cur, &prev, (0.1, -0.2), (0.5, 0.5), false, false);
        let p = [5012.0, -2970.0, 43.0];
        let (now, before) = (project(&cur, p), project(&prev, p));
        let check = |from: [f32; 4], m: &Mat4, want: [f32; 4]| {
            let o = xf(from, m);
            for i in 0..2 {
                assert!((o[i] / o[3] - want[i]).abs() < 2e-3, "{o:?} vs {want:?}");
            }
        };
        check(now, &k.clip_to_prev_clip, before);
        check(before, &k.prev_clip_to_clip, now);
    }

    #[test]
    fn dlss_modes_and_jitter() {
        let out = (2560, 1440);
        assert_eq!(dlss_mode_for((2560, 1440), out), DLSS_DLAA);
        assert_eq!(dlss_mode_for((1920, 1080), out), DLSS_MAX_QUALITY);
        assert_eq!(dlss_mode_for((1706, 960), out), DLSS_MAX_QUALITY);
        assert_eq!(dlss_mode_for((1506, 846), out), DLSS_BALANCED);
        assert_eq!(dlss_mode_for((1280, 720), out), DLSS_MAX_PERFORMANCE);
        assert_eq!(jitter_phase_count(2560, 2560), 8);
        assert_eq!(jitter_phase_count(1280, 2560), 32);
        assert_eq!(jitter_offset(0, 8), (0.0, 1.0 / 3.0 - 0.5));
        assert_eq!(jitter_offset(8, 8), jitter_offset(0, 8));
        for i in 0..64 {
            let (x, y) = jitter_offset(i, 32);
            assert!((-0.5..0.5).contains(&x) && (-0.5..0.5).contains(&y));
        }
    }

    #[test]
    fn reflex_and_frame_generation_policy() {
        use ReflexMode::{Boost, Off, On};
        assert_eq!(effective_reflex_mode(Off, true, true), On);
        assert_eq!(effective_reflex_mode(Off, true, false), Off);
        assert_eq!(effective_reflex_mode(Off, false, true), Off);
        assert_eq!(effective_reflex_mode(Boost, true, true), Boost);
        assert_eq!(ReflexMode::parse("Boost"), Some(Boost));
        assert_eq!(ReflexMode::parse("nonsense"), None);
        assert_eq!(fps_cap_to_us(Some(60.0)), 16_667);
        assert_eq!(fps_cap_to_us(None), 0);
        assert_eq!(frames_to_generate(3, 1), 1);
        assert_eq!(frames_to_generate(2, 3), 2);
        assert_eq!(frames_to_generate(1, 0), 1);
    }

    #[test]
    fn dlss_presets_match_the_sdk_enum() {
        use DlssPreset::*;
        for (i, (p, sl)) in [(Default, 0), (J, 10), (K, 11), (L, 12), (M, 13)].into_iter().enumerate() {
            assert_eq!(p as usize, i);
            assert_eq!(DlssPreset::from_u32(i as u32), p);
            assert_eq!(DlssPreset::parse(p.as_str()), Some(p));
            assert_eq!(p.sl_value(), sl);
        }
        assert_eq!(DlssPreset::from_u32(99), Default);
        assert_eq!(DlssPreset::parse("a"), None);
    }

    #[test]
    fn dlssg_plugin_follows_the_settings_without_switch_loops() {
        // Selected -> loaded, deselected -> unloaded.
        assert!(dlssg_wanted(true, true, false, false));
        assert!(!dlssg_wanted(true, false, false, false));
        // Unsupported or failed: never (re)loaded.
        assert!(!dlssg_wanted(false, true, false, false));
        assert!(!dlssg_wanted(true, true, true, false));
        // A refused unload keeps it loaded, so no switch is pending.
        assert!(dlssg_wanted(true, false, false, true));
    }

    #[test]
    fn shown_rate_uses_driver_counts() {
        use std::time::Duration;
        let t0 = Instant::now();
        let mut r = ShownRate::new();
        r.add(t0, 2);
        for i in 1..=20u64 {
            assert_eq!(r.last, None);
            r.add(t0 + Duration::from_millis(i * 25), if i % 4 == 0 { 1 } else { 2 });
        }
        // 20 rendered frames in 0.5 s, 35 shown.
        let (fps, per_frame) = r.last.unwrap();
        assert!((fps - 70.0).abs() < 1e-6 && (per_frame - 1.75).abs() < 1e-9);
        assert_eq!((r.shown, r.rendered), (0, 0));
    }
}
