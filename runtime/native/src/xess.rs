//! Native Intel XeSS 3 SDK (v3.0.2) integration:
//! - XeSS Super Resolution (`libxess.dll`, v2.0.2.68): cross-vendor AI upscaling (SM 6.4 / XMX).
//! - XeSS Frame Generation (`libxess_fg.dll`, v1.3.1.78): cross-vendor AI frame generation
//!   (`2x` on AMD/NVIDIA SM 6.4 GPUs; up to `4x` on supported Intel Arc GPUs).
//! - Xe Low Latency (`libxell.dll`, v1.3.2.10): required latency partner for XeSS-FG on all GPUs,
//!   and standalone low-latency mode on Intel Arc GPUs.
//!
//! Architecture rules (`AGENTS.md` + `docs/native/TRI_VENDOR_UPSCALE_FG_LATENCY_DESIGN.md`):
//! - **Zero overhead when OFF (default)**: zero DLL loads, zero GPU allocations, zero proxy
//!   swapchain unless XeSS-SR, XeSS-FG, or Intel XeLL is explicitly enabled.
//! - **Official signed Intel production DLLs only**: verified via `WinVerifyTrust` + Intel CN
//!   before `LoadLibraryExW`. No unofficial unlockers or runtime patches.
//! - **Strict metric isolation**: XeFG interpolated frames never count toward `frame_times_3d.tsv`
//!   or the 3s Present watchdog; `xefgSwapChainGetLastPresentStatus` feeds dual-metric OSD only.
//! - **Safe teardown order**: proxy swapchain COM refs -> `xefgSwapChainDestroy` ->
//!   `xellDestroyContext` (strictly honoring XeSS-FG Developer Guide §Shutdown).

#![allow(non_snake_case)]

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
    D3D12_RESOURCE_STATE_COPY_SOURCE, ID3D12CommandQueue, ID3D12Device,
    ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::{DXGI_SWAP_CHAIN_DESC1, IDXGIFactory4, IDXGISwapChain1};
use windows::core::Interface;
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};

// =============================================================================
// Official Intel XeSS 3 SDK (v3.0.2) C ABI (`#pragma pack(push, 8)`)
// Verified verbatim against `xess.h`, `xess_d3d12.h`, `xefg_swapchain.h`,
// `xefg_swapchain_d3d12.h`, `xell.h`, `xell_d3d12.h`.
// =============================================================================

pub const INTEL_VENDOR_ID: u32 = 0x8086;

const XESS_RESULT_SUCCESS: i32 = 0;
const XESS_RESULT_ERROR_UNSUPPORTED_DEVICE: i32 = -1;
const XESS_RESULT_ERROR_UNSUPPORTED_DRIVER: i32 = -2;

const XESS_QUALITY_PERFORMANCE: i32 = 101;
const XESS_QUALITY_BALANCED: i32 = 102;
const XESS_QUALITY_QUALITY: i32 = 103;
const XESS_QUALITY_ULTRA_QUALITY: i32 = 104;
const XESS_QUALITY_AA: i32 = 106;

const XESS_INIT_FLAG_INVERTED_DEPTH: u32 = 1 << 1;
const XESS_INIT_FLAG_LDR_INPUT_COLOR: u32 = 1 << 6;
const XESS_INIT_FLAG_ENABLE_AUTOEXPOSURE: u32 = 1 << 8;

const XESS_LOG_DEBUG: i32 = 0;
const XESS_LOG_WARNING: i32 = 2;

const XELL_RESULT_SUCCESS: i32 = 0;
const XELL_SIMULATION_START: i32 = 0;
const XELL_SIMULATION_END: i32 = 1;
const XELL_RENDERSUBMIT_START: i32 = 2;
const XELL_RENDERSUBMIT_END: i32 = 3;
const XELL_PRESENT_START: i32 = 4;
const XELL_PRESENT_END: i32 = 5;

const XEFG_USE_MAX_SUPPORTED_INTERPOLATED_FRAMES: u32 = u32::MAX;
const XEFG_RV_ONLY_NOW: i32 = 1;
const XEFG_INIT_FLAG_INVERTED_DEPTH: u32 = 1 << 0;

const XEFG_RES_HUDLESS_COLOR: i32 = 0;
const XEFG_RES_DEPTH: i32 = 1;
const XEFG_RES_MOTION_VECTOR: i32 = 2;
const XEFG_RES_UI: i32 = 3;

const XEFG_UI_MODE_BACKBUFFER_HUDLESS_UITEXTURE: i32 = 5;
const XEFG_UI_COMP_DISABLED: i32 = 0;
const XEFG_UI_COMP_ENABLED: i32 = 1;

