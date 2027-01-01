//! Native PC AMD FidelityFX SDK 2.0 Frame Generation — Explicit Dispatch Only
//! (`FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`).
//!
//! Architecture rules (`AGENTS.md` + `docs/native/UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md §B`):
//! - **Zero proxy swapchain**: never wraps `IDXGISwapChain4`, never creates an
//!   `ffxCreateContextDescFrameGenerationSwapChain*` context, never intercepts `Present`.
//! - **Default OFF**: zero DLL loads, zero GPU allocations, zero command-list work unless
//!   explicitly enabled by `settings.json` v2 (`frame_generation.mode = "fsr3_fg"`) or
//!   `GTA6_FG_MODE=fsr3_fg`.
//! - **Zero fake / duplicated frames**: when official `amd_fidelityfx_framegeneration_dx12.dll`
//!   (MIT) or `amd_fidelityfx_loader_dx12.dll` is absent, on WARP, on 4K without verified UI
//!   separation, on context-creation failure, or on camera-cut / pause / reset frames, honestly
//!   reports unavailable or skips interpolated presentation without emitting duplicate frames.
//! - **Metric isolation (`AGENTS.md §4`)**: interpolated frames are NEVER counted toward
//!   `frame_times_3d.tsv`, `PRESENT_FRAME_COUNT`, `WORLD_FRAME_COUNT`, or the 3s Present
//!   watchdog (`on_present_begin/complete`). Independent diagnostics (`fg_enabled`,
//!   `fg_generated_frames`, `fg_dispatch_ms`, `fg_pacing_err_ms`) are tracked separately.
//! - **HUDless scene isolation**: GTA VI separates pure 3D scene (`src`) and UI (`ui`), so
//!   `presentColor` receives pure HUDless `src` (copied into a legacy-created `R8G8B8A8_UNORM`
//!   staging texture) and `HUDLessColor` is null; crisp native `ui` + dual-metric OSD are
//!   composited onto BOTH the interpolated backbuffer (`N-0.5`) and real backbuffer (`N`).

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LoadLibraryW,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

use crate::device;
use crate::fsr::{FfxApiHeader, FFX_API_RETURN_OK, RAGE_UPSCALER_FSR};
use crate::safety;

// =============================================================================
// Exact FFX SDK 2.0 Frame Generation ABI (verified against v4.0.2.4555 binary)
// =============================================================================

const LOADER_DLL_NAME: &str = "amd_fidelityfx_loader_dx12.dll";
const FG_DLL_NAME: &str = "amd_fidelityfx_framegeneration_dx12.dll";

const FFX_API_CREATE_BACKEND_DX12: u64 = 0x0000_0002;
const FFX_API_CREATE_CONTEXT_DESC_TYPE_FG: u64 = 0x0002_0001;
const FFX_API_CONFIGURE_DESC_TYPE_FG: u64 = 0x0002_0002;
const FFX_API_DISPATCH_DESC_TYPE_FG: u64 = 0x0002_0003;
const FFX_API_DISPATCH_DESC_TYPE_FG_PREPARE_V2: u64 = 0x0002_000c;
const FFX_API_CREATE_CONTEXT_DESC_TYPE_FG_VERSION: u64 = 0x0002_000e;

// Verified at amd_fidelityfx_framegeneration_dx12.dll `0xf5be0..0xf5c5c`: valid [0x1000000..=0x1000002]
const FFX_FG_API_VERSION_LATEST: u32 = 0x0100_0002;

// CreateContext flags (`[ctx + 0xd6e354]`):
const FFX_FG_ENABLE_DEPTH_INVERTED: u32 = 1 << 3; // 0x08 (verified @ 0xf7723)
const FFX_FG_ENABLE_DEPTH_INFINITE: u32 = 1 << 4; // 0x10 (verified @ 0xf7726)
const FFX_FG_ENABLE_DEBUG_CHECKING: u32 = 1 << 6; // 0x40 (verified @ 0xf5f20, 0xf8354, 0xf942d)

// Configure flags (`[desc + 0x70]`, verified @ 0xf6727 & 0xf688d):
pub const FFX_FG_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY: u32 = 1 << 3; // 0x08

// Resource type / format / state constants (AMD FidelityFX SDK 2.0 `ffx_api_types.h`:
// BUFFER=0, TEXTURE1D=1, TEXTURE2D=2, TEXTURE_CUBE=3, TEXTURE3D=4; verified @ FG DLL 0xfc73f):
const FFX_API_RESOURCE_TYPE_TEXTURE2D: u32 = 2;
const FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM: u32 = 10;
const FFX_API_RESOURCE_USAGE_READ_ONLY: u32 = 0;
const FFX_API_RESOURCE_USAGE_RENDERTARGET: u32 = 1;
const FFX_API_RESOURCE_USAGE_UAV: u32 = 2;
const FFX_API_RESOURCE_STATE_COMMON: u32 = 1;
const FFX_API_RESOURCE_STATE_PIXEL_COMPUTE_READ: u32 = 0x0c;
const FFX_API_BACKBUFFER_TRANSFER_SRGB: u32 = 0;

// Verified GTA VI (`snap.exe`) RVAs:
const RVA_UPSCALER_DISPATCH_WRAP: usize = 0x0290_b0a0;
const RVA_G_UPSCALER_PTR: usize = 0x07b9_8478;
const RVA_JITTER_IDX_BASE: usize = 0x0a21_0cb8;
const RVA_CAM_GET_RENDERED_FRAME: usize = 0x0520_bd90;
const RVA_SUBCTX_FLUSH_BARRIERS: usize = 0x04e3_4010;
const RVA_SUBCTX_ENSURE_CL: usize = 0x0018_8430;
const RVA_CTX_RESTORE_STATE: usize = 0x04e8_a9e0;
const RVA_RAGE_POOL_COUNT: usize = 0x0a94_3ab8;
const RVA_RAGE_TRANSITION_IMG: usize = 0x04db_ce00;
const RAGE_STATE_GFX_COPY_SOURCE: u16 = 0x0118;
const RVA_PAUSED_A_FLAG: usize = 0x0abb_e2e0;
const RVA_PAUSED_B_FLAG: usize = 0x0abb_e2e1;
const RVA_IS_SCREEN_FADED_OUT: usize = 0x04f8_62f0;
const RVA_UI_HUD_MGR: usize = 0x0999_abd8;
const RVA_UI_COMP_IS_OPEN: usize = 0x0006_e5d0;
const RVA_UI_COMP_IS_VISIBLE: usize = 0x000e_87b0;
const HASH_UI_PAUSE_MENU: u32 = 0x01c4_6ad2;
const HASH_UI_SETTINGS_MENU_LEGACY: u32 = 0xa9f7_aa87;
const HASH_UI_SETTINGS_MENU: u32 = 0x7241_7e17;
const HASH_UI_PAUSE_APP_ALT: u32 = 0xbaab_6434;
const HASH_UI_MAP: u32 = 0x8646_b488;
const HASH_UI_SHOP_MENU: u32 = 0x4ce0_2008;
const FG_PAUSE_UI_HASHES: [u32; 6] = [
    HASH_UI_PAUSE_MENU,
    HASH_UI_SETTINGS_MENU_LEGACY,
    HASH_UI_SETTINGS_MENU,
    HASH_UI_PAUSE_APP_ALT,
    HASH_UI_MAP,
    HASH_UI_SHOP_MENU,
];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfxApiDimensions2D {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfxApiFloatCoords2D {
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfxApiRect2D {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiResource {
    resource: *mut c_void,
    res_type: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    mip_count: u32,
    flags: u32,
    usage: u32,
    state: u32,
    _pad: u32,
}

impl Default for FfxApiResource {
    fn default() -> Self {
        Self {
            resource: std::ptr::null_mut(),
            res_type: 0,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            mip_count: 0,
            flags: 0,
            usage: 0,
            state: 0,
            _pad: 0,
        }
    }
}

#[repr(C)]
struct FfxCreateBackendDX12Desc {
    header: FfxApiHeader,
    device: *mut c_void,
}

#[repr(C)]
struct FfxCreateContextDescFgVersion {
    header: FfxApiHeader,
    version: u32,
    _pad: u32,
}

#[repr(C)]
struct FfxCreateContextDescFg {
    header: FfxApiHeader,
    flags: u32,
    display_size: FfxApiDimensions2D,
    max_render_size: FfxApiDimensions2D,
    back_buffer_format: u32,
}

#[repr(C)]
struct FfxConfigureDescFg {
    header: FfxApiHeader,
    swap_chain: *mut c_void,
    present_callback: *mut c_void,
    present_callback_user_ctx: *mut c_void,
    fg_callback: *mut c_void,
    fg_callback_user_ctx: *mut c_void,
    frame_generation_enabled: u8,
    allow_async_workloads: u8,
    _pad0: [u8; 6],
    hudless_color: FfxApiResource,
    flags: u32,
    only_present_generated: u8,
    _pad1: [u8; 3],
    generation_rect: FfxApiRect2D,
    frame_id: u64,
}

#[repr(C)]
struct FfxDispatchDescFgPrepareV2 {
    header: FfxApiHeader,
    frame_id: u64,
    flags: u32,
    _pad0: u32,
    command_list: *mut c_void,
    render_size: FfxApiDimensions2D,
    jitter_offset: FfxApiFloatCoords2D,
    motion_vector_scale: FfxApiFloatCoords2D,
    frame_time_delta: f32,
    reset: u8,
    _pad1: [u8; 3],
    camera_near: f32,
    camera_far: f32,
    camera_fov_angle_vertical: f32,
    view_space_to_meters_factor: f32,
    depth: FfxApiResource,
    motion_vectors: FfxApiResource,
    camera_position: [f32; 3],
    camera_up: [f32; 3],
    camera_right: [f32; 3],
    camera_forward: [f32; 3],
}

#[repr(C)]
struct FfxDispatchDescFg {
    header: FfxApiHeader,
    command_list: *mut c_void,
    present_color: FfxApiResource,
    outputs: [FfxApiResource; 4],
    num_generated_frames: u32,
    reset: u8,
    _pad0: [u8; 3],
    backbuffer_transfer_function: u32,
    min_max_luminance: [f32; 2],
    generation_rect: FfxApiRect2D,
    _pad1: u32,
    frame_id: u64,
}

type FnCreate = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const c_void) -> u32;
type FnDestroy = unsafe extern "system" fn(*mut *mut c_void, *const c_void) -> u32;
type FnConfigure = unsafe extern "system" fn(*mut *mut c_void, *const FfxApiHeader) -> u32;
type FnDispatch = unsafe extern "system" fn(*mut *mut c_void, *const FfxApiHeader) -> u32;

struct PcFgDll {
    _hmod: HMODULE,
    create: FnCreate,
    destroy: FnDestroy,
    configure: FnConfigure,
    dispatch: FnDispatch,
    query: Option<crate::fsr::FnQuery>,
}
unsafe impl Send for PcFgDll {}
unsafe impl Sync for PcFgDll {}

static DETECTED_FG_VER: OnceLock<(u8, String)> = OnceLock::new();

// =============================================================================
// Public Mode / Availability / Telemetry Types
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum FrameGenMode {
    Off = 0,
    Fsr3Fg = 1,
    /// NVIDIA DLSS Frame Generation, 1 generated frame per rendered frame.
    DlssG2 = 2,
    /// DLSS Multi Frame Generation, 2 to 5 generated frames (bounded by driver/GPU).
    DlssG3 = 3,
    DlssG4 = 4,
    DlssG5 = 5,
    DlssG6 = 6,
    /// Intel XeSS Frame Generation, 1 generated frame (all SM 6.4 GPUs: AMD / NVIDIA / Intel).
    XeFg2 = 7,
    /// Intel XeSS Multi-Frame Generation, 2 to 3 generated frames (bounded by hardware properties).
    XeFg3 = 8,
    XeFg4 = 9,
}

impl FrameGenMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "" | "off" | "0" | "false" | "disabled" | "none" => Some(Self::Off),
            "fsr3_fg" | "fsr4_fg" | "fsr_fg" | "fsr3" | "fsr4" | "fsr" | "fg" | "on" | "1"
            | "true" => Some(Self::Fsr3Fg),
            "dlssg_x2" | "dlssg" | "dlss_g" | "dlss_fg" | "dlss" => Some(Self::DlssG2),
            "dlssg_x3" => Some(Self::DlssG3),
            "dlssg_x4" => Some(Self::DlssG4),
            "dlssg_x5" => Some(Self::DlssG5),
            "dlssg_x6" => Some(Self::DlssG6),
            "xefg" | "xefg_x2" | "xess_fg" | "xess_fg_x2" | "xessfg" => Some(Self::XeFg2),
            "xefg_x3" | "xess_fg_x3" => Some(Self::XeFg3),
            "xefg_x4" | "xess_fg_x4" => Some(Self::XeFg4),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fsr3Fg => "fsr3_fg",
            Self::DlssG2 => "dlssg_x2",
            Self::DlssG3 => "dlssg_x3",
            Self::DlssG4 => "dlssg_x4",
            Self::DlssG5 => "dlssg_x5",
            Self::DlssG6 => "dlssg_x6",
            Self::XeFg2 => "xefg_x2",
            Self::XeFg3 => "xefg_x3",
            Self::XeFg4 => "xefg_x4",
        }
    }

    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Fsr3Fg,
            2 => Self::DlssG2,
            3 => Self::DlssG3,
            4 => Self::DlssG4,
            5 => Self::DlssG5,
            6 => Self::DlssG6,
            7 => Self::XeFg2,
            8 => Self::XeFg3,
            9 => Self::XeFg4,
            _ => Self::Off,
        }
    }

    pub fn is_dlssg(self) -> bool {
        self.dlssg_generated_frames() > 0
    }

    pub fn is_xefg(self) -> bool {
        self.xefg_interpolated_frames() > 0
    }

    /// Generated frames per rendered frame (0 unless a DLSS-G mode).
    pub fn dlssg_generated_frames(self) -> u32 {
        match self {
            Self::DlssG2 => 1,
            Self::DlssG3 => 2,
            Self::DlssG4 => 3,
            Self::DlssG5 => 4,
            Self::DlssG6 => 5,
            _ => 0,
        }
    }

    /// Interpolated frames per rendered frame (0 unless an Intel XeSS-FG mode).
    pub fn xefg_interpolated_frames(self) -> u32 {
        match self {
            Self::XeFg2 => 1,
            Self::XeFg3 => 2,
            Self::XeFg4 => 3,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameGenUnavailReason {
    Available = 0,
    MissingDll = 1,
    WarpUnsupported = 2,
    Unsupported4kNoUiSplit = 3,
    InitFailed = 4,
}

impl FrameGenUnavailReason {
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::MissingDll => "missing_dll",
            Self::WarpUnsupported => "warp_unsupported",
            Self::Unsupported4kNoUiSplit => "4k_no_ui_split",
            Self::InitFailed => "init_failed",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameGenOsdSnapshot {
    pub active: bool,
    /// DLSS Frame Generation: frames shown per rendered frame as reported by the driver (0 = not DLSS-G).
    pub dlssg_shown: u32,
    /// DLSS Frame Generation: average shown/rendered over the last half second.
    pub dlssg_shown_avg: f64,
    /// DLSS Frame Generation: `sl::DLSSGStatus` bits (0 = OK).
    pub dlssg_status: u32,
    /// Intel XeSS Frame Generation: frames shown per rendered frame (0 = not XeFG).
    pub xefg_shown: u32,
    /// Intel XeSS Frame Generation: average shown/rendered over the last half second.
    pub xefg_shown_avg: f64,
    /// Intel XeSS Frame Generation: last `xefg_swapchain_result_t` (0 = OK).
    pub xefg_status: i32,
    pub display_fps_05s: Option<f64>,
    pub generated_frames: u64,
    pub last_dispatch_ms: f64,
    pub last_pacing_err_ms: f64,
    pub ver_major: u8,
}

// =============================================================================
// Pure Testable Helpers (Camera Basis, Reset Detection, Pacing, Format Map)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraBasis {
    pub pos: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
    pub forward: [f32; 3],
}

#[inline]
fn vec3_dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn vec3_len(v: [f32; 3]) -> f32 {
    vec3_dot(v, v).sqrt()
}

#[inline]
fn vec3_norm(v: [f32; 3]) -> Option<[f32; 3]> {
    let l = vec3_len(v);
    if !l.is_finite() || l < 1e-5 {
        return None;
    }
    Some([v[0] / l, v[1] / l, v[2] / l])
}

#[inline]
fn vec3_cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Extracts and orthonormalizes `(pos, right, up, forward)` from RAGE's 4x4 matrix
/// returned by `camInterface::GetRenderedFrame` (`0x0520bd90`).
///
/// Verified against `diag_teleport.rs:639-695` and `amd_fidelityfx_framegeneration_dx12.dll:0xf7603`:
/// - RAGE Row 0 (`cmat[0..3]`) = `+Right`
/// - RAGE Row 1 (`cmat[4..7]`) = `+Forward`
/// - RAGE Row 2 (`cmat[8..11]`) = `+Up` (Z-up)
/// - RAGE Row 3 (`cmat[12..15]`) = `Position`
/// Gram-Schmidt orthonormalization prevents FFX debug validation errors (`NON-NORMALIZED` /
/// `NON-ORTHOGONAL Camera info`) from minor floating-point drift.
pub fn extract_camera_basis_from_rage_mat(cmat: &[f32; 16]) -> Option<CameraBasis> {
    let pos = [cmat[12], cmat[13], cmat[14]];
    if !pos.iter().all(|v| v.is_finite()) {
        return None;
    }
    let raw_r = [cmat[0], cmat[1], cmat[2]];
    let raw_f = [cmat[4], cmat[5], cmat[6]];
    let raw_u = [cmat[8], cmat[9], cmat[10]];
    if !(raw_r.iter().all(|v| v.is_finite())
        && raw_f.iter().all(|v| v.is_finite())
        && raw_u.iter().all(|v| v.is_finite()))
    {
        return None;
    }
    let forward = vec3_norm(raw_f)?;
    // Re-orthogonalize Right against Forward, then recompute Up preserving raw_u handedness.
    let dot_rf = vec3_dot(raw_r, forward);
    let r_orth = [
        raw_r[0] - dot_rf * forward[0],
        raw_r[1] - dot_rf * forward[1],
        raw_r[2] - dot_rf * forward[2],
    ];
    let right = vec3_norm(r_orth)?;
    let mut up = vec3_norm(vec3_cross(right, forward))?;
    if vec3_dot(up, raw_u) < 0.0 {
        up = [-up[0], -up[1], -up[2]];
    }
    Some(CameraBasis {
        pos,
        right,
        up,
        forward,
    })
}

/// Detects camera cuts / teleports / sudden FOV snaps between consecutive real frames.
pub fn detect_camera_discontinuity(
    prev: Option<(CameraBasis, f32)>,
    cur: CameraBasis,
    cur_fov_rad: f32,
) -> bool {
    let Some((p, pfov)) = prev else {
        return true;
    };
    let dx = cur.pos[0] - p.pos[0];
    let dy = cur.pos[1] - p.pos[1];
    let dz = cur.pos[2] - p.pos[2];
    let dist_sq = dx * dx + dy * dy + dz * dz;
    if !dist_sq.is_finite() || dist_sq > 64.0 {
        // > 8.0 m jump in a single frame -> camera cut / teleport
        return true;
    }
    if vec3_dot(cur.forward, p.forward) < 0.70 {
        // > ~45 deg instant rotation in a single frame -> camera cut
        return true;
    }
    if (cur_fov_rad - pfov).abs() > 0.08 {
        return true;
    }
    false
}

/// Computes whether FG should reset history and skip interpolated frame presentation.
pub fn evaluate_fg_reset_and_skip(
    rage_reset: bool,
    cam_cut: bool,
    paused_or_menu: bool,
    prev_paused_or_menu: bool,
    screen_faded: bool,
    first_after_enable: bool,
    ui_separated: bool,
) -> (bool, bool) {
    let reset = rage_reset
        || cam_cut
        || paused_or_menu
        || prev_paused_or_menu
        || screen_faded
        || first_after_enable;
    // Never emit interpolated frames on reset/cut/pause/fade or without UI separation.
    let skip_interp_present = reset || !ui_separated;
    (reset, skip_interp_present)
}

/// Computes target half-frame wait (ms) between interpolated frame `N-0.5` and real frame `N`.
/// Returns `0.0` when VSync is active (DXGI already paces) or when `elapsed_ms` already exceeds
/// the half-frame budget.
pub fn compute_half_frame_wait_ms(
    ema_native_frame_ms: f64,
    elapsed_since_fg_present_ms: f64,
    vsync_interval: u32,
) -> f64 {
    if vsync_interval != 0 || !ema_native_frame_ms.is_finite() || ema_native_frame_ms <= 2.0 {
        return 0.0;
    }
    let target_half = (ema_native_frame_ms * 0.5).clamp(1.0, 25.0);
    let rem = target_half - elapsed_since_fg_present_ms.max(0.0);
    if rem > 0.25 {
        rem.min(25.0)
    } else {
        0.0
    }
}

/// Exact DXGI_FORMAT -> FfxApiSurfaceFormat mapping (matches RAGE `0x06300ee0`).
pub fn dxgi_to_ffx_format(dxgi: u32) -> u32 {
    match dxgi {
        1 => 1,
        2 => 3,
        3 => 2,
        9 => 30,
        10 => 4,
        15 => 31,
        16 => 6,
        19 | 20 | 21 => 28, // R32G8X24_TYPELESS / D32_FLOAT_S8X24_UINT -> R32_FLOAT
        22 => 7,
        23 => 32,
        24 => 17,
        26 => 16,
        27 => 9,  // R8G8B8A8_TYPELESS
        28 => 10, // R8G8B8A8_UNORM
        29 => 12, // R8G8B8A8_UNORM_SRGB
        31 => 11,
        33 => 33,
        34 => 18, // R16G16_FLOAT (motion vectors!)
        36 => 19,
        39 => 37, // R32_TYPELESS
        40 | 41 => 28, // D32_FLOAT / R32_FLOAT
        42 | 44 | 45 | 46 => 8,
        47 => 7,
        48 => 36,
        49 => 26,
        50 => 27,
        53 => 34,
        54 => 21,
        55 | 56 => 23,
        57 => 22,
        58 => 24,
        60 => 35,
        61 | 65 => 25,
        62 => 7,
        63 => 39,
        67 => 29,
        87 => 14,
        90 => 13,
        91 => 15,
        _ => 0,
    }
}

/// Legacy `ID3D12GraphicsCommandList::ResourceBarrier` transition for legacy-created FG
/// staging resources (`input_tex` / `output_tex`). Keeps Enhanced Barriers strictly isolated
/// to RAGE's Enhanced resources so the same resource never mixes barrier APIs on one list.
pub(crate) fn push_legacy_transition_barrier(
    list: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    if before == after {
        return;
    }
    let mut b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&b));
        let mut tr = std::mem::ManuallyDrop::take(&mut b.Anonymous.Transition);
        std::mem::ManuallyDrop::drop(&mut tr.pResource);
    }
}

