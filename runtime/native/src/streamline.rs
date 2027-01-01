//! Native NVIDIA Streamline (SDK 2.14.16) integration: DLSS Super Resolution / DLAA,
//! NVIDIA Reflex, and DLSS Frame Generation (manual hooking mode).
//!
//! Architecture rules:
//! - **Zero overhead when OFF (default)**: when DLSS, DLSS-G, and Reflex are all Off at boot,
//!   this module loads ZERO DLLs, calls ZERO Streamline APIs, creates ZERO proxy objects, and
//!   leaves the engine on 100% pure native D3D12 queues and DXGI swapchain (1 relaxed atomic check
//!   per frame).
//! - **On-demand lazy activation & clean deactivation**: enabling any NVIDIA feature live lazily
//!   verifies NVIDIA's Authenticode signature on `sl.interposer.dll`, starts Streamline, and
//!   recreates the swapchain via Streamline's proxy factory; turning all three features back Off
//!   clears tags, disables Reflex, unloads DLSS-G, and restores a pure native DXGI swapchain.
//! - **Direct native RAGE inputs**: DLSS receives RAGE's native D3D12 textures and states directly
//!   from `FSR::Dispatch` via build-time `pe_relinker` patches (no FFX descriptor translation).
//! - **Official signed NVIDIA production DLLs only** (verified via `WinVerifyTrust` + NVIDIA CN).
//!   No third-party memory patchers / unlockers.
//!
//! FFI layouts mirror NVIDIA's MIT-licensed public headers (`sl_core_types.h`, `sl_consts.h`,
//! `sl_dlss.h`, `sl_dlss_g.h`, `sl_reflex.h`), pinned by `abi_layout_matches_sdk_headers`.

use crate::framegen::CameraBasis;
use crate::safety;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_QUEUE_DESC, ID3D12CommandQueue, ID3D12Device, ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC1, IDXGIFactory4, IDXGISwapChain1};
use windows::core::Interface;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

// =============================================================================
// SDK ABI (Streamline v2.14.16)
// =============================================================================