const XEFG_RESULT_SUCCESS: i32 = 0;
const XEFG_RESULT_ERROR_UNSUPPORTED_DEVICE: i32 = -1;
const XEFG_RESULT_ERROR_UNSUPPORTED_DRIVER: i32 = -2;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct XessVersion {
    major: u16,
    minor: u16,
    patch: u16,
    reserved: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Xess2d {
    x: u32,
    y: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct XessProperties {
    required_descriptor_count: u32,
    temp_buffer_heap_size: u64,
    temp_texture_heap_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XessD3d12InitParams {
    output_resolution: Xess2d,
    quality_setting: i32,
    init_flags: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XessD3d12ExecuteParams {
    color_texture: *mut c_void,
    velocity_texture: *mut c_void,
    depth_texture: *mut c_void,
    exposure_scale_texture: *mut c_void,
    responsive_pixel_mask_texture: *mut c_void,
    output_texture: *mut c_void,
    jitter_offset_x: f32,
    jitter_offset_y: f32,
    exposure_scale: f32,
    reset_history: u32,
    input_width: u32,
    input_height: u32,
    input_color_base: Xess2d,
    input_motion_vector_base: Xess2d,
    input_depth_base: Xess2d,
    input_responsive_mask_base: Xess2d,
    reserved0: Xess2d,
    output_color_base: Xess2d,
    descriptor_heap: *mut c_void,
    descriptor_heap_offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct XellSleepParams {
    minimum_interval_us: u32,
    /// Bit 0: `bLowLatencyMode`, Bit 1: `bLowLatencyBoost`, Bits 2..31: reserved.
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XefgFrameConstants {
    view_matrix: [f32; 16],
    projection_matrix: [f32; 16],
    jitter_offset_x: f32,
    jitter_offset_y: f32,
    motion_vector_scale_x: f32,
    motion_vector_scale_y: f32,
    reset_history: u32,
    frame_render_time: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct XefgProperties {
    required_descriptor_count: u32,
    temp_buffer_heap_size: u64,
    temp_texture_heap_size: u64,
    constant_buffer_size: u64,
    max_supported_interpolations: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct XefgPresentStatus {
    frames_presented: u32,
    frame_gen_result: i32,
    is_frame_gen_enabled: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XefgD3d12InitParams {
    application_swap_chain: *mut c_void,
    init_flags: u32,
    max_interpolated_frames: u32,
    creation_node_mask: u32,
    visible_node_mask: u32,
    temp_buffer_heap: *mut c_void,
    buffer_heap_offset: u64,
    temp_texture_heap: *mut c_void,
    texture_heap_offset: u64,
    pipeline_library: *mut c_void,
    ui_mode: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XefgD3d12ResourceData {
    res_type: i32,
    validity: i32,
    resource_base: Xess2d,
    resource_size: Xess2d,
    resource: *mut c_void,
    incoming_state: u32,
}

type XessLogCb = unsafe extern "C" fn(*const c_char, i32);
type XefgLogCb = unsafe extern "C" fn(*const c_char, i32, *mut c_void);

type FnXessGetVersion = unsafe extern "C" fn(*mut XessVersion) -> i32;
type FnXessD3d12CreateContext = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnXessDestroyContext = unsafe extern "C" fn(*mut c_void) -> i32;
type FnXessSetLoggingCallback = unsafe extern "C" fn(*mut c_void, i32, XessLogCb) -> i32;
type FnXessForceLegacyScaleFactors = unsafe extern "C" fn(*mut c_void, bool) -> i32;
type FnXessD3d12Init = unsafe extern "C" fn(*mut c_void, *const XessD3d12InitParams) -> i32;
type FnXessD3d12Execute =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const XessD3d12ExecuteParams) -> i32;
type FnXessGetProperties =
    unsafe extern "C" fn(*mut c_void, *const Xess2d, *mut XessProperties) -> i32;

type FnXellGetVersion = unsafe extern "C" fn(*mut XessVersion) -> i32;
type FnXellD3d12CreateContext = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnXellDestroyContext = unsafe extern "C" fn(*mut c_void) -> i32;
type FnXellSetLoggingCallback = unsafe extern "C" fn(*mut c_void, i32, XessLogCb) -> i32;
type FnXellSetSleepMode = unsafe extern "C" fn(*mut c_void, *const XellSleepParams) -> i32;
type FnXellSleep = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type FnXellAddMarkerData = unsafe extern "C" fn(*mut c_void, u32, i32) -> i32;

type FnXefgGetVersion = unsafe extern "C" fn(*mut XessVersion) -> i32;
type FnXefgD3d12CreateContext = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnXefgDestroy = unsafe extern "C" fn(*mut c_void) -> i32;
type FnXefgSetLoggingCallback =
    unsafe extern "C" fn(*mut c_void, i32, XefgLogCb, *mut c_void) -> i32;
type FnXefgSetLatencyReduction = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
type FnXefgGetProperties = unsafe extern "C" fn(*mut c_void, *mut XefgProperties) -> i32;
type FnXefgD3d12InitFromDesc = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    *const DXGI_SWAP_CHAIN_DESC1,
    *const c_void,
    *mut c_void,
    *mut c_void,
    *const XefgD3d12InitParams,
) -> i32;
type FnXefgD3d12GetSwapChainPtr =
    unsafe extern "C" fn(*mut c_void, *const windows::core::GUID, *mut *mut c_void) -> i32;
type FnXefgSetEnabled = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type FnXefgSetNumInterpolatedFrames = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type FnXefgSetUiCompositionState = unsafe extern "C" fn(*mut c_void, i32) -> i32;
type FnXefgTagFrameConstants =
    unsafe extern "C" fn(*mut c_void, u32, *const XefgFrameConstants) -> i32;
type FnXefgD3d12TagFrameResource =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const XefgD3d12ResourceData) -> i32;
type FnXefgSetPresentId = unsafe extern "C" fn(*mut c_void, u32) -> i32;
type FnXefgGetLastPresentStatus =
    unsafe extern "C" fn(*mut c_void, *mut XefgPresentStatus) -> i32;
type FnXefgD3d12GetInitParams =
    unsafe extern "C" fn(*mut c_void, *mut XefgD3d12InitParams) -> i32;

// =============================================================================
// Public Types & Unavailability Codes
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum XeUnavail {
    None = 0,
    MissingDll = 1,
    Warp = 2,
    UnsupportedDevice = 3,
    UnsupportedDriver = 4,
    InitFailed = 5,
    NotIntelForStandaloneXell = 6,
}

#[derive(Clone, Copy)]
pub struct XeCamera {
    pub basis: CameraBasis,
    pub near: f32,
    pub far: f32,
    pub fov_y: f32,
    pub aspect: f32,
}

impl XeCamera {
    /// Returns `true` iff all basis vectors, position, and projection parameters are finite and
    /// non-degenerate so `world_to_view()` and `view_to_clip()` cannot feed `NaN`/`Inf` into XeFG.
    pub fn is_valid(&self) -> bool {
        let vec_finite = |v: [f32; 3]| v[0].is_finite() && v[1].is_finite() && v[2].is_finite();
        let len_sq = |v: [f32; 3]| v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
        let b = &self.basis;
        vec_finite(b.pos)
            && vec_finite(b.right)
            && vec_finite(b.up)
            && vec_finite(b.forward)
            && len_sq(b.right) > 1e-6
            && len_sq(b.up) > 1e-6
            && len_sq(b.forward) > 1e-6
            && self.near.is_finite()
            && self.far.is_finite()
            && self.fov_y.is_finite()
            && self.aspect.is_finite()
            && self.near > 0.0
            && self.far > self.near
            && self.fov_y > 0.05
            && self.fov_y < 3.0
            && self.aspect >= 0.1
    }

    /// Row-major left-handed world-to-view matrix matching `view_to_clip()` (`[p, 1] * V`).
    pub fn world_to_view(&self) -> [f32; 16] {
        let b = &self.basis;
        let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
        [
            b.right[0], b.up[0], b.forward[0], 0.0,
            b.right[1], b.up[1], b.forward[1], 0.0,
            b.right[2], b.up[2], b.forward[2], 0.0,
            -dot(b.pos, b.right), -dot(b.pos, b.up), -dot(b.pos, b.forward), 1.0,
        ]
    }

    /// Row-major reversed-Z perspective projection matrix (`near -> 1, far -> 0`).
    pub fn view_to_clip(&self) -> [f32; 16] {
        let sy = 1.0 / (self.fov_y * 0.5).tan();
        let sx = sy / self.aspect.max(0.1);
        let d = (self.far - self.near).max(1e-3);
        let a = -self.near / d;
        let b = self.far * self.near / d;
        [
            sx, 0.0, 0.0, 0.0,
            0.0, sy, 0.0, 0.0,
            0.0, 0.0, a, 1.0,
            0.0, 0.0, b, 0.0,
        ]
    }
}

pub struct XeSrInputs {
    pub command_list: *mut c_void,
    pub color: *mut c_void,
    pub depth: *mut c_void,
    pub motion_vectors: *mut c_void,
    pub output: *mut c_void,
    pub render: (u32, u32),
    pub jitter: (f32, f32),
    pub reset: bool,
}

pub struct XeFgRenderInputs {
    pub command_list: *mut c_void,
    pub depth: *mut c_void,
    pub motion_vectors: *mut c_void,
    pub state: u32,
    pub render: (u32, u32),
    pub jitter: (f32, f32),
    pub interpolate: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct XeFgStats {
    pub shown: u32,
    pub status: i32,
    pub rate: Option<(f64, f64)>,
    pub generated_frames: u64,
}

// =============================================================================
// Global State (1 relaxed atomic fast-path when all XeSS features are OFF)
// =============================================================================

static GPU_VENDOR_ID: AtomicU32 = AtomicU32::new(0);
static GPU_IS_WARP: AtomicBool = AtomicBool::new(false);

static XELL_STANDALONE_REQ: AtomicBool = AtomicBool::new(false);
static XELL_ACTIVE: AtomicBool = AtomicBool::new(false);
static XELL_LIMITING_FPS: AtomicBool = AtomicBool::new(false);
static SIM_STARTED_ONCE: AtomicBool = AtomicBool::new(false);

static SR_UNAVAIL: AtomicU32 = AtomicU32::new(XeUnavail::None as u32);
static FG_UNAVAIL: AtomicU32 = AtomicU32::new(XeUnavail::None as u32);
static XELL_UNAVAIL: AtomicU32 = AtomicU32::new(XeUnavail::None as u32);

static SR_VRAM_BYTES: AtomicU64 = AtomicU64::new(0);
static XEFG_SWAPCHAIN_ACTIVE: AtomicBool = AtomicBool::new(false);
static XEFG_GENERATING: AtomicBool = AtomicBool::new(false);
static XEFG_MAX_INTERPOLATED: AtomicU32 = AtomicU32::new(1);
static XEFG_LAST_SHOWN: AtomicU32 = AtomicU32::new(1);
static XEFG_LAST_STATUS: AtomicU32 = AtomicU32::new(0);
static XEFG_GENERATED_TOTAL: AtomicU64 = AtomicU64::new(0);
static XEFG_UI_COMP_APPLIED: AtomicU32 = AtomicU32::new(u32::MAX);
static XEFG_ENABLED_APPLIED: AtomicU32 = AtomicU32::new(u32::MAX);
static XEFG_MULT_APPLIED: AtomicU32 = AtomicU32::new(0);

static STAT_SR_EXEC: AtomicU64 = AtomicU64::new(0);
static STAT_SR_ERR: AtomicU64 = AtomicU64::new(0);
static STAT_XELL_SLEEP: AtomicU64 = AtomicU64::new(0);
static STAT_XEFG_PRESENTS: AtomicU64 = AtomicU64::new(0);

static SR_VER_STR: OnceLock<String> = OnceLock::new();
static FG_VER_STR: OnceLock<String> = OnceLock::new();

// =============================================================================
// Loaded Official DLLs (Lazy, Intel Authenticode Verified)
// =============================================================================

struct SrApi {
    _h: HMODULE,
    get_version: FnXessGetVersion,
    create_context: FnXessD3d12CreateContext,
    destroy_context: FnXessDestroyContext,
    set_logging: FnXessSetLoggingCallback,
    force_legacy_scale: FnXessForceLegacyScaleFactors,
    init: FnXessD3d12Init,
    execute: FnXessD3d12Execute,
    get_properties: FnXessGetProperties,
}
unsafe impl Send for SrApi {}
unsafe impl Sync for SrApi {}

struct XellApi {
    _h: HMODULE,
    get_version: FnXellGetVersion,
    create_context: FnXellD3d12CreateContext,
    destroy_context: FnXellDestroyContext,
    set_logging: FnXellSetLoggingCallback,
    set_sleep_mode: FnXellSetSleepMode,
    sleep: FnXellSleep,
    add_marker: FnXellAddMarkerData,
}
unsafe impl Send for XellApi {}
unsafe impl Sync for XellApi {}

struct XefgApi {
    _h: HMODULE,
    get_version: FnXefgGetVersion,
    create_context: FnXefgD3d12CreateContext,
    destroy: FnXefgDestroy,
    set_logging: FnXefgSetLoggingCallback,
    set_latency_reduction: FnXefgSetLatencyReduction,
    get_properties: FnXefgGetProperties,
    init_from_desc: FnXefgD3d12InitFromDesc,
    get_swap_chain_ptr: FnXefgD3d12GetSwapChainPtr,
    set_enabled: FnXefgSetEnabled,
    set_num_interpolated: FnXefgSetNumInterpolatedFrames,
    set_ui_comp_state: FnXefgSetUiCompositionState,
    tag_constants: FnXefgTagFrameConstants,
    tag_resource: FnXefgD3d12TagFrameResource,
    set_present_id: FnXefgSetPresentId,
    get_last_present_status: FnXefgGetLastPresentStatus,
    get_init_params: FnXefgD3d12GetInitParams,
}
unsafe impl Send for XefgApi {}
unsafe impl Sync for XefgApi {}

static SR_API: OnceLock<Option<SrApi>> = OnceLock::new();
static XELL_API: OnceLock<Option<XellApi>> = OnceLock::new();
static XEFG_API: OnceLock<Option<XefgApi>> = OnceLock::new();

struct SrContextState {
    ctx: *mut c_void,
    output: (u32, u32),
    quality: i32,
    init_flags: u32,
}
unsafe impl Send for SrContextState {}

struct XellContextState {
    ctx: *mut c_void,
    last_params: Option<(bool, u32)>,
}
unsafe impl Send for XellContextState {}

struct XefgContextState {
    ctx: *mut c_void,
    initialized: bool,
    resizing: bool,
}
impl XefgContextState {
    #[inline]
    fn is_usable(&self) -> bool {
        self.initialized && !self.resizing
    }
}
unsafe impl Send for XefgContextState {}

static SR_STATE: Mutex<Option<SrContextState>> = Mutex::new(None);
static XELL_STATE: Mutex<Option<XellContextState>> = Mutex::new(None);
static XEFG_STATE: Mutex<Option<XefgContextState>> = Mutex::new(None);

#[derive(Clone, Copy)]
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

    fn record(&mut self, shown: u32) {
        let now = Instant::now();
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

static XEFG_RATE: Mutex<ShownRate> = Mutex::new(ShownRate::new());

// =============================================================================
// Frame Pairing (Simulation -> Render -> Present, unified frame_id for XeLL + XeFG)
// =============================================================================

/// `libxess_fg.dll` stores tagged per-frame inputs in a 4-slot ring indexed by `frame_id & 3`
/// without an internal mutex (`+0x21b998`). Clamping render lead to `MAX_LAG = 2` frames ahead
/// of `min(present_last, presenting_id)` guarantees the 4 slots `{pid-1, pid, pid+1, pid+2}` are
/// pairwise disjoint so Render Thread can never clear a slot currently read by `Present(pid)` or
/// its immediately-preceding history frame.
const MAX_LAG: u32 = 2;
const XELL_SLOT_COUNT: usize = 32;

const BIT_SIM_START: u8 = 1 << 0;
const BIT_SIM_END: u8 = 1 << 1;
const BIT_SUBMIT_START: u8 = 1 << 2;
const BIT_SUBMIT_END: u8 = 1 << 3;
const BIT_PRESENT_START: u8 = 1 << 4;
const BIT_PRESENT_END: u8 = 1 << 5;

#[derive(Debug, Clone, Copy, Default)]
struct XellSlot {
    id: u32,
    mask: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderedFrame {
    id: u32,
    fg_ready: bool,
    xell_valid: bool,
}

struct XeFramePairing {
    /// Strictly monotonic `+1` frame ID reserved by `sim_next()` for `xellSleep`.
    /// Invisible to Render / Submit / Present threads until `mark_sim_started(id)`
    /// publishes it to `sim_started_seq` (after `xellSleep` returns and `XELL_SIMULATION_START`
    /// is emitted), preventing workers from stealing a sleeping ID and dropping `PRESENT_START`.
    sim_alloc_seq: u32,
    /// Highest frame ID for which `XELL_SIMULATION_START` has already been submitted.
    sim_started_seq: u32,
    render_last: u32,
    present_last: u32,
    /// Frame ID currently owned by an in-flight `XePresentFrame` (`begin_present`..`mark_present_end`/`Drop`).
    presenting_id: Option<u32>,
    rendered: VecDeque<RenderedFrame>,
    xell_slots: [XellSlot; XELL_SLOT_COUNT],
}

impl XeFramePairing {
    const fn new() -> Self {
        Self {
            sim_alloc_seq: 0,
            sim_started_seq: 0,
            render_last: 0,
            present_last: 0,
            presenting_id: None,
            rendered: VecDeque::new(),
            xell_slots: [XellSlot { id: 0, mask: 0 }; XELL_SLOT_COUNT],
        }
    }

    fn reset(&mut self) {
        self.render_last = self.sim_started_seq;
        self.present_last = self.sim_started_seq;
        self.presenting_id = None;
        self.rendered.clear();
    }

    /// Reserves the next strictly consecutive `+1` simulation frame ID for `xellSleep`.
    /// Does NOT publish to `sim_started_seq` or set `BIT_SIM_START` yet — call
    /// `mark_sim_started(id)` right after `XELL_SIMULATION_START` is submitted so no
    /// worker thread can steal a sleeping ID or submit an earlier marker.
    fn sim_next(&mut self) -> u32 {
        self.sim_alloc_seq = self.sim_alloc_seq.wrapping_add(1).max(1);
        let idx = (self.sim_alloc_seq as usize) & (XELL_SLOT_COUNT - 1);
        self.xell_slots[idx] = XellSlot {
            id: self.sim_alloc_seq,
            mask: 0,
        };
        self.sim_alloc_seq
    }

    fn mark_sim_started(&mut self, id: u32) {
        let idx = (id as usize) & (XELL_SLOT_COUNT - 1);
        if self.xell_slots[idx].id == id {
            self.xell_slots[idx].mask |= BIT_SIM_START;
            if id > self.sim_started_seq || self.sim_started_seq == u32::MAX {
                self.sim_started_seq = id;
            }
        }
    }

    /// Returns true at most once per `(id, bit)`, and ONLY after `XELL_SIMULATION_START` ran for `id`.
    fn claim_marker(&mut self, id: u32, bit: u8) -> bool {
        if id == 0 {
            return false;
        }
        let idx = (id as usize) & (XELL_SLOT_COUNT - 1);
        let slot = &mut self.xell_slots[idx];
        if slot.id != id || (slot.mask & BIT_SIM_START) == 0 || (slot.mask & bit) != 0 {
            return false;
        }
        slot.mask |= bit;
        true
    }

    fn has_marker(&self, id: u32, bit: u8) -> bool {
        if id == 0 {
            return false;
        }
        let slot = &self.xell_slots[(id as usize) & (XELL_SLOT_COUNT - 1)];
        slot.id == id && (slot.mask & bit) != 0
    }

    fn render_begin(&mut self) -> Option<u32> {
        if self.sim_started_seq == 0 {
            return None;
        }
        let floor = self.sim_started_seq.saturating_sub(MAX_LAG).max(1);
        let next = self.render_last.max(self.present_last).saturating_add(1).max(floor);
        if next > self.sim_started_seq {
            // Render caught up to simulation: never steal an unstarted `sim_alloc_seq` sleeping in `xellSleep`.
            return None;
        }
        // Protect `libxess_fg.dll`'s 4-slot ring (`frame_id & 3`): never allow Render Thread to
        // wrap onto the live `presenting_id & 3` slot or its history `(presenting_id - 1) & 3`.
        let lead_anchor = self
            .presenting_id
            .map_or(self.present_last, |pid| pid.min(self.present_last));
        if next > lead_anchor.saturating_add(MAX_LAG) {
            return None;
        }
        self.render_last = next;
        Some(next)
    }

    fn render_done(&mut self, r: RenderedFrame) {
        self.rendered.push_back(r);
        while self.rendered.len() > MAX_LAG as usize {
            self.rendered.pop_front();
        }
    }

    /// Picks the in-flight sim-started frame ID ready for `SIMULATION_END` + `RENDERSUBMIT_START`.
    fn claim_submit_id(&mut self, active_render_id: Option<u32>) -> Option<u32> {
        if self.sim_started_seq == 0 {
            return None;
        }
        let cand = active_render_id
            .or_else(|| self.rendered.iter().find(|r| r.id > self.present_last).map(|r| r.id))
            .unwrap_or_else(|| {
                let floor = self.sim_started_seq.saturating_sub(MAX_LAG).max(1);
                self.render_last
                    .max(self.present_last)
                    .saturating_add(1)
                    .max(floor)
                    .min(self.sim_started_seq)
            });
        if cand <= self.present_last || cand > self.sim_started_seq {
            return None;
        }
        if self.claim_marker(cand, BIT_SIM_END | BIT_SUBMIT_START) {
            Some(cand)
        } else {
            None
        }
    }

    fn present_take(&mut self) -> RenderedFrame {
        while let Some(r) = self.rendered.pop_front() {
            if r.id > self.present_last {
                self.present_last = r.id;
                self.presenting_id = Some(r.id);
                return r;
            }
        }
        if self.sim_started_seq > self.present_last {
            let floor = self.sim_started_seq.saturating_sub(MAX_LAG).max(1);
            let id = self
                .present_last
                .saturating_add(1)
                .max(floor)
                .min(self.sim_started_seq);
            self.present_last = id;
            self.presenting_id = Some(id);
            let valid = self.has_marker(id, BIT_SIM_START);
            return RenderedFrame {
                id,
                fg_ready: false,
                xell_valid: valid,
            };
        }
        // Loading screen or extra present with no new started simulation frame: never fabricate or steal a XeLL frame ID.
        RenderedFrame {
            id: self.present_last,
            fg_ready: false,
            xell_valid: false,
        }
    }

    fn clear_presenting_id(&mut self, id: u32) {
        if self.presenting_id == Some(id) {
            self.presenting_id = None;
        }
    }
}

struct ActiveRenderFrame {
    id: u32,
    camera: XeCamera,
    reset: bool,
}

struct XeFrames {
    pairing: XeFramePairing,
    render: Option<ActiveRenderFrame>,
}

static FRAMES: Mutex<XeFrames> = Mutex::new(XeFrames {
    pairing: XeFramePairing::new(),
    render: None,
});

// =============================================================================
// Search Paths & Intel Authenticode Verification
// =============================================================================

fn xess_debug_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_XESS_DEBUG").is_ok_and(|v| v.trim() == "1"))
}

fn candidate_xess_dirs() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("GTA6_XESS_DLL_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            if matches!(
                t.to_ascii_lowercase().as_str(),
                "none" | "off" | "0" | "disabled"
            ) {
                return Vec::new();
            }
            return vec![PathBuf::from(t)];
        }
    }

    let mut dirs = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.iter().any(|e| e == &p) {
            dirs.push(p);
        }
    };

    let build_dir = safety::build_dir();
    push(build_dir.join("xess"));
    push(build_dir);

    let assets_dir = std::env::var("GTA6_ASSETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("assets"));
    push(assets_dir.join("xess"));
    push(assets_dir);

    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            push(parent.join("xess"));
            push(parent.to_path_buf());
        }
    }

    push(PathBuf::from(r"redist\xess"));
    push(PathBuf::from("."));
    dirs
}

fn find_dll(name: &str) -> Option<PathBuf> {
    candidate_xess_dirs()
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn wide_path(p: &Path) -> Vec<u16> {
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    s.strip_prefix(r"\\?\")
        .unwrap_or(&s)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// Verifies Authenticode trust chain and checks that the signer CN starts with "intel".
fn is_signed_by_intel(wide: &[u16]) -> bool {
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
        file.pcwszFilePath = wide.as_ptr();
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
        let mut intel = false;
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
                intel = String::from_utf16_lossy(&name[..len])
                    .to_ascii_lowercase()
                    .starts_with("intel");
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&raw mut data).cast(),
        );
        trusted && intel
    }
}

unsafe fn load_signed_intel_dll(name: &str) -> Option<HMODULE> {
    let path = find_dll(name)?;
    let w = wide_path(&path);
    if !is_signed_by_intel(&w) {
        safety::log_line(&format!(
            "[XeSS] refusing {}: no valid Intel Corporation Authenticode signature",
            path.display()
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
        safety::log_line(&format!("[XeSS] LoadLibraryExW failed for {}", path.display()));
        return None;
    }
    safety::log_line(&format!("[XeSS] loaded signed Intel binary: {}", path.display()));
    Some(h)
}

unsafe extern "C" fn xess_log_cb(msg: *const c_char, level: i32) {
    if msg.is_null() {
        return;
    }
    if level < XESS_LOG_WARNING && !xess_debug_enabled() {
        return;
    }
    let s = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    safety::log_line(&format!("[XeSS-SDK lvl={level}] {}", s.trim()));
}

unsafe extern "C" fn xefg_log_cb(msg: *const c_char, level: i32, _user: *mut c_void) {
    unsafe { xess_log_cb(msg, level) };
}

fn sr_api() -> Option<&'static SrApi> {
    SR_API
        .get_or_init(|| unsafe {
            let h = load_signed_intel_dll("libxess.dll")?;
            macro_rules! sym {
                ($n:literal) => {
                    match GetProcAddress(h, concat!($n, "\0").as_ptr()) {
                        Some(p) => std::mem::transmute(p),
                        None => {
                            safety::log_line(concat!("[XeSS] missing export ", $n));
                            return None;
                        }
                    }
                };
            }
            let api = SrApi {
                _h: h,
                get_version: sym!("xessGetVersion"),
                create_context: sym!("xessD3D12CreateContext"),
                destroy_context: sym!("xessDestroyContext"),
                set_logging: sym!("xessSetLoggingCallback"),
                force_legacy_scale: sym!("xessForceLegacyScaleFactors"),
                init: sym!("xessD3D12Init"),
                execute: sym!("xessD3D12Execute"),
                get_properties: sym!("xessGetProperties"),
            };
            let mut v = XessVersion::default();
            if (api.get_version)(&mut v) == XESS_RESULT_SUCCESS {
                let s = format!("{}.{}.{}", v.major, v.minor, v.patch);
                let _ = SR_VER_STR.set(s.clone());
                safety::log_line(&format!("[XeSS-SR] SDK runtime version {s}"));
            }
            Some(api)
        })
        .as_ref()
}

fn xell_api() -> Option<&'static XellApi> {
    XELL_API
        .get_or_init(|| unsafe {
            let h = load_signed_intel_dll("libxell.dll")?;
            macro_rules! sym {
                ($n:literal) => {
                    match GetProcAddress(h, concat!($n, "\0").as_ptr()) {
                        Some(p) => std::mem::transmute(p),
                        None => {
                            safety::log_line(concat!("[XeLL] missing export ", $n));
                            return None;
                        }
                    }
                };
            }
            let api = XellApi {
                _h: h,
                get_version: sym!("xellGetVersion"),
                create_context: sym!("xellD3D12CreateContext"),
                destroy_context: sym!("xellDestroyContext"),
                set_logging: sym!("xellSetLoggingCallback"),
                set_sleep_mode: sym!("xellSetSleepMode"),
                sleep: sym!("xellSleep"),
                add_marker: sym!("xellAddMarkerData"),
            };
            let mut v = XessVersion::default();
            if (api.get_version)(&mut v) == XELL_RESULT_SUCCESS {
                safety::log_line(&format!(
                    "[XeLL] SDK runtime version {}.{}.{}",
                    v.major, v.minor, v.patch
                ));
            }
            Some(api)
        })
        .as_ref()
}

fn xefg_api() -> Option<&'static XefgApi> {
    XEFG_API
        .get_or_init(|| unsafe {
            let h = load_signed_intel_dll("libxess_fg.dll")?;
            macro_rules! sym {
                ($n:literal) => {
                    match GetProcAddress(h, concat!($n, "\0").as_ptr()) {
                        Some(p) => std::mem::transmute(p),
                        None => {
                            safety::log_line(concat!("[XeFG] missing export ", $n));
                            return None;
                        }
                    }
                };
            }
            let api = XefgApi {
                _h: h,
                get_version: sym!("xefgSwapChainGetVersion"),
                create_context: sym!("xefgSwapChainD3D12CreateContext"),
                destroy: sym!("xefgSwapChainDestroy"),
                set_logging: sym!("xefgSwapChainSetLoggingCallback"),
                set_latency_reduction: sym!("xefgSwapChainSetLatencyReduction"),
                get_properties: sym!("xefgSwapChainGetProperties"),
                init_from_desc: sym!("xefgSwapChainD3D12InitFromSwapChainDesc"),
                get_swap_chain_ptr: sym!("xefgSwapChainD3D12GetSwapChainPtr"),
                set_enabled: sym!("xefgSwapChainSetEnabled"),
                set_num_interpolated: sym!("xefgSwapChainSetNumInterpolatedFrames"),
                set_ui_comp_state: sym!("xefgSwapChainSetUiCompositionState"),
                tag_constants: sym!("xefgSwapChainTagFrameConstants"),
                tag_resource: sym!("xefgSwapChainD3D12TagFrameResource"),
                set_present_id: sym!("xefgSwapChainSetPresentId"),
                get_last_present_status: sym!("xefgSwapChainGetLastPresentStatus"),
                get_init_params: sym!("xefgSwapChainD3D12GetInitializationParameters"),
            };
            let mut v = XessVersion::default();
            if (api.get_version)(&mut v) == XEFG_RESULT_SUCCESS {
                let s = format!("{}.{}.{}", v.major, v.minor, v.patch);
                let _ = FG_VER_STR.set(s.clone());
                safety::log_line(&format!("[XeFG] SDK runtime version {s}"));
            }
            Some(api)
        })
        .as_ref()
}

// =============================================================================
// Boot, Capability Queries & Availability (Zero DLL Load when OFF)
// =============================================================================

pub fn boot(device: &ID3D12Device, vendor_id: u32, is_warp: bool) {
    GPU_VENDOR_ID.store(vendor_id, Ordering::Release);
    GPU_IS_WARP.store(is_warp, Ordering::Release);
    XEFG_MAX_INTERPOLATED.store(if vendor_id == INTEL_VENDOR_ID { 3 } else { 1 }, Ordering::Release);

    if crate::blackbox::is_prewarm_mode() {
        return;
    }
    if is_warp {
        SR_UNAVAIL.store(XeUnavail::Warp as u32, Ordering::Release);
        FG_UNAVAIL.store(XeUnavail::Warp as u32, Ordering::Release);
        XELL_UNAVAIL.store(XeUnavail::Warp as u32, Ordering::Release);
        return;
    }

    // Check env / settings.json for standalone XeLL on Intel Arc at boot (0 DLL loads when OFF).
    let env_xell = std::env::var("GTA6_XELL")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
        || std::env::var("GTA6_LOW_LATENCY")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("xell"));
    let cfg_xell = crate::pc_settings::low_latency_mode_from_settings() == Some(4);
    if env_xell || cfg_xell {
        XELL_STANDALONE_REQ.store(true, Ordering::Release);
    }

    // Initialize standalone XeLL at boot only if explicitly requested on an Intel GPU.
    if XELL_STANDALONE_REQ.load(Ordering::Acquire) && vendor_id == INTEL_VENDOR_ID {
        let _ = ensure_xell_context(device);
        sync_xell_sleep_mode();
    }
}

#[inline]
pub fn is_intel_gpu() -> bool {
    GPU_VENDOR_ID.load(Ordering::Acquire) == INTEL_VENDOR_ID
}

pub fn sr_version_str() -> String {
    SR_VER_STR.get().cloned().unwrap_or_else(|| "2.0.2".to_string())
}

pub fn fg_version_str() -> String {
    FG_VER_STR.get().cloned().unwrap_or_else(|| "1.3.1".to_string())
}

pub fn set_live_xell_standalone(enabled: bool) {
    let prev = XELL_STANDALONE_REQ.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        safety::log_line(&format!(
            "[XeLL] standalone requested -> {}",
            if enabled { "ON" } else { "OFF" }
        ));
    }
    if enabled && is_intel_gpu() && !GPU_IS_WARP.load(Ordering::Acquire) {
        if let Some(g) = crate::device::try_gpu() {
            let _ = ensure_xell_context(&g.device);
        }
    }
    sync_xell_sleep_mode();
}

pub fn selectable_sr() -> (bool, XeUnavail) {
    if GPU_IS_WARP.load(Ordering::Acquire) || safety::adapter_is_warp() {
        return (false, XeUnavail::Warp);
    }
    let failed = SR_UNAVAIL.load(Ordering::Acquire);
    if failed != XeUnavail::None as u32 {
        return (false, unavail_from_u32(failed));
    }
    if find_dll("libxess.dll").is_none() {
        return (false, XeUnavail::MissingDll);
    }
    (true, XeUnavail::None)
}

pub fn selectable_fg() -> (bool, XeUnavail) {
    if GPU_IS_WARP.load(Ordering::Acquire) || safety::adapter_is_warp() {
        return (false, XeUnavail::Warp);
    }
    let failed = FG_UNAVAIL.load(Ordering::Acquire);
    if failed != XeUnavail::None as u32 {
        return (false, unavail_from_u32(failed));
    }
    if find_dll("libxess_fg.dll").is_none() || find_dll("libxell.dll").is_none() {
        return (false, XeUnavail::MissingDll);
    }
    (true, XeUnavail::None)
}

pub fn selectable_xell_standalone() -> (bool, XeUnavail) {
    if GPU_IS_WARP.load(Ordering::Acquire) || safety::adapter_is_warp() {
        return (false, XeUnavail::Warp);
    }
    if !is_intel_gpu() {
        return (false, XeUnavail::NotIntelForStandaloneXell);
    }
    let failed = XELL_UNAVAIL.load(Ordering::Acquire);
    if failed != XeUnavail::None as u32 {
        return (false, unavail_from_u32(failed));
    }
    if find_dll("libxell.dll").is_none() {
        return (false, XeUnavail::MissingDll);
    }
    (true, XeUnavail::None)
}

fn unavail_from_u32(v: u32) -> XeUnavail {
    match v {
        1 => XeUnavail::MissingDll,
        2 => XeUnavail::Warp,
        3 => XeUnavail::UnsupportedDevice,
        4 => XeUnavail::UnsupportedDriver,
        5 => XeUnavail::InitFailed,
        6 => XeUnavail::NotIntelForStandaloneXell,
        _ => XeUnavail::None,
    }
}

#[inline]
pub fn sr_ready() -> bool {
    selectable_sr().0
}

#[inline]
pub fn xefg_max_interpolated() -> u32 {
    XEFG_MAX_INTERPOLATED.load(Ordering::Acquire).clamp(1, 3)
}

#[inline]
pub fn xefg_swapchain_active() -> bool {
    XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire)
}