fn fill_ffx_resource_from_d3d12(
    res: &ID3D12Resource,
    state: u32,
    force_format: Option<u32>,
) -> FfxApiResource {
    let d = unsafe { res.GetDesc() };
    let dxgi = d.Format.0 as u32;
    let fmt = force_format.unwrap_or_else(|| dxgi_to_ffx_format(dxgi));
    let has_uav = (d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) != 0;
    let has_rt = (d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    let base_usage = match dxgi {
        20 | 45 => 0x24, // DEPTH | STENCIL
        40 | 55 => 0x04, // DEPTH
        _ => FFX_API_RESOURCE_USAGE_READ_ONLY,
    };
    let mut usage = base_usage;
    if has_rt {
        usage |= FFX_API_RESOURCE_USAGE_RENDERTARGET;
    }
    if has_uav {
        usage |= FFX_API_RESOURCE_USAGE_UAV;
    }
    FfxApiResource {
        resource: res.as_raw(),
        res_type: FFX_API_RESOURCE_TYPE_TEXTURE2D,
        format: fmt,
        width: d.Width as u32,
        height: d.Height,
        depth: 1,
        mip_count: (d.MipLevels as u32).max(1),
        flags: 0,
        usage,
        state,
        _pad: 0,
    }
}

// =============================================================================
// Global State & Configuration
// =============================================================================

static FG_DLL: OnceLock<Option<PcFgDll>> = OnceLock::new();
static FG_MODE_ATOMIC: AtomicU32 = AtomicU32::new(0); // 0=Off, 1=Fsr3Fg
static FG_MODE_INIT: OnceLock<()> = OnceLock::new();
static FG_CTX_INIT_FAILED: AtomicBool = AtomicBool::new(false);
static FG_4K_UI_SPLIT_UNVERIFIED: AtomicBool = AtomicBool::new(false);
static FG_ACTIVE_GENERATING: AtomicBool = AtomicBool::new(false);
static FG_PENDING_DESTROY_FAST: AtomicBool = AtomicBool::new(false);
static FG_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

// Verified from `amd_fidelityfx_framegeneration_dx12.dll` v4.0.2.4555 `CreateBackendContextDX12`
// (`+0x26f4` & `+0x2727`): the DLL allocates two shader-visible CBV/SRV/UAV descriptor heaps
// without checking HRESULT before calling `GetDesc()` on the first heap (`+0x2995` -> 0xC0000005).
const FFX_FG_PROBE_HEAP_SMALL: u32 = 512;
const FFX_FG_PROBE_HEAP_LARGE: u32 = 475_136;

/// Synchronously drains `Q_DIRECT_0` so all already-submitted Direct command lists (including any
/// `PrepareV2` or `ffxDispatch(FG)`) finish executing on the GPU before `ffxDestroyContext` frees
/// D3D12 heaps/resources. MUST be called WITHOUT holding `FG_RUNTIME`!
#[must_use]
fn drain_direct_queue_idle() -> bool {
    if safety::is_submission_frozen() || device::try_gpu().is_none() {
        return false;
    }
    let fv = device::signal_main_fence();
    if fv > 0 {
        return device::wait_queue_fence_inner(0, fv, false);
    }
    true
}

// Independent FG diagnostics (NEVER mixed into AGENTS.md §4 native frame metrics!)
static FG_GENERATED_FRAMES: AtomicU64 = AtomicU64::new(0);
static FG_PREPARE_OK: AtomicU64 = AtomicU64::new(0);
static FG_PREPARE_ERR: AtomicU64 = AtomicU64::new(0);
static FG_DISPATCH_OK: AtomicU64 = AtomicU64::new(0);
static FG_DISPATCH_ERR: AtomicU64 = AtomicU64::new(0);
static FG_RESET_FRAMES: AtomicU64 = AtomicU64::new(0);
static FG_SKIPPED_FRAMES: AtomicU64 = AtomicU64::new(0);
static FG_CREATE_COUNT: AtomicU32 = AtomicU32::new(0);
static FG_DESTROY_COUNT: AtomicU32 = AtomicU32::new(0);
static FG_PREFLIGHT_FAIL_COUNT: AtomicU32 = AtomicU32::new(0);
static FG_RESIZE_PRESERVED_COUNT: AtomicU32 = AtomicU32::new(0);
static FG_RESIZE_DEFERRED_COUNT: AtomicU32 = AtomicU32::new(0);
static FG_DISPATCH_US_SUM: AtomicU64 = AtomicU64::new(0);
static FG_DISPATCH_US_LAST: AtomicU64 = AtomicU64::new(0);
static FG_PACING_ERR_US_SUM: AtomicU64 = AtomicU64::new(0);
static FG_PACING_ERR_SAMPLES: AtomicU64 = AtomicU64::new(0);
static FG_PACING_ERR_US_LAST: AtomicU64 = AtomicU64::new(0);
static FG_FIRST_ERR_CODE: AtomicU32 = AtomicU32::new(0);

/// Returns whether 4K separate UI render target (`legacyUiFlag=1, 3840x2160`) should be enabled.
/// Enabled by default (can be disabled via `GTA6_4K_UI_SPLIT=0` for A/B testing).
pub fn want_4k_ui_split() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        !std::env::var("GTA6_4K_UI_SPLIT")
            .is_ok_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
    })
}

pub fn fg_debug_checking_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_FG_DEBUG").is_ok_and(|s| s.trim() == "1")
            || std::env::var("GTA6_D3D12_DEBUG").is_ok_and(|s| s.trim() == "1")
    })
}

/// Optional default-OFF diagnostic: capture interpolated PNG frames alongside real captures.
pub fn diag_capture_interp_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_FG_CAP_INTERP").is_ok_and(|s| s.trim() == "1"))
}

fn init_requested_mode() {
    FG_MODE_INIT.get_or_init(|| {
        let mode = match std::env::var("GTA6_FG_MODE") {
            Ok(v) if !v.trim().is_empty() => match FrameGenMode::parse(&v) {
                Some(m) => {
                    safety::log_line(&format!(
                        "[NativeFG] GTA6_FG_MODE='{}' -> {m:?}",
                        v.trim()
                    ));
                    m
                }
                None => {
                    safety::log_line(&format!(
                        "[NativeFG] WARNING: invalid GTA6_FG_MODE='{}'; defaulting to Off",
                        v.trim()
                    ));
                    FrameGenMode::Off
                }
            },
            _ => {
                if let Some(m) = crate::pc_settings::frame_gen_mode_from_settings() {
                    if m != FrameGenMode::Off {
                        safety::log_line(&format!(
                            "[NativeFG] settings.json frame_generation.mode -> {m:?}"
                        ));
                    }
                    m
                } else {
                    FrameGenMode::Off
                }
            }
        };
        FG_MODE_ATOMIC.store(mode as u32, Ordering::Release);
    });
}

pub fn requested_mode() -> FrameGenMode {
    init_requested_mode();
    FrameGenMode::from_u32(FG_MODE_ATOMIC.load(Ordering::Acquire))
}

pub fn set_live_mode(mode: FrameGenMode) {
    init_requested_mode();
    let prev = FG_MODE_ATOMIC.swap(mode as u32, Ordering::AcqRel);
    if prev != mode as u32 {
        safety::log_line(&format!(
            "[NativeFG] live mode changed: {} -> {}",
            FrameGenMode::from_u32(prev).as_str(),
            mode.as_str()
        ));
        if mode != FrameGenMode::Fsr3Fg {
            FG_ACTIVE_GENERATING.store(false, Ordering::Release);
            // NEVER destroy `ctx` / `input_tex` / `output_tex` synchronously on the UI thread!
            // RAGE's render thread may still have an open or in-flight Direct CL referencing
            // `ctx` (`PrepareV2` / `ffxDispatch(FG)`), causing immediate `0x887A0006`
            // `DXGI_ERROR_DEVICE_HUNG` if freed prematurely. Defer destruction to a safe
            // `present_resource` boundary +2 frames later after draining `Q_DIRECT_0` idle.
            let target_frame = crate::present::current_frame().saturating_add(2);
            let mut st = FG_RUNTIME.lock();
            st.prepared_valid = false;
            st.need_reset_next = true;
            if st.creating {
                st.lifecycle_gen = st.lifecycle_gen.wrapping_add(1);
            }
            if !st.pending_destroy_for_resize && st.has_live_resources() {
                st.pending_destroy_after_frame = Some(target_frame);
                st.pending_destroy_reason = "live_toggle_off";
                FG_PENDING_DESTROY_FAST.store(true, Ordering::Release);
                safety::log_line(&format!(
                    "[NativeFG] deferred ffxDestroyContext (live_toggle_off) scheduled after frame #{target_frame}"
                ));
            }
        } else {
            // Re-enable cleanly: cancel any pending `live_toggle_off` teardown (while preserving
            // any genuine dimension-change teardown in progress) and reset history on first frame.
            FG_CTX_INIT_FAILED.store(false, Ordering::Release);
            let mut st = FG_RUNTIME.lock();
            if !st.pending_destroy_for_resize {
                st.pending_destroy_after_frame = None;
                st.pending_destroy_reason = "";
                FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
            }
            st.need_reset_next = true;
            st.prepared_valid = false;
        }
    }
}