const SL_SDK_VERSION: u64 = (2 << 48) | (14 << 32) | (16 << 16) | 0xfedc;
const SL_OK: i32 = 0;
const SL_ERR_DRIVER_OUT_OF_DATE: i32 = 2;
const SL_ERR_OS_OUT_OF_DATE: i32 = 3;
const SL_ERR_OS_DISABLED_HWS: i32 = 4;
const SL_ERR_NO_SUPPORTED_ADAPTER: i32 = 6;
const SL_ERR_ADAPTER_NOT_SUPPORTED: i32 = 7;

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
const T_DLSS_STATE: StructType =
    StructType(0x9366_b056, 0x8c01, 0x463c, [0xbb, 0x91, 0xe6, 0x87, 0x82, 0x63, 0x6c, 0xe9]);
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
    const fn wh((width, height): (u32, u32)) -> Self {
        Self {
            top: 0,
            left: 0,
            width,
            height,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ResourceTag {
    base: Base,
    resource: *const SlResource,
    ty: u32,
    lifecycle: u32,
    extent: Extent,
}

impl ResourceTag {
    const fn new(resource: *const SlResource, ty: u32, lifecycle: u32, extent: Extent) -> Self {
        Self {
            base: Base::new(T_RESOURCE_TAG, 1),
            resource,
            ty,
            lifecycle,
            extent,
        }
    }

    /// Null tag (`resource == null`) per Streamline 2.14.16 `commonEntry.cpp:214,325-339`:
    /// releases Streamline's COM references and recycles any volatile clones for `ty`.
    const fn null(ty: u32) -> Self {
        Self {
            base: Base::new(T_RESOURCE_TAG, 1),
            resource: std::ptr::null(),
            ty,
            lifecycle: LIFECYCLE_VALID_UNTIL_PRESENT,
            extent: Extent {
                top: 0,
                left: 0,
                width: 0,
                height: 0,
            },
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
struct DlssState {
    base: Base,
    estimated_vram_usage_in_bytes: u64,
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
type FnFreeResources = unsafe extern "C" fn(u32, *const ViewportHandle) -> i32;

type FnDlssSetOptions = unsafe extern "C" fn(*const ViewportHandle, *const DlssOptions) -> i32;
type FnDlssGetOptimal =
    unsafe extern "C" fn(*const DlssOptions, *mut DlssOptimalSettings) -> i32;
type FnDlssGetState = unsafe extern "C" fn(*const ViewportHandle, *mut DlssState) -> i32;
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
    free_resources: Option<FnFreeResources>,
}

struct DlssApi {
    set_options: FnDlssSetOptions,
    get_optimal: FnDlssGetOptimal,
    get_state: Option<FnDlssGetState>,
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
    /// Populated only if DLSS-G was requested at boot (`create_present_queue`). When lazily started
    /// later, `dxgiFactory.cpp::CreateSwapChainForHwnd` accepts the native `ID3D12CommandQueue`.
    proxy_queue: OnceLock<ID3D12CommandQueue>,
}
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

static SESSION: OnceLock<Option<Session>> = OnceLock::new();
/// True only while a Streamline session is initialized AND at least one NVIDIA feature is active
/// on the live swapchain. False means 100% pure native swapchain and 0 per-frame Streamline calls.
static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
/// True once a session start permanently failed (e.g. missing/unsigned DLLs or unsupported GPU).
static SESSION_INIT_FAILED: AtomicBool = AtomicBool::new(false);

/// True while the *current* DLSS configuration temporarily failed repeatedly and fell back to
/// native TAA2. Unlike hardware/driver support, this is NOT permanent: `selectable(Dlss)` remains
/// true in Settings UI and any explicit upscaling/preset/display change clears it cleanly.
static DLSS_CONFIG_FAILED: AtomicBool = AtomicBool::new(false);
static DLSS_POLICY: Mutex<DlssEvalPolicy> = Mutex::new(DlssEvalPolicy::new());
static DLSSG_FAILED: AtomicBool = AtomicBool::new(false);
static DLSSG_MAX_GENERATED: AtomicU32 = AtomicU32::new(1);
static DLSSG_ON: AtomicBool = AtomicBool::new(false);
/// Generated-frame count last accepted by `slDLSSGSetOptions` (`u32::MAX` = never set).
static DLSSG_APPLIED: AtomicU32 = AtomicU32::new(u32::MAX);
static DLSSG_LAST_PRESENTED: AtomicU32 = AtomicU32::new(1);
/// Load state of the DLSS-G plugin; changes only on the present thread, without a swapchain.
static DLSSG_LOADED: AtomicBool = AtomicBool::new(false);
/// True while Streamline holds non-null HUD-less/UI tags that must be cleared on pause/disable.
static DLSSG_TAGS_BOUND: AtomicBool = AtomicBool::new(false);
/// The SDK refused to unload DLSS-G: keep it loaded (and off) instead of retrying every frame.
static DLSSG_UNLOAD_FAILED: AtomicBool = AtomicBool::new(false);
static DLSSG_STATUS: AtomicU32 = AtomicU32::new(0);
static DLSSG_VSYNC_SUPPORTED: AtomicBool = AtomicBool::new(false);
static DLSSG_INPUTS_FENCE_PTR: AtomicUsize = AtomicUsize::new(0);
static DLSSG_INPUTS_FENCE_VAL: AtomicU64 = AtomicU64::new(0);
static DLSSG_RATE: Mutex<ShownRate> = Mutex::new(ShownRate::new());

static UNAVAIL_REASON: AtomicU32 = AtomicU32::new(0);
static DLSS_UNAVAIL_REASON: AtomicU32 = AtomicU32::new(0);
static DLSSG_UNAVAIL_REASON: AtomicU32 = AtomicU32::new(0);
static REFLEX_UNAVAIL_REASON: AtomicU32 = AtomicU32::new(0);

static REFLEX_MODE: AtomicU32 = AtomicU32::new(u32::MAX);
static DLSS_PRESET: AtomicU32 = AtomicU32::new(u32::MAX);
/// Mode last accepted by `slReflexSetOptions`.
static REFLEX_APPLIED: AtomicU32 = AtomicU32::new(ReflexMode::Off as u32);
static REFLEX_LAST_SIG: AtomicU64 = AtomicU64::new(u64::MAX);

static STAT_DLSS_OK: AtomicU64 = AtomicU64::new(0);
static STAT_DLSS_ERR: AtomicU64 = AtomicU64::new(0);
static STAT_DLSS_TRANSIENT_SKIP: AtomicU64 = AtomicU64::new(0);
static STAT_DLSSG_ON_FRAMES: AtomicU64 = AtomicU64::new(0);
static STAT_DLSSG_GENERATED: AtomicU64 = AtomicU64::new(0);
static STAT_SLEEP_CALLS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn session() -> Option<&'static Session> {
    if !SESSION_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    SESSION.get().and_then(Option::as_ref)
}

/// True ONLY while Streamline is active on the current swapchain (at least one NVIDIA feature on).
#[inline]
pub fn session_live() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}

/// Pure helper for render-thread camera/tag tracking: remains true while RAGE's live upscaler
/// slot still holds a DLSS context (`dlss_live`) so in-flight frames between `apply_flat(Taa2)`
/// and `ExecuteDeviceReset -> upscaler_destroy_ctx` never hit `dlss_err`.
#[inline]
fn render_tracking_needed_impl(
    session_active: bool,
    dlss_requested: bool,
    dlss_live: bool,
    dlssg_requested: bool,
    dlssg_is_loaded: bool,
) -> bool {
    session_active && (dlss_requested || dlss_live || dlssg_requested || dlssg_is_loaded)
}

/// True when the render thread needs `begin_render_frame` / `end_render_frame` camera & tag work.
#[inline]
pub fn render_tracking_needed() -> bool {
    if !session_live() {
        return false;
    }
    render_tracking_needed_impl(
        true,
        crate::fsr::requested_upscale_mode() == crate::fsr::UpscaleMode::Dlss,
        crate::fsr::is_dlss_live(),
        crate::framegen::requested_mode().is_dlssg(),
        dlssg_loaded(),
    )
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
// Requested configuration & availability (zero Streamline DLL loads)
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

/// Takes effect on the next DLSS frame: resets dirty-checked options, arms a history reset, and
/// clears any prior temporary DLSS fallback / preset override so the new preset takes effect cleanly.
pub fn set_live_dlss_preset(preset: DlssPreset) {
    DLSS_PRESET.store(preset as u32, Ordering::Release);
    on_dlss_config_changed("dlss_preset");
}

/// DLSS Frame Generation requires Reflex, so it raises Off to On.
fn effective_reflex_mode(
    requested: ReflexMode,
    dlssg_loaded: bool,
    dlssg_requested: bool,
) -> ReflexMode {
    if crate::framegen::requested_mode().is_xefg() || crate::xess::xefg_swapchain_active() {
        return ReflexMode::Off;
    }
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

/// True when any of the 3 NVIDIA features (DLSS/DLAA, DLSS-G, Reflex) is currently requested
/// OR a live DLSS context is still draining in-flight frames prior to `ExecuteDeviceReset`.
pub fn any_nv_feature_requested() -> bool {
    crate::fsr::requested_upscale_mode() == crate::fsr::UpscaleMode::Dlss
        || crate::fsr::is_dlss_live()
        || crate::framegen::requested_mode().is_dlssg()
        || requested_reflex_mode() != ReflexMode::Off
}

/// True when the active adapter is a genuine hardware NVIDIA GPU (not WARP, not spoofed).
pub fn is_nvidia_gpu() -> bool {
    crate::device::try_gpu()
        .is_some_and(|g| !g.caps.is_warp && g.caps.effective_vendor_id() == 0x10de)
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
    /// Windows Hardware-Accelerated GPU Scheduling (HAGS) is disabled (required for DLSS-G).
    HagsDisabled = 6,
}

impl Unavail {
    fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::NotNvidia,
            2 => Self::MissingFiles,
            3 => Self::Warp,
            4 => Self::Unsupported,
            5 => Self::InitFailed,
            6 => Self::HagsDisabled,
            _ => Self::None,
        }
    }
}

fn map_sl_support_error(res: i32) -> Unavail {
    match res {
        SL_OK => Unavail::None,
        SL_ERR_OS_DISABLED_HWS => Unavail::HagsDisabled,
        SL_ERR_DRIVER_OUT_OF_DATE
        | SL_ERR_OS_OUT_OF_DATE
        | SL_ERR_NO_SUPPORTED_ADAPTER
        | SL_ERR_ADAPTER_NOT_SUPPORTED => Unavail::Unsupported,
        _ => Unavail::Unsupported,
    }
}

const CORE_DLLS: &[&str] = &["sl.interposer.dll", "sl.common.dll", "sl.pcl.dll"];
const DLSS_DLLS: &[&str] = &["sl.dlss.dll", "nvngx_dlss.dll"];
const DLSSG_DLLS: &[&str] = &["sl.dlss_g.dll", "nvngx_dlssg.dll", "sl.reflex.dll"];
const REFLEX_DLLS: &[&str] = &["sl.reflex.dll"];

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

/// First directory holding the Streamline core DLLs. Cached (no DLL loads).
fn sdk_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| search_dirs().into_iter().find(|d| has_all(d, CORE_DLLS)))
        .as_ref()
}

/// Native Win32 WDDM 2.7 HAGS query (`gdi32.dll`, zero Streamline DLL loads).
/// Mirrors Streamline `commonInterface.cpp` (`KMTQAITYPE_WDDM_2_7_CAPS = 70`, bit 1 = `HwSchEnabled`).
fn query_hags_enabled_for_device(device: &ID3D12Device) -> Option<bool> {
    static CACHED: OnceLock<Option<bool>> = OnceLock::new();
    *CACHED.get_or_init(|| {
        #[repr(C)]
        struct Luid {
            low: u32,
            high: i32,
        }
        #[repr(C)]
        struct OpenAdapterFromLuid {
            adapter_luid: Luid,
            h_adapter: u32,
        }
        #[repr(C)]
        struct QueryAdapterInfo {
            h_adapter: u32,
            ty: u32,
            private_driver_data: *mut c_void,
            private_driver_data_size: u32,
        }
        #[repr(C)]
        struct CloseAdapter {
            h_adapter: u32,
        }
        type FnOpenFromLuid = unsafe extern "system" fn(*mut OpenAdapterFromLuid) -> i32;
        type FnQueryInfo = unsafe extern "system" fn(*const QueryAdapterInfo) -> i32;
        type FnClose = unsafe extern "system" fn(*const CloseAdapter) -> i32;

        const KMTQAITYPE_WDDM_2_7_CAPS: u32 = 70;
        const HW_SCH_ENABLED_BIT: u32 = 1 << 1;

        let gdi_name: [u16; 10] = [
            b'g' as u16,
            b'd' as u16,
            b'i' as u16,
            b'3' as u16,
            b'2' as u16,
            b'.' as u16,
            b'd' as u16,
            b'l' as u16,
            b'l' as u16,
            0,
        ];
        unsafe {
            let hmod = LoadLibraryExW(
                gdi_name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if hmod.is_null() {
                return None;
            }
            let open: FnOpenFromLuid =
                std::mem::transmute(GetProcAddress(hmod, c"D3DKMTOpenAdapterFromLuid".as_ptr().cast())?);
            let query: FnQueryInfo =
                std::mem::transmute(GetProcAddress(hmod, c"D3DKMTQueryAdapterInfo".as_ptr().cast())?);
            let close: FnClose =
                std::mem::transmute(GetProcAddress(hmod, c"D3DKMTCloseAdapter".as_ptr().cast())?);

            let luid = device.GetAdapterLuid();
            let mut open_arg = OpenAdapterFromLuid {
                adapter_luid: Luid {
                    low: luid.LowPart,
                    high: luid.HighPart,
                },
                h_adapter: 0,
            };
            if open(&mut open_arg) < 0 || open_arg.h_adapter == 0 {
                return None;
            }
            let mut caps_bits: u32 = 0;
            let q = QueryAdapterInfo {
                h_adapter: open_arg.h_adapter,
                ty: KMTQAITYPE_WDDM_2_7_CAPS,
                private_driver_data: (&raw mut caps_bits).cast(),
                private_driver_data_size: std::mem::size_of::<u32>() as u32,
            };
            let st = query(&q);
            let close_arg = CloseAdapter {
                h_adapter: open_arg.h_adapter,
            };
            let _ = close(&close_arg);
            if st < 0 {
                return None;
            }
            Some((caps_bits & HW_SCH_ENABLED_BIT) != 0)
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvFeature {
    Dlss,
    DlssFrameGen,
    Reflex,
}

/// Pure hardware + file check (zero Streamline DLL loads).
fn missing_for(f: NvFeature) -> Unavail {
    let Some(g) = crate::device::try_gpu() else {
        return Unavail::InitFailed;
    };
    if g.caps.is_warp {
        return Unavail::Warp;
    }
    if g.caps.effective_vendor_id() != 0x10de {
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
    if !has_all(dir, files) {
        return Unavail::MissingFiles;
    }
    if f == NvFeature::DlssFrameGen && query_hags_enabled_for_device(&g.device) == Some(false) {
        return Unavail::HagsDisabled;
    }
    Unavail::None
}

/// Whether the user may select `f` in the settings (works both before and after lazy session init).
pub fn selectable(f: NvFeature) -> (bool, Unavail) {
    let missing = missing_for(f);
    if missing != Unavail::None {
        return (false, missing);
    }
    // If a Streamline session was already initialized at least once, report its exact driver query.
    if let Some(Some(s)) = SESSION.get() {
        let (ok, reason_atom) = match f {
            // `selectable(Dlss)` reports hardware/driver/DLL capability only — a transient or
            // preset-specific runtime failure falls back to TAA2 via `DLSS_CONFIG_FAILED` without
            // permanently greying out DLSS in Settings UI.
            NvFeature::Dlss => (s.dlss.is_some(), &DLSS_UNAVAIL_REASON),
            NvFeature::Reflex => (s.reflex.is_some(), &REFLEX_UNAVAIL_REASON),
            NvFeature::DlssFrameGen => (
                s.dlssg.is_some() && !DLSSG_FAILED.load(Ordering::Acquire),
                &DLSSG_UNAVAIL_REASON,
            ),
        };
        if ok {
            return (true, Unavail::None);
        }
        let r = Unavail::from_u32(reason_atom.load(Ordering::Acquire));
        return (
            false,
            if r == Unavail::None {
                Unavail::Unsupported
            } else {
                r
            },
        );
    }
    match Unavail::from_u32(UNAVAIL_REASON.load(Ordering::Acquire)) {
        Unavail::None => (true, Unavail::None),
        r => (false, r),
    }
}

/// DLSS Super Resolution can run right now.
pub fn dlss_ready() -> bool {
    session().is_some_and(|s| s.dlss.is_some()) && !DLSS_CONFIG_FAILED.load(Ordering::Acquire)
}

/// The DLSS Frame Generation plugin is loaded, whether or not it is currently generating.
pub fn dlssg_loaded() -> bool {
    session().is_some() && DLSSG_LOADED.load(Ordering::Acquire)
}

/// Highest number of generated frames per rendered frame the GPU supports (1 = x2 .. 5 = x6).
pub fn dlssg_max_generated() -> u32 {
    DLSSG_MAX_GENERATED.load(Ordering::Relaxed)
}

/// Whether the NVIDIA driver reported VSync=1 support for DLSS-G (`DLSSGState::bIsVsyncSupportAvailable`).
pub fn dlssg_vsync_supported() -> bool {
    DLSSG_VSYNC_SUPPORTED.load(Ordering::Relaxed)
}

/// Pure VSync compatibility rule for DLSS-G:
/// - `vsync == 0` (Off): always allowed.
/// - `vsync == 1` (On): allowed ONLY when driver reports `bIsVsyncSupportAvailable == true`.
/// - `vsync >= 2` (Half-rate): never allowed with DLSS-G.
#[inline]
pub fn dlssg_vsync_compatible(vsync_interval: u32, driver_vsync_supported: bool) -> bool {
    vsync_interval == 0 || (vsync_interval == 1 && driver_vsync_supported)
}

/// `(actively generating, frames shown per rendered frame)`.
pub fn dlssg_live() -> (bool, u32) {
    (
        DLSSG_ON.load(Ordering::Relaxed),
        DLSSG_LAST_PRESENTED.load(Ordering::Relaxed),
    )
}

/// Estimated VRAM used by DLSS Super Resolution (`slDLSSGetState`), or 0 if inactive.
pub fn dlss_vram_bytes() -> u64 {
    let Some(s) = session() else { return 0 };
    let Some(d) = &s.dlss else { return 0 };
    let Some(get_state) = d.get_state else { return 0 };
    let mut st: DlssState = unsafe { std::mem::zeroed() };
    st.base = Base::new(T_DLSS_STATE, 1);
    if unsafe { get_state(&ViewportHandle::MAIN, &mut st) } == SL_OK {
        st.estimated_vram_usage_in_bytes
    } else {
        0
    }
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
// Boot & lazy on-demand lifecycle (zero overhead when all 3 OFF)
// =============================================================================

/// Checks the Authenticode chain and that the signer is NVIDIA before loading `sl.interposer.dll`
/// (production plugins are then verified by the interposer itself).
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
            "[Streamline] refusing {}\\sl.interposer.dll: no valid NVIDIA signature (use official NVIDIA Streamline v2.14.16 production DLLs)",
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
        free_resources: unsafe { GetProcAddress(h, b"slFreeResources\0".as_ptr()) }
            .map(|p| unsafe { std::mem::transmute(p) }),
    })
}

/// Initializes Streamline ONLY when at least one NVIDIA feature is already requested at boot.
/// When all three features (DLSS, DLSS-G, Reflex) are Off (the default), this is a strict no-op:
/// zero DLL loads, zero `slInit`, zero proxy objects.
pub fn boot(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    if crate::blackbox::is_prewarm_mode() || !any_nv_feature_requested() {
        return;
    }
    ensure_session_initialized(device, vendor_id, is_warp);
    if let Some(Some(s)) = SESSION.get() {
        // Unload DLSS-G right away if only DLSS/Reflex was requested at boot (before swapchain).
        sync_dlssg_plugin_loaded(s);
        SESSION_ACTIVE.store(true, Ordering::Release);
    }
}

fn ensure_session_initialized(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    let supported = !is_warp && vendor_id == 0x10de;
    SESSION.get_or_init(|| {
        if !supported {
            let reason = if is_warp {
                Unavail::Warp
            } else {
                Unavail::NotNvidia
            };
            UNAVAIL_REASON.store(reason as u32, Ordering::Release);
            SESSION_INIT_FAILED.store(true, Ordering::Release);
            safety::log_line(&format!(
                "[Streamline] NVIDIA features requested on non-NVIDIA adapter (vendor={vendor_id:#06x}, warp={is_warp}); staying native"
            ));
            return None;
        }
        match unsafe { start_session(device) } {
            Ok(s) => {
                DLSSG_LOADED.store(s.dlssg.is_some(), Ordering::Release);
                if let Some(d) = &s.dlssg {
                    if let Some(st) = dlssg_state(d) {
                        DLSSG_MAX_GENERATED
                            .store(st.num_frames_to_generate_max.max(1), Ordering::Relaxed);
                        DLSSG_VSYNC_SUPPORTED.store(
                            st.b_is_vsync_support_available == SL_TRUE,
                            Ordering::Relaxed,
                        );
                    }
                }
                Some(s)
            }
            Err(reason) => {
                UNAVAIL_REASON.store(reason as u32, Ordering::Release);
                SESSION_INIT_FAILED.store(true, Ordering::Release);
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
    let api = unsafe { load_core(dir) }.ok_or(Unavail::InitFailed)?;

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
        // OTA stays off: no network downloads.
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
    let check_support = |f: u32, reason_atom: &AtomicU32| -> bool {
        if !features.contains(&f) {
            reason_atom.store(Unavail::MissingFiles as u32, Ordering::Release);
            return false;
        }
        let r = unsafe { (api.is_feature_supported)(f, &adapter) };
        if r != SL_OK {
            let mapped = map_sl_support_error(r);
            reason_atom.store(mapped as u32, Ordering::Release);
            safety::log_line(&format!(
                "[Streamline] feature {f} not supported by this GPU/driver/OS (sl::Result={r}, reason={mapped:?})"
            ));
            return false;
        }
        reason_atom.store(Unavail::None as u32, Ordering::Release);
        true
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

    let dlss = check_support(FEATURE_DLSS, &DLSS_UNAVAIL_REASON)
        .then(|| {
            Some(DlssApi {
                set_options: ffn!(FEATURE_DLSS, c"slDLSSSetOptions")?,
                get_optimal: ffn!(FEATURE_DLSS, c"slDLSSGetOptimalSettings")?,
                get_state: ffn!(FEATURE_DLSS, c"slDLSSGetState"),
            })
        })
        .flatten();
    let reflex = (check_support(FEATURE_REFLEX, &REFLEX_UNAVAIL_REASON)
        && check_support(FEATURE_PCL, &REFLEX_UNAVAIL_REASON))
    .then(|| {
        Some(ReflexApi {
            sleep: ffn!(FEATURE_REFLEX, c"slReflexSleep")?,
            set_options: ffn!(FEATURE_REFLEX, c"slReflexSetOptions")?,
            set_marker: ffn!(FEATURE_PCL, c"slPCLSetMarker")?,
        })
    })
    .flatten();
    let dlssg = (reflex.is_some() && check_support(FEATURE_DLSS_G, &DLSSG_UNAVAIL_REASON))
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

/// Creates the presenting queue through the proxy device ONLY when DLSS-G was requested at boot.
/// In all other cases (including the default 3-OFF boot) returns `None` so the engine creates a
/// 100% native `ID3D12CommandQueue`.
pub fn create_present_queue(desc: &D3D12_COMMAND_QUEUE_DESC) -> Option<ID3D12CommandQueue> {
    if !crate::framegen::requested_mode().is_dlssg() {
        return None;
    }
    let s = session()?;
    if s.dlssg.is_none() {
        return None;
    }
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
    Some(unsafe { ID3D12CommandQueue::from_raw(native) })
}

/// Creates the swapchain through Streamline's proxy factory ONLY while `SESSION_ACTIVE` is true.
/// When all NVIDIA features are Off, returns `None` so the caller creates a pure native DXGI swapchain.
pub fn create_swap_chain(
    factory: &IDXGIFactory4,
    native_queue: &ID3D12CommandQueue,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> Option<IDXGISwapChain1> {
    // When Intel XeSS-FG is requested (e.g. DLSS SR + XeSS-FG on RTX 20/30), let XeFG own the
    // proxy swapchain so DLSS SR can still evaluate on Tensor Cores without dual-proxy conflict.
    if crate::framegen::requested_mode().is_xefg() {
        return None;
    }
    let s = session()?;
    let queue: &ID3D12CommandQueue = s.proxy_queue.get().unwrap_or(native_queue);
    let Some(proxy_factory) = (unsafe { upgrade(&s.api, factory) }) else {
        deactivate("proxy factory unavailable");
        return None;
    };
    let create = || unsafe { proxy_factory.CreateSwapChainForHwnd(queue, hwnd, desc, None, None) };
    let mut res = create();
    if let (Err(e), true) = (&res, dlssg_loaded()) {
        safety::log_line(&format!(
            "[Streamline] swapchain with DLSS-G failed ({e}); frame generation turned off"
        ));
        DLSSG_FAILED.store(true, Ordering::Release);
        sync_dlssg_plugin_loaded(s);
        res = create();
    }
    match res {
        Ok(sc) => {
            safety::log_line(&format!(
                "[Streamline] swapchain created via Streamline manual-hook factory (DLSS-G loaded={})",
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

/// Pure decision helper for lazy Streamline activation, deactivation, and DLSS-G switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapchainTransition {
    None,
    Activate,
    Deactivate,
    ToggleDlssg,
}

fn decide_swapchain_transition(
    session_active: bool,
    any_requested: bool,
    can_activate: bool,
    dlssg_loaded_now: bool,
    dlssg_needed: bool,
) -> SwapchainTransition {
    if !session_active {
        if any_requested && can_activate {
            SwapchainTransition::Activate
        } else {
            SwapchainTransition::None
        }
    } else if !any_requested {
        SwapchainTransition::Deactivate
    } else if dlssg_loaded_now != dlssg_needed {
        SwapchainTransition::ToggleDlssg
    } else {
        SwapchainTransition::None
    }
}

fn current_transition() -> SwapchainTransition {
    let active = SESSION_ACTIVE.load(Ordering::Acquire);
    let any_req = any_nv_feature_requested();
    let can_activate = !SESSION_INIT_FAILED.load(Ordering::Acquire)
        && is_nvidia_gpu()
        && sdk_dir().is_some();
    let dlssg_avail = SESSION
        .get()
        .and_then(Option::as_ref)
        .is_some_and(|s| s.dlssg.is_some());
    let dlssg_needed = dlssg_wanted(
        dlssg_avail,
        crate::framegen::requested_mode().is_dlssg(),
        DLSSG_FAILED.load(Ordering::Acquire),
        DLSSG_UNLOAD_FAILED.load(Ordering::Acquire),
    );
    decide_swapchain_transition(active, any_req, can_activate, DLSSG_LOADED.load(Ordering::Acquire), dlssg_needed)
}

/// True when the swapchain must be rebuilt to activate Streamline lazily, deactivate back to a
/// pure native DXGI swapchain, or load/unload the DLSS-G plugin.
pub fn swapchain_transition_pending() -> bool {
    current_transition() != SwapchainTransition::None
}

fn sync_dlssg_plugin_loaded(s: &Session) {
    let want = dlssg_wanted(
        s.dlssg.is_some(),
        crate::framegen::requested_mode().is_dlssg(),
        DLSSG_FAILED.load(Ordering::Acquire),
        DLSSG_UNLOAD_FAILED.load(Ordering::Acquire),
    );
    let loaded = DLSSG_LOADED.load(Ordering::Acquire);
    if loaded == want {
        return;
    }
    let r = unsafe { (s.api.set_feature_loaded)(FEATURE_DLSS_G, want) };
    if check(r, "slSetFeatureLoaded(DLSS-G)") {
        DLSSG_LOADED.store(want, Ordering::Release);
        safety::log_line(&format!(
            "[Streamline] DLSS-G plugin {}",
            if want { "loaded" } else { "unloaded" }
        ));
    } else if want {
        DLSSG_FAILED.store(true, Ordering::Release);
    } else {
        DLSSG_UNLOAD_FAILED.store(true, Ordering::Release);
    }
    DLSSG_APPLIED.store(u32::MAX, Ordering::Release);
}

/// Applies the pending Streamline swapchain transition on the present thread, with GPU idle and
/// NO swapchain alive.
pub fn apply_swapchain_transition(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    match current_transition() {
        SwapchainTransition::None => {}
        SwapchainTransition::Activate => {
            ensure_session_initialized(device, vendor_id, is_warp);
            if let Some(Some(s)) = SESSION.get() {
                sync_dlssg_plugin_loaded(s);
                REFLEX_LAST_SIG.store(u64::MAX, Ordering::Release);
                DLSSG_APPLIED.store(u32::MAX, Ordering::Release);
                on_dlss_config_changed("session_activate");
                SESSION_ACTIVE.store(true, Ordering::Release);
                safety::log_line(
                    "[Streamline] lazily activated on demand; rebuilding swapchain with Streamline",
                );
            }
        }
        SwapchainTransition::Deactivate => {
            if let Some(Some(s)) = SESSION.get() {
                release_dlss_resources_on_session(s, "deactivate", true);
                if let Some(r) = &s.reflex {
                    let o = ReflexOptions {
                        base: Base::new(T_REFLEX_OPTIONS, 1),
                        mode: ReflexMode::Off as i32,
                        frame_limit_us: 0,
                        use_markers_to_optimize: 0,
                        virtual_key: 0,
                        id_thread: 0,
                    };
                    let _ = check(unsafe { (r.set_options)(&o) }, "slReflexSetOptions(Off)");
                    REFLEX_APPLIED.store(ReflexMode::Off as u32, Ordering::Release);
                    REFLEX_LAST_SIG.store(u64::MAX, Ordering::Release);
                }
                if DLSSG_LOADED.load(Ordering::Acquire) {
                    let r = unsafe { (s.api.set_feature_loaded)(FEATURE_DLSS_G, false) };
                    if check(r, "slSetFeatureLoaded(DLSS-G, false)") {
                        DLSSG_LOADED.store(false, Ordering::Release);
                        safety::log_line("[Streamline] DLSS-G plugin unloaded on deactivation");
                    } else {
                        DLSSG_UNLOAD_FAILED.store(true, Ordering::Release);
                    }
                }
            }
            FRAMES.lock().reset_session_caches();
            SUBMIT_MARKED.store(false, Ordering::Release);
            DLSSG_APPLIED.store(u32::MAX, Ordering::Release);
            DLSSG_ON.store(false, Ordering::Release);
            DLSSG_TAGS_BOUND.store(false, Ordering::Release);
            DLSSG_INPUTS_FENCE_PTR.store(0, Ordering::Release);
            DLSSG_INPUTS_FENCE_VAL.store(0, Ordering::Release);
            *DLSSG_RATE.lock() = ShownRate::new();
            SESSION_ACTIVE.store(false, Ordering::Release);
            safety::log_line(
                "[Streamline] all NVIDIA features OFF -> deactivated; restoring pure native DXGI swapchain (0 overhead)",
            );
        }
        SwapchainTransition::ToggleDlssg => {
            if let Some(s) = session() {
                sync_dlssg_plugin_loaded(s);
            }
        }
    }
}

/// Permanently disables Streamline in this process (only while no proxy swapchain exists).
fn deactivate(why: &str) {
    SESSION_ACTIVE.store(false, Ordering::Release);
    SESSION_INIT_FAILED.store(true, Ordering::Release);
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
    last_present_token: Token,
    render: Option<RenderFrame>,
    prev_camera: Option<Camera>,
}
unsafe impl Send for FrameState {}

static FRAMES: Mutex<FrameState> = Mutex::new(FrameState {
    pairing: FramePairing {
        sim_latest: 0,
        render_last: 0,
        present_last: 0,
        rendered: VecDeque::new(),
    },
    tokens: TokenCache([(0, std::ptr::null_mut()); 8]),
    last_present_token: std::ptr::null_mut(),
    render: None,
    prev_camera: None,
});

impl FrameState {
    /// The SDK returns a *new* token when asked for any id but the latest, so each id is asked
    /// once and remembered.
    fn token_res(&mut self, s: &Session, id: u32) -> Result<Token, i32> {
        let slot = &mut self.tokens.0[(id % 8) as usize];
        if slot.0 != id || slot.1.is_null() {
            let mut t = std::ptr::null_mut();
            let r = unsafe { (s.api.get_new_frame_token)(&mut t, &id) };
            if !check(r, "slGetNewFrameToken") {
                return Err(r);
            }
            if t.is_null() {
                return Err(-1);
            }
            *slot = (id, t);
        }
        Ok(slot.1)
    }

    fn token(&mut self, s: &Session, id: u32) -> Option<Token> {
        self.token_res(s, id).ok()
    }

    /// Clears transient per-session frame/token caches when Streamline deactivates while
    /// preserving monotonic `sim_latest` / `render_last` / `present_last` frame IDs required by
    /// `slGetNewFrameToken` if Streamline is reactivated later in the same process.
    fn reset_session_caches(&mut self) {
        self.pairing.rendered.clear();
        self.tokens = TokenCache([(0, std::ptr::null_mut()); 8]);
        self.last_present_token = std::ptr::null_mut();
        self.render = None;
        self.prev_camera = None;
    }
}

// =============================================================================
// Reflex & PCL markers (main thread + Direct queue only)
// =============================================================================

#[inline]
fn reflex_or_dlssg_active() -> bool {
    effective_reflex_mode(
        requested_reflex_mode(),
        dlssg_loaded(),
        crate::framegen::requested_mode().is_dlssg(),
    ) != ReflexMode::Off
}

fn marker(s: &Session, m: u32, token: Token) {
    if let Some(r) = &s.reflex {
        check(unsafe { (r.set_marker)(m, token) }, "slPCLSetMarker");
    }
}

/// Main-thread start of a simulation frame (called from `gta6_native_diag_main_sync`, right after
/// `0x023cf6a0` render-thread sync): Reflex sleep + `PCL_SIMULATION_START`.
/// Fast-returns on a single atomic check when Streamline or Reflex/DLSS-G is inactive.
pub fn on_simulation_start() {
    if !session_live() || !reflex_or_dlssg_active() {
        return;
    }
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

/// Pure queue filter: Reflex `RenderSubmitStart` MUST only fire on the Direct graphics queue
/// (`kind == 0`), never on async Compute (`kind == 2`) or Copy (`kind == 3`) queues.
#[inline]
pub fn should_note_render_submit(queue_kind: u32) -> bool {
    queue_kind == 0
}

/// First Direct-queue submission after a present: `SimulationEnd` + `RenderSubmitStart`.
#[inline]
pub fn note_render_submit(queue_kind: u32) {
    if !should_note_render_submit(queue_kind)
        || !session_live()
        || !reflex_or_dlssg_active()
        || SUBMIT_MARKED.swap(true, Ordering::AcqRel)
    {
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
    let sig = ((mode as u64) << 32) | u64::from(limit);
    if REFLEX_LAST_SIG.swap(sig, Ordering::AcqRel) == sig {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstantsErr {
    NoRenderFrame,
    TokenFailed(i32),
    SetConstantsFailed(i32),
}

fn ensure_constants(
    s: &Session,
    jitter: (f32, f32),
    mvec_scale: (f32, f32),
    mvec_jittered: bool,
    extra_reset: bool,
) -> Result<Token, ConstantsErr> {
    let mut f = FRAMES.lock();
    let Some(rf) = f.render else {
        return Err(ConstantsErr::NoRenderFrame);
    };
    let token = f.token_res(s, rf.id).map_err(ConstantsErr::TokenFailed)?;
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
            return Err(ConstantsErr::SetConstantsFailed(r));
        }
        if let Some(rf) = &mut f.render {
            rf.constants_set = true;
        }
    }
    Ok(token)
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
    /// False on pause/fade/bypass: caller already skipped tagging.
    pub interpolate: bool,
}

/// Closes the render-side frame and queues it for the presenting thread.
pub fn end_render_frame(inputs: Option<FrameGenInputs>) {
    let Some(s) = session() else { return };
    let mut fg_ready = false;
    if let (Some(i), Some(_)) = (inputs, &s.dlssg) {
        if i.interpolate {
            let scale = (1.0 / i.render.0 as f32, 1.0 / i.render.1 as f32);
            if let Ok(token) = ensure_constants(s, i.jitter, scale, false, false) {
                let depth = SlResource::texture(i.depth, i.state);
                let mvec = SlResource::texture(i.motion_vectors, i.state);
                let e = Extent::wh(i.render);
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
                fg_ready = check(r, "slSetTagForFrame(depth, mvec)");
            }
        }
    }
    let mut f = FRAMES.lock();
    if let Some(rf) = f.render.take() {
        f.pairing.render_done(Rendered { id: rf.id, fg_ready });
    }
}

// =============================================================================
// DLSS Super Resolution / DLAA (direct native RAGE inputs, zero heap allocs)
// =============================================================================

const DLSS_MODE_OFF: u32 = 0;
const DLSS_MAX_PERFORMANCE: u32 = 1;
const DLSS_BALANCED: u32 = 2;
const DLSS_MAX_QUALITY: u32 = 3;
const DLSS_DLAA: u32 = 6;

const DLSS_SDK_ERR_LIMIT: u32 = 3;
const DLSS_TRANSIENT_ERR_LIMIT: u32 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DlssAppliedKey {
    mode: u32,
    preset: DlssPreset,
    render: (u32, u32),
    upscale: (u32, u32),
    pre_exposure_bits: u32,
    hdr: bool,
    auto_exposure: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransientReason {
    NullResource,
    DimMismatch,
    NoRenderFrame,
}

impl TransientReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::NullResource => "null_resource",
            Self::DimMismatch => "dim_mismatch",
            Self::NoRenderFrame => "no_render_frame",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalFail {
    Inactive,
    Transient(TransientReason),
    SdkError {
        stage: &'static str,
        res: i32,
        mode: u32,
        preset: DlssPreset,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DlssFailureOutcome {
    RetryTransient { consec: u32 },
    FallbackPreset { failed: DlssPreset, fallback: DlssPreset },
    RetrySdk { consec: u32 },
    TripConfigFallback { transient: bool, consec: u32 },
}

/// Pure, unit-testable DLSS evaluation & recovery state machine.
///
/// Key invariants:
/// - Consecutive error counters reset to 0 on every successful frame (never lifetime-cumulative).
/// - Transient skips (resize dim mismatch, null resource during teardown, menu frame without
///   camera) do NOT burn SDK strikes unless stuck for `DLSS_TRANSIENT_ERR_LIMIT` consecutive frames.
/// - On the first SDK error with a non-fallback preset, immediately rolls back to `last_good_preset`
///   (if distinct) or `DlssPreset::Default` instead of burning retries and locking out DLSS.
/// - `on_resources_released()` (from `FSR::Destroy`) clears `applied_key` and sets `need_reset`,
///   but MUST NOT clear `config_failed` (prevents TAA2 <-> DLSS infinite oscillation).
/// - Only explicit configuration changes (`on_config_changed`) clear `config_failed` & preset override.
struct DlssEvalPolicy {
    config_failed: bool,
    consec_sdk_err: u32,
    consec_transient_err: u32,
    last_good_preset: Option<DlssPreset>,
    preset_override: Option<DlssPreset>,
    applied_key: Option<DlssAppliedKey>,
    need_reset: bool,
}

impl DlssEvalPolicy {
    const fn new() -> Self {
        Self {
            config_failed: false,
            consec_sdk_err: 0,
            consec_transient_err: 0,
            last_good_preset: None,
            preset_override: None,
            applied_key: None,
            need_reset: true,
        }
    }

    fn active_preset(&self, requested: DlssPreset) -> DlssPreset {
        self.preset_override.unwrap_or(requested)
    }

    fn prepare_frame(&self, key: DlssAppliedKey) -> (bool, bool) {
        let options_changed = self.applied_key != Some(key);
        let extra_reset = self.need_reset || options_changed;
        (options_changed, extra_reset)
    }

    fn on_eval_ok(&mut self, key: DlssAppliedKey) {
        self.applied_key = Some(key);
        self.need_reset = false;
        self.consec_sdk_err = 0;
        self.consec_transient_err = 0;
        self.last_good_preset = Some(key.preset);
    }

    fn on_transient_fail(&mut self) -> DlssFailureOutcome {
        self.need_reset = true;
        self.consec_transient_err = self.consec_transient_err.saturating_add(1);
        if self.consec_transient_err >= DLSS_TRANSIENT_ERR_LIMIT && !self.config_failed {
            self.config_failed = true;
            DlssFailureOutcome::TripConfigFallback {
                transient: true,
                consec: self.consec_transient_err,
            }
        } else {
            DlssFailureOutcome::RetryTransient {
                consec: self.consec_transient_err,
            }
        }
    }

    fn on_sdk_fail(&mut self, active_preset: DlssPreset) -> DlssFailureOutcome {
        self.applied_key = None;
        self.need_reset = true;
        // Strictly terminating fallback chain (DAG):
        //   requested_preset -> last_good_preset (if distinct) -> DlssPreset::Default -> 3 retries -> TAA2.
        if self.preset_override.is_none() {
            let fallback = self
                .last_good_preset
                .filter(|&g| g != active_preset)
                .unwrap_or(DlssPreset::Default);
            if fallback != active_preset {
                self.preset_override = Some(fallback);
                self.consec_sdk_err = 0;
                return DlssFailureOutcome::FallbackPreset {
                    failed: active_preset,
                    fallback,
                };
            }
        } else if active_preset != DlssPreset::Default {
            // Previously working preset also failed under the new mode/resolution -> try NVIDIA Default.
            self.last_good_preset = None;
            self.preset_override = Some(DlssPreset::Default);
            self.consec_sdk_err = 0;
            return DlssFailureOutcome::FallbackPreset {
                failed: active_preset,
                fallback: DlssPreset::Default,
            };
        }

        self.consec_sdk_err = self.consec_sdk_err.saturating_add(1);
        if self.consec_sdk_err >= DLSS_SDK_ERR_LIMIT && !self.config_failed {
            self.config_failed = true;
            DlssFailureOutcome::TripConfigFallback {
                transient: false,
                consec: self.consec_sdk_err,
            }
        } else {
            DlssFailureOutcome::RetrySdk {
                consec: self.consec_sdk_err,
            }
        }
    }

    fn on_resources_released(&mut self) -> bool {
        let had = self.applied_key.take().is_some();
        self.need_reset = true;
        had
    }

    fn on_config_changed(&mut self) -> bool {
        let was_degraded = self.config_failed || self.preset_override.is_some();
        self.config_failed = false;
        self.consec_sdk_err = 0;
        self.consec_transient_err = 0;
        self.preset_override = None;
        self.applied_key = None;
        self.need_reset = true;
        was_degraded
    }
}

/// Resets temporary DLSS fallback/error state and dirty-checked options when the user changes
/// upscaling mode, render scale, DLSS preset, display resolution, or reactivates Streamline.
pub fn on_dlss_config_changed(reason: &str) {
    let was_degraded = {
        let mut p = DLSS_POLICY.lock();
        let was = p.on_config_changed();
        DLSS_CONFIG_FAILED.store(false, Ordering::Release);
        was
    };
    if was_degraded {
        safety::log_line(&format!(
            "[Streamline] DLSS recovery armed after config change ({reason})"
        ));
    }
}

fn release_dlss_resources_on_session(s: &Session, reason: &str, gpu_already_idle: bool) {
    let had_applied = {
        let mut p = DLSS_POLICY.lock();
        p.on_resources_released()
    };
    if !had_applied {
        return;
    }
    if !gpu_already_idle && !safety::is_submission_frozen() && crate::device::try_gpu().is_some() {
        let fv = crate::device::signal_main_fence();
        if fv > 0 {
            let _ = crate::device::wait_queue_fence_inner(0, fv, false);
        }
    }
    if let Some(d) = &s.dlss {
        let mut off: DlssOptions = unsafe { std::mem::zeroed() };
        off.base = Base::new(T_DLSS_OPTIONS, 3);
        off.mode = DLSS_MODE_OFF;
        off.pre_exposure = 1.0;
        off.exposure_scale = 1.0;
        let _ = check(
            unsafe { (d.set_options)(&ViewportHandle::MAIN, &off) },
            "slDLSSSetOptions(Off)",
        );
    }
    if let Some(free_res) = s.api.free_resources {
        let r = unsafe { free_res(FEATURE_DLSS, &ViewportHandle::MAIN) };
        if check(r, "slFreeResources(DLSS)") {
            safety::log_line(&format!(
                "[Streamline] released DLSS viewport resources ({reason})"
            ));
        }
    }
}

/// Called from `fsr::upscaler_destroy_ctx` on the render thread when RAGE destroys the DLSS slot.
/// Drains `Q_DIRECT_0` and frees Streamline DLSS viewport VRAM while intentionally preserving
/// `DLSS_CONFIG_FAILED` so a failed configuration cannot oscillate back into DLSS on the next tick.
pub fn on_dlss_context_destroyed() {
    if let Some(Some(s)) = SESSION.get() {
        release_dlss_resources_on_session(s, "context_destroyed", false);
    } else {
        DLSS_POLICY.lock().on_resources_released();
    }
}

/// Called from `pc_settings::apply_pending_live` inside `reset_with_render_thread_drained`
/// (render thread already flushed idle) before live DLSS scale/preset reconfiguration.
pub fn release_dlss_viewport_for_reconfigure(reason: &str) {
    if let Some(s) = session() {
        release_dlss_resources_on_session(s, reason, false);
    }
    on_dlss_config_changed(reason);
}

/// Called from `present::resize_swap_chain_buffers` after display dimensions change.
/// Only marks dirty state / arms recovery here (never calls `slFreeResources` off the render thread).
pub fn on_display_resized() {
    on_dlss_config_changed("display_resize");
}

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
    /// Native `D3D12_RESOURCE_STATES` of the texture when DLSS runs.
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
    pub depth_dims: (u32, u32),
    pub mvec_dims: (u32, u32),
    pub upscale: (u32, u32),
    pub jitter: (f32, f32),
    pub mv_scale: (f32, f32),
    pub mv_jittered: bool,
    pub pre_exposure: f32,
    pub hdr: bool,
    pub reset: bool,
}

fn validate_dlss_input_dims(
    render: (u32, u32),
    depth: (u32, u32),
    mvec: (u32, u32),
    upscale: (u32, u32),
) -> bool {
    render.0 > 0
        && render.1 > 0
        && depth == render
        && mvec == render
        && upscale.0 >= render.0
        && upscale.1 >= render.1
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

fn log_dlss_setup(d: &DlssApi, o: &DlssOptions, active_preset: DlssPreset, i: &DlssInputs) {
    type Setup = ((u32, u32), (u32, u32), u32, u32);
    static LAST: Mutex<Option<Setup>> = Mutex::new(None);
    let setup = (i.render, i.upscale, o.mode, o.presets[0]);
    if LAST.lock().replace(setup) == Some(setup) {
        return;
    }
    let mut opt: DlssOptimalSettings = unsafe { std::mem::zeroed() };
    opt.base = Base::new(T_DLSS_OPTIMAL, 1);
    check(unsafe { (d.get_optimal)(o, &mut opt) }, "slDLSSGetOptimalSettings");
    safety::log_line(&format!(
        "[Streamline] DLSS mode={} preset={} render={}x{} output={}x{} sdk_range={}x{}..{}x{} hdr={} auto_exposure={} mv_scale=({:.4},{:.4})",
        o.mode,
        active_preset.as_str(),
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

/// Records DLSS directly on RAGE's open Direct command list. Caller restores CL state afterwards.
pub fn evaluate_dlss(i: &DlssInputs) -> bool {
    if !session_live() {
        return false;
    }
    match try_evaluate_dlss(i) {
        Ok(key) => {
            DLSS_POLICY.lock().on_eval_ok(key);
            STAT_DLSS_OK.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(EvalFail::Inactive) => false,
        Err(EvalFail::Transient(reason)) => {
            if session_live() {
                STAT_DLSS_TRANSIENT_SKIP.fetch_add(1, Ordering::Relaxed);
                let outcome = {
                    let mut p = DLSS_POLICY.lock();
                    let o = p.on_transient_fail();
                    DLSS_CONFIG_FAILED.store(p.config_failed, Ordering::Release);
                    o
                };
                match outcome {
                    DlssFailureOutcome::TripConfigFallback { consec, .. } => {
                        safety::log_line(&format!(
                            "[Streamline] DLSS skipped {consec} consecutive frames ({}); temporarily falling back to native TAA2 (DLSS remains selectable)",
                            reason.as_str()
                        ));
                    }
                    DlssFailureOutcome::RetryTransient { consec } if consec <= 3 => {
                        safety::log_line(&format!(
                            "[Streamline] DLSS transient skip #{consec} ({}; render={}x{} depth={}x{} mvec={}x{} output={}x{})",
                            reason.as_str(),
                            i.render.0,
                            i.render.1,
                            i.depth_dims.0,
                            i.depth_dims.1,
                            i.mvec_dims.0,
                            i.mvec_dims.1,
                            i.upscale.0,
                            i.upscale.1
                        ));
                    }
                    _ => {}
                }
            }
            false
        }
        Err(EvalFail::SdkError {
            stage,
            res,
            mode,
            preset,
        }) => {
            if session_live() {
                STAT_DLSS_ERR.fetch_add(1, Ordering::Relaxed);
                let outcome = {
                    let mut p = DLSS_POLICY.lock();
                    let o = p.on_sdk_fail(preset);
                    DLSS_CONFIG_FAILED.store(p.config_failed, Ordering::Release);
                    o
                };
                static ERR_LOG_N: AtomicU32 = AtomicU32::new(0);
                let log_detail = ERR_LOG_N.fetch_add(1, Ordering::Relaxed) < 32;
                match outcome {
                    DlssFailureOutcome::FallbackPreset { failed, fallback } => {
                        safety::log_line(&format!(
                            "[Streamline] DLSS {stage} failed (sl::Result={res}, mode={mode}, preset={}, render={}x{}, output={}x{}); falling back to preset '{}'",
                            failed.as_str(),
                            i.render.0,
                            i.render.1,
                            i.upscale.0,
                            i.upscale.1,
                            fallback.as_str()
                        ));
                    }
                    DlssFailureOutcome::TripConfigFallback { consec, .. } => {
                        safety::log_line(&format!(
                            "[Streamline] DLSS {stage} failed {consec} consecutive frames (sl::Result={res}, mode={mode}, preset={}, render={}x{}, output={}x{}); temporarily falling back to native TAA2 (DLSS remains selectable)",
                            preset.as_str(),
                            i.render.0,
                            i.render.1,
                            i.upscale.0,
                            i.upscale.1
                        ));
                    }
                    DlssFailureOutcome::RetrySdk { consec } if log_detail => {
                        safety::log_line(&format!(
                            "[Streamline] DLSS {stage} failed #{consec} (sl::Result={res}, mode={mode}, preset={}, render={}x{}, output={}x{}); retrying with history reset",
                            preset.as_str(),
                            i.render.0,
                            i.render.1,
                            i.upscale.0,
                            i.upscale.1
                        ));
                    }
                    _ => {}
                }
            }
            false
        }
    }
}

fn try_evaluate_dlss(i: &DlssInputs) -> Result<DlssAppliedKey, EvalFail> {
    let Some(s) = session() else {
        return Err(EvalFail::Inactive);
    };
    let Some(d) = s.dlss.as_ref() else {
        return Err(EvalFail::Inactive);
    };
    if i.color.resource.is_null()
        || i.depth.resource.is_null()
        || i.motion_vectors.resource.is_null()
        || i.output.resource.is_null()
    {
        return Err(EvalFail::Transient(TransientReason::NullResource));
    }
    if !validate_dlss_input_dims(i.render, i.depth_dims, i.mvec_dims, i.upscale) {
        return Err(EvalFail::Transient(TransientReason::DimMismatch));
    }

    let mode = dlss_mode_for(i.render, i.upscale);
    let pre_exposure = if i.pre_exposure.is_finite() && i.pre_exposure > 0.0 {
        i.pre_exposure
    } else {
        1.0
    };
    let requested_preset = requested_dlss_preset();
    let (active_preset, key, need_set_options, extra_reset) = {
        let p = DLSS_POLICY.lock();
        let preset = p.active_preset(requested_preset);
        let key = DlssAppliedKey {
            mode,
            preset,
            render: i.render,
            upscale: i.upscale,
            pre_exposure_bits: pre_exposure.to_bits(),
            hdr: i.hdr,
            auto_exposure: i.exposure.is_none(),
        };
        let (need_opts, reset_req) = p.prepare_frame(key);
        (preset, key, need_opts, reset_req)
    };

    let scale = (
        i.mv_scale.0 / i.render.0 as f32,
        i.mv_scale.1 / i.render.1 as f32,
    );
    let token = ensure_constants(s, i.jitter, scale, i.mv_jittered, i.reset || extra_reset)
        .map_err(|e| match e {
            ConstantsErr::NoRenderFrame => EvalFail::Transient(TransientReason::NoRenderFrame),
            ConstantsErr::TokenFailed(res) => EvalFail::SdkError {
                stage: "slGetNewFrameToken",
                res,
                mode,
                preset: active_preset,
            },
            ConstantsErr::SetConstantsFailed(res) => EvalFail::SdkError {
                stage: "slSetConstants",
                res,
                mode,
                preset: active_preset,
            },
        })?;

    if need_set_options {
        let o = dlss_options(mode, active_preset, i);
        log_dlss_setup(d, &o, active_preset, i);
        let r = unsafe { (d.set_options)(&ViewportHandle::MAIN, &o) };
        if !check(r, "slDLSSSetOptions") {
            return Err(EvalFail::SdkError {
                stage: "slDLSSSetOptions",
                res: r,
                mode,
                preset: active_preset,
            });
        }
    }

    // Zero heap allocations: fixed stack arrays for resource tags & input pointer list.
    let res = |t: Texture| SlResource::texture(t.resource, t.state);
    let color = res(i.color);
    let depth = res(i.depth);
    let mvec = res(i.motion_vectors);
    let output = res(i.output);
    let exposure = i.exposure.map(res);
    let (re, oe) = (Extent::wh(i.render), Extent::wh(i.upscale));
    let l = LIFECYCLE_VALID_UNTIL_EVALUATE;

    let dummy_exp = SlResource::texture(std::ptr::null_mut(), 0);
    let exp_ref = exposure.as_ref().unwrap_or(&dummy_exp);
    let tags = [
        ResourceTag::new(&color, BUFFER_SCALING_INPUT_COLOR, l, re),
        ResourceTag::new(&output, BUFFER_SCALING_OUTPUT_COLOR, l, oe),
        ResourceTag::new(&depth, BUFFER_DEPTH, l, re),
        ResourceTag::new(&mvec, BUFFER_MOTION_VECTORS, l, re),
        ResourceTag::new(exp_ref, BUFFER_EXPOSURE, l, Extent::default()),
    ];
    let n_tags = if exposure.is_some() { 5 } else { 4 };
    let viewport = ViewportHandle::MAIN;
    let inputs: [*const Base; 6] = [
        &raw const viewport.base,
        &raw const tags[0].base,
        &raw const tags[1].base,
        &raw const tags[2].base,
        &raw const tags[3].base,
        &raw const tags[4].base,
    ];
    let n_inputs = (1 + n_tags) as u32;
    let r = unsafe {
        (s.api.evaluate)(
            FEATURE_DLSS,
            token,
            inputs.as_ptr(),
            n_inputs,
            i.command_list,
        )
    };
    if check(r, "slEvaluateFeature(DLSS)") {
        Ok(key)
    } else {
        Err(EvalFail::SdkError {
            stage: "slEvaluateFeature(DLSS)",
            res: r,
            mode,
            preset: active_preset,
        })
    }
}

// =============================================================================
// Presenting thread
// =============================================================================

/// One present through Streamline's active swapchain.
pub struct PresentFrame {
    token: Token,
    fg_ready: bool,
}

/// Picks the frame about to be presented. `None` = Streamline inactive (0 overhead).
pub fn begin_present() -> Option<PresentFrame> {
    let s = session()?;
    apply_reflex_options(s);
    let mut f = FRAMES.lock();
    let r = f.pairing.present_take();
    let token = f.token(s, r.id)?;
    f.last_present_token = token;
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
        b_reserved15: 2, // sl::Boolean::eInvalid, header default
        queue_parallelism_mode: 0,
        enable_user_interface_recomposition: SL_FALSE,
        dynamic_target_frame_rate: 0.0,
    };
    check(
        unsafe { (d.set_options)(&ViewportHandle::MAIN, &o) },
        "slDLSSGSetOptions",
    )
}

fn clear_dlssg_tags_on_token(s: &Session, token: Token, include_depth_mv: bool) {
    if token.is_null() {
        return;
    }
    let tags = [
        ResourceTag::null(BUFFER_HUDLESS_COLOR),
        ResourceTag::null(BUFFER_UI_COLOR_AND_ALPHA),
        ResourceTag::null(BUFFER_DEPTH),
        ResourceTag::null(BUFFER_MOTION_VECTORS),
    ];
    let count = if include_depth_mv { 4 } else { 2 };
    let _ = check(
        unsafe {
            (s.api.set_tag_for_frame)(
                token,
                &ViewportHandle::MAIN,
                tags.as_ptr(),
                count,
                std::ptr::null_mut(),
            )
        },
        "slSetTagForFrame(null clear)",
    );
    DLSSG_TAGS_BOUND.store(false, Ordering::Release);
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

    /// Tags the HUD-less image (and UI layer) when generating, or sends null tags when paused /
    /// disabled so Streamline releases COM refs immediately (zero heap allocations).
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
            let h_res = SlResource::texture(h.as_raw(), 0);
            let u_res = ui.map(|u| SlResource::texture(u.as_raw(), 0));
            let dummy_u = SlResource::texture(std::ptr::null_mut(), 0);
            let e = Extent::wh(output);
            let l = LIFECYCLE_VALID_UNTIL_PRESENT;
            let tags = [
                ResourceTag::new(&h_res, BUFFER_HUDLESS_COLOR, l, e),
                if let Some(u) = u_res.as_ref() {
                    ResourceTag::new(u, BUFFER_UI_COLOR_AND_ALPHA, l, e)
                } else {
                    ResourceTag::null(BUFFER_UI_COLOR_AND_ALPHA)
                },
            ];
            let _ = &dummy_u;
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
                DLSSG_TAGS_BOUND.store(true, Ordering::Release);
                gen_n = frames_to_generate(
                    crate::framegen::requested_mode().dlssg_generated_frames(),
                    dlssg_max_generated(),
                );
            }
        } else if DLSSG_TAGS_BOUND.load(Ordering::Acquire) {
            // Streamline 2.14.16 guide §5.2: clear tags to null on pause/menu/loading/fade/disable.
            clear_dlssg_tags_on_token(s, self.token, false);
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
        if !reflex_or_dlssg_active() {
            return;
        }
        if let Some(s) = session() {
            marker(s, PCL_RENDER_SUBMIT_END, self.token);
            marker(s, PCL_PRESENT_START, self.token);
        }
    }

    pub fn mark_present_end(&self) {
        let Some(s) = session() else { return };
        if reflex_or_dlssg_active() {
            marker(s, PCL_PRESENT_END, self.token);
        }
        SUBMIT_MARKED.store(false, Ordering::Release);
        if let Some(d) = loaded_dlssg(s) {
            poll_dlssg_state(d);
        }
    }
}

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
    DLSSG_VSYNC_SUPPORTED.store(st.b_is_vsync_support_available == SL_TRUE, Ordering::Relaxed);
    if !st.inputs_processing_completion_fence.is_null() {
        DLSSG_INPUTS_FENCE_PTR.store(
            st.inputs_processing_completion_fence as usize,
            Ordering::Release,
        );
        DLSSG_INPUTS_FENCE_VAL.store(
            st.last_present_inputs_processing_completion_fence_value,
            Ordering::Release,
        );
    }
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

/// Waits for `DLSSGState::inputsProcessingCompletionFence` (if reported by Streamline) before
/// destroying/resizing tagged `dlssg_ui` / swapchain resources.
#[must_use]
pub fn wait_dlssg_inputs_fence() -> bool {
    if !dlssg_loaded() {
        return true;
    }
    if safety::is_submission_frozen() {
        return false;
    }
    let ptr = DLSSG_INPUTS_FENCE_PTR.load(Ordering::Acquire);
    let val = DLSSG_INPUTS_FENCE_VAL.load(Ordering::Acquire);
    if ptr == 0 || val == 0 {
        return true;
    }
    let fence = unsafe { std::mem::ManuallyDrop::new(ID3D12Fence::from_raw(ptr as *mut c_void)) };
    crate::device::wait_fence_until_complete(
        &fence,
        val,
        std::ptr::null_mut(),
        "dlssg_inputs_fence",
    )
}

/// Stops frame generation and clears all DLSS-G resource tags (including depth/MV) before
/// swapchain resize, swapchain teardown, or RAGE `ExecuteDeviceReset`.
pub fn stop_generation(keep_resources: bool) {
    let Some(s) = session() else { return };
    let token = FRAMES.lock().last_present_token;
    if !token.is_null() && (DLSSG_TAGS_BOUND.load(Ordering::Acquire) || dlssg_loaded()) {
        clear_dlssg_tags_on_token(s, token, true);
    }
    if let Some(d) = loaded_dlssg(s) {
        set_dlssg_mode(d, 0, keep_resources);
        DLSSG_APPLIED.store(0, Ordering::Release);
        DLSSG_ON.store(false, Ordering::Release);
        *DLSSG_RATE.lock() = ShownRate::new();
    }
    if !keep_resources {
        DLSSG_INPUTS_FENCE_PTR.store(0, Ordering::Release);
        DLSSG_INPUTS_FENCE_VAL.store(0, Ordering::Release);
    }
}

/// Exit summary. `slShutdown` is deliberately not called because process exit may terminate
/// background threads while inside the SDK.
pub fn log_summary() {
    if SESSION.get().and_then(Option::as_ref).is_none() {
        return;
    }
    safety::log_line(&format!(
        "[Streamline] summary: active={} dlss_ok={} dlss_err={} dlss_skip={} dlssg_on_frames={} dlssg_generated={} reflex_sleeps={}",
        session_live(),
        STAT_DLSS_OK.load(Ordering::Relaxed),
        STAT_DLSS_ERR.load(Ordering::Relaxed),
        STAT_DLSS_TRANSIENT_SKIP.load(Ordering::Relaxed),
        STAT_DLSSG_ON_FRAMES.load(Ordering::Relaxed),
        STAT_DLSSG_GENERATED.load(Ordering::Relaxed),
        STAT_SLEEP_CALLS.load(Ordering::Relaxed),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// Pinned against the official NVIDIA Streamline v2.14.16 C++ headers.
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
        assert_eq!(size_of::<DlssState>(), 40);
        assert_eq!(offset_of!(DlssState, estimated_vram_usage_in_bytes), 32);
        assert_eq!(size_of::<DlssgOptions>(), 120);
        assert_eq!(offset_of!(DlssgOptions, on_error_callback), 96);
        assert_eq!(size_of::<DlssgState>(), 88);
        assert_eq!(offset_of!(DlssgState, num_frames_to_generate_max), 52);
        assert_eq!(offset_of!(DlssgState, b_is_vsync_support_available), 57);
        assert_eq!(offset_of!(DlssgState, inputs_processing_completion_fence), 64);
        assert_eq!(size_of::<ReflexOptions>(), 48);
        assert_eq!(offset_of!(ReflexOptions, id_thread), 44);
    }

    #[test]
    fn frame_ids_follow_each_frame_through_the_three_threads() {
        let mut p = FramePairing::default();
        for _ in 0..5 {
            p.sim_start();
            assert!(!p.present_take().fg_ready);
        }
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
        let mut last = 0;
        for _ in 0..10 {
            let r = p.present_take();
            assert!(r.id > last);
            last = r.id;
        }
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
        let prev = camera([5000.0, -3000.0, 40.0], 0.30);
        let cur = camera([5000.4, -2999.7, 40.1], 0.33);
        let k = build_constants(&cur, &prev, (0.1, -0.2), (0.5, 0.5), false, false);
        let p = [5012.0, -2970.0, 43.0];
        let (now, before) = (project(&cur, p), project(&prev, p));
        let check_pt = |from: [f32; 4], m: &Mat4, want: [f32; 4]| {
            let o = xf(from, m);
            for i in 0..2 {
                assert!((o[i] / o[3] - want[i]).abs() < 2e-3, "{o:?} vs {want:?}");
            }
        };
        check_pt(now, &k.clip_to_prev_clip, before);
        check_pt(before, &k.prev_clip_to_clip, now);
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
        let cases = [
            (0, "default", DlssPreset::Default, 0),
            (1, "j", DlssPreset::J, 10),
            (2, "k", DlssPreset::K, 11),
            (3, "l", DlssPreset::L, 12),
            (4, "m", DlssPreset::M, 13),
        ];
        for (id, name, p, sl) in cases {
            assert_eq!(DlssPreset::from_u32(id), p);
            assert_eq!(DlssPreset::parse(name), Some(p));
            assert_eq!(p.as_str(), name);
            assert_eq!(p.sl_value(), sl);
        }
        assert_eq!(DlssPreset::parse("a"), None);
        assert_eq!(DlssPreset::parse("e"), None);
        assert_eq!(DlssPreset::from_u32(99), DlssPreset::Default);
    }

    #[test]
    fn should_note_render_submit_only_on_direct_queue() {
        assert!(should_note_render_submit(0)); // Direct queue
        assert!(!should_note_render_submit(1)); // Bundle / Upload
        assert!(!should_note_render_submit(2)); // Compute queue
        assert!(!should_note_render_submit(3)); // Copy queue
    }

    #[test]
    fn dlssg_vsync_compatibility_enforces_driver_cap_and_rejects_half_rate() {
        assert!(dlssg_vsync_compatible(0, false));
        assert!(dlssg_vsync_compatible(0, true));
        assert!(!dlssg_vsync_compatible(1, false));
        assert!(dlssg_vsync_compatible(1, true));
        assert!(!dlssg_vsync_compatible(2, false));
        assert!(!dlssg_vsync_compatible(2, true));
    }

    #[test]
    fn null_resource_tag_has_null_ptr_and_valid_base() {
        let t = ResourceTag::null(BUFFER_HUDLESS_COLOR);
        assert!(t.resource.is_null());
        assert_eq!(t.ty, BUFFER_HUDLESS_COLOR);
        assert_eq!(t.lifecycle, LIFECYCLE_VALID_UNTIL_PRESENT);
        assert_eq!(t.base.version, 1);
        assert_eq!(t.base.ty.0, T_RESOURCE_TAG.0);
    }

    #[test]
    fn lazy_transition_policy_is_zero_overhead_when_all_three_off() {
        // Default boot: all 3 OFF -> never activates even on NVIDIA with DLLs present.
        assert_eq!(
            decide_swapchain_transition(false, false, true, false, false),
            SwapchainTransition::None
        );
        // User enables any feature on NVIDIA with DLLs -> Activate.
        assert_eq!(
            decide_swapchain_transition(false, true, true, false, false),
            SwapchainTransition::Activate
        );
        // Non-NVIDIA / missing DLLs -> never activates.
        assert_eq!(
            decide_swapchain_transition(false, true, false, false, false),
            SwapchainTransition::None
        );
        // User turns all 3 back OFF -> Deactivate back to pure native swapchain.
        assert_eq!(
            decide_swapchain_transition(true, false, true, false, false),
            SwapchainTransition::Deactivate
        );
        // While active, toggling DLSS-G on/off triggers ToggleDlssg.
        assert_eq!(
            decide_swapchain_transition(true, true, true, false, true),
            SwapchainTransition::ToggleDlssg
        );
        assert_eq!(
            decide_swapchain_transition(true, true, true, true, false),
            SwapchainTransition::ToggleDlssg
        );
        assert_eq!(
            decide_swapchain_transition(true, true, true, true, true),
            SwapchainTransition::None
        );
    }

    #[test]
    fn sl_result_maps_hags_disabled_distinct_from_unsupported() {
        assert_eq!(map_sl_support_error(SL_OK), Unavail::None);
        assert_eq!(
            map_sl_support_error(SL_ERR_OS_DISABLED_HWS),
            Unavail::HagsDisabled
        );
        assert_eq!(
            map_sl_support_error(SL_ERR_ADAPTER_NOT_SUPPORTED),
            Unavail::Unsupported
        );
        assert_eq!(
            map_sl_support_error(SL_ERR_DRIVER_OUT_OF_DATE),
            Unavail::Unsupported
        );
    }

    #[test]
    fn live_dlss_keeps_render_tracking_until_device_reset_destroys_context() {
        // Inactive session: always false (0 overhead).
        assert!(!render_tracking_needed_impl(false, true, true, true, true));
        // User just toggled DLSS -> TAA2 on main thread, but old DLSS context is still live
        // for 1-2 in-flight frames before ExecuteDeviceReset destroys it -> MUST keep tracking!
        assert!(render_tracking_needed_impl(true, false, true, false, false));
        // Once ExecuteDeviceReset destroys DLSS context (`dlss_live = false`), tracking stops.
        assert!(!render_tracking_needed_impl(true, false, false, false, false));
    }

    #[test]
    fn dlss_input_dims_validation_rejects_mismatched_depth_or_mvec() {
        // Consistent 16:10 Balanced (1506x940 -> 2560x1600) and 16:9 Balanced (1506x846 -> 2560x1440)
        assert!(validate_dlss_input_dims(
            (1506, 940),
            (1506, 940),
            (1506, 940),
            (2560, 1600)
        ));
        assert!(validate_dlss_input_dims(
            (1506, 846),
            (1506, 846),
            (1506, 846),
            (2560, 1440)
        ));
        // Exact failing 16:10 split signature: color/depth=1506x846, mvec=1506x940 -> MUST reject
        assert!(!validate_dlss_input_dims(
            (1506, 846),
            (1506, 846),
            (1506, 940),
            (2560, 1440)
        ));
        // Depth mismatch or zero dims or output < render -> MUST reject
        assert!(!validate_dlss_input_dims(
            (1506, 846),
            (1506, 940),
            (1506, 846),
            (2560, 1440)
        ));
        assert!(!validate_dlss_input_dims(
            (0, 846),
            (0, 846),
            (0, 846),
            (2560, 1440)
        ));
        assert!(!validate_dlss_input_dims(
            (2560, 1600),
            (2560, 1600),
            (2560, 1600),
            (2560, 1440)
        ));
    }

    fn sample_dlss_key(mode: u32, preset: DlssPreset, render: (u32, u32)) -> DlssAppliedKey {
        DlssAppliedKey {
            mode,
            preset,
            render,
            upscale: (2560, 1440),
            pre_exposure_bits: 1.0f32.to_bits(),
            hdr: true,
            auto_exposure: true,
        }
    }

    #[test]
    fn dlss_policy_dirty_checks_set_options_and_resets_history_on_change() {
        let mut p = DlssEvalPolicy::new();
        let k_qual = sample_dlss_key(DLSS_MAX_QUALITY, DlssPreset::K, (1706, 960));
        // First frame must call slDLSSSetOptions and pass reset=true.
        assert_eq!(p.prepare_frame(k_qual), (true, true));
        p.on_eval_ok(k_qual);
        // Steady-state frame skips redundant slDLSSSetOptions and keeps reset=false.
        assert_eq!(p.prepare_frame(k_qual), (false, false));

        // Changing mode/render scale triggers slDLSSSetOptions and reset=true.
        let k_perf = sample_dlss_key(DLSS_MAX_PERFORMANCE, DlssPreset::K, (1280, 720));
        assert_eq!(p.prepare_frame(k_perf), (true, true));
        p.on_eval_ok(k_perf);
        assert_eq!(p.prepare_frame(k_perf), (false, false));
    }

    #[test]
    fn dlss_policy_transient_skips_and_success_reset_streaks() {
        let mut p = DlssEvalPolicy::new();
        let k = sample_dlss_key(DLSS_MAX_QUALITY, DlssPreset::Default, (1706, 960));
        p.on_eval_ok(k);

        // Brief resize/camera skips tolerate transient misses and arm history reset without tripping TAA2.
        for expected in 1..=5 {
            assert_eq!(
                p.on_transient_fail(),
                DlssFailureOutcome::RetryTransient { consec: expected }
            );
            assert!(!p.config_failed);
            assert_eq!(p.prepare_frame(k), (false, true));
        }
        // One successful frame clears consecutive counters completely (never lifetime-cumulative!).
        p.on_eval_ok(k);
        assert_eq!(p.consec_transient_err, 0);
        assert_eq!(p.consec_sdk_err, 0);

        // Repeated intermittent 2-frame SDK blips separated by successes never trip fallback.
        for _ in 0..5 {
            assert_eq!(
                p.on_sdk_fail(DlssPreset::Default),
                DlssFailureOutcome::RetrySdk { consec: 1 }
            );
            assert_eq!(
                p.on_sdk_fail(DlssPreset::Default),
                DlssFailureOutcome::RetrySdk { consec: 2 }
            );
            assert!(!p.config_failed);
            p.on_eval_ok(k);
        }
    }

    #[test]
    fn dlss_policy_preset_failure_falls_back_cleanly_without_looping_or_lockout() {
        let mut p = DlssEvalPolicy::new();
        let k_k = sample_dlss_key(DLSS_MAX_QUALITY, DlssPreset::K, (1706, 960));
        p.on_eval_ok(k_k);
        assert_eq!(p.last_good_preset, Some(DlssPreset::K));

        // User switches to Preset L -> SDK rejects Preset L on frame 1 -> immediately falls back
        // to last known good preset (K) instead of burning retries and killing DLSS.
        assert_eq!(p.active_preset(DlssPreset::L), DlssPreset::L);
        assert_eq!(
            p.on_sdk_fail(DlssPreset::L),
            DlssFailureOutcome::FallbackPreset {
                failed: DlssPreset::L,
                fallback: DlssPreset::K,
            }
        );
        assert!(!p.config_failed);
        assert_eq!(p.active_preset(DlssPreset::L), DlssPreset::K);

        // If K also fails (e.g. mode/res combo), fallback advances strictly to Default (no K<->Default loop).
        assert_eq!(
            p.on_sdk_fail(DlssPreset::K),
            DlssFailureOutcome::FallbackPreset {
                failed: DlssPreset::K,
                fallback: DlssPreset::Default,
            }
        );
        assert_eq!(p.active_preset(DlssPreset::L), DlssPreset::Default);

        // Only after 3 consecutive SDK errors on Default does config_failed trip.
        assert_eq!(
            p.on_sdk_fail(DlssPreset::Default),
            DlssFailureOutcome::RetrySdk { consec: 1 }
        );
        assert_eq!(
            p.on_sdk_fail(DlssPreset::Default),
            DlssFailureOutcome::RetrySdk { consec: 2 }
        );
        assert_eq!(
            p.on_sdk_fail(DlssPreset::Default),
            DlssFailureOutcome::TripConfigFallback {
                transient: false,
                consec: 3,
            }
        );
        assert!(p.config_failed);

        // CRITICAL anti-oscillation invariant: `FSR::Destroy` (`on_resources_released`) MUST NOT
        // clear `config_failed`, otherwise `SelectUpscalerMode` would bounce back to DLSS next tick.
        p.on_resources_released();
        assert!(p.config_failed);

        // Only an explicit configuration change clears `config_failed` & preset override so DLSS recovers.
        assert!(p.on_config_changed());
        assert!(!p.config_failed);
        assert_eq!(p.active_preset(DlssPreset::K), DlssPreset::K);
        assert_eq!(p.prepare_frame(k_k), (true, true));
    }

    #[test]
    fn frame_state_deactivate_clears_caches_while_preserving_monotonic_ids() {
        let mut fs = FrameState {
            pairing: FramePairing::default(),
            tokens: TokenCache([(0, std::ptr::null_mut()); 8]),
            last_present_token: 0x1234usize as Token,
            render: None,
            prev_camera: Some(camera([1.0, 2.0, 3.0], 0.0)),
        };
        for _ in 0..5 {
            fs.pairing.sim_start();
            let id = fs.pairing.render_begin();
            fs.pairing.render_done(Rendered { id, fg_ready: true });
            fs.tokens.0[(id % 8) as usize] = (id, (id as usize + 0x100) as Token);
        }
        let prev_present = fs.pairing.present_take().id;
        let prev_render = fs.pairing.render_last;
        let prev_sim = fs.pairing.sim_latest;

        fs.reset_session_caches();
        assert!(fs.pairing.rendered.is_empty());
        assert!(fs.last_present_token.is_null());
        assert!(fs.render.is_none());
        assert!(fs.prev_camera.is_none());
        assert!(fs.tokens.0.iter().all(|&(id, t)| id == 0 && t.is_null()));

        // Subsequent reactivation MUST continue strictly increasing frame IDs for slGetNewFrameToken.
        assert!(fs.pairing.sim_start() > prev_sim);
        assert!(fs.pairing.render_begin() > prev_render);
        assert!(fs.pairing.present_take().id > prev_present);
    }
}