#[inline]
pub fn xefg_live() -> (bool, u32) {
    let on = XEFG_GENERATING.load(Ordering::Acquire);
    let shown = if on {
        XEFG_LAST_SHOWN.load(Ordering::Acquire).max(1)
    } else {
        1
    };
    (on, shown)
}

#[inline]
pub fn xell_active() -> bool {
    XELL_ACTIVE.load(Ordering::Acquire)
}

#[inline]
pub fn xell_limits_fps() -> bool {
    XELL_LIMITING_FPS.load(Ordering::Acquire)
}

#[inline]
pub fn render_tracking_needed() -> bool {
    XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire) || xell_should_run()
}

pub fn sr_vram_bytes() -> u64 {
    SR_VRAM_BYTES.load(Ordering::Relaxed)
}

pub fn xefg_stats() -> Option<XeFgStats> {
    if !XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    Some(XeFgStats {
        shown: XEFG_LAST_SHOWN.load(Ordering::Acquire),
        status: XEFG_LAST_STATUS.load(Ordering::Acquire) as i32,
        rate: XEFG_RATE.lock().last,
        generated_frames: XEFG_GENERATED_TOTAL.load(Ordering::Relaxed),
    })
}

// =============================================================================
// XeSS Super Resolution (XeSS-SR)
// =============================================================================