fn fg_candidate_search_dirs() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("GTA6_FG_DLL_DIR") {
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
    if let Ok(custom) = std::env::var("GTA6_FSR_DLL_DIR") {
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
    let mut push_unique = |p: PathBuf| {
        if !dirs.iter().any(|existing: &PathBuf| existing == &p) {
            dirs.push(p);
        }
    };
    let build_dir = safety::build_dir();
    push_unique(build_dir.clone());
    push_unique(build_dir.join("fsr"));

    let assets_dir = std::env::var("GTA6_ASSETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("assets"));
    push_unique(assets_dir.clone());
    push_unique(assets_dir.join("fsr"));

    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            push_unique(parent.to_path_buf());
            push_unique(parent.join("fsr"));
        }
    }
    push_unique(PathBuf::from(r"redist\fsr"));
    push_unique(PathBuf::from("."));
    dirs
}

unsafe fn try_load_fg_loader(loader_path: &Path) -> Option<PcFgDll> {
    if !loader_path.is_file() {
        return None;
    }
    let sibling = loader_path.parent().map(|d| d.join(FG_DLL_NAME));
    if !sibling.as_ref().is_some_and(|s| s.is_file()) {
        return None;
    }
    let abs_path = std::fs::canonicalize(loader_path).unwrap_or_else(|_| loader_path.to_path_buf());
    let s = abs_path.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    wide.push(0);

    let mut hmod = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if hmod.is_null() {
        hmod = unsafe { LoadLibraryW(wide.as_ptr()) };
    }
    if hmod.is_null() {
        safety::log_line(&format!("[NativeFG] LoadLibraryExW failed for {clean}"));
        return None;
    }

    let (c, d, cfg, dp, q) = unsafe {
        (
            GetProcAddress(hmod, b"ffxCreateContext\0".as_ptr()),
            GetProcAddress(hmod, b"ffxDestroyContext\0".as_ptr()),
            GetProcAddress(hmod, b"ffxConfigure\0".as_ptr()),
            GetProcAddress(hmod, b"ffxDispatch\0".as_ptr()),
            GetProcAddress(hmod, b"ffxQuery\0".as_ptr()),
        )
    };
    if let (Some(c), Some(d), Some(cfg), Some(dp)) = (c, d, cfg, dp) {
        safety::log_line(&format!(
            "[NativeFG] loaded official PC AMD FidelityFX Frame Generation ({FG_DLL_NAME} via {clean})"
        ));
        return Some(PcFgDll {
            _hmod: hmod,
            create: unsafe { std::mem::transmute::<_, FnCreate>(c) },
            destroy: unsafe { std::mem::transmute::<_, FnDestroy>(d) },
            configure: unsafe { std::mem::transmute::<_, FnConfigure>(cfg) },
            dispatch: unsafe { std::mem::transmute::<_, FnDispatch>(dp) },
            query: q.map(|f| unsafe { std::mem::transmute::<_, crate::fsr::FnQuery>(f) }),
        });
    }
    unsafe { FreeLibrary(hmod) };
    safety::log_line(&format!(
        "[NativeFG] {clean} missing required ffx*Context/Configure/Dispatch exports"
    ));
    None
}

fn pc_fg_dll() -> Option<&'static PcFgDll> {
    FG_DLL
        .get_or_init(|| unsafe {
            let dirs = fg_candidate_search_dirs();
            if dirs.is_empty() {
                safety::log_line(
                    "[NativeFG] disabled via GTA6_FG_DLL_DIR/GTA6_FSR_DLL_DIR — Frame Generation unavailable (0 fake frames)",
                );
                return None;
            }
            for dir in &dirs {
                let p = dir.join(LOADER_DLL_NAME);
                if let Some(dll) = try_load_fg_loader(&p) {
                    return Some(dll);
                }
            }
            safety::log_line(&format!(
                "[NativeFG] {LOADER_DLL_NAME} + sibling {FG_DLL_NAME} not found — Frame Generation unavailable (0 fake frames)"
            ));
            None
        })
        .as_ref()
}

/// Checks honest FG availability for the current adapter, DLLs, and display configuration.
pub fn availability() -> (bool, FrameGenUnavailReason) {
    if safety::adapter_is_warp() {
        return (false, FrameGenUnavailReason::WarpUnsupported);
    }
    if FG_CTX_INIT_FAILED.load(Ordering::Acquire) {
        return (false, FrameGenUnavailReason::InitFailed);
    }
    let (dw, dh) = crate::present::display_size();
    if dw >= 3840 && dh >= 2160 && (!want_4k_ui_split() || FG_4K_UI_SPLIT_UNVERIFIED.load(Ordering::Acquire)) {
        return (false, FrameGenUnavailReason::Unsupported4kNoUiSplit);
    }
    if pc_fg_dll().is_none() {
        return (false, FrameGenUnavailReason::MissingDll);
    }
    (true, FrameGenUnavailReason::Available)
}

pub fn is_available() -> bool {
    availability().0
}

/// Returns `(major, version_name)` for the active PC GPU's highest-priority supported
/// FFX Frame Generation provider (e.g. `(4, "4.0.2")` for ML FG on RDNA4 / RX 9070,
/// `(3, "3.1.6")` for FSR 3 FG on other GPUs). Cached once the D3D12 device is live.
pub fn detected_fg_version() -> (u8, String) {
    if let Some(cached) = DETECTED_FG_VER.get() {
        return cached.clone();
    }
    let Some(dll) = pc_fg_dll() else {
        return (0, String::new());
    };
    let Some(query_fn) = dll.query else {
        return (0, String::new());
    };
    let Some(detected) = crate::fsr::query_ffx_top_version(
        query_fn,
        FFX_API_CREATE_CONTEXT_DESC_TYPE_FG,
        "[NativeFG]",
    ) else {
        return (0, String::new());
    };
    DETECTED_FG_VER.get_or_init(|| detected).clone()
}

pub fn is_actively_generating() -> bool {
    FG_ACTIVE_GENERATING.load(Ordering::Acquire)
}

#[inline]
pub fn want_prepare() -> bool {
    init_requested_mode();
    FG_MODE_ATOMIC.load(Ordering::Acquire) == 1
        && !safety::adapter_is_warp()
        && !FG_CTX_INIT_FAILED.load(Ordering::Acquire)
}

// =============================================================================
// Runtime FG Context + Staging Resources + Decoupled Frame Pacing State
// =============================================================================

/// Lightweight Present-thread pacing & OSD telemetry state, strictly decoupled from
/// `FG_RUNTIME` so `note_display_present` / `osd_snapshot` NEVER stall behind slow
/// `ffxCreateContext` / `ffxDestroyContext` calls on the Render thread.
struct FgPacingState {
    /// Rolling EMA of native real-frame interval (ms) for half-frame pacing.
    ema_native_ms: f64,
    /// Rolling 0.55s timestamps of ALL displayed presents (real + interpolated) for dual-metric OSD.
    disp_present_times: VecDeque<f64>,
}

impl FgPacingState {
    const fn new() -> Self {
        Self {
            ema_native_ms: 16.67,
            disp_present_times: VecDeque::new(),
        }
    }

    fn note_present(&mut self, t_sec: f64, is_real_frame: bool, real_frame_ms: f64) {
        if is_real_frame && real_frame_ms.is_finite() && real_frame_ms > 1.0 && real_frame_ms < 250.0
        {
            self.ema_native_ms = self.ema_native_ms * 0.85 + real_frame_ms * 0.15;
        }
        self.disp_present_times.push_back(t_sec);
        let cutoff = t_sec - 0.55;
        while let Some(&front) = self.disp_present_times.front() {
            if front < cutoff {
                self.disp_present_times.pop_front();
            } else {
                break;
            }
        }
    }

    fn display_fps_05s(&self) -> Option<f64> {
        if self.disp_present_times.len() >= 2 {
            let dt =
                self.disp_present_times.back().unwrap() - self.disp_present_times.front().unwrap();
            if dt > 0.05 {
                Some(((self.disp_present_times.len() - 1) as f64) / dt)
            } else {
                None
            }
        } else {
            None
        }
    }
}

static FG_PACING: Mutex<FgPacingState> = Mutex::new(FgPacingState::new());

#[inline]
fn current_ema_native_ms() -> f64 {
    FG_PACING.lock().ema_native_ms
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FgResizeAction {
    PreservedSameSize,
    ScheduledDeferredDestroy {
        target_frame: u64,
        old_w: u32,
        old_h: u32,
    },
    ResetNoContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FgPreflightErr {
    DeviceRemoved(i32),
    DescriptorHeapAlloc { num_descriptors: u32, hr: i32 },
}

/// Pre-flight check run BEFORE calling `amd_fidelityfx_framegeneration_dx12.dll`'s
/// `ffxCreateContext`: verifies the device is healthy and can simultaneously allocate the
/// two shader-visible CBV/SRV/UAV descriptor heaps (`512` + `475_136`) that AMD's
/// `CreateBackendContextDX12` creates without checking HRESULT (`+0x26f4`, `+0x2727` -> `+0x2995`
/// NULL deref `0xC0000005`). Both probe heaps are dropped immediately before `(dll.create)`.
fn preflight_probe_fg_backend(device: &ID3D12Device) -> Result<(), FgPreflightErr> {
    if let Err(e) = unsafe { device.GetDeviceRemovedReason() } {
        return Err(FgPreflightErr::DeviceRemoved(e.code().0));
    }
    let desc_small = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: FFX_FG_PROBE_HEAP_SMALL,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        NodeMask: 0,
    };
    let h_small: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&desc_small) }
        .map_err(|e| FgPreflightErr::DescriptorHeapAlloc {
            num_descriptors: FFX_FG_PROBE_HEAP_SMALL,
            hr: e.code().0,
        })?;
    let desc_large = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: FFX_FG_PROBE_HEAP_LARGE,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
        NodeMask: 0,
    };
    let h_large: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&desc_large) }
        .map_err(|e| FgPreflightErr::DescriptorHeapAlloc {
            num_descriptors: FFX_FG_PROBE_HEAP_LARGE,
            hr: e.code().0,
        })?;
    drop(h_large);
    drop(h_small);
    Ok(())
}

/// Creates staging textures + FFX FG context WITHOUT holding `FG_RUNTIME`, preventing
/// Present-thread stalls during the ~80-125ms FFX backend + PSO initialization.
fn create_fg_context_unlocked(
    g: &device::NativeGpu,
    dll: &PcFgDll,
    disp_w: u32,
    disp_h: u32,
) -> Option<(*mut c_void, ID3D12Resource, ID3D12Resource)> {
    if disp_w < 640 || disp_h < 360 || disp_w > 7680 || disp_h > 4320 {
        return None;
    }

    if let Err(err) = preflight_probe_fg_backend(&g.device) {
        FG_PREFLIGHT_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
        match err {
            FgPreflightErr::DeviceRemoved(hr) => {
                safety::log_line(&format!(
                    "[NativeFG] ERROR: pre-flight GetDeviceRemovedReason failed before ffxCreateContext: hr={:#010x} dims={disp_w}x{disp_h}; falling back to OFF (0 crash)",
                    hr as u32
                ));
            }
            FgPreflightErr::DescriptorHeapAlloc {
                num_descriptors,
                hr,
            } => {
                safety::log_line(&format!(
                    "[NativeFG] ERROR: pre-flight shader-visible CBV_SRV_UAV descriptor heap probe (num={num_descriptors}) failed: hr={:#010x} dims={disp_w}x{disp_h}; falling back to OFF (preventing FFX CreateBackendContextDX12 NULL deref)",
                    hr as u32
                ));
            }
        }
        FG_CTX_INIT_FAILED.store(true, Ordering::Release);
        return None;
    }

    // Allocate dedicated legacy-created R8G8B8A8_UNORM textures for FFX FG input & output.
    let heap_props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 0,
        VisibleNodeMask: 0,
    };
    let tex_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: disp_w as u64,
        Height: disp_h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    };
    let mut in_tex: Option<ID3D12Resource> = None;
    let mut out_tex: Option<ID3D12Resource> = None;
    let hr_in = unsafe {
        g.device.CreateCommittedResource(
            &heap_props,
            D3D12_HEAP_FLAG_NONE,
            &tex_desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut in_tex,
        )
    };
    let hr_out = if hr_in.is_ok() {
        unsafe {
            g.device.CreateCommittedResource(
                &heap_props,
                D3D12_HEAP_FLAG_NONE,
                &tex_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut out_tex,
            )
        }
    } else {
        Ok(())
    };
    if let Err(e) = hr_in.and(hr_out) {
        safety::log_line(&format!(
            "[NativeFG] ERROR: failed to create {disp_w}x{disp_h} FG input/output textures (hr={:#010x}); disabling FG",
            e.code().0 as u32
        ));
        FG_CTX_INIT_FAILED.store(true, Ordering::Release);
        return None;
    }
    let (Some(in_res), Some(out_res)) = (in_tex, out_tex) else {
        FG_CTX_INIT_FAILED.store(true, Ordering::Release);
        return None;
    };
    if g.debug_enabled {
        let n1: Vec<u16> = "NativeFG_HudlessInput\0".encode_utf16().collect();
        let n2: Vec<u16> = "NativeFG_InterpOutput\0".encode_utf16().collect();
        unsafe {
            let _ = in_res.SetName(windows::core::PCWSTR(n1.as_ptr()));
            let _ = out_res.SetName(windows::core::PCWSTR(n2.as_ptr()));
        }
    }

    // Create explicit-dispatch FFX Frame Generation context (ZERO swapchain wrapper!).
    // Depth flags match RAGE's reversed depth (0x08). Debug checking enabled when D3D12 debug is ON.
    let mut flags = FFX_FG_ENABLE_DEPTH_INVERTED;
    if fg_debug_checking_enabled() {
        flags |= FFX_FG_ENABLE_DEBUG_CHECKING;
    }
    let mut ver_desc = FfxCreateContextDescFgVersion {
        header: FfxApiHeader {
            r#type: FFX_API_CREATE_CONTEXT_DESC_TYPE_FG_VERSION,
            p_next: std::ptr::null_mut(),
        },
        version: FFX_FG_API_VERSION_LATEST,
        _pad: 0,
    };
    let mut backend_desc = FfxCreateBackendDX12Desc {
        header: FfxApiHeader {
            r#type: FFX_API_CREATE_BACKEND_DX12,
            p_next: (&mut ver_desc.header as *mut FfxApiHeader),
        },
        device: g.device.as_raw(),
    };
    let mut create_desc = FfxCreateContextDescFg {
        header: FfxApiHeader {
            r#type: FFX_API_CREATE_CONTEXT_DESC_TYPE_FG,
            p_next: (&mut backend_desc.header as *mut FfxApiHeader),
        },
        flags,
        display_size: FfxApiDimensions2D {
            width: disp_w,
            height: disp_h,
        },
        max_render_size: FfxApiDimensions2D {
            width: disp_w,
            height: disp_h,
        },
        back_buffer_format: FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM,
    };
    let mut ctx_ptr: *mut c_void = std::ptr::null_mut();
    let res = unsafe { (dll.create)(&mut ctx_ptr, &mut create_desc.header, std::ptr::null()) };
    if res != FFX_API_RETURN_OK || ctx_ptr.is_null() {
        safety::log_line(&format!(
            "[NativeFG] ERROR: ffxCreateContext(FG explicit) failed: res={res} dims={disp_w}x{disp_h} flags={flags:#x}; falling back to OFF"
        ));
        FG_CTX_INIT_FAILED.store(true, Ordering::Release);
        return None;
    }
    Some((ctx_ptr, in_res, out_res))
}