/// Maps Snap render-to-output ratio to XeSS legacy quality setting (1.0/1.3/1.5/1.7/2.0).
pub fn xess_quality_for(render: (u32, u32), output: (u32, u32)) -> i32 {
    if render == output {
        return XESS_QUALITY_AA;
    }
    let scale = render.0 as f32 / output.0.max(1) as f32;
    if scale >= 0.71 {
        XESS_QUALITY_ULTRA_QUALITY
    } else if scale >= 0.625 {
        XESS_QUALITY_QUALITY
    } else if scale >= 0.54 {
        XESS_QUALITY_BALANCED
    } else {
        XESS_QUALITY_PERFORMANCE
    }
}

/// Creates or re-initializes the XeSS-SR D3D12 context inside RAGE's GPU-drained `FSR::Create`.
pub fn create_sr_context(
    render: (u32, u32),
    output: (u32, u32),
    hdr: bool,
) -> bool {
    if !selectable_sr().0 {
        return false;
    }
    let Some(g) = crate::device::try_gpu() else {
        return false;
    };
    let Some(api) = sr_api() else {
        SR_UNAVAIL.store(XeUnavail::MissingDll as u32, Ordering::Release);
        return false;
    };

    let quality = xess_quality_for(render, output);
    let mut init_flags = XESS_INIT_FLAG_INVERTED_DEPTH;
    if hdr {
        init_flags |= XESS_INIT_FLAG_ENABLE_AUTOEXPOSURE;
    } else {
        init_flags |= XESS_INIT_FLAG_LDR_INPUT_COLOR;
    }

    // Protect first-time XeSS compute kernel compilation from 3s stall watchdog.
    let _wd_guard = safety::CpuDecompGuard::enter();
    let mut guard = SR_STATE.lock();

    if let Some(st) = guard.as_ref() {
        if st.output == output && st.quality == quality && st.init_flags == init_flags {
            return true;
        }
    }

    let ctx = if let Some(st) = guard.as_ref() {
        st.ctx
    } else {
        let mut h = std::ptr::null_mut();
        let r = unsafe { (api.create_context)(g.device.as_raw(), &mut h) };
        if r != XESS_RESULT_SUCCESS || h.is_null() {
            let reason = match r {
                XESS_RESULT_ERROR_UNSUPPORTED_DEVICE => XeUnavail::UnsupportedDevice,
                XESS_RESULT_ERROR_UNSUPPORTED_DRIVER => XeUnavail::UnsupportedDriver,
                _ => XeUnavail::InitFailed,
            };
            SR_UNAVAIL.store(reason as u32, Ordering::Release);
            safety::log_line(&format!(
                "[XeSS-SR] xessD3D12CreateContext failed (res={r}, reason={reason:?}); falling back to TAA2"
            ));
            return false;
        }
        let log_lvl = if xess_debug_enabled() {
            XESS_LOG_DEBUG
        } else {
            XESS_LOG_WARNING
        };
        unsafe {
            let _ = (api.set_logging)(h, log_lvl, xess_log_cb);
            let _ = (api.force_legacy_scale)(h, true);
        }
        h
    };

    let params = XessD3d12InitParams {
        output_resolution: Xess2d {
            x: output.0,
            y: output.1,
        },
        quality_setting: quality,
        init_flags,
        creation_node_mask: 0,
        visible_node_mask: 0,
        temp_buffer_heap: std::ptr::null_mut(),
        buffer_heap_offset: 0,
        temp_texture_heap: std::ptr::null_mut(),
        texture_heap_offset: 0,
        pipeline_library: std::ptr::null_mut(),
    };
    let r = unsafe { (api.init)(ctx, &params) };
    if r != XESS_RESULT_SUCCESS {
        safety::log_line(&format!(
            "[XeSS-SR] xessD3D12Init({}x{}, quality={quality}, flags={init_flags:#x}) failed (res={r})",
            output.0, output.1
        ));
        if guard.is_none() {
            unsafe {
                let _ = (api.destroy_context)(ctx);
            }
        }
        SR_UNAVAIL.store(XeUnavail::InitFailed as u32, Ordering::Release);
        return false;
    }

    let mut props = XessProperties::default();
    let out2d = Xess2d {
        x: output.0,
        y: output.1,
    };
    if unsafe { (api.get_properties)(ctx, &out2d, &mut props) } == XESS_RESULT_SUCCESS {
        SR_VRAM_BYTES.store(
            props
                .temp_buffer_heap_size
                .saturating_add(props.temp_texture_heap_size),
            Ordering::Relaxed,
        );
    }

    *guard = Some(SrContextState {
        ctx,
        output,
        quality,
        init_flags,
    });
    safety::log_line(&format!(
        "[XeSS-SR] initialized OK: render={}x{} output={}x{} quality={quality} hdr={hdr} flags={init_flags:#x} vram={:.1}MiB",
        render.0,
        render.1,
        output.0,
        output.1,
        SR_VRAM_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0)
    ));
    true
}

/// Destroys the XeSS-SR context during RAGE's GPU-drained `FSR::Destroy` to reclaim VRAM.
pub fn destroy_sr_context() {
    let mut guard = SR_STATE.lock();
    if let Some(st) = guard.take() {
        if let Some(api) = sr_api() {
            let r = unsafe { (api.destroy_context)(st.ctx) };
            safety::log_line(&format!("[XeSS-SR] context destroyed (res={r})"));
        }
        SR_VRAM_BYTES.store(0, Ordering::Relaxed);
    }
}

pub fn evaluate_sr(inputs: &XeSrInputs) -> bool {
    if inputs.command_list.is_null()
        || inputs.color.is_null()
        || inputs.depth.is_null()
        || inputs.motion_vectors.is_null()
        || inputs.output.is_null()
        || inputs.render.0 == 0
        || inputs.render.1 == 0
    {
        return false;
    }
    let Some(api) = sr_api() else {
        return false;
    };
    let guard = SR_STATE.lock();
    let Some(st) = guard.as_ref() else {
        return false;
    };
    let params = XessD3d12ExecuteParams {
        color_texture: inputs.color,
        velocity_texture: inputs.motion_vectors,
        depth_texture: inputs.depth,
        exposure_scale_texture: std::ptr::null_mut(),
        responsive_pixel_mask_texture: std::ptr::null_mut(),
        output_texture: inputs.output,
        jitter_offset_x: inputs.jitter.0,
        jitter_offset_y: inputs.jitter.1,
        exposure_scale: 1.0,
        reset_history: u32::from(inputs.reset),
        input_width: inputs.render.0,
        input_height: inputs.render.1,
        input_color_base: Xess2d::default(),
        input_motion_vector_base: Xess2d::default(),
        input_depth_base: Xess2d::default(),
        input_responsive_mask_base: Xess2d::default(),
        reserved0: Xess2d::default(),
        output_color_base: Xess2d::default(),
        descriptor_heap: std::ptr::null_mut(),
        descriptor_heap_offset: 0,
    };
    let r = unsafe { (api.execute)(st.ctx, inputs.command_list, &params) };
    if r == XESS_RESULT_SUCCESS {
        STAT_SR_EXEC.fetch_add(1, Ordering::Relaxed);
        true
    } else {
        let errs = STAT_SR_ERR.fetch_add(1, Ordering::Relaxed);
        if errs < 5 {
            safety::log_line(&format!(
                "[XeSS-SR] xessD3D12Execute failed (res={r}, render={}x{})",
                inputs.render.0, inputs.render.1
            ));
        }
        false
    }
}