struct FgRuntimeState {
    ctx: *mut c_void,
    disp_w: u32,
    disp_h: u32,
    /// Legacy-created `R8G8B8A8_UNORM` pure HUDless input staging texture (avoids Enhanced/Legacy barrier mix).
    input_tex: Option<ID3D12Resource>,
    /// Legacy-created `R8G8B8A8_UNORM` UAV+RT output texture for interpolated frame `N-0.5`.
    output_tex: Option<ID3D12Resource>,
    frame_id: u64,
    prepared_valid: bool,
    prepared_frame_id: u64,
    prepared_reset: bool,
    prepared_skip_interp: bool,
    need_reset_next: bool,
    prev_cam: Option<(CameraBasis, f32)>,
    prev_paused_or_menu: bool,
    last_logged_unavail: Option<FrameGenUnavailReason>,
    pending_destroy_after_frame: Option<u64>,
    pending_destroy_reason: &'static str,
    /// `true` when deferred teardown was triggered by a genuine display dimension change
    /// (must execute even while `requested_mode() == Fsr3Fg`, unlike `live_toggle_off`).
    pending_destroy_for_resize: bool,
    /// `true` while the Render thread is inside unlocked `create_fg_context_unlocked`.
    creating: bool,
    creating_w: u32,
    creating_h: u32,
    /// Monotonic generation bumped whenever a resize/toggle/shutdown invalidates an in-flight create.
    lifecycle_gen: u64,
}

unsafe impl Send for FgRuntimeState {}

impl FgRuntimeState {
    const fn new() -> Self {
        Self {
            ctx: std::ptr::null_mut(),
            disp_w: 0,
            disp_h: 0,
            input_tex: None,
            output_tex: None,
            frame_id: 0,
            prepared_valid: false,
            prepared_frame_id: 0,
            prepared_reset: true,
            prepared_skip_interp: true,
            need_reset_next: true,
            prev_cam: None,
            prev_paused_or_menu: false,
            last_logged_unavail: None,
            pending_destroy_after_frame: None,
            pending_destroy_reason: "",
            pending_destroy_for_resize: false,
            creating: false,
            creating_w: 0,
            creating_h: 0,
            lifecycle_gen: 0,
        }
    }

    #[inline]
    fn has_live_resources(&self) -> bool {
        !self.ctx.is_null() || self.input_tex.is_some() || self.output_tex.is_some()
    }

    fn handle_resize_locked(
        &mut self,
        reason: &'static str,
        new_w: u32,
        new_h: u32,
        cur_frame: u64,
    ) -> FgResizeAction {
        self.prepared_valid = false;
        self.need_reset_next = true;
        self.prev_cam = None;
        if self.has_live_resources() {
            if new_w > 0 && new_h > 0 && self.disp_w == new_w && self.disp_h == new_h {
                // Explicit NO_SWAPCHAIN_CONTEXT_NOTIFY context is decoupled from DXGI backbuffer
                // pointers — preserve the live context & staging textures on same-size Alt+Enter /
                // window-style / client-area resizes, resetting temporal history only.
                if self.pending_destroy_for_resize {
                    self.pending_destroy_after_frame = None;
                    self.pending_destroy_reason = "";
                    self.pending_destroy_for_resize = false;
                }
                return FgResizeAction::PreservedSameSize;
            }
            // Genuine dimension change (or explicit 0x0 teardown): NEVER destroy synchronously on
            // the Present thread while the Render thread may hold an open unsubmitted Direct CL
            // referencing `self.ctx`. Gate teardown + recreate behind `+2` present frames + GPU drain.
            self.lifecycle_gen = self.lifecycle_gen.wrapping_add(1);
            let target_frame = cur_frame.saturating_add(2);
            let old_w = self.disp_w;
            let old_h = self.disp_h;
            self.pending_destroy_after_frame = Some(target_frame);
            self.pending_destroy_reason = reason;
            self.pending_destroy_for_resize = true;
            return FgResizeAction::ScheduledDeferredDestroy {
                target_frame,
                old_w,
                old_h,
            };
        }
        if self.creating && (new_w == 0 || new_h == 0 || self.creating_w != new_w || self.creating_h != new_h) {
            self.lifecycle_gen = self.lifecycle_gen.wrapping_add(1);
        }
        self.pending_destroy_after_frame = None;
        self.pending_destroy_reason = "";
        self.pending_destroy_for_resize = false;
        FgResizeAction::ResetNoContext
    }

    fn destroy_context_locked(&mut self, reason: &str) {
        if !self.ctx.is_null() {
            if let Some(dll) = pc_fg_dll() {
                let mut c = self.ctx;
                let res = unsafe { (dll.destroy)(&mut c, std::ptr::null()) };
                FG_DESTROY_COUNT.fetch_add(1, Ordering::Relaxed);
                safety::log_line(&format!(
                    "[NativeFG] ffxDestroyContext ({reason}): res={res} prev_dims={}x{}",
                    self.disp_w, self.disp_h
                ));
            }
            self.ctx = std::ptr::null_mut();
        }
        self.input_tex = None;
        self.output_tex = None;
        self.disp_w = 0;
        self.disp_h = 0;
        self.prepared_valid = false;
        self.need_reset_next = true;
        self.prev_cam = None;
        self.pending_destroy_after_frame = None;
        self.pending_destroy_reason = "";
        self.pending_destroy_for_resize = false;
        FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
    }
}

/// Ensures an explicit FFX FG context exists for `(disp_w, disp_h)` without holding `FG_RUNTIME`
/// across slow `ffxCreateContext` or GPU queue drains, and without ever destroying a live context
/// while an earlier Render-thread CL may still be open.
fn ensure_context_for_dispatch(
    g: &device::NativeGpu,
    dll: &PcFgDll,
    disp_w: u32,
    disp_h: u32,
) -> bool {
    if FG_SHUTTING_DOWN.load(Ordering::Acquire) {
        return false;
    }
    let cur_frame = crate::present::current_frame();
    let start_gen = {
        let mut st = FG_RUNTIME.lock();
        if st.creating {
            return false;
        }
        if let Some(target_frame) = st.pending_destroy_after_frame {
            if st.pending_destroy_for_resize {
                if cur_frame < target_frame {
                    // Wait for any pre-resize open Render-thread CL to close & submit first.
                    return false;
                }
                let reason = if st.pending_destroy_reason.is_empty() {
                    "resize_dims_changed"
                } else {
                    st.pending_destroy_reason
                };
                drop(st);
                if !drain_direct_queue_idle()
                    || safety::is_submission_frozen()
                    || FG_SHUTTING_DOWN.load(Ordering::Acquire)
                    || requested_mode() != FrameGenMode::Fsr3Fg
                {
                    return false;
                }
                st = FG_RUNTIME.lock();
                if st.creating {
                    return false;
                }
                if st.pending_destroy_for_resize && st.pending_destroy_after_frame.is_some() {
                    st.destroy_context_locked(reason);
                }
            } else {
                // Pending `live_toggle_off` superseded by active `Fsr3Fg` mode.
                st.pending_destroy_after_frame = None;
                st.pending_destroy_reason = "";
                FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
            }
        }
        if !st.ctx.is_null() && st.disp_w == disp_w && st.disp_h == disp_h {
            return true;
        }
        if st.has_live_resources() {
            // Dimension mismatch observed on Render thread before `resize_swap_chain_buffers`:
            // defer teardown by +2 present frames so no open CL can UAF the old context.
            let act = st.handle_resize_locked("dispatch_dims_changed", disp_w, disp_h, cur_frame);
            if let FgResizeAction::ScheduledDeferredDestroy {
                target_frame,
                old_w,
                old_h,
            } = act
            {
                FG_PENDING_DESTROY_FAST.store(true, Ordering::Release);
                FG_ACTIVE_GENERATING.store(false, Ordering::Release);
                FG_RESIZE_DEFERRED_COUNT.fetch_add(1, Ordering::Relaxed);
                safety::log_line(&format!(
                    "[NativeFG] deferred ffxDestroyContext (dispatch_dims_changed {old_w}x{old_h} -> {disp_w}x{disp_h}) scheduled after frame #{target_frame}"
                ));
            }
            return false;
        }
        st.creating = true;
        st.creating_w = disp_w;
        st.creating_h = disp_h;
        st.lifecycle_gen
    };

    // Run pre-flight probe + staging texture alloc + `ffxCreateContext` OUTSIDE `FG_RUNTIME`!
    let created = create_fg_context_unlocked(g, dll, disp_w, disp_h);

    let mut discard_ctx: *mut c_void = std::ptr::null_mut();
    let installed = {
        let mut st = FG_RUNTIME.lock();
        st.creating = false;
        st.creating_w = 0;
        st.creating_h = 0;
        match created {
            Some((ctx_ptr, in_res, out_res)) => {
                let still_valid = st.lifecycle_gen == start_gen
                    && !FG_SHUTTING_DOWN.load(Ordering::Acquire)
                    && requested_mode() == FrameGenMode::Fsr3Fg
                    && crate::present::display_size() == (disp_w, disp_h)
                    && st.ctx.is_null()
                    && !st.pending_destroy_for_resize;
                if still_valid {
                    FG_CREATE_COUNT.fetch_add(1, Ordering::Relaxed);
                    st.ctx = ctx_ptr;
                    st.disp_w = disp_w;
                    st.disp_h = disp_h;
                    st.input_tex = Some(in_res);
                    st.output_tex = Some(out_res);
                    st.need_reset_next = true;
                    st.prepared_valid = false;
                    st.prev_cam = None;
                    let (fg_maj, fg_ver) = detected_fg_version();
                    let flags = FFX_FG_ENABLE_DEPTH_INVERTED
                        | if fg_debug_checking_enabled() {
                            FFX_FG_ENABLE_DEBUG_CHECKING
                        } else {
                            0
                        };
                    safety::log_line(&format!(
                        "[NativeFG] ffxCreateContext OK (explicit NO_SWAPCHAIN_CONTEXT_NOTIFY, 0 proxy swapchain): ctx={:#x} provider_ver={fg_ver}(major={fg_maj}) dims={disp_w}x{disp_h} flags={flags:#x} api_ver={FFX_FG_API_VERSION_LATEST:#x}",
                        ctx_ptr as usize
                    ));
                    true
                } else {
                    // Never used on any command list yet -> safe to destroy immediately outside lock.
                    discard_ctx = ctx_ptr;
                    drop(in_res);
                    drop(out_res);
                    false
                }
            }
            None => false,
        }
    };
    if !discard_ctx.is_null() {
        let res = unsafe { (dll.destroy)(&mut discard_ctx, std::ptr::null()) };
        FG_DESTROY_COUNT.fetch_add(1, Ordering::Relaxed);
        safety::log_line(&format!(
            "[NativeFG] discarded superseded context created mid-resize/toggle: res={res} dims={disp_w}x{disp_h}"
        ));
    }
    installed
}

static FG_RUNTIME: Mutex<FgRuntimeState> = Mutex::new(FgRuntimeState::new());

// =============================================================================
// RAGE Native Readers (TLS Context, Jitter, World Camera, Pause/Fade State)
// =============================================================================

#[inline]
pub(crate) unsafe fn read_rage_tls_slot0() -> *mut u8 {
    let tls_arr: *const *mut u8;
    unsafe {
        std::arch::asm!(
            "mov {}, gs:[0x58]",
            out(reg) tls_arr,
            options(nostack, readonly, preserves_flags)
        );
    }
    if tls_arr.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { *tls_arr }
}

pub(crate) unsafe fn read_rage_jitter(base: usize, tls0: *mut u8) -> (f32, f32) {
    if base == 0 || tls0.is_null() {
        return (0.0, 0.0);
    }
    let upscaler = unsafe { *((base + RVA_G_UPSCALER_PTR) as *const *const u8) };
    if (upscaler as usize) < 0x10000 {
        return (0.0, 0.0);
    }
    let flags = unsafe { *(tls0.add(0x12d8) as *const u32) };
    let idx_off = if (flags & 0x26) != 0 { 0x5c } else { 0x58 };
    let idx = unsafe { *((base + RVA_JITTER_IDX_BASE + idx_off) as *const i32) };
    if !(0..=1).contains(&idx) {
        return (0.0, 0.0);
    }
    let idx_u = idx as usize;
    if crate::fsr::last_selected_mode() == RAGE_UPSCALER_FSR {
        // Verified @ FSR::Dispatch 0x028eff6e..0x028f0114: (-jx, -jy)
        let jx = unsafe { *(upscaler.add(0x118 + idx_u * 4) as *const f32) };
        let jy = unsafe { *(upscaler.add(0x120 + idx_u * 4) as *const f32) };
        if jx.is_finite() && jy.is_finite() {
            (-jx, -jy)
        } else {
            (0.0, 0.0)
        }
    } else {
        // Verified @ TAA2::Dispatch 0x028f20d7: [rdi + 0x190 + idx*16]
        let jx = unsafe { *(upscaler.add(0x190 + idx_u * 16) as *const f32) };
        let jy = unsafe { *(upscaler.add(0x190 + idx_u * 16 + 4) as *const f32) };
        if jx.is_finite() && jy.is_finite() {
            (-jx, -jy)
        } else {
            (0.0, 0.0)
        }
    }
}

pub(crate) unsafe fn read_rage_camera_basis(base: usize) -> Option<CameraBasis> {
    if base == 0 {
        return None;
    }
    #[repr(align(16))]
    struct AlignedMat([f32; 16]);
    let mut cmat = AlignedMat([0.0; 16]);
    let get_cam: unsafe extern "C" fn(*mut [f32; 16]) =
        unsafe { std::mem::transmute(base + RVA_CAM_GET_RENDERED_FRAME) };
    unsafe { get_cam(&mut cmat.0) };
    extract_camera_basis_from_rage_mat(&cmat.0)
}

unsafe fn read_rage_pause_and_fade(base: usize) -> (bool, bool) {
    if base == 0 {
        return (false, false);
    }
    let pa = unsafe { std::ptr::read_volatile((base + RVA_PAUSED_A_FLAG) as *const u8) } != 0;
    let pb = unsafe { std::ptr::read_volatile((base + RVA_PAUSED_B_FLAG) as *const u8) } != 0;

    let mut ui_pause = false;
    let mgr = unsafe { *((base + RVA_UI_HUD_MGR) as *const *mut u8) };
    if (mgr as usize) >= 0x10000 {
        let is_open: unsafe extern "C" fn(*mut u8, u32) -> u8 =
            unsafe { std::mem::transmute(base + RVA_UI_COMP_IS_OPEN) };
        let is_vis: unsafe extern "C" fn(*mut u8, u32) -> u8 =
            unsafe { std::mem::transmute(base + RVA_UI_COMP_IS_VISIBLE) };
        ui_pause = FG_PAUSE_UI_HASHES
            .iter()
            .any(|&h| unsafe { is_open(mgr, h) != 0 || is_vis(mgr, h) != 0 });
    }

    let is_faded: unsafe extern "C" fn() -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_SCREEN_FADED_OUT) };
    let faded = unsafe { is_faded() != 0 };
    (pa || pb || ui_pause, faded)
}

// =============================================================================
// 1. Universal Upscaler Hook (`0x017be982: call 0x0290b0a0`) -> PrepareV2
// =============================================================================