// =============================================================================
// Intel Xe Low Latency (XeLL)
// =============================================================================

#[inline]
fn xell_should_run() -> bool {
    if GPU_IS_WARP.load(Ordering::Acquire) {
        return false;
    }
    if XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire)
        || crate::framegen::requested_mode().is_xefg()
    {
        return true;
    }
    XELL_STANDALONE_REQ.load(Ordering::Acquire) && is_intel_gpu()
}

fn ensure_xell_context(device: &ID3D12Device) -> Option<*mut c_void> {
    if GPU_IS_WARP.load(Ordering::Acquire) {
        return None;
    }
    let mut guard = XELL_STATE.lock();
    if let Some(st) = guard.as_ref() {
        return Some(st.ctx);
    }
    let Some(api) = xell_api() else {
        XELL_UNAVAIL.store(XeUnavail::MissingDll as u32, Ordering::Release);
        return None;
    };
    let mut ctx = std::ptr::null_mut();
    let r = unsafe { (api.create_context)(device.as_raw(), &mut ctx) };
    if r != XELL_RESULT_SUCCESS || ctx.is_null() {
        let reason = match r {
            XESS_RESULT_ERROR_UNSUPPORTED_DEVICE => XeUnavail::UnsupportedDevice,
            XESS_RESULT_ERROR_UNSUPPORTED_DRIVER => XeUnavail::UnsupportedDriver,
            _ => XeUnavail::InitFailed,
        };
        XELL_UNAVAIL.store(reason as u32, Ordering::Release);
        safety::log_line(&format!(
            "[XeLL] xellD3D12CreateContext failed (res={r}, reason={reason:?})"
        ));
        return None;
    }
    let log_lvl = if xess_debug_enabled() {
        XESS_LOG_DEBUG
    } else {
        XESS_LOG_WARNING
    };
    unsafe {
        let _ = (api.set_logging)(ctx, log_lvl, xess_log_cb);
    }
    *guard = Some(XellContextState {
        ctx,
        last_params: None,
    });
    safety::log_line("[XeLL] context created OK");
    Some(ctx)
}

fn destroy_xell_context_if_unused() {
    if xell_should_run() || XEFG_STATE.lock().is_some() {
        return;
    }
    let mut guard = XELL_STATE.lock();
    if let Some(st) = guard.take() {
        if let Some(api) = xell_api() {
            let r = unsafe { (api.destroy_context)(st.ctx) };
            safety::log_line(&format!("[XeLL] context destroyed (res={r})"));
        }
    }
    XELL_ACTIVE.store(false, Ordering::Release);
    XELL_LIMITING_FPS.store(false, Ordering::Release);
}

fn fps_cap_to_us(cap: Option<f64>) -> u32 {
    match cap {
        Some(c) if c >= 1.0 => (1_000_000.0 / c).round() as u32,
        _ => 0,
    }
}

pub fn sync_xell_sleep_mode() {
    // Keep XeLL quiescent during early boot/loading screens before `on_simulation_start()` has
    // fired at least once, preventing out-of-order marker warnings from pre-sim presents.
    let want = xell_should_run() && SIM_STARTED_ONCE.load(Ordering::Acquire);
    let Some(api) = XELL_API.get().and_then(|o| o.as_ref()) else {
        XELL_ACTIVE.store(false, Ordering::Release);
        XELL_LIMITING_FPS.store(false, Ordering::Release);
        return;
    };
    let mut guard = XELL_STATE.lock();
    let Some(st) = guard.as_mut() else {
        XELL_ACTIVE.store(false, Ordering::Release);
        XELL_LIMITING_FPS.store(false, Ordering::Release);
        return;
    };
    let cap_us = if want {
        fps_cap_to_us(crate::present::active_fps_cap())
    } else {
        0
    };
    if st.last_params == Some((want, cap_us)) {
        return;
    }
    let params = XellSleepParams {
        minimum_interval_us: cap_us,
        flags: u32::from(want),
    };
    let r = unsafe { (api.set_sleep_mode)(st.ctx, &params) };
    if r == XELL_RESULT_SUCCESS {
        st.last_params = Some((want, cap_us));
        XELL_ACTIVE.store(want, Ordering::Release);
        XELL_LIMITING_FPS.store(want && cap_us > 0, Ordering::Release);
    } else {
        safety::log_line(&format!(
            "[XeLL] xellSetSleepMode(on={want}, min_us={cap_us}) failed (res={r})"
        ));
    }
}

fn xell_marker(frame_id: u32, marker: i32) {
    let Some(api) = XELL_API.get().and_then(|o| o.as_ref()) else {
        return;
    };
    let ctx = XELL_STATE.lock().as_ref().map(|s| s.ctx);
    if let Some(c) = ctx {
        unsafe {
            let _ = (api.add_marker)(c, frame_id, marker);
        }
    }
}

/// Main-thread simulation start hook (`gta6_native_diag_main_sync`): `xellSleep` + `SIMULATION_START`.
/// Fast-returns on relaxed atomics when XeLL and XeFG are inactive.
pub fn on_simulation_start() {
    if !XELL_ACTIVE.load(Ordering::Acquire) && !xell_should_run() {
        return;
    }
    SIM_STARTED_ONCE.store(true, Ordering::Release);
    sync_xell_sleep_mode();
    let Some(api) = XELL_API.get().and_then(|o| o.as_ref()) else {
        return;
    };
    let ctx = XELL_STATE.lock().as_ref().map(|s| s.ctx);
    let Some(ctx) = ctx else { return };

    let id = FRAMES.lock().pairing.sim_next();
    // `xellSleep` may sleep for most of a frame: never hold any lock across it.
    if unsafe { (api.sleep)(ctx, id) } == XELL_RESULT_SUCCESS {
        STAT_XELL_SLEEP.fetch_add(1, Ordering::Relaxed);
    }
    unsafe {
        let _ = (api.add_marker)(ctx, id, XELL_SIMULATION_START);
    }
    FRAMES.lock().pairing.mark_sim_started(id);
}

/// First Direct-queue submission for the current sim-started frame: `SIMULATION_END` + `RENDERSUBMIT_START`.
#[inline]
pub fn note_render_submit(queue_kind: u32) {
    if queue_kind != 0 || !XELL_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let id = {
        let mut f = FRAMES.lock();
        let active_id = f.render.as_ref().map(|r| r.id);
        f.pairing.claim_submit_id(active_id)
    };
    if let Some(id) = id {
        xell_marker(id, XELL_SIMULATION_END);
        xell_marker(id, XELL_RENDERSUBMIT_START);
    }
}

// =============================================================================
// Intel XeSS Frame Generation (XeSS-FG Proxy SwapChain)
// =============================================================================

/// True when `present.rs` must tear down & recreate the swapchain to enter or leave XeSS-FG.
#[inline]
pub fn swapchain_transition_pending() -> bool {
    let want = crate::framegen::requested_mode().is_xefg() && selectable_fg().0;
    let active = XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire);
    want != active
}

fn reset_xefg_cached_state(enabled_val: u32) {
    XEFG_GENERATING.store(false, Ordering::Release);
    XEFG_LAST_SHOWN.store(1, Ordering::Release);
    XEFG_ENABLED_APPLIED.store(enabled_val, Ordering::Release);
    XEFG_UI_COMP_APPLIED.store(u32::MAX, Ordering::Release);
    XEFG_MULT_APPLIED.store(0, Ordering::Release);
}

/// Called by `present.rs::switch_streamline_swap_chain` BEFORE `drain_swap_chain`:
/// atomically prevents Render Thread from tagging any further `RV_ONLY_NOW` copies onto the
/// outgoing XeFG context while the GPU drains prior to proxy swapchain release & destroy.
pub fn begin_swapchain_teardown() {
    XEFG_SWAPCHAIN_ACTIVE.store(false, Ordering::Release);
    reset_xefg_cached_state(0);
    {
        let mut guard = XEFG_STATE.lock();
        if let Some(st) = guard.as_mut() {
            if st.initialized {
                if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                    unsafe {
                        let _ = (api.set_enabled)(st.ctx, 0);
                    }
                }
            }
            st.initialized = false;
            st.resizing = false;
        }
    }
    let mut f = FRAMES.lock();
    f.render = None;
    f.pairing.reset();
}

/// Called by `present.rs::resize_swap_chain_buffers` BEFORE `drain_swap_chain` and `ResizeBuffers`:
/// fences Render Thread out of `xefgSwapChain*` APIs, disables interpolation, and clears stale
/// frame pairing while backbuffers are resized. Pair with `on_resize_end()`.
pub fn on_resize_begin() {
    reset_xefg_cached_state(0);
    {
        let mut guard = XEFG_STATE.lock();
        if let Some(st) = guard.as_mut() {
            st.resizing = true;
            if st.initialized {
                if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                    unsafe {
                        let _ = (api.set_enabled)(st.ctx, 0);
                    }
                }
            }
        }
    }
    let mut f = FRAMES.lock();
    f.render = None;
    f.pairing.reset();
}

/// Called by `present.rs::resize_swap_chain_buffers` AFTER `ResizeBuffers` completes.
pub fn on_resize_end() {
    let mut guard = XEFG_STATE.lock();
    if let Some(st) = guard.as_mut() {
        st.resizing = false;
    }
}

/// Called by `present.rs` AFTER the GPU is idle AND all references to the previous swapchain &
/// backbuffers have been dropped (COM refcount == 0).
pub fn apply_swapchain_transition_after_release(device: &ID3D12Device) {
    let want = crate::framegen::requested_mode().is_xefg() && selectable_fg().0;
    let destroyed = {
        let mut fg_guard = XEFG_STATE.lock();
        // Always destroy any existing XeFG context while swapchain is torn down.
        if let Some(st) = fg_guard.take() {
            if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                let r = unsafe { (api.destroy)(st.ctx) };
                safety::log_line(&format!("[XeFG] xefgSwapChainDestroy(res={r})"));
            }
            XEFG_SWAPCHAIN_ACTIVE.store(false, Ordering::Release);
            reset_xefg_cached_state(u32::MAX);
            true
        } else {
            false
        }
    };
    if destroyed {
        *XEFG_RATE.lock() = ShownRate::new();
        let mut f = FRAMES.lock();
        f.render = None;
        f.pairing.reset();
    }

    if !want {
        destroy_xell_context_if_unused();
        sync_xell_sleep_mode();
        return;
    }

    // Prepare fresh XeLL + XeFG contexts ready for `create_swap_chain`.
    let _wd_guard = safety::CpuDecompGuard::enter();
    let Some(xell_ctx) = ensure_xell_context(device) else {
        FG_UNAVAIL.store(XeUnavail::InitFailed as u32, Ordering::Release);
        safety::log_line("[XeFG] unavailable because required XeLL context failed to initialize");
        return;
    };
    let Some(api) = xefg_api() else {
        FG_UNAVAIL.store(XeUnavail::MissingDll as u32, Ordering::Release);
        return;
    };
    let mut fg_ctx = std::ptr::null_mut();
    let r = unsafe { (api.create_context)(device.as_raw(), &mut fg_ctx) };
    if r != XEFG_RESULT_SUCCESS || fg_ctx.is_null() {
        let reason = match r {
            XEFG_RESULT_ERROR_UNSUPPORTED_DEVICE => XeUnavail::UnsupportedDevice,
            XEFG_RESULT_ERROR_UNSUPPORTED_DRIVER => XeUnavail::UnsupportedDriver,
            _ => XeUnavail::InitFailed,
        };
        FG_UNAVAIL.store(reason as u32, Ordering::Release);
        safety::log_line(&format!(
            "[XeFG] xefgSwapChainD3D12CreateContext failed (res={r}, reason={reason:?})"
        ));
        destroy_xell_context_if_unused();
        return;
    }

    let log_lvl = if xess_debug_enabled() {
        XESS_LOG_DEBUG
    } else {
        XESS_LOG_WARNING
    };
    unsafe {
        let _ = (api.set_logging)(fg_ctx, log_lvl, xefg_log_cb, std::ptr::null_mut());
    }
    let rl = unsafe { (api.set_latency_reduction)(fg_ctx, xell_ctx) };
    if rl < 0 {
        safety::log_line(&format!(
            "[XeFG] xefgSwapChainSetLatencyReduction failed (res={rl})"
        ));
        unsafe {
            let _ = (api.destroy)(fg_ctx);
        }
        FG_UNAVAIL.store(XeUnavail::InitFailed as u32, Ordering::Release);
        destroy_xell_context_if_unused();
        return;
    }

    let mut props = XefgProperties::default();
    if unsafe { (api.get_properties)(fg_ctx, &mut props) } >= 0 && props.max_supported_interpolations >= 1 {
        let max_i = props.max_supported_interpolations.clamp(1, 3);
        XEFG_MAX_INTERPOLATED.store(max_i, Ordering::Release);
        safety::log_line(&format!(
            "[XeFG] context created & linked to XeLL (maxSupportedInterpolations={max_i} -> up to {}x)",
            max_i + 1
        ));
    }

    *XEFG_STATE.lock() = Some(XefgContextState {
        ctx: fg_ctx,
        initialized: false,
        resizing: false,
    });
}