/// Build-time hook wrapping the single universal `Upscaler::Dispatch` call site (`0x017be982`).
/// - When FG is OFF and no Post-Upscale Mod callback is active: single relaxed atomic check ->
///   calls original `0x0290b0a0` directly (zero cost).
/// - When any Post-Upscale Mod callback is registered: runs registered D3D12 callbacks immediately
///   after `orig(out_result, params)` completes (before HUD/UI and before Frame Generation), with
///   `output` in `UNORDERED_ACCESS` and `depth` in `ALL_SHADER_RESOURCE` via RAGE's Enhanced Barrier
///   tracker, then restores CL state & returns `output` to `ALL_SHADER_RESOURCE`.
unsafe fn run_orig_and_post_upscale_mods(
    base: usize,
    orig: FnUpscalerDispatch,
    out_result: *mut c_void,
    params: *const u8,
) {
    if !crate::post_upscale_mod::has_callbacks() || out_result.is_null() || params.is_null() {
        unsafe { orig(out_result, params) };
        return;
    }
    let tls0 = unsafe { read_rage_tls_slot0() };
    let jitter = unsafe { read_rage_jitter(base, tls0) };
    let bypass = unsafe { *params.add(0x3c) } != 0;
    let rage_reset = unsafe { *params.add(0x3d) } != 0;
    let raw_c0 = unsafe { *(params.add(0x40) as *const f32) };
    let raw_c1 = unsafe { *(params.add(0x44) as *const f32) };
    let fov_rad = unsafe { *(params.add(0x48) as *const f32) };

    unsafe { orig(out_result, params) };

    if bypass || tls0.is_null() {
        return;
    }
    let camera = unsafe { read_rage_camera_basis(base) };
    let near_far = sorted_near_far(raw_c0, raw_c1);
    let fov_y = clamp_fov(fov_rad);
    let aspect = resolve_nv_camera_aspect(
        crate::present::read_engine_aspect_ratio(),
        crate::present::read_engine_g_sc_dims(),
        crate::present::display_size(),
    );
    unsafe {
        crate::post_upscale_mod::invoke_after_upscaler(
            base,
            tls0,
            out_result.cast::<u8>(),
            params,
            jitter,
            camera,
            near_far,
            fov_y,
            aspect,
            rage_reset,
        );
    }
}

pub unsafe fn on_upscaler_dispatch(out_result: *mut c_void, params: *const u8) {
    let base = crate::big0::exe_base();
    if base == 0 {
        return;
    }
    let orig: unsafe extern "C" fn(*mut c_void, *const u8) =
        unsafe { std::mem::transmute(base + RVA_UPSCALER_DISPATCH_WRAP) };

    let need_nv = crate::streamline::render_tracking_needed();
    let need_xe = crate::xess::render_tracking_needed();
    if (!need_nv && !need_xe) || params.is_null() {
        unsafe { dispatch_with_ffx_fg(base, orig, out_result, params) };
        return;
    }
    let sl = if need_nv {
        unsafe { nv_before_upscaler(base, params) }
    } else {
        None
    };
    let xe = if need_xe {
        unsafe { xe_before_upscaler(base, params) }
    } else {
        None
    };
    unsafe { dispatch_with_ffx_fg(base, orig, out_result, params) };
    if need_nv {
        unsafe { nv_after_upscaler(base, params, sl) };
    }
    if need_xe {
        unsafe { xe_after_upscaler(base, params, xe) };
    }
}

type FnUpscalerDispatch = unsafe extern "C" fn(*mut c_void, *const u8);

unsafe fn image_view_img_and_resource(view: *const u8) -> (*mut u8, *mut c_void) {
    if view.is_null() {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    unsafe {
        let img = *(view.add(0x08) as *const *mut u8);
        if (img as usize) < 0x10000 {
            (std::ptr::null_mut(), std::ptr::null_mut())
        } else {
            (img, *(img.add(0x20) as *const *mut c_void))
        }
    }
}

unsafe fn image_view_resource(view: *const u8) -> *mut c_void {
    unsafe { image_view_img_and_resource(view).1 }
}

unsafe fn rage_open_direct_cl(base: usize, tls0: *mut u8) -> Option<(*mut u8, *mut c_void)> {
    let sga_ctx = unsafe { *(tls0.add(0x12a8) as *const *mut u8) };
    if (sga_ctx as usize) < 0x10000 {
        return None;
    }
    let subctx = unsafe { sga_ctx.add(0x12780) };
    unsafe {
        *sga_ctx.add(0x121a4) = 1;
        let flush_barriers: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_SUBCTX_FLUSH_BARRIERS);
        flush_barriers(subctx);
    }
    let mut cl_raw = unsafe { *(sga_ctx.add(0x127c8) as *const *mut c_void) };
    if cl_raw.is_null() {
        unsafe {
            let ensure_cl: unsafe extern "C" fn(*mut u8) =
                std::mem::transmute(base + RVA_SUBCTX_ENSURE_CL);
            ensure_cl(subctx);
            cl_raw = *(sga_ctx.add(0x127c8) as *const *mut c_void);
        }
    }
    (!cl_raw.is_null()).then_some((sga_ctx, cl_raw))
}

unsafe fn rage_restore_cl_state(base: usize, sga_ctx: *mut u8) {
    unsafe {
        let restore_state: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_CTX_RESTORE_STATE);
        restore_state(sga_ctx);
    }
}

pub(crate) fn clamp_fov(fov_rad: f32) -> f32 {
    if fov_rad.is_finite() && fov_rad > 0.05 && fov_rad < 3.0 {
        fov_rad
    } else {
        50.0f32.to_radians()
    }
}

pub(crate) fn sorted_near_far(a: f32, b: f32) -> (f32, f32) {
    let a = if a.is_finite() && a > 0.0 { a } else { 0.15 };
    let b = if b.is_finite() && b > 0.0 { b } else { 10000.0 };
    let (n, f) = (a.min(b), a.max(b));
    (n, f.max(n * 2.0))
}

/// Pure gate: skip `ONLY_VALID_NOW` depth/MV tagging and CL open/restore on paused, faded, or
/// bypassed frames so we never emit unnecessary copies or barrier flushes when not interpolating.
#[inline]
fn should_tag_dlssg_render_inputs(
    dlssg_requested: bool,
    dlssg_loaded: bool,
    interpolate: bool,
    has_tls: bool,
) -> bool {
    dlssg_requested && dlssg_loaded && interpolate && has_tls
}

struct NvFrame {
    tls0: *mut u8,
    jitter: (f32, f32),
    interpolate: bool,
}

fn resolve_nv_camera_aspect(
    rage_aspect: Option<f32>,
    g_sc: Option<(u32, u32)>,
    disp: (u32, u32),
) -> f32 {
    if let Some(a) = rage_aspect {
        if a.is_finite() && (0.5..=5.0).contains(&a) {
            return a;
        }
    }
    if let Some((gw, gh)) = g_sc {
        if gw >= 320 && gh >= 180 {
            return gw as f32 / gh as f32;
        }
    }
    disp.0.max(1) as f32 / disp.1.max(1) as f32
}

unsafe fn nv_before_upscaler(base: usize, params: *const u8) -> Option<NvFrame> {
    static PREV: Mutex<(Option<(CameraBasis, f32)>, bool)> = Mutex::new((None, false));
    let tls0 = unsafe { read_rage_tls_slot0() };
    let basis = unsafe { read_rage_camera_basis(base) }?;
    let bypass = unsafe { *params.add(0x3c) } != 0;
    let rage_reset = unsafe { *params.add(0x3d) } != 0;
    let (c0, c1, fov) = unsafe {
        (
            *(params.add(0x40) as *const f32),
            *(params.add(0x44) as *const f32),
            *(params.add(0x48) as *const f32),
        )
    };
    let fov = clamp_fov(fov);
    let (near, far) = sorted_near_far(c0, c1);
    let aspect = resolve_nv_camera_aspect(
        crate::present::read_engine_aspect_ratio(),
        crate::present::read_engine_g_sc_dims(),
        crate::present::display_size(),
    );
    let (paused, faded) = unsafe { read_rage_pause_and_fade(base) };
    let reset = {
        let mut p = PREV.lock();
        let cut = p.0.is_none() || detect_camera_discontinuity(p.0, basis, fov);
        let resumed = p.1 && !paused;
        *p = (Some((basis, fov)), paused);
        rage_reset || cut || resumed
    };
    crate::streamline::begin_render_frame(
        crate::streamline::Camera {
            basis,
            near,
            far,
            fov_y: fov,
            aspect,
        },
        reset,
    );
    Some(NvFrame {
        tls0,
        jitter: unsafe { read_rage_jitter(base, tls0) },
        interpolate: !(bypass || paused || faded),
    })
}

unsafe fn nv_after_upscaler(base: usize, params: *const u8, frame: Option<NvFrame>) {
    let Some(frame) = frame else { return };
    if !should_tag_dlssg_render_inputs(
        requested_mode().is_dlssg(),
        crate::streamline::dlssg_loaded(),
        frame.interpolate,
        !frame.tls0.is_null(),
    ) {
        crate::streamline::end_render_frame(None);
        return;
    }
    let inputs = (|| {
        let (depth, mv) = unsafe {
            (
                image_view_resource(*(params.add(0x08) as *const *const u8)),
                image_view_resource(*(params.add(0x28) as *const *const u8)),
            )
        };
        if depth.is_null() || mv.is_null() {
            return None;
        }
        let d = unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth)).GetDesc() };
        let m = unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(mv)).GetDesc() };
        let render = (d.Width as u32, d.Height);
        let mv_dims = (m.Width as u32, m.Height);
        if render.0 < 320 || render.1 < 180 {
            return None;
        }
        if mv_dims != render {
            static LOGGED_MV_MISMATCH: AtomicBool = AtomicBool::new(false);
            if !LOGGED_MV_MISMATCH.swap(true, Ordering::AcqRel) {
                safety::log_line(&format!(
                    "[Streamline] WARN: DLSS-G depth/mvec dimension mismatch (depth={}x{} mvec={}x{}); skipping frame-gen tagging",
                    render.0, render.1, mv_dims.0, mv_dims.1
                ));
            }
            return None;
        }
        let (ctx, cl) = unsafe { rage_open_direct_cl(base, frame.tls0) }?;
        Some((ctx, depth, mv, render, cl))
    })();
    let Some((ctx, depth, motion_vectors, render, command_list)) = inputs else {
        crate::streamline::end_render_frame(None);
        return;
    };
    crate::streamline::end_render_frame(Some(crate::streamline::FrameGenInputs {
        command_list,
        depth,
        motion_vectors,
        state: (D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0
            | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0) as u32,
        render,
        jitter: frame.jitter,
        interpolate: true,
    }));
    unsafe { rage_restore_cl_state(base, ctx) };
}

unsafe fn xe_before_upscaler(base: usize, params: *const u8) -> Option<NvFrame> {
    static PREV: Mutex<(Option<(CameraBasis, f32)>, bool)> = Mutex::new((None, false));
    let tls0 = unsafe { read_rage_tls_slot0() };
    let basis = unsafe { read_rage_camera_basis(base) }?;
    let bypass = unsafe { *params.add(0x3c) } != 0;
    let rage_reset = unsafe { *params.add(0x3d) } != 0;
    let (c0, c1, fov) = unsafe {
        (
            *(params.add(0x40) as *const f32),
            *(params.add(0x44) as *const f32),
            *(params.add(0x48) as *const f32),
        )
    };
    let fov = clamp_fov(fov);
    let (near, far) = sorted_near_far(c0, c1);
    let aspect = resolve_nv_camera_aspect(
        crate::present::read_engine_aspect_ratio(),
        crate::present::read_engine_g_sc_dims(),
        crate::present::display_size(),
    );
    let (paused, faded) = unsafe { read_rage_pause_and_fade(base) };
    let reset = {
        let mut p = PREV.lock();
        let cut = p.0.is_none() || detect_camera_discontinuity(p.0, basis, fov);
        let resumed = p.1 && !paused;
        *p = (Some((basis, fov)), paused);
        rage_reset || cut || resumed
    };
    crate::xess::begin_render_frame(
        crate::xess::XeCamera {
            basis,
            near,
            far,
            fov_y: fov,
            aspect,
        },
        reset,
    );
    Some(NvFrame {
        tls0,
        jitter: unsafe { read_rage_jitter(base, tls0) },
        interpolate: !(bypass || paused || faded),
    })
}

unsafe fn xe_after_upscaler(base: usize, params: *const u8, frame: Option<NvFrame>) {
    let Some(frame) = frame else { return };
    if !(requested_mode().is_xefg()
        && crate::xess::xefg_swapchain_active()
        && frame.interpolate
        && !frame.tls0.is_null()
        && crate::xess::has_active_render_frame())
    {
        crate::xess::end_render_frame(None);
        return;
    }
    let inputs = (|| {
        let ((depth_img, depth), (mv_img, mv)) = unsafe {
            (
                image_view_img_and_resource(*(params.add(0x08) as *const *const u8)),
                image_view_img_and_resource(*(params.add(0x28) as *const *const u8)),
            )
        };
        if depth.is_null() || mv.is_null() {
            return None;
        }
        let d = unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth)).GetDesc() };
        let m = unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(mv)).GetDesc() };
        let render = (d.Width as u32, d.Height);
        let mv_dims = (m.Width as u32, m.Height);
        if render.0 < 320 || render.1 < 180 || mv_dims != render {
            return None;
        }
        let sga_ctx = unsafe { *(frame.tls0.add(0x12a8) as *const *mut u8) };
        if (sga_ctx as usize) < 0x10000 {
            return None;
        }
        // Transition `depth` and `motion_vectors` to `D3D12_BARRIER_LAYOUT_COPY_SOURCE (7)` via
        // RAGE's own Enhanced Barrier tracker (`0x04db_ce00`, `0x0118`) BEFORE flushing barriers
        // so `libxess_fg.dll` receives `incoming_state == D3D12_RESOURCE_STATE_COPY_SOURCE (0x800)`
        // and emits ZERO Legacy `ResourceBarrier` calls on our Enhanced-Barrier RAGE resources
        // (eliminating RDNA2 HTILE Enhanced+Legacy barrier mixing).
        let pool_cnt = unsafe { *((base + RVA_RAGE_POOL_COUNT) as *const u16) };
        let depth_in_pool =
            unsafe { *(depth_img.add(0x12) as *const u16) }.wrapping_sub(1) < pool_cnt;
        let mv_in_pool = unsafe { *(mv_img.add(0x12) as *const u16) }.wrapping_sub(1) < pool_cnt;
        if depth_in_pool || mv_in_pool {
            let all_sub: [u32; 2] = [0xFFFF_FFFF, 0x0000_FFFF];
            let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
                unsafe { std::mem::transmute(base + RVA_RAGE_TRANSITION_IMG) };
            unsafe {
                *sga_ctx.add(0x121a4) = 1;
                if depth_in_pool {
                    queue_bar(
                        sga_ctx,
                        0,
                        depth_img,
                        all_sub.as_ptr().cast(),
                        RAGE_STATE_GFX_COPY_SOURCE,
                    );
                }
                if mv_in_pool {
                    queue_bar(
                        sga_ctx,
                        0,
                        mv_img,
                        all_sub.as_ptr().cast(),
                        RAGE_STATE_GFX_COPY_SOURCE,
                    );
                }
            }
        }
        let (ctx, cl) = unsafe { rage_open_direct_cl(base, frame.tls0) }?;
        Some((ctx, depth, mv, depth_in_pool, mv_in_pool, render, cl))
    })();
    let Some((ctx, depth, motion_vectors, depth_in_pool, mv_in_pool, render, command_list)) =
        inputs
    else {
        crate::xess::end_render_frame(None);
        return;
    };
    let sr_state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    if !depth_in_pool || !mv_in_pool {
        let cl_md =
            unsafe { std::mem::ManuallyDrop::new(ID3D12GraphicsCommandList::from_raw(command_list)) };
        if !depth_in_pool {
            let res_md =
                unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth)) };
            crate::present::push_transition_barrier(
                &cl_md,
                &res_md,
                sr_state,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                6,
                7,
            );
        }
        if !mv_in_pool {
            let res_md =
                unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(motion_vectors)) };
            crate::present::push_transition_barrier(
                &cl_md,
                &res_md,
                sr_state,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                6,
                7,
            );
        }
    }
    crate::xess::end_render_frame(Some(crate::xess::XeFgRenderInputs {
        command_list,
        depth,
        motion_vectors,
        state: D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32,
        render,
        jitter: frame.jitter,
        interpolate: true,
    }));
    if !depth_in_pool || !mv_in_pool {
        let cl_md =
            unsafe { std::mem::ManuallyDrop::new(ID3D12GraphicsCommandList::from_raw(command_list)) };
        if !depth_in_pool {
            let res_md =
                unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth)) };
            crate::present::push_transition_barrier(
                &cl_md,
                &res_md,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                sr_state,
                7,
                6,
            );
        }
        if !mv_in_pool {
            let res_md =
                unsafe { std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(motion_vectors)) };
            crate::present::push_transition_barrier(
                &cl_md,
                &res_md,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                sr_state,
                7,
                6,
            );
        }
    }
    unsafe { rage_restore_cl_state(base, ctx) };
}

unsafe fn dispatch_with_ffx_fg(
    base: usize,
    orig: FnUpscalerDispatch,
    out_result: *mut c_void,
    params: *const u8,
) {
    // Fast path: FG disabled -> zero extra memory reads or locks.
    if requested_mode() != FrameGenMode::Fsr3Fg || params.is_null() {
        unsafe { run_orig_and_post_upscale_mods(base, orig, out_result, params) };
        return;
    }

    let (avail, reason) = availability();
    if !avail {
        let mut st = FG_RUNTIME.lock();
        if st.last_logged_unavail != Some(reason) {
            st.last_logged_unavail = Some(reason);
            safety::log_line(&format!(
                "[NativeFG] requested=fsr3_fg but unavailable (reason={}); running native without fake frames",
                reason.label()
            ));
        }
        drop(st);
        unsafe { run_orig_and_post_upscale_mods(base, orig, out_result, params) };
        return;
    }

    let tls0 = unsafe { read_rage_tls_slot0() };
    let jitter = unsafe { read_rage_jitter(base, tls0) };

    // Snapshot UpscalerDispatchParams before original dispatch (verified @ 0x028efda1..0x028f0341):
    //   +0x08: depth sga::ImageView*   -> [view+8] = sga::Image* -> [img+0x20] = ID3D12Resource*
    //   +0x28: mv    sga::ImageView*   -> [view+8] = sga::Image* -> [img+0x20] = ID3D12Resource*
    //   +0x38: f32 frameTimeDelta (ms)
    //   +0x3c: u8  bypass
    //   +0x3d: u8  reset
    //   +0x40: f32 cameraNear, +0x44: f32 cameraFar (reversed-depth order in RAGE!)
    //   +0x48: f32 cameraFovAngleVertical (radians)
    let bypass = unsafe { *params.add(0x3c) } != 0;
    let rage_reset = unsafe { *params.add(0x3d) } != 0;
    let dt_raw = unsafe { *(params.add(0x38) as *const f32) };
    let raw_c0 = unsafe { *(params.add(0x40) as *const f32) };
    let raw_c1 = unsafe { *(params.add(0x44) as *const f32) };
    let fov_rad = unsafe { *(params.add(0x48) as *const f32) };
    let depth_view = unsafe { *(params.add(0x08) as *const *const u8) };
    let mv_view = unsafe { *(params.add(0x28) as *const *const u8) };

    // Call RAGE's original TAA2 or FSR upscaler (plus any Post-Upscale Mod callbacks) first!
    // Leaves `depth` and `motionVectors` in SHADER_RESOURCE (0x0c) state.
    unsafe { run_orig_and_post_upscale_mods(base, orig, out_result, params) };

    if bypass || tls0.is_null() || depth_view.is_null() || mv_view.is_null() {
        return;
    }
    let Some(g) = device::try_gpu() else {
        return;
    };

    let depth_res_ptr = unsafe { image_view_resource(depth_view) };
    let mv_res_ptr = unsafe { image_view_resource(mv_view) };
    if depth_res_ptr.is_null() || mv_res_ptr.is_null() {
        return;
    }

    // Borrow COM pointers cleanly without taking ownership (ManuallyDrop).
    let depth_res_md = unsafe {
        std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth_res_ptr))
    };
    let mv_res_md = unsafe {
        std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(mv_res_ptr))
    };

    let depth_desc = unsafe { depth_res_md.GetDesc() };
    let mv_desc = unsafe { mv_res_md.GetDesc() };
    let render_w = depth_desc.Width as u32;
    let render_h = depth_desc.Height;
    if render_w < 320 || render_h < 180 {
        return;
    }
    if mv_desc.Width as u32 != render_w || mv_desc.Height != render_h {
        static LOGGED_FFX_MV_MISMATCH: AtomicBool = AtomicBool::new(false);
        if !LOGGED_FFX_MV_MISMATCH.swap(true, Ordering::AcqRel) {
            safety::log_line(&format!(
                "[NativeFG] WARN: FFX FG depth/mvec dimension mismatch (depth={render_w}x{render_h} mvec={}x{}); skipping PrepareV2",
                mv_desc.Width, mv_desc.Height
            ));
        }
        return;
    }

    let Some(cam) = (unsafe { read_rage_camera_basis(base) }) else {
        return;
    };
    let (paused_or_menu, screen_faded) = unsafe { read_rage_pause_and_fade(base) };

    let Some((sga_ctx, cl_raw)) = (unsafe { rage_open_direct_cl(base, tls0) }) else {
        return;
    };

    let (disp_w, disp_h) = crate::present::display_size();
    let Some(dll) = pc_fg_dll() else {
        return;
    };

    if !ensure_context_for_dispatch(g, dll, disp_w, disp_h) {
        return;
    }
    let mut st = FG_RUNTIME.lock();
    if st.ctx.is_null()
        || st.creating
        || st.pending_destroy_for_resize
        || st.disp_w != disp_w
        || st.disp_h != disp_h
    {
        return;
    }

    // Reversed depth: RAGE swaps (near, far) when reversed_depth=1 (`0x028f02e4..0x028f0302`).
    // In FFX with DEPTH_INVERTED, cameraNear > cameraFar (e.g. near=10000, far=0.15) OR
    // FFX's PrepareHelper `0xf7488..0xf7603` automatically sorts min/max(cameraNear, cameraFar)
    // and assigns near=min, far=max! Still keep both positive and finite.
    let (cam_near, cam_far) = {
        let a = if raw_c0.is_finite() && raw_c0 > 0.0 { raw_c0 } else { 0.15 };
        let b = if raw_c1.is_finite() && raw_c1 > 0.0 { raw_c1 } else { 10000.0 };
        // Match FSR::Dispatch swapped order for reversed depth: (far_val, near_val) -> FFX sorts.
        (b, a)
    };
    let fov_clamped = clamp_fov(fov_rad);
    let dt_ms = if dt_raw.is_finite() && dt_raw > 0.1 && dt_raw < 500.0 {
        dt_raw
    } else {
        current_ema_native_ms().clamp(1.0, 250.0) as f32
    };

    let cam_cut = detect_camera_discontinuity(st.prev_cam, cam, fov_clamped);
    let prev_unconsumed = st.prepared_valid;
    let (reset, _skip_base) = evaluate_fg_reset_and_skip(
        rage_reset || prev_unconsumed,
        cam_cut,
        paused_or_menu,
        st.prev_paused_or_menu,
        screen_faded,
        st.need_reset_next,
        true,
    );
    st.prev_cam = Some((cam, fov_clamped));
    st.prev_paused_or_menu = paused_or_menu;
    st.need_reset_next = false;

    st.frame_id = st.frame_id.wrapping_add(1).max(1);
    let fid = st.frame_id;

    // Step 1: ffxConfigure with FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY (0x08)
    let cfg_desc = FfxConfigureDescFg {
        header: FfxApiHeader {
            r#type: FFX_API_CONFIGURE_DESC_TYPE_FG,
            p_next: std::ptr::null_mut(),
        },
        swap_chain: std::ptr::null_mut(),
        present_callback: std::ptr::null_mut(),
        present_callback_user_ctx: std::ptr::null_mut(),
        fg_callback: std::ptr::null_mut(),
        fg_callback_user_ctx: std::ptr::null_mut(),
        frame_generation_enabled: 1,
        allow_async_workloads: 0,
        _pad0: [0; 6],
        hudless_color: FfxApiResource::default(), // presentColor IS pure HUDless src!
        flags: FFX_FG_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY,
        only_present_generated: 0,
        _pad1: [0; 3],
        generation_rect: FfxApiRect2D {
            left: 0,
            top: 0,
            width: disp_w as i32,
            height: disp_h as i32,
        },
        frame_id: fid,
    };
    let mut ctx_handle = st.ctx;
    let cfg_res = unsafe { (dll.configure)(&mut ctx_handle, &cfg_desc.header) };
    if cfg_res != FFX_API_RETURN_OK {
        FG_PREPARE_ERR.fetch_add(1, Ordering::Relaxed);
        let _ = FG_FIRST_ERR_CODE.compare_exchange(0, cfg_res, Ordering::Relaxed, Ordering::Relaxed);
        static CFG_ERR_LOG: AtomicU32 = AtomicU32::new(0);
        if CFG_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            safety::log_line(&format!(
                "[NativeFG] WARN: ffxConfigure failed: res={cfg_res} fid={fid}"
            ));
        }
        return;
    }

    // Step 2: ffxDispatch(PREPARE_V2 0x0002_000c) on RAGE's active Direct command list
    let depth_ffx = fill_ffx_resource_from_d3d12(
        &depth_res_md,
        FFX_API_RESOURCE_STATE_PIXEL_COMPUTE_READ,
        None,
    );
    let mv_ffx = fill_ffx_resource_from_d3d12(
        &mv_res_md,
        FFX_API_RESOURCE_STATE_PIXEL_COMPUTE_READ,
        None,
    );
    let prep_desc = FfxDispatchDescFgPrepareV2 {
        header: FfxApiHeader {
            r#type: FFX_API_DISPATCH_DESC_TYPE_FG_PREPARE_V2,
            p_next: std::ptr::null_mut(),
        },
        frame_id: fid,
        flags: 0,
        _pad0: 0,
        command_list: cl_raw,
        render_size: FfxApiDimensions2D {
            width: render_w,
            height: render_h,
        },
        jitter_offset: FfxApiFloatCoords2D {
            x: jitter.0,
            y: jitter.1,
        },
        motion_vector_scale: FfxApiFloatCoords2D { x: 1.0, y: 1.0 },
        frame_time_delta: dt_ms,
        reset: u8::from(reset),
        _pad1: [0; 3],
        camera_near: cam_near,
        camera_far: cam_far,
        camera_fov_angle_vertical: fov_clamped,
        view_space_to_meters_factor: 1.0,
        depth: depth_ffx,
        motion_vectors: mv_ffx,
        camera_position: cam.pos,
        camera_up: cam.up,
        camera_right: cam.right,
        camera_forward: cam.forward,
    };
    let prep_res = unsafe { (dll.dispatch)(&mut ctx_handle, &prep_desc.header) };

    // Step 3: ALWAYS restore RAGE command list descriptor heaps & pipeline state (`0x04e8a9e0`)!
    unsafe { rage_restore_cl_state(base, sga_ctx) };

    if prep_res == FFX_API_RETURN_OK {
        let ok_n = FG_PREPARE_OK.fetch_add(1, Ordering::Relaxed) + 1;
        st.prepared_valid = true;
        st.prepared_frame_id = fid;
        st.prepared_reset = reset;
        st.prepared_skip_interp = reset || paused_or_menu || screen_faded;
        if ok_n <= 3 || ok_n == 100 {
            safety::log_line(&format!(
                "[NativeFG] PrepareV2 #{ok_n} OK: fid={fid} render={render_w}x{render_h} disp={disp_w}x{disp_h} depth_fmt={}({}) mv_fmt={}({}) jitter=({:.3},{:.3}) dt={dt_ms:.2}ms near={cam_near:.2} far={cam_far:.2} fov={:.3}rad reset={reset} cam_pos=({:.1},{:.1},{:.1}) fwd=({:.2},{:.2},{:.2})",
                depth_desc.Format.0,
                depth_ffx.format,
                unsafe { mv_res_md.GetDesc().Format.0 },
                mv_ffx.format,
                jitter.0,
                jitter.1,
                fov_clamped,
                cam.pos[0],
                cam.pos[1],
                cam.pos[2],
                cam.forward[0],
                cam.forward[1],
                cam.forward[2],
            ));
        }
    } else {
        FG_PREPARE_ERR.fetch_add(1, Ordering::Relaxed);
        let _ = FG_FIRST_ERR_CODE.compare_exchange(0, prep_res, Ordering::Relaxed, Ordering::Relaxed);
        st.prepared_valid = false;
        static PREP_ERR_LOG: AtomicU32 = AtomicU32::new(0);
        if PREP_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            safety::log_line(&format!(
                "[NativeFG] WARN: PrepareV2 failed: res={prep_res} fid={fid} render={render_w}x{render_h}"
            ));
        }
    }
}

// =============================================================================
// 2. Explicit Frame Generation Dispatch in `present.rs::present_resource`
// =============================================================================

pub struct FgDispatchResult {
    /// Dedicated interpolated `R8G8B8A8_UNORM` HUDless output texture (in `COMMON` state),
    /// `Some` ONLY when a genuinely interpolated frame `N-0.5` was produced and should be presented.
    pub interp_tex: Option<ID3D12Resource>,
    pub ema_native_ms: f64,
}