/// Initializes the XeFG proxy swapchain inside `present.rs::ensure_swap_chain`.
/// Returns `None` when XeFG is not requested or fails (caller falls back to pure native DXGI).
pub fn create_swap_chain(
    factory: &IDXGIFactory4,
    queue: &ID3D12CommandQueue,
    hwnd: HWND,
    desc: &DXGI_SWAP_CHAIN_DESC1,
) -> Option<IDXGISwapChain1> {
    if !crate::framegen::requested_mode().is_xefg() || !selectable_fg().0 {
        return None;
    }
    // Ensure contexts exist on cold boot (when XeFG was requested via settings/env at launch).
    if XEFG_STATE.lock().is_none() {
        let g = crate::device::try_gpu()?;
        apply_swapchain_transition_after_release(&g.device);
    }
    let api = xefg_api()?;
    let _wd_guard = safety::CpuDecompGuard::enter();

    let mut fg_guard = XEFG_STATE.lock();
    let st = fg_guard.as_mut()?;
    let init_params = XefgD3d12InitParams {
        application_swap_chain: std::ptr::null_mut(),
        init_flags: XEFG_INIT_FLAG_INVERTED_DEPTH,
        max_interpolated_frames: XEFG_USE_MAX_SUPPORTED_INTERPOLATED_FRAMES,
        creation_node_mask: 0,
        visible_node_mask: 0,
        temp_buffer_heap: std::ptr::null_mut(),
        buffer_heap_offset: 0,
        temp_texture_heap: std::ptr::null_mut(),
        texture_heap_offset: 0,
        pipeline_library: std::ptr::null_mut(),
        ui_mode: XEFG_UI_MODE_BACKBUFFER_HUDLESS_UITEXTURE,
    };

    let r = unsafe {
        (api.init_from_desc)(
            st.ctx,
            hwnd.0,
            desc,
            std::ptr::null(),
            queue.as_raw(),
            factory.as_raw(),
            &init_params,
        )
    };
    if r < 0 {
        safety::log_line(&format!(
            "[XeFG] xefgSwapChainD3D12InitFromSwapChainDesc({}x{}) failed (res={r}); falling back to native DXGI swapchain",
            desc.Width, desc.Height
        ));
        let dead = fg_guard.take();
        drop(fg_guard);
        if let Some(d) = dead {
            unsafe {
                let _ = (api.destroy)(d.ctx);
            }
        }
        FG_UNAVAIL.store(XeUnavail::InitFailed as u32, Ordering::Release);
        XEFG_SWAPCHAIN_ACTIVE.store(false, Ordering::Release);
        destroy_xell_context_if_unused();
        return None;
    }

    let mut applied_params: XefgD3d12InitParams = unsafe { std::mem::zeroed() };
    if unsafe { (api.get_init_params)(st.ctx, &mut applied_params) } >= 0
        && applied_params.max_interpolated_frames >= 1
    {
        let max_i = applied_params.max_interpolated_frames.clamp(1, 3);
        XEFG_MAX_INTERPOLATED.store(max_i, Ordering::Release);
    }

    let mut raw_sc: *mut c_void = std::ptr::null_mut();
    let rg = unsafe { (api.get_swap_chain_ptr)(st.ctx, &IDXGISwapChain1::IID, &mut raw_sc) };
    if rg < 0 || raw_sc.is_null() {
        safety::log_line(&format!(
            "[XeFG] xefgSwapChainD3D12GetSwapChainPtr failed (res={rg})"
        ));
        let dead = fg_guard.take();
        drop(fg_guard);
        if let Some(d) = dead {
            unsafe {
                let _ = (api.destroy)(d.ctx);
            }
        }
        FG_UNAVAIL.store(XeUnavail::InitFailed as u32, Ordering::Release);
        XEFG_SWAPCHAIN_ACTIVE.store(false, Ordering::Release);
        destroy_xell_context_if_unused();
        return None;
    }

    st.initialized = true;
    st.resizing = false;
    XEFG_SWAPCHAIN_ACTIVE.store(true, Ordering::Release);
    reset_xefg_cached_state(0);
    drop(fg_guard);

    sync_xell_sleep_mode();
    safety::log_line(&format!(
        "[XeFG] proxy swapchain created OK ({}x{}, max_interp={} -> {}x, uiMode=BACKBUFFER_HUDLESS_UITEXTURE)",
        desc.Width,
        desc.Height,
        xefg_max_interpolated(),
        xefg_max_interpolated() + 1
    ));
    Some(unsafe { IDXGISwapChain1::from_raw(raw_sc) })
}

// =============================================================================
// Render Thread Hooks (Depth, Motion Vectors, Frame Constants)
// =============================================================================

pub fn begin_render_frame(camera: XeCamera, reset: bool) {
    let mut f = FRAMES.lock();
    let Some(id) = f.pairing.render_begin() else {
        f.render = None;
        return;
    };
    f.render = Some(ActiveRenderFrame { id, camera, reset });
}

/// Fast check used by `framegen.rs::xe_after_upscaler` before queueing RAGE barriers or opening a
/// command list, avoiding wasted GPU work when Render Thread was throttled by the 4-slot guard.
#[inline]
pub fn has_active_render_frame() -> bool {
    FRAMES.lock().render.is_some()
}

pub fn end_render_frame(inputs: Option<XeFgRenderInputs>) {
    let rf = FRAMES.lock().render.take();
    let Some(rf) = rf else { return };

    let mut fg_ready = false;
    if let Some(inp) = inputs {
        if inp.interpolate && rf.camera.is_valid() && XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire) {
            let view_matrix = rf.camera.world_to_view();
            let projection_matrix = rf.camera.view_to_clip();
            let mats_finite = view_matrix.iter().all(|v| v.is_finite())
                && projection_matrix.iter().all(|v| v.is_finite());
            if mats_finite {
                if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                    // Hold `XEFG_STATE` across all non-blocking `xefgSwapChain*` calls so Render
                    // Thread and Present Thread never race on `libxess_fg.dll`'s unlocked ring/pool.
                    let guard = XEFG_STATE.lock();
                    if let Some(st) = guard.as_ref().filter(|s| s.is_usable()) {
                        let ctx = st.ctx;
                        let jx = if inp.jitter.0.is_finite() { inp.jitter.0 } else { 0.0 };
                        let jy = if inp.jitter.1.is_finite() { inp.jitter.1 } else { 0.0 };
                        let constants = XefgFrameConstants {
                            view_matrix,
                            projection_matrix,
                            jitter_offset_x: jx,
                            jitter_offset_y: jy,
                            motion_vector_scale_x: 1.0,
                            motion_vector_scale_y: 1.0,
                            reset_history: u32::from(rf.reset),
                            frame_render_time: 0.0,
                        };
                        let rc = unsafe { (api.tag_constants)(ctx, rf.id, &constants) };
                        let depth_desc = XefgD3d12ResourceData {
                            res_type: XEFG_RES_DEPTH,
                            validity: XEFG_RV_ONLY_NOW,
                            resource_base: Xess2d::default(),
                            resource_size: Xess2d {
                                x: inp.render.0,
                                y: inp.render.1,
                            },
                            resource: inp.depth,
                            incoming_state: inp.state,
                        };
                        let mv_desc = XefgD3d12ResourceData {
                            res_type: XEFG_RES_MOTION_VECTOR,
                            validity: XEFG_RV_ONLY_NOW,
                            resource_base: Xess2d::default(),
                            resource_size: Xess2d {
                                x: inp.render.0,
                                y: inp.render.1,
                            },
                            resource: inp.motion_vectors,
                            incoming_state: inp.state,
                        };
                        let rd = unsafe {
                            (api.tag_resource)(ctx, inp.command_list, rf.id, &depth_desc)
                        };
                        let rm = unsafe {
                            (api.tag_resource)(ctx, inp.command_list, rf.id, &mv_desc)
                        };
                        fg_ready = rc >= 0 && rd >= 0 && rm >= 0;
                        if !fg_ready {
                            static ERR_LOG: AtomicU32 = AtomicU32::new(0);
                            if ERR_LOG.fetch_add(1, Ordering::Relaxed) < 5 {
                                safety::log_line(&format!(
                                    "[XeFG] render-thread tag error (id={}, const={rc}, depth={rd}, mv={rm})",
                                    rf.id
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    let mut f = FRAMES.lock();
    let xell_valid = f.pairing.has_marker(rf.id, BIT_SIM_START);
    f.pairing.render_done(RenderedFrame {
        id: rf.id,
        fg_ready,
        xell_valid,
    });
}

// =============================================================================
// Present Thread Hooks (HUDless + UI Tagging, XeLL Present Markers, Present Status)
// =============================================================================

pub struct XePresentFrame {
    pub id: u32,
    pub fg_ready: bool,
    pub xell_valid: bool,
    pub xefg_active: bool,
}

impl Drop for XePresentFrame {
    fn drop(&mut self) {
        if self.id > 0 {
            FRAMES.lock().pairing.clear_presenting_id(self.id);
        }
    }
}

impl XePresentFrame {
    pub fn wants_generation(&self, eligible: bool) -> bool {
        self.xefg_active
            && self.fg_ready
            && eligible
            && crate::framegen::requested_mode().is_xefg()
    }

    /// Copies `HUDLESS_COLOR` into XeFG's internal ring buffer directly on `present_list` while
    /// `hudless` is ALREADY in `D3D12_RESOURCE_STATE_COPY_SOURCE (0x800)`.
    /// Per `libxess_fg.dll+0x218d56`, `incoming_state == COPY_SOURCE` makes XeFG emit ZERO Legacy
    /// `ResourceBarrier` calls on our Enhanced-Barrier-managed RAGE resource, and `RV_ONLY_NOW`
    /// prevents XeFG's high-priority async presentation queue from ever reading `src_res` post-Present.
    pub fn tag_hudless_on_cl(
        &self,
        plist: &ID3D12GraphicsCommandList,
        hudless: &ID3D12Resource,
        dims: (u32, u32),
    ) -> bool {
        self.tag_copy_source_on_cl(XEFG_RES_HUDLESS_COLOR, plist, hudless, dims)
    }

    /// Copies `UI` color+alpha into XeFG's internal ring buffer directly on `present_list` while
    /// `ui` is in `D3D12_RESOURCE_STATE_COPY_SOURCE (0x800)` (zero Legacy barrier on `sc.dlssg_ui[idx]`,
    /// zero post-Present cross-queue read race).
    pub fn tag_ui_on_cl(
        &self,
        plist: &ID3D12GraphicsCommandList,
        ui: &ID3D12Resource,
        dims: (u32, u32),
    ) -> bool {
        self.tag_copy_source_on_cl(XEFG_RES_UI, plist, ui, dims)
    }

    fn tag_copy_source_on_cl(
        &self,
        res_type: i32,
        plist: &ID3D12GraphicsCommandList,
        res: &ID3D12Resource,
        dims: (u32, u32),
    ) -> bool {
        if !self.xefg_active || self.id == 0 || dims.0 == 0 || dims.1 == 0 {
            return false;
        }
        let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) else {
            return false;
        };
        let guard = XEFG_STATE.lock();
        let Some(st) = guard.as_ref().filter(|s| s.is_usable()) else {
            return false;
        };
        let d = XefgD3d12ResourceData {
            res_type,
            validity: XEFG_RV_ONLY_NOW,
            resource_base: Xess2d::default(),
            resource_size: Xess2d { x: dims.0, y: dims.1 },
            resource: res.as_raw(),
            incoming_state: D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32,
        };
        let r = unsafe { (api.tag_resource)(st.ctx, plist.as_raw(), self.id, &d) };
        if r < 0 {
            static TAG_ERR_LOG: AtomicU32 = AtomicU32::new(0);
            if TAG_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 5 {
                safety::log_line(&format!(
                    "[XeFG] present-thread RV_ONLY_NOW tag error (id={}, type={res_type}, rc={r})",
                    self.id
                ));
            }
            false
        } else {
            true
        }
    }

    /// Configures XeFG multiplier, UI composition mode, and enabled state after `present_list`
    /// has recorded all `RV_ONLY_NOW` resource copies.
    pub fn configure_generation(&self, generate: bool, ui_tagged: bool) {
        if !self.xefg_active {
            return;
        }
        let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) else {
            return;
        };
        let guard = XEFG_STATE.lock();
        let Some(st) = guard.as_ref().filter(|s| s.is_usable()) else {
            return;
        };
        let ctx = st.ctx;

        let want_num = crate::framegen::requested_mode()
            .xefg_interpolated_frames()
            .clamp(1, xefg_max_interpolated());
        if generate && XEFG_MULT_APPLIED.load(Ordering::Acquire) != want_num {
            let r = unsafe { (api.set_num_interpolated)(ctx, want_num) };
            if r >= 0 {
                XEFG_MULT_APPLIED.store(want_num, Ordering::Release);
            } else {
                safety::log_line(&format!(
                    "[XeFG] xefgSwapChainSetNumInterpolatedFrames({want_num}) failed (res={r})"
                ));
            }
        }

        if generate {
            let want_ui_comp = if ui_tagged {
                XEFG_UI_COMP_ENABLED
            } else {
                XEFG_UI_COMP_DISABLED
            };
            if XEFG_UI_COMP_APPLIED.load(Ordering::Acquire) != want_ui_comp as u32 {
                if unsafe { (api.set_ui_comp_state)(ctx, want_ui_comp) } >= 0 {
                    XEFG_UI_COMP_APPLIED.store(want_ui_comp as u32, Ordering::Release);
                }
            }
        }

        let want_en = u32::from(generate);
        if XEFG_ENABLED_APPLIED.load(Ordering::Acquire) != want_en {
            let r = unsafe { (api.set_enabled)(ctx, want_en) };
            if r >= 0 {
                XEFG_ENABLED_APPLIED.store(want_en, Ordering::Release);
                safety::log_line(&format!(
                    "[XeFG] interpolation -> {} (mult={}x)",
                    if generate { "ON" } else { "PAUSED" },
                    want_num + 1
                ));
            } else {
                safety::log_line(&format!(
                    "[XeFG] xefgSwapChainSetEnabled({want_en}) failed (res={r})"
                ));
            }
        }
        XEFG_GENERATING.store(generate, Ordering::Release);
    }

    pub fn mark_present_start(&self) {
        if self.xell_valid && XELL_ACTIVE.load(Ordering::Acquire) {
            let (emit_submit_end, emit_pres_start) = {
                let mut f = FRAMES.lock();
                let had_submit = f.pairing.has_marker(self.id, BIT_SUBMIT_START);
                let sub_end = had_submit && f.pairing.claim_marker(self.id, BIT_SUBMIT_END);
                let pres_start = f.pairing.claim_marker(self.id, BIT_PRESENT_START);
                (sub_end, pres_start)
            };
            if emit_submit_end {
                xell_marker(self.id, XELL_RENDERSUBMIT_END);
            }
            if emit_pres_start {
                xell_marker(self.id, XELL_PRESENT_START);
            }
        }
        if self.xefg_active && self.id > 0 {
            if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                let guard = XEFG_STATE.lock();
                if let Some(st) = guard.as_ref().filter(|s| s.is_usable()) {
                    unsafe {
                        let _ = (api.set_present_id)(st.ctx, self.id);
                    }
                }
            }
        }
    }

    pub fn mark_present_end(&self) {
        if self.xell_valid && XELL_ACTIVE.load(Ordering::Acquire) {
            let emit_pres_end = FRAMES
                .lock()
                .pairing
                .claim_marker(self.id, BIT_PRESENT_END);
            if emit_pres_end {
                xell_marker(self.id, XELL_PRESENT_END);
            }
        }
        if self.xefg_active {
            STAT_XEFG_PRESENTS.fetch_add(1, Ordering::Relaxed);
            let mut status_out: Option<(i32, XefgPresentStatus)> = None;
            if let Some(api) = XEFG_API.get().and_then(|o| o.as_ref()) {
                let guard = XEFG_STATE.lock();
                if let Some(st) = guard.as_ref().filter(|s| s.is_usable()) {
                    let mut ps = XefgPresentStatus::default();
                    let r = unsafe { (api.get_last_present_status)(st.ctx, &mut ps) };
                    status_out = Some((r, ps));
                }
            }
            if let Some((r, st)) = status_out {
                static LAST_LOGGED: AtomicU64 = AtomicU64::new(u64::MAX);
                static LOG_COUNT: AtomicU32 = AtomicU32::new(0);
                if r >= 0 {
                    let sig = ((r as u32 as u64) << 48)
                        | ((st.frames_presented as u64) << 32)
                        | ((st.is_frame_gen_enabled as u64) << 16)
                        | ((st.frame_gen_result as u32 as u64) & 0xffff);
                    if (xess_debug_enabled() || st.is_frame_gen_enabled != 0)
                        && LAST_LOGGED.swap(sig, Ordering::AcqRel) != sig
                        && LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 12
                    {
                        safety::log_line(&format!(
                            "[XeFG] lastPresentStatus(id={}): api_rc={r} framesPresented={} frameGenResult={} isFrameGenEnabled={}",
                            self.id, st.frames_presented, st.frame_gen_result, st.is_frame_gen_enabled
                        ));
                    }
                    let shown = st.frames_presented.max(1);
                    XEFG_LAST_SHOWN.store(shown, Ordering::Release);
                    XEFG_LAST_STATUS.store(st.frame_gen_result as u32, Ordering::Release);
                    let gen_now = st.is_frame_gen_enabled != 0 && shown > 1;
                    XEFG_GENERATING.store(gen_now, Ordering::Release);
                    if shown > 1 {
                        XEFG_GENERATED_TOTAL.fetch_add(u64::from(shown - 1), Ordering::Relaxed);
                    }
                    XEFG_RATE.lock().record(shown);
                } else if LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 12 {
                    safety::log_line(&format!(
                        "[XeFG] xefgSwapChainGetLastPresentStatus(id={}) failed (rc={r})",
                        self.id
                    ));
                }
            }
        }
        if self.id > 0 {
            FRAMES.lock().pairing.clear_presenting_id(self.id);
        }
    }
}

pub fn begin_present() -> Option<XePresentFrame> {
    let xefg_active = XEFG_SWAPCHAIN_ACTIVE.load(Ordering::Acquire);
    let xell_on = XELL_ACTIVE.load(Ordering::Acquire);
    if !xefg_active && !xell_on {
        return None;
    }
    sync_xell_sleep_mode();
    let r = FRAMES.lock().pairing.present_take();
    Some(XePresentFrame {
        id: r.id,
        fg_ready: r.fg_ready,
        xell_valid: r.xell_valid,
        xefg_active,
    })
}

pub fn log_summary() {
    let sr = STAT_SR_EXEC.load(Ordering::Relaxed);
    let sr_err = STAT_SR_ERR.load(Ordering::Relaxed);
    let xell = STAT_XELL_SLEEP.load(Ordering::Relaxed);
    let fg_p = STAT_XEFG_PRESENTS.load(Ordering::Relaxed);
    let fg_gen = XEFG_GENERATED_TOTAL.load(Ordering::Relaxed);
    if sr == 0 && sr_err == 0 && xell == 0 && fg_p == 0 && fg_gen == 0 {
        return;
    }
    safety::log_line(&format!(
        "[XeSS] summary: sr_exec={sr} sr_err={sr_err} xell_sleep={xell} xefg_presents={fg_p} xefg_generated={fg_gen} max_interp={}",
        xefg_max_interpolated()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn abi_layout_matches_xess_302_headers() {
        assert_eq!(size_of::<XessVersion>(), 8);
        assert_eq!(size_of::<Xess2d>(), 8);
        assert_eq!(size_of::<XessProperties>(), 24);
        assert_eq!(offset_of!(XessProperties, temp_buffer_heap_size), 8);
        assert_eq!(offset_of!(XessProperties, temp_texture_heap_size), 16);

        assert_eq!(size_of::<XessD3d12InitParams>(), 64);
        assert_eq!(offset_of!(XessD3d12InitParams, quality_setting), 8);
        assert_eq!(offset_of!(XessD3d12InitParams, init_flags), 12);
        assert_eq!(offset_of!(XessD3d12InitParams, temp_buffer_heap), 24);
        assert_eq!(offset_of!(XessD3d12InitParams, pipeline_library), 56);

        assert_eq!(size_of::<XessD3d12ExecuteParams>(), 136);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, output_texture), 40);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, jitter_offset_x), 48);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, reset_history), 60);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, input_width), 64);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, descriptor_heap), 120);
        assert_eq!(offset_of!(XessD3d12ExecuteParams, descriptor_heap_offset), 128);

        assert_eq!(size_of::<XellSleepParams>(), 8);
        assert_eq!(offset_of!(XellSleepParams, flags), 4);

        assert_eq!(size_of::<XefgFrameConstants>(), 152);
        assert_eq!(offset_of!(XefgFrameConstants, projection_matrix), 64);
        assert_eq!(offset_of!(XefgFrameConstants, jitter_offset_x), 128);
        assert_eq!(offset_of!(XefgFrameConstants, motion_vector_scale_x), 136);
        assert_eq!(offset_of!(XefgFrameConstants, reset_history), 144);
        assert_eq!(offset_of!(XefgFrameConstants, frame_render_time), 148);

        assert_eq!(size_of::<XefgProperties>(), 40);
        assert_eq!(offset_of!(XefgProperties, temp_buffer_heap_size), 8);
        assert_eq!(offset_of!(XefgProperties, max_supported_interpolations), 32);

        assert_eq!(size_of::<XefgPresentStatus>(), 12);
        assert_eq!(offset_of!(XefgPresentStatus, frame_gen_result), 4);
        assert_eq!(offset_of!(XefgPresentStatus, is_frame_gen_enabled), 8);

        assert_eq!(size_of::<XefgD3d12InitParams>(), 72);
        assert_eq!(offset_of!(XefgD3d12InitParams, init_flags), 8);
        assert_eq!(offset_of!(XefgD3d12InitParams, max_interpolated_frames), 12);
        assert_eq!(offset_of!(XefgD3d12InitParams, pipeline_library), 56);
        assert_eq!(offset_of!(XefgD3d12InitParams, ui_mode), 64);

        assert_eq!(size_of::<XefgD3d12ResourceData>(), 40);
        assert_eq!(offset_of!(XefgD3d12ResourceData, resource_base), 8);
        assert_eq!(offset_of!(XefgD3d12ResourceData, resource_size), 16);
        assert_eq!(offset_of!(XefgD3d12ResourceData, resource), 24);
        assert_eq!(offset_of!(XefgD3d12ResourceData, incoming_state), 32);
    }

    #[test]
    fn quality_mapping_and_camera_matrices_are_exact() {
        assert_eq!(xess_quality_for((2560, 1440), (2560, 1440)), XESS_QUALITY_AA);
        assert_eq!(xess_quality_for((1920, 1080), (2560, 1440)), XESS_QUALITY_ULTRA_QUALITY);
        assert_eq!(xess_quality_for((1706, 960), (2560, 1440)), XESS_QUALITY_QUALITY);
        assert_eq!(xess_quality_for((1504, 846), (2560, 1440)), XESS_QUALITY_BALANCED);
        assert_eq!(xess_quality_for((1280, 720), (2560, 1440)), XESS_QUALITY_PERFORMANCE);

        let cam = XeCamera {
            basis: CameraBasis {
                pos: [10.0, 20.0, 30.0],
                right: [1.0, 0.0, 0.0],
                up: [0.0, 1.0, 0.0],
                forward: [0.0, 0.0, 1.0],
            },
            near: 0.25,
            far: 1000.0,
            fov_y: std::f32::consts::FRAC_PI_2,
            aspect: 16.0 / 9.0,
        };
        let v = cam.world_to_view();
        // Transform camera position -> origin
        let tx = cam.basis.pos[0] * v[0] + cam.basis.pos[1] * v[4] + cam.basis.pos[2] * v[8] + v[12];
        let ty = cam.basis.pos[0] * v[1] + cam.basis.pos[1] * v[5] + cam.basis.pos[2] * v[9] + v[13];
        let tz = cam.basis.pos[0] * v[2] + cam.basis.pos[1] * v[6] + cam.basis.pos[2] * v[10] + v[14];
        assert!(tx.abs() < 1e-5 && ty.abs() < 1e-5 && tz.abs() < 1e-5);

        // Reversed-Z projection: z=near -> ndc.z=1, z=far -> ndc.z=0
        let p = cam.view_to_clip();
        let z_near_ndc = (cam.near * p[10] + p[14]) / (cam.near * p[11]);
        let z_far_ndc = (cam.far * p[10] + p[14]) / (cam.far * p[11]);
        assert!((z_near_ndc - 1.0).abs() < 1e-4);
        assert!(z_far_ndc.abs() < 1e-4);
    }

    #[test]
    fn frame_pairing_xell_markers_strictly_monotonic_and_deduped() {
        let mut p = XeFramePairing::new();
        // Pre-simulation loading screen presents produce no XeLL markers and never bump sim_seq.
        let pre = p.present_take();
        assert_eq!(pre.id, 0);
        assert!(!pre.xell_valid);
        assert!(!p.claim_marker(0, BIT_PRESENT_START));
        assert_eq!(p.render_begin(), None);

        // Normal simulation -> render -> submit -> present lockstep.
        let id1 = p.sim_next();
        assert_eq!(id1, 1);
        // Before mark_sim_started, no worker can emit a marker for id1.
        assert!(!p.claim_marker(id1, BIT_SIM_END));
        p.mark_sim_started(id1);
        assert_eq!(p.render_begin(), Some(1));
        assert_eq!(p.claim_submit_id(Some(1)), Some(1));
        // Second submit on same frame must be suppressed.
        assert_eq!(p.claim_submit_id(Some(1)), None);
        p.render_done(RenderedFrame {
            id: 1,
            fg_ready: true,
            xell_valid: true,
        });
        let f1 = p.present_take();
        assert_eq!(f1.id, 1);
        assert!(f1.fg_ready && f1.xell_valid);
        assert!(p.claim_marker(1, BIT_PRESENT_START));
        assert!(!p.claim_marker(1, BIT_PRESENT_START));
        assert!(p.claim_marker(1, BIT_PRESENT_END));
        assert!(!p.claim_marker(1, BIT_PRESENT_END));

        // Extra loading/menu presents without a new sim tick never skip sim_seq!
        let extra = p.present_take();
        assert!(!extra.xell_valid && !extra.fg_ready);
        let id2 = p.sim_next();
        assert_eq!(id2, 2);
    }

    #[test]
    fn frame_pairing_never_steals_sleeping_sim_id_or_reorders_submits() {
        let mut p = XeFramePairing::new();

        // Frame 1 reserves id=1 and enters xellSleep(1) before mark_sim_started(1).
        assert_eq!(p.sim_next(), 1);
        assert_eq!(p.render_begin(), None, "Render must not steal sleeping id=1");
        assert_eq!(p.claim_submit_id(None), None, "Submit must not steal sleeping id=1");
        let early_pres = p.present_take();
        assert_eq!(early_pres.id, 0);
        assert!(!early_pres.xell_valid, "Present must not steal sleeping id=1");

        // Main thread wakes from xellSleep(1), emits XELL_SIMULATION_START(1).
        p.mark_sim_started(1);
        assert_eq!(p.render_begin(), Some(1));
        assert_eq!(p.claim_submit_id(Some(1)), Some(1));
        p.render_done(RenderedFrame { id: 1, fg_ready: true, xell_valid: true });

        // Main thread loops immediately and sleeps inside xellSleep(2) while Render/Present finish id=1.
        assert_eq!(p.sim_next(), 2);
        // Present takes id=1 cleanly.
        let f1 = p.present_take();
        assert_eq!(f1.id, 1);
        assert!(f1.fg_ready && f1.xell_valid);
        assert!(p.claim_marker(1, BIT_PRESENT_START));
        assert!(p.claim_marker(1, BIT_PRESENT_END));
        p.clear_presenting_id(1);

        // While Main thread is STILL sleeping inside xellSleep(2), no worker may steal id=2!
        assert_eq!(p.render_begin(), None, "Render must not steal sleeping id=2");
        assert_eq!(p.claim_submit_id(None), None, "Submit must not steal sleeping id=2");
        let dup_pres = p.present_take();
        assert_eq!(dup_pres.id, 1);
        assert!(!dup_pres.xell_valid, "Present must not steal sleeping id=2");

        // Swapchain reset during xellSleep(2) must anchor to sim_started_seq (1), not sim_alloc_seq (2).
        p.reset();
        assert_eq!(p.render_begin(), None);

        // Main thread wakes from xellSleep(2) -> id=2 becomes immediately available and 100% valid.
        p.mark_sim_started(2);
        // Also simulate Main 1 frame ahead (id=3 started) before Render begins id=2:
        // early Direct-queue submit MUST claim id=2 (matching render_begin), never skip ahead to 3!
        assert_eq!(p.sim_next(), 3);
        p.mark_sim_started(3);
        assert_eq!(p.claim_submit_id(None), Some(2));
        assert_eq!(p.render_begin(), Some(2));
        assert_eq!(p.claim_submit_id(Some(2)), None); // already claimed cleanly
        p.render_done(RenderedFrame { id: 2, fg_ready: true, xell_valid: true });
        let f2 = p.present_take();
        assert_eq!(f2.id, 2);
        assert!(f2.fg_ready && f2.xell_valid);
        assert!(p.claim_marker(2, BIT_PRESENT_START));
        assert!(p.claim_marker(2, BIT_PRESENT_END));
        p.clear_presenting_id(2);

        // Now id=3 claims & renders strictly in order.
        assert_eq!(p.claim_submit_id(None), Some(3));
        assert_eq!(p.render_begin(), Some(3));
        p.render_done(RenderedFrame { id: 3, fg_ready: true, xell_valid: true });
        let f3 = p.present_take();
        assert_eq!(f3.id, 3);
        assert!(f3.fg_ready && f3.xell_valid);
        assert!(p.claim_marker(3, BIT_PRESENT_START));
        assert!(p.claim_marker(3, BIT_PRESENT_END));
    }

    #[test]
    fn frame_pairing_4slot_ring_collision_is_impossible() {
        let mut p = XeFramePairing::new();
        // Advance simulation ahead of present by 6 frames and verify Render Thread can NEVER
        // issue a frame ID colliding with live `presenting_id & 3` or `(presenting_id - 1) & 3`.
        for _ in 0..6 {
            let id = p.sim_next();
            p.mark_sim_started(id);
        }
        // Before any present (`present_last=0`), floor = 6 - 2 = 4 > 0 + 2 -> blocked until present catches up!
        assert_eq!(p.render_begin(), None);
        // Reset cleanly and test lockstep -> stall -> resume.
        let mut p = XeFramePairing::new();
        for i in 1..=3 {
            let id = p.sim_next();
            assert_eq!(id, i);
            p.mark_sim_started(id);
        }
        // `present_last = 0`: floor = 3 - 2 = 1 -> ids 1 and 2 allowed; id 3 blocked (> 0 + 2).
        assert_eq!(p.render_begin(), Some(1));
        p.render_done(RenderedFrame { id: 1, fg_ready: true, xell_valid: true });
        assert_eq!(p.render_begin(), Some(2));
        p.render_done(RenderedFrame { id: 2, fg_ready: true, xell_valid: true });
        assert_eq!(p.render_begin(), None);

        // Present takes id=1 -> presenting_id=Some(1), live slot=1, history slot=0.
        let f1 = p.present_take();
        assert_eq!(f1.id, 1);
        assert_eq!(p.presenting_id, Some(1));

        // Simulation runs ahead to id=5 while Present(1) is still in flight.
        for i in 4..=5 {
            let id = p.sim_next();
            assert_eq!(id, i);
            p.mark_sim_started(id);
        }
        // id=3 (slot 3) is allowed (`3 <= 1 + 2`), but id=4 (slot 0 == history!) and id=5 (slot 1 == live!) MUST be blocked!
        assert_eq!(p.render_begin(), Some(3));
        p.render_done(RenderedFrame { id: 3, fg_ready: true, xell_valid: true });
        assert_eq!(p.render_begin(), None);

        // Finish Present(1) and present id=2 -> now id=4 (slot 0) becomes safe (history is 1, live is 2).
        p.clear_presenting_id(1);
        assert_eq!(p.presenting_id, None);
        let f2 = p.present_take();
        assert_eq!(f2.id, 2);
        assert_eq!(p.render_begin(), Some(4));
        assert_eq!(p.render_begin(), None); // id=5 still blocked while presenting_id=2 (slot 1 == history!)
    }

    #[test]
    fn xe_camera_rejects_nan_and_degenerate_inputs() {
        let good = XeCamera {
            basis: CameraBasis {
                pos: [1.0, 2.0, 3.0],
                right: [1.0, 0.0, 0.0],
                up: [0.0, 1.0, 0.0],
                forward: [0.0, 0.0, 1.0],
            },
            near: 0.15,
            far: 5000.0,
            fov_y: 1.0,
            aspect: 16.0 / 9.0,
        };
        assert!(good.is_valid());

        let mut bad_nan = good;
        bad_nan.basis.pos[0] = f32::NAN;
        assert!(!bad_nan.is_valid());

        let mut bad_zero_axis = good;
        bad_zero_axis.basis.forward = [0.0, 0.0, 0.0];
        assert!(!bad_zero_axis.is_valid());

        let mut bad_clip = good;
        bad_clip.far = bad_clip.near;
        assert!(!bad_clip.is_valid());

        let mut bad_fov = good;
        bad_fov.fov_y = f32::INFINITY;
        assert!(!bad_fov.is_valid());
    }

    #[test]
    fn stop_and_resize_reset_cached_xefg_toggles() {
        XEFG_GENERATING.store(true, Ordering::Release);
        XEFG_LAST_SHOWN.store(2, Ordering::Release);
        XEFG_ENABLED_APPLIED.store(1, Ordering::Release);
        XEFG_UI_COMP_APPLIED.store(1, Ordering::Release);
        XEFG_MULT_APPLIED.store(1, Ordering::Release);

        reset_xefg_cached_state(0);
        assert!(!XEFG_GENERATING.load(Ordering::Acquire));
        assert_eq!(XEFG_LAST_SHOWN.load(Ordering::Acquire), 1);
        assert_eq!(XEFG_ENABLED_APPLIED.load(Ordering::Acquire), 0);
        assert_eq!(XEFG_UI_COMP_APPLIED.load(Ordering::Acquire), u32::MAX);
        assert_eq!(XEFG_MULT_APPLIED.load(Ordering::Acquire), 0);
    }
}