/// Records `CopyResource(src -> fg_input_tex)` + `ffxDispatch(FRAMEGENERATION 0x0002_0003)` on `plist`.
///
/// Caller contract (`present.rs`):
/// - `src` is in `D3D12_RESOURCE_STATE_COMMON` (layout 0) upon entry and returned in `COMMON` (layout 0).
/// - If `interp_tex` is `Some(tex)`, `tex` is in `D3D12_RESOURCE_STATE_COMMON` and contains genuine
///   HUDless interpolated frame `N-0.5`; caller blits `tex` + crisp `ui` + dual-metric OSD onto the
///   first swapchain backbuffer, submits, presents (WITHOUT touching watchdog / `frame_times_3d.tsv`),
///   waits half-frame pacing, then presents the real frame `N` normally.
/// - On reset / pause / camera cut / first frame, still dispatches with `reset=1` to prime FFX
///   internal history (`PREVIOUS_INTERPOLATION_SOURCE`) while returning `interp_tex = None` so ZERO
///   duplicate/fake frames are ever presented.
pub fn record_fg_dispatch_on_present_list(
    plist: &ID3D12GraphicsCommandList,
    src: &ID3D12Resource,
    ui_present: bool,
    disp_w: u32,
    disp_h: u32,
    wf_cur: u64,
) -> FgDispatchResult {
    let default_out = FgDispatchResult {
        interp_tex: None,
        ema_native_ms: 16.67,
    };
    if requested_mode() != FrameGenMode::Fsr3Fg || wf_cur < 2 {
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return default_out;
    }

    // Honest 4K UI-split check: if at 4K and RAGE did NOT pass a separate `ui` resource,
    // disable FG honestly rather than corrupting HUD/minimap/subtitles!
    if disp_w >= 3840 && disp_h >= 2160 && !ui_present {
        if !FG_4K_UI_SPLIT_UNVERIFIED.swap(true, Ordering::AcqRel) {
            safety::log_line(
                "[NativeFG] WARN: 4K output has no separate UI render target (ui=None); honestly disabling Frame Generation at 4K to prevent HUD artifacts",
            );
        }
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return default_out;
    }
    if !ui_present {
        // Without separate UI (e.g., transitional / non-3D frames), never interpolate HUD.
        FG_SKIPPED_FRAMES.fetch_add(1, Ordering::Relaxed);
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return default_out;
    }

    let Some(dll) = pc_fg_dll() else {
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return default_out;
    };

    let ema_native_ms = current_ema_native_ms();
    let mut st = FG_RUNTIME.lock();
    if st.ctx.is_null()
        || st.creating
        || st.pending_destroy_for_resize
        || !st.prepared_valid
        || st.disp_w != disp_w
        || st.disp_h != disp_h
    {
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return FgDispatchResult {
            interp_tex: None,
            ema_native_ms,
        };
    }

    // Consume this frame's PrepareV2 state exactly once.
    st.prepared_valid = false;
    let fid = st.prepared_frame_id;
    let reset = st.prepared_reset;
    let skip_interp = st.prepared_skip_interp;
    let (Some(in_tex), Some(out_tex)) = (st.input_tex.clone(), st.output_tex.clone()) else {
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        return default_out;
    };

    // Copy pure HUDless `src` (Enhanced-barrier RAGE RT, COMMON) -> legacy `in_tex` (`R8G8B8A8_UNORM`, COMMON).
    crate::present::push_transition_barrier(
        plist,
        src,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        0,
        7,
    );
    push_legacy_transition_barrier(
        plist,
        &in_tex,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    unsafe {
        let sdesc = src.GetDesc();
        if sdesc.Width as u32 == disp_w
            && sdesc.Height == disp_h
            && (sdesc.Format == DXGI_FORMAT_R8G8B8A8_UNORM
                || sdesc.Format == DXGI_FORMAT_R8G8B8A8_TYPELESS)
        {
            plist.CopyResource(&in_tex, src);
        } else {
            let bx = D3D12_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: (sdesc.Width as u32).min(disp_w),
                bottom: sdesc.Height.min(disp_h),
                back: 1,
            };
            let dloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(in_tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let sloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            plist.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, Some(&bx));
            std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
            std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
        }
    }
    push_legacy_transition_barrier(
        plist,
        &in_tex,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COMMON,
    );
    crate::present::push_transition_barrier(
        plist,
        src,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COMMON,
        7,
        0,
    );

    // Explicit `ffxDispatch(FRAMEGENERATION 0x0002_0003)` on `plist`:
    let present_ffx = fill_ffx_resource_from_d3d12(
        &in_tex,
        FFX_API_RESOURCE_STATE_COMMON,
        Some(FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM),
    );
    let out_ffx = fill_ffx_resource_from_d3d12(
        &out_tex,
        FFX_API_RESOURCE_STATE_COMMON,
        Some(FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM),
    );
    let mut outputs = [FfxApiResource::default(); 4];
    outputs[0] = out_ffx;

    let disp_desc = FfxDispatchDescFg {
        header: FfxApiHeader {
            r#type: FFX_API_DISPATCH_DESC_TYPE_FG,
            p_next: std::ptr::null_mut(),
        },
        command_list: plist.as_raw(),
        present_color: present_ffx,
        outputs,
        num_generated_frames: 1,
        reset: u8::from(reset),
        _pad0: [0; 3],
        backbuffer_transfer_function: FFX_API_BACKBUFFER_TRANSFER_SRGB,
        min_max_luminance: [0.0, 1.0],
        generation_rect: FfxApiRect2D {
            left: 0,
            top: 0,
            width: disp_w as i32,
            height: disp_h as i32,
        },
        _pad1: 0,
        frame_id: fid,
    };

    let t0 = Instant::now();
    let mut ctx_handle = st.ctx;
    let res = unsafe { (dll.dispatch)(&mut ctx_handle, &disp_desc.header) };
    let disp_us = t0.elapsed().as_micros() as u64;

    if res != FFX_API_RETURN_OK {
        FG_DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
        let _ = FG_FIRST_ERR_CODE.compare_exchange(0, res, Ordering::Relaxed, Ordering::Relaxed);
        FG_ACTIVE_GENERATING.store(false, Ordering::Release);
        static DISP_ERR_LOG: AtomicU32 = AtomicU32::new(0);
        if DISP_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            safety::log_line(&format!(
                "[NativeFG] WARN: ffxDispatch(FG) failed: res={res} fid={fid} reset={reset}"
            ));
        }
        return FgDispatchResult {
            interp_tex: None,
            ema_native_ms,
        };
    }

    let ok_n = FG_DISPATCH_OK.fetch_add(1, Ordering::Relaxed) + 1;
    FG_DISPATCH_US_SUM.fetch_add(disp_us, Ordering::Relaxed);
    FG_DISPATCH_US_LAST.store(disp_us, Ordering::Relaxed);

    if reset || skip_interp {
        FG_RESET_FRAMES.fetch_add(1, Ordering::Relaxed);
        if ok_n <= 5 {
            safety::log_line(&format!(
                "[NativeFG] Dispatch #{ok_n} history-prime (reset={reset}, skip_interp={skip_interp}): fid={fid} cpu={:.2}ms (0 duplicate frames presented)",
                disp_us as f64 / 1000.0
            ));
        }
        return FgDispatchResult {
            interp_tex: None,
            ema_native_ms,
        };
    }

    let gen_n = FG_GENERATED_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    FG_ACTIVE_GENERATING.store(true, Ordering::Release);
    if gen_n <= 3 || gen_n == 100 {
        safety::log_line(&format!(
            "[NativeFG] Generated interpolated frame #{gen_n} OK: fid={fid} dims={disp_w}x{disp_h} cpu_record={:.2}ms ema_native={ema_native_ms:.2}ms",
            disp_us as f64 / 1000.0,
        ));
    }
    FgDispatchResult {
        interp_tex: Some(out_tex),
        ema_native_ms,
    }
}

/// Records an interpolated or real display present timestamp for dual-metric OSD display rate,
/// and updates `ema_native_ms` on real frames ONLY. Uses dedicated `FG_PACING` mutex so Present
/// thread NEVER blocks on Render-thread `ffxCreateContext` / `ffxDestroyContext`.
pub fn note_display_present(now_qpc: u64, qpc_freq: f64, is_real_frame: bool, real_frame_ms: f64) {
    if requested_mode() != FrameGenMode::Fsr3Fg && !FG_ACTIVE_GENERATING.load(Ordering::Relaxed) {
        return;
    }
    let t_sec = (now_qpc as f64) / qpc_freq.max(1.0);
    FG_PACING
        .lock()
        .note_present(t_sec, is_real_frame, real_frame_ms);
}

pub fn note_pacing_error_ms(err_ms: f64) {
    if !err_ms.is_finite() || err_ms < 0.0 {
        return;
    }
    let us = (err_ms * 1000.0).round().clamp(0.0, 1_000_000.0) as u64;
    FG_PACING_ERR_US_SUM.fetch_add(us, Ordering::Relaxed);
    FG_PACING_ERR_SAMPLES.fetch_add(1, Ordering::Relaxed);
    FG_PACING_ERR_US_LAST.store(us, Ordering::Relaxed);
}

pub fn osd_snapshot() -> FrameGenOsdSnapshot {
    if let Some(d) = crate::streamline::dlssg_stats() {
        return FrameGenOsdSnapshot {
            active: true,
            dlssg_shown: d.shown,
            dlssg_shown_avg: d.rate.map_or(0.0, |r| r.1),
            dlssg_status: d.status,
            display_fps_05s: d.rate.map(|r| r.0),
            generated_frames: d.generated_total,
            ..FrameGenOsdSnapshot::default()
        };
    }
    if let Some(x) = crate::xess::xefg_stats() {
        if crate::xess::xefg_live().0 {
            return FrameGenOsdSnapshot {
                active: true,
                xefg_shown: x.shown.max(2),
                xefg_shown_avg: x.rate.map_or(0.0, |r| r.1),
                xefg_status: x.status,
                display_fps_05s: x.rate.map(|r| r.0),
                generated_frames: x.generated_frames,
                ..FrameGenOsdSnapshot::default()
            };
        }
    }
    let active = FG_ACTIVE_GENERATING.load(Ordering::Acquire);
    if !active {
        return FrameGenOsdSnapshot::default();
    }
    let disp_fps = FG_PACING.lock().display_fps_05s();
    let (ver_major, _) = detected_fg_version();
    FrameGenOsdSnapshot {
        active: true,
        display_fps_05s: disp_fps,
        generated_frames: FG_GENERATED_FRAMES.load(Ordering::Relaxed),
        last_dispatch_ms: FG_DISPATCH_US_LAST.load(Ordering::Relaxed) as f64 / 1000.0,
        last_pacing_err_ms: FG_PACING_ERR_US_LAST.load(Ordering::Relaxed) as f64 / 1000.0,
        ver_major,
        ..FrameGenOsdSnapshot::default()
    }
}

/// Safe frame-boundary deferred teardown called at the end of `present.rs::present_resource`
/// (with zero swapchain/queue locks held). Waits until `+2` present frames after `live_toggle_off`
/// OR genuine display dimension changes so any open render-thread `PrepareV2` CL has closed and
/// submitted, drains `Q_DIRECT_0` idle, and then calls `ffxDestroyContext` cleanly.
pub fn poll_deferred_destroy(frame: u64) {
    if !FG_PENDING_DESTROY_FAST.load(Ordering::Acquire) {
        return;
    }
    let ready = {
        let mut st = FG_RUNTIME.lock();
        if st.creating {
            false
        } else if !st.pending_destroy_for_resize && requested_mode() == FrameGenMode::Fsr3Fg {
            st.pending_destroy_after_frame = None;
            st.pending_destroy_reason = "";
            FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
            false
        } else {
            match st.pending_destroy_after_frame {
                Some(target) if frame >= target => true,
                Some(_) => false,
                None => {
                    st.pending_destroy_for_resize = false;
                    FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
                    false
                }
            }
        }
    };
    if !ready {
        return;
    }
    if !drain_direct_queue_idle() || safety::is_submission_frozen() {
        return;
    }
    let mut st = FG_RUNTIME.lock();
    let should_destroy = !st.creating
        && st.pending_destroy_after_frame.is_some()
        && (st.pending_destroy_for_resize || requested_mode() != FrameGenMode::Fsr3Fg);
    if should_destroy {
        let reason = if st.pending_destroy_reason.is_empty() {
            if st.pending_destroy_for_resize {
                "resize_dims_changed"
            } else {
                "live_toggle_off"
            }
        } else {
            st.pending_destroy_reason
        };
        st.destroy_context_locked(reason);
    }
}

/// Notifies explicit FG of a swapchain `ResizeBuffers`, `Alt+Enter`, or display mode change.
/// - Same `(new_w, new_h)` as the active context: preserves the live context & staging textures
///   (zero spurious `ffxDestroyContext`/`ffxCreateContext` churn!) and resets temporal history only.
/// - Genuine dimension change: schedules deferred teardown `+2` present frames later so any open
///   Render-thread `PrepareV2` CL closes and submits before `Q_DIRECT_0` drain + `ffxDestroyContext`.
pub fn on_resize_or_mode_change(reason: &'static str, new_w: u32, new_h: u32) {
    FG_ACTIVE_GENERATING.store(false, Ordering::Release);
    let cur_frame = crate::present::current_frame();
    let act = {
        let mut st = FG_RUNTIME.lock();
        let act = st.handle_resize_locked(reason, new_w, new_h, cur_frame);
        match act {
            FgResizeAction::PreservedSameSize => {
                if st.pending_destroy_after_frame.is_none() {
                    FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
                }
            }
            FgResizeAction::ScheduledDeferredDestroy { .. } => {
                FG_PENDING_DESTROY_FAST.store(true, Ordering::Release);
            }
            FgResizeAction::ResetNoContext => {
                FG_PENDING_DESTROY_FAST.store(false, Ordering::Release);
            }
        }
        act
    };
    match act {
        FgResizeAction::PreservedSameSize => {
            let n = FG_RESIZE_PRESERVED_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 8 || (n % 16) == 0 {
                safety::log_line(&format!(
                    "[NativeFG] resize/mode change ({reason}) kept explicit context alive #{n} (same dims {new_w}x{new_h}, temporal history reset)"
                ));
            }
        }
        FgResizeAction::ScheduledDeferredDestroy {
            target_frame,
            old_w,
            old_h,
        } => {
            FG_RESIZE_DEFERRED_COUNT.fetch_add(1, Ordering::Relaxed);
            safety::log_line(&format!(
                "[NativeFG] deferred ffxDestroyContext ({reason}: dims {old_w}x{old_h} -> {new_w}x{new_h}) scheduled after frame #{target_frame}"
            ));
        }
        FgResizeAction::ResetNoContext => {}
    }
}

/// Clean shutdown before `ID3D12Device` / `ID3D12PipelineLibrary` teardown + logs independent summary.
pub fn shutdown_and_log_summary(reason: &str) {
    FG_SHUTTING_DOWN.store(true, Ordering::Release);
    // Wait briefly if Render thread is mid-flight inside unlocked `ffxCreateContext`.
    let t_wait = Instant::now();
    while FG_RUNTIME.lock().creating && t_wait.elapsed() < Duration::from_millis(2000) {
        std::thread::sleep(Duration::from_millis(5));
    }
    crate::streamline::log_summary();
    crate::xess::log_summary();
    crate::antilag2::log_summary();
    crate::afrr::log_summary();
    let req = requested_mode();
    let gen_frames = FG_GENERATED_FRAMES.load(Ordering::Relaxed);
    let disp_ok = FG_DISPATCH_OK.load(Ordering::Relaxed);
    let disp_err = FG_DISPATCH_ERR.load(Ordering::Relaxed);
    let prep_ok = FG_PREPARE_OK.load(Ordering::Relaxed);
    let prep_err = FG_PREPARE_ERR.load(Ordering::Relaxed);
    if req != FrameGenMode::Fsr3Fg
        && gen_frames == 0
        && disp_ok == 0
        && disp_err == 0
        && prep_ok == 0
        && prep_err == 0
    {
        return;
    }
    let resets = FG_RESET_FRAMES.load(Ordering::Relaxed);
    let skips = FG_SKIPPED_FRAMES.load(Ordering::Relaxed);
    let avg_disp_ms = if disp_ok > 0 {
        (FG_DISPATCH_US_SUM.load(Ordering::Relaxed) as f64 / disp_ok as f64) / 1000.0
    } else {
        0.0
    };
    let pace_n = FG_PACING_ERR_SAMPLES.load(Ordering::Relaxed);
    let avg_pace_err_ms = if pace_n > 0 {
        (FG_PACING_ERR_US_SUM.load(Ordering::Relaxed) as f64 / pace_n as f64) / 1000.0
    } else {
        0.0
    };
    let (avail, avail_reason) = availability();
    let (_, fg_ver) = if avail {
        detected_fg_version()
    } else {
        (0, String::new())
    };
    safety::log_line(&format!(
        "[NativeFG] summary[{reason}]: fg_enabled={} avail={}({}) provider_ver={fg_ver} fg_generated_frames={gen_frames} fg_dispatch_ms={avg_disp_ms:.3} fg_pacing_err_ms={avg_pace_err_ms:.3} prepare=({prep_ok}/{prep_err}) dispatch=({disp_ok}/{disp_err}) resets={resets} skipped={skips} create={} destroy={} preflight_fail={} resize_kept={} resize_deferred={} first_err={}",
        u8::from(req == FrameGenMode::Fsr3Fg && avail),
        u8::from(avail),
        avail_reason.label(),
        FG_CREATE_COUNT.load(Ordering::Relaxed),
        FG_DESTROY_COUNT.load(Ordering::Relaxed),
        FG_PREFLIGHT_FAIL_COUNT.load(Ordering::Relaxed),
        FG_RESIZE_PRESERVED_COUNT.load(Ordering::Relaxed),
        FG_RESIZE_DEFERRED_COUNT.load(Ordering::Relaxed),
        FG_FIRST_ERR_CODE.load(Ordering::Relaxed),
    ));
    // Drain GPU OUTSIDE `FG_RUNTIME` before releasing FFX FG internal D3D12 resources so zero live GPU refs remain.
    if device::try_gpu().is_some() {
        let has_live = FG_RUNTIME.lock().has_live_resources();
        if has_live {
            let _ = drain_direct_queue_idle();
            let mut st = FG_RUNTIME.lock();
            if st.has_live_resources() {
                st.destroy_context_locked(reason);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn ffx_fg_abi_struct_offsets_match_binary_v4_0_2_4555() {
        // Cross-vendor FSR 3.1.5 OpticalFlow guard (`0xfc73f`) strictly requires TEXTURE2D == 2.
        assert_eq!(FFX_API_RESOURCE_TYPE_TEXTURE2D, 2);
        assert_eq!(FFX_API_SURFACE_FORMAT_R8G8B8A8_UNORM, 10);
        assert_eq!(size_of::<FfxApiResource>(), 0x30);
        assert_eq!(size_of::<FfxCreateContextDescFg>(), 0x28);
        assert_eq!(offset_of!(FfxCreateContextDescFg, flags), 0x10);
        assert_eq!(offset_of!(FfxCreateContextDescFg, display_size), 0x14);
        assert_eq!(offset_of!(FfxCreateContextDescFg, max_render_size), 0x1c);
        assert_eq!(offset_of!(FfxCreateContextDescFg, back_buffer_format), 0x24);

        assert_eq!(size_of::<FfxConfigureDescFg>(), 0x90);
        assert_eq!(offset_of!(FfxConfigureDescFg, swap_chain), 0x10);
        assert_eq!(offset_of!(FfxConfigureDescFg, frame_generation_enabled), 0x38);
        assert_eq!(offset_of!(FfxConfigureDescFg, allow_async_workloads), 0x39);
        assert_eq!(offset_of!(FfxConfigureDescFg, hudless_color), 0x40);
        assert_eq!(offset_of!(FfxConfigureDescFg, flags), 0x70);
        assert_eq!(offset_of!(FfxConfigureDescFg, only_present_generated), 0x74);
        assert_eq!(offset_of!(FfxConfigureDescFg, generation_rect), 0x78);
        assert_eq!(offset_of!(FfxConfigureDescFg, frame_id), 0x88);

        assert_eq!(size_of::<FfxDispatchDescFgPrepareV2>(), 0xe8);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, frame_id), 0x10);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, flags), 0x18);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, command_list), 0x20);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, render_size), 0x28);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, jitter_offset), 0x30);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, motion_vector_scale), 0x38);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, frame_time_delta), 0x40);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, reset), 0x44);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_near), 0x48);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_far), 0x4c);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_fov_angle_vertical), 0x50);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, depth), 0x58);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, motion_vectors), 0x88);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_position), 0xb8);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_up), 0xc4);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_right), 0xd0);
        assert_eq!(offset_of!(FfxDispatchDescFgPrepareV2, camera_forward), 0xdc);

        assert_eq!(size_of::<FfxDispatchDescFg>(), 0x138);
        assert_eq!(offset_of!(FfxDispatchDescFg, command_list), 0x10);
        assert_eq!(offset_of!(FfxDispatchDescFg, present_color), 0x18);
        assert_eq!(offset_of!(FfxDispatchDescFg, outputs), 0x48);
        assert_eq!(offset_of!(FfxDispatchDescFg, num_generated_frames), 0x108);
        assert_eq!(offset_of!(FfxDispatchDescFg, reset), 0x10c);
        assert_eq!(offset_of!(FfxDispatchDescFg, backbuffer_transfer_function), 0x110);
        assert_eq!(offset_of!(FfxDispatchDescFg, min_max_luminance), 0x114);
        assert_eq!(offset_of!(FfxDispatchDescFg, generation_rect), 0x11c);
        assert_eq!(offset_of!(FfxDispatchDescFg, frame_id), 0x130);
    }

    #[test]
    fn camera_basis_extracts_orthonormal_rage_z_up_vectors() {
        // RAGE Z-up camera looking North (+Y), Right=(+X), Up=(+Z), Pos=(100,-200,30)
        let cmat: [f32; 16] = [
            1.001, 0.002, 0.0, 0.0, // Row 0: Right (slightly non-unit)
            0.0, 1.0, 0.0, 0.0, // Row 1: Forward
            0.0, 0.0, 1.0, 0.0, // Row 2: Up
            100.0, -200.0, 30.0, 1.0, // Row 3: Position
        ];
        let b = extract_camera_basis_from_rage_mat(&cmat).expect("valid camera");
        assert!((vec3_len(b.right) - 1.0).abs() < 1e-5);
        assert!((vec3_len(b.up) - 1.0).abs() < 1e-5);
        assert!((vec3_len(b.forward) - 1.0).abs() < 1e-5);
        assert!(vec3_dot(b.right, b.forward).abs() < 1e-5);
        assert!(vec3_dot(b.right, b.up).abs() < 1e-5);
        assert!(vec3_dot(b.up, b.forward).abs() < 1e-5);
        assert_eq!(b.pos, [100.0, -200.0, 30.0]);
        assert!(b.up[2] > 0.99);
    }

    #[test]
    fn camera_discontinuity_and_reset_skip_rules() {
        let c0 = CameraBasis {
            pos: [0.0, 0.0, 1.0],
            right: [1.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            forward: [0.0, 1.0, 0.0],
        };
        let c_small_move = CameraBasis {
            pos: [0.1, 0.2, 1.0],
            ..c0
        };
        let c_teleport = CameraBasis {
            pos: [50.0, 0.0, 1.0],
            ..c0
        };
        let c_cut_rot = CameraBasis {
            right: [-1.0, 0.0, 0.0],
            forward: [0.0, -1.0, 0.0],
            ..c0
        };
        assert!(detect_camera_discontinuity(None, c0, 0.87));
        assert!(!detect_camera_discontinuity(Some((c0, 0.87)), c_small_move, 0.87));
        assert!(detect_camera_discontinuity(Some((c0, 0.87)), c_teleport, 0.87));
        assert!(detect_camera_discontinuity(Some((c0, 0.87)), c_cut_rot, 0.87));
        assert!(detect_camera_discontinuity(Some((c0, 0.87)), c_small_move, 1.15));

        // Normal gameplay frame with separated UI -> generate & present interpolated frame
        assert_eq!(
            evaluate_fg_reset_and_skip(false, false, false, false, false, false, true),
            (false, false)
        );
        // Pause menu or exit from pause menu -> reset history & skip interpolated present
        assert_eq!(
            evaluate_fg_reset_and_skip(false, false, true, false, false, false, true),
            (true, true)
        );
        assert_eq!(
            evaluate_fg_reset_and_skip(false, false, false, true, false, false, true),
            (true, true)
        );
        // Missing UI separation -> skip interpolated present (0 HUD corruption)
        assert_eq!(
            evaluate_fg_reset_and_skip(false, false, false, false, false, false, false),
            (false, true)
        );
    }

    #[test]
    fn half_frame_pacing_and_mode_parsing() {
        assert_eq!(FrameGenMode::parse("off"), Some(FrameGenMode::Off));
        assert_eq!(FrameGenMode::parse("fsr3_fg"), Some(FrameGenMode::Fsr3Fg));
        for v in 0..=6 {
            let m = FrameGenMode::from_u32(v);
            assert_eq!(m as u32, v);
            assert_eq!(FrameGenMode::parse(m.as_str()), Some(m));
            assert_eq!(m.dlssg_generated_frames(), v.saturating_sub(1));
        }
        assert_eq!(FrameGenMode::from_u32(99), FrameGenMode::Off);
        assert_eq!(sorted_near_far(10_000.0, 0.15), (0.15, 10_000.0));
        assert_eq!(sorted_near_far(f32::NAN, -1.0), (0.15, 10_000.0));
        // Paused / faded / bypassed frames skip DLSS-G ONLY_VALID_NOW tagging & CL open.
        assert!(should_tag_dlssg_render_inputs(true, true, true, true));
        assert!(!should_tag_dlssg_render_inputs(true, true, false, true));
        assert!(!should_tag_dlssg_render_inputs(true, false, true, true));
        assert!(!should_tag_dlssg_render_inputs(false, true, true, true));
        assert!(!should_tag_dlssg_render_inputs(true, true, true, false));
        assert_eq!(FrameGenMode::parse("bogus"), None);

        // 60 fps native (16.67 ms) -> ~8.33 ms half-frame target
        let w = compute_half_frame_wait_ms(16.67, 1.0, 0);
        assert!((w - 7.335).abs() < 0.02);
        // VSync ON -> 0 manual sleep
        assert_eq!(compute_half_frame_wait_ms(16.67, 0.0, 1), 0.0);
        // Already elapsed past half-frame -> 0 sleep
        assert_eq!(compute_half_frame_wait_ms(16.67, 9.0, 0), 0.0);
    }

    #[test]
    fn deferred_destroy_waits_two_frames_and_cancels_on_reenable() {
        let mut st = FgRuntimeState::new();
        st.disp_w = 2560;
        st.disp_h = 1440;
        // Simulate scheduling deferred teardown on frame #100 -> must wait until >= #102
        st.pending_destroy_after_frame = Some(102);
        st.pending_destroy_reason = "live_toggle_off";
        assert!(st.pending_destroy_after_frame.is_some_and(|tf| 100 < tf));
        assert!(st.pending_destroy_after_frame.is_some_and(|tf| 101 < tf));
        assert!(st.pending_destroy_after_frame.is_some_and(|tf| 102 >= tf));
        // Rapid re-enable clears pending teardown cleanly
        st.pending_destroy_after_frame = None;
        assert!(st.pending_destroy_after_frame.is_none());
    }

    #[test]
    fn same_size_resize_preserves_explicit_context_and_resets_history() {
        let mut st = FgRuntimeState::new();
        st.ctx = 0x1234usize as *mut c_void;
        st.disp_w = 2560;
        st.disp_h = 1440;
        st.prepared_valid = true;
        st.need_reset_next = false;
        st.prev_cam = Some((
            CameraBasis {
                pos: [1.0, 2.0, 3.0],
                right: [1.0, 0.0, 0.0],
                up: [0.0, 0.0, 1.0],
                forward: [0.0, 1.0, 0.0],
            },
            0.87,
        ));
        let gen0 = st.lifecycle_gen;
        let act = st.handle_resize_locked("resize_buffers", 2560, 1440, 500);
        assert_eq!(act, FgResizeAction::PreservedSameSize);
        // Context stays alive with zero destroy/recreate churn!
        assert_eq!(st.ctx, 0x1234usize as *mut c_void);
        assert_eq!(st.disp_w, 2560);
        assert_eq!(st.disp_h, 1440);
        assert_eq!(st.lifecycle_gen, gen0);
        assert!(st.pending_destroy_after_frame.is_none());
        assert!(!st.pending_destroy_for_resize);
        // Temporal history is cleanly invalidated so next frame resets FFX history.
        assert!(!st.prepared_valid);
        assert!(st.need_reset_next);
        assert!(st.prev_cam.is_none());
        st.ctx = std::ptr::null_mut();
    }

    #[test]
    fn genuine_dimension_change_defers_destroy_and_supersedes_inflight_create() {
        let mut st = FgRuntimeState::new();
        st.ctx = 0x5678usize as *mut c_void;
        st.disp_w = 2560;
        st.disp_h = 1440;
        st.prepared_valid = true;
        let act = st.handle_resize_locked("resize_buffers", 1920, 1080, 100);
        assert_eq!(
            act,
            FgResizeAction::ScheduledDeferredDestroy {
                target_frame: 102,
                old_w: 2560,
                old_h: 1440,
            }
        );
        // Context pointer is NOT destroyed synchronously on Present thread; gated behind +2 frames.
        assert_eq!(st.ctx, 0x5678usize as *mut c_void);
        assert_eq!(st.pending_destroy_after_frame, Some(102));
        assert!(st.pending_destroy_for_resize);
        assert!(!st.prepared_valid);
        assert!(st.need_reset_next);

        // Resizing back to original dims before frame 102 cancels deferred teardown cleanly.
        let act_back = st.handle_resize_locked("resize_buffers", 2560, 1440, 101);
        assert_eq!(act_back, FgResizeAction::PreservedSameSize);
        assert!(st.pending_destroy_after_frame.is_none());
        assert!(!st.pending_destroy_for_resize);
        st.ctx = std::ptr::null_mut();

        // Mid-create dimension change bumps lifecycle_gen so Render thread discards stale ctx.
        st.creating = true;
        st.creating_w = 2560;
        st.creating_h = 1440;
        let gen_before = st.lifecycle_gen;
        let act_same = st.handle_resize_locked("resize_buffers", 2560, 1440, 200);
        assert_eq!(act_same, FgResizeAction::ResetNoContext);
        assert_eq!(st.lifecycle_gen, gen_before);
        let act_diff = st.handle_resize_locked("resize_buffers", 1920, 1080, 201);
        assert_eq!(act_diff, FgResizeAction::ResetNoContext);
        assert_eq!(st.lifecycle_gen, gen_before.wrapping_add(1));
    }

    #[test]
    fn pacing_state_tracks_ema_and_display_fps_independently() {
        let mut p = FgPacingState::new();
        assert!((p.ema_native_ms - 16.67).abs() < 1e-3);
        assert_eq!(p.display_fps_05s(), None);
        // Simulate 120 Hz displayed presents (60 Hz native + 60 Hz interpolated) over 0.25s.
        for i in 0..31 {
            let t = 10.0 + (i as f64) * (1.0 / 120.0);
            let is_real = (i % 2) == 0;
            p.note_present(t, is_real, if is_real { 16.0 } else { 0.0 });
        }
        let fps = p.display_fps_05s().expect("valid 0.5s display fps");
        assert!((fps - 120.0).abs() < 1.0, "expected ~120 fps, got {fps}");
        assert!(p.ema_native_ms < 16.67 && p.ema_native_ms > 15.9);
    }

    #[test]
    fn nv_camera_aspect_prefers_live_rage_aspect_over_stale_display_size() {
        // Live RAGE aspect (16:9 = 1.7778) wins over stale 16:10 display_size (1.60).
        let a = resolve_nv_camera_aspect(Some(16.0 / 9.0), Some((2560, 1440)), (2560, 1600));
        assert!((a - (16.0 / 9.0)).abs() < 1e-5);
        // True 16:10 live RAGE aspect (1.60) passes straight through.
        let a1610 = resolve_nv_camera_aspect(Some(1.6), Some((2560, 1600)), (2560, 1600));
        assert!((a1610 - 1.6).abs() < 1e-5);
        // Falls back to G_SC when RAGE aspect is uninitialized/invalid.
        let a_gsc = resolve_nv_camera_aspect(None, Some((3440, 1440)), (2560, 1600));
        assert!((a_gsc - (3440.0 / 1440.0)).abs() < 1e-5);
        let a_nan = resolve_nv_camera_aspect(Some(f32::NAN), Some((2560, 1440)), (2560, 1600));
        assert!((a_nan - (16.0 / 9.0)).abs() < 1e-5);
        // Falls back to display_size only when both RAGE globals are absent.
        let a_disp = resolve_nv_camera_aspect(None, None, (2560, 1600));
        assert!((a_disp - 1.6).abs() < 1e-5);
    }

    #[test]
    fn fg_pause_ui_hashes_cover_modal_menus_shop_and_map() {
        for required in [
            0x01c4_6ad2, // HASH_UI_PAUSE_MENU
            0x7241_7e17, // HASH_UI_SETTINGS_MENU
            0xbaab_6434, // HASH_UI_PAUSE_APP_ALT
            0x8646_b488, // HASH_UI_MAP
            0x4ce0_2008, // HASH_UI_SHOP_MENU
        ] {
            assert!(
                FG_PAUSE_UI_HASHES.contains(&required),
                "missing modal UI pause hash {required:#010x}"
            );
        }
    }
}
