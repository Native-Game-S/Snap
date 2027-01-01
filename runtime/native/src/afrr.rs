//! Native PC AMD FidelityFX FSR Ray Regeneration (`AFRR`, Phase 1 MVP).
//!
//! Invokes official AMD FidelityFX SDK v2.4.0 (`amd_fidelityfx_denoiser_dx12.dll` v1.2.1 via
//! `amd_fidelityfx_loader_dx12.dll`) natively on RAGE9's PC `ID3D12Device*` and Direct command
//! list, strictly targeting `FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR` (Opaque SR reflections,
//! `layer == 0`) while keeping Alpha/Glass (`layer == 1`), Water (`layer == 2`), GI ScreenProbes,
//! and RT Shadows on their verified native RAGE9 paths.
//!
//! Architecture red lines (`AGENTS.md`):
//! - **Default OFF = 0 DLL loads, 0 VRAM, 0 passes, 0 barriers, 0 regression**:
//!   `amd_fidelityfx_denoiser_dx12.dll` is NEVER loaded while `ray_regen_mode == 0`.
//!   UI availability on AMD RDNA 4 (`0x7550..=0x759F`) checks on-disk DLL presence only until
//!   explicitly enabled; non-RDNA4 GPUs, Intel, WARP, and Phase-1 NVIDIA honestly report
//!   unavailable with zero spoofing or fake outputs.
//! - **Zero runtime bridge / zero hooks / zero per-frame descriptors**:
//!   Entered strictly via build-time `pe_relinker` patches at `0x03596564` & `0x004d583c`,
//!   reading RAGE's native `sga::Image*` / `VIEW_HEAP` descriptors directly.
//! - **Legacy-barrier isolation**:
//!   All 6 guide textures passed to `ffxDispatch` live in `rr_guides.rs` (Legacy states only,
//!   never registered in RAGE's Enhanced Barrier tracker).

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::{ID3D12GraphicsCommandList, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT,
    DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R10G10B10A2_TYPELESS,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R16G16_TYPELESS,
    DXGI_FORMAT_R16_TYPELESS, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R24G8_TYPELESS,
    DXGI_FORMAT_R24_UNORM_X8_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS, DXGI_FORMAT_R32_FLOAT,
    DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R8G8B8A8_TYPELESS,
    DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows_core::Interface;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LoadLibraryW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

use crate::adapter::{VENDOR_AMD, VENDOR_NVIDIA};
use crate::framegen::{
    clamp_fov, detect_camera_discontinuity, read_rage_camera_basis, read_rage_jitter,
    read_rage_tls_slot0, sorted_near_far, CameraBasis,
};
use crate::fsr::{FfxApiHeader, FnQuery, FFX_API_RETURN_OK};
use crate::rr_guides::{self, RrPackParams, RrWritebackParams};
use crate::{descriptors, device, safety};

// =============================================================================
// Official AMD FidelityFX SDK v2.4.0 (`ffx_denoiser.h` v1.2.1) ABI Constants
// =============================================================================

const LOADER_DLL_NAME: &str = "amd_fidelityfx_loader_dx12.dll";
const DENOISER_DLL_NAME: &str = "amd_fidelityfx_denoiser_dx12.dll";

const FFX_API_CREATE_BACKEND_DX12: u64 = 0x0000_0002;
const FFX_API_EFFECT_ID_DENOISER: u64 = 0x0005_0000;
const FFX_API_CREATE_CONTEXT_DESC_TYPE_DENOISER: u64 = FFX_API_EFFECT_ID_DENOISER | 0x01;
const FFX_API_DISPATCH_DESC_TYPE_DENOISER: u64 = FFX_API_EFFECT_ID_DENOISER | 0x41;
const FFX_API_DISPATCH_DESC_TYPE_DENOISER_INDIRECT_SPECULAR: u64 = FFX_API_EFFECT_ID_DENOISER | 0x48;
const FFX_API_QUERY_DESC_TYPE_DENOISER_GPU_MEMORY_USAGE: u64 = FFX_API_EFFECT_ID_DENOISER | 0x82;

const FFX_DENOISER_VERSION: u32 = (1 << 22) | (2 << 12) | 1; // 1.2.1 = 0x0040_2001
const FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR: u32 = 1 << 5; // 0x20
const FFX_DENOISER_DISPATCH_RESET: u32 = 1 << 0;

// `ffx_api_types.h` exact enum values
const FFX_API_RESOURCE_TYPE_TEXTURE2D: u32 = 2;
const FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT: u32 = 4;
const FFX_API_SURFACE_FORMAT_R11G11B10_FLOAT: u32 = 16;
const FFX_API_SURFACE_FORMAT_R32_FLOAT: u32 = 28;
const FFX_API_RESOURCE_USAGE_READ_ONLY: u32 = 0;
const FFX_API_RESOURCE_USAGE_UAV: u32 = 2;
const FFX_API_RESOURCE_STATE_UNORDERED_ACCESS: u32 = 1 << 1; // 2
const FFX_API_RESOURCE_STATE_COMPUTE_READ: u32 = 1 << 2; // 4

// Verified RAGE9 (`game_scarlett_master.exe` v1.0.2.1) RVAs
const RVA_SR_ENABLED_A: usize = 0x0876_e10c;
const RVA_SR_ENABLED_B: usize = 0x0876_e1c0;
const RVA_SR_PINGPONG_LAYER0: usize = 0x0876_e190;
// Dense Opaque SR inputs consumed by stock `SR_TemporalResolve2` (`0x004d70a6` & `0x004d71bf`):
// RAGE9's `CS_RayBudgeting_Cull` leaves 50-90% of `0x0876e210` untraced (bit 29 in `rt_flags`);
// `CS_SpatialFilter` (`0x03597640`) reconstructs dense radiance into `0x0876e310[0]` (full render
// res, R11G11B10F) and dense hole-filled hit distance into `0x0876e880[0]` (SR res, RGBA16F).
const RVA_SR_DENSE_RAD_LAYER0: usize = 0x0876_e310; // grcRenderTarget* (full-res R11G11B10F)
const RVA_SR_DENSE_HIT_LAYER0: usize = 0x0876_e880; // grcRenderTarget* (SR-res RGBA16F, .x = signed hit dist)
const RVA_SR_RT_FLAGS_LAYER0: usize = 0x0876_e3a0; // grcRenderTarget* (R32_UINT ray owner/flags, SR grid)
const RVA_SR_OUT_UAV_LAYER0: usize = 0x0876_e8f0; // sga::ImageView*[2] (R32_UINT UAV, full render res)
const RVA_SR_CUR_NORM_ARRAY: usize = 0x0876_e980; // grcRenderTarget*[2] (full-res oct12 normal + roughness)
const RVA_DEPTH_SRV_VIEW: usize = 0x0766_5bc0; // sga::ImageView* (`fn_4e6b070`, UpscalerParams+0x08)
const RVA_GB3_VIEW: usize = 0x0918_8b58; // sga::ImageView* (GB3 dual-sqrt F0 + Coat/Wetness, GBuffer array[3])
const RVA_MV_VIEW: usize = 0x0918_8b60; // sga::ImageView* (RT4 R16G16F pixel delta MV, UpscalerParams+0x28)
// Live `ud0` (global compute group 0) bound at `0x004d5837` via `0x052d22b0 -> 0x04fa8620`
// into `sga_ctx + 0x32160`: slot `22` is `cb_exp_cur` (`ByteAddressBuffer`: Load(0)=exp_mul, Load(4)=exp_inv),
// matching `cs_temporal_resolve2_opaque_frame_stats.hlsl:183,652`.
const SGA_CTX_GLOBAL_GROUP0_OFF: usize = 0x32160;
const SR_UD0_SLOT_EXP_CB: u32 = 22;
const RVA_VP_IDX_BASE: usize = 0x0a21_0cb8;
const RVA_VP_ARRAY_BASE: usize = 0x0a94_bbb0;
const RVA_DEG_TO_RAD: usize = 0x0615_9b38;
const RVA_RAGE_POOL_COUNT: usize = 0x0a94_3ab8;
const RVA_RAGE_TRANSITION_IMG: usize = 0x04db_ce00;
const RVA_SUBCTX_FLUSH_BARRIERS: usize = 0x04e3_4010;
const RVA_SUBCTX_ENSURE_CL: usize = 0x0018_8430;
const RVA_CTX_RESTORE_STATE: usize = 0x04e8_a9e0;
const RVA_HEAP_VIEW_RAW: usize = 0x075e_7390;
const RVA_HEAP_SAMP_RAW: usize = 0x075e_73d8;

const RAGE_STATE_NON_PIXEL_SR: u16 = 0x0103;
const RAGE_STATE_UAV: u16 = 0x0105;

// =============================================================================
// Exact `#[repr(C)]` FFX Denoiser v1.2.1 ABI Structs (layout-tested below)
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfxApiDimensions2D {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

impl FfxApiResource {
    const fn zeroed() -> Self {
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

    fn tex2d(resource: *mut c_void, format: u32, w: u32, h: u32, usage: u32, state: u32) -> Self {
        Self {
            resource,
            res_type: FFX_API_RESOURCE_TYPE_TEXTURE2D,
            format,
            width: w,
            height: h,
            depth: 1,
            mip_count: 1,
            flags: 0,
            usage,
            state,
            _pad: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FfxApiDenoiserSignal {
    input: FfxApiResource,
    output: FfxApiResource,
    checkerboard_origin: u32,
    _pad: u32,
}

#[repr(C)]
struct FfxCreateBackendDx12Desc {
    header: FfxApiHeader,
    device: *mut c_void,
}

#[repr(C)]
struct FfxCreateContextDescDenoiser {
    header: FfxApiHeader,
    version: u32,
    max_render_size: FfxApiDimensions2D,
    signal_flags: u32,
    checkerboard_signal_flags: u32,
    flags: u32,
}

#[repr(C)]
struct FfxDispatchDescDenoiser {
    header: FfxApiHeader,
    command_list: *mut c_void,
    linear_depth: FfxApiResource,
    motion_vectors: FfxApiResource,
    normals: FfxApiResource,
    specular_albedo: FfxApiResource,
    diffuse_albedo: FfxApiResource,
    motion_vector_scale: [f32; 3],
    jitter_offsets: [f32; 2],
    camera_position_delta: [f32; 3],
    view: [[f32; 4]; 4],
    projection: [[f32; 4]; 4],
    linear_depth_bounds: [f32; 2],
    render_size: FfxApiDimensions2D,
    frame_index: u32,
    flags: u32,
}

#[repr(C)]
struct FfxDispatchDescDenoiserIndirectSpecular {
    header: FfxApiHeader,
    signal: FfxApiDenoiserSignal,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FfxApiEffectMemoryUsage {
    total_usage_in_bytes: u64,
    aliasable_usage_in_bytes: u64,
}

#[repr(C)]
struct FfxQueryDescDenoiserGetGpuMemoryUsage {
    header: FfxApiHeader,
    device: *mut c_void,
    max_render_size: FfxApiDimensions2D,
    signal_flags: u32,
    checkerboard_signal_flags: u32,
    flags: u32,
    _pad: u32,
    gpu_memory_usage: *mut FfxApiEffectMemoryUsage,
}

type FnCreate = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const c_void) -> u32;
type FnDestroy = unsafe extern "system" fn(*mut *mut c_void, *const c_void) -> u32;
type FnDispatch = unsafe extern "system" fn(*mut *mut c_void, *const FfxApiHeader) -> u32;

struct AfrrDll {
    _hmod: HMODULE,
    create: FnCreate,
    destroy: FnDestroy,
    dispatch: FnDispatch,
    query: FnQuery,
}
unsafe impl Send for AfrrDll {}
unsafe impl Sync for AfrrDll {}

// =============================================================================
// Zero-DLL-Load Capability Probe & UI Status Snapshot
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RayRegenStatus {
    pub available: bool,
    /// `0 = None`, `1 = AMD FSR Ray Regeneration`, `2 = NVIDIA DLSS Ray Reconstruction`
    pub vendor: u8,
    /// `0 = OK`, `1 = MissingDll`, `2 = Warp`, `3 = UnsupportedGpu`, `4 = DriverTooOld`, `5 = Phase2Pending`, `6 = GiLow`
    pub unavail_reason: u8,
    pub ver_str: String,
}

/// Runtime failure code latched only after user explicitly enables AFRR (`0` = ok/unprobed, `4` = driver/init failed).
static RUNTIME_UNAVAIL_REASON: AtomicU8 = AtomicU8::new(0);
static DETECTED_VER: OnceLock<String> = OnceLock::new();
static AFRR_DLL: OnceLock<Option<AfrrDll>> = OnceLock::new();

/// Active flag read by `0x03596564` (`SR_SpatialFilter`) — set to `1` only after AFRR has
/// successfully initialized and dispatched, immediately cleared to `0` on disable/fallback/reset.
static AFRR_LIVE_ACTIVE: AtomicU32 = AtomicU32::new(0);
static DISPATCH_OK: AtomicU64 = AtomicU64::new(0);
static DISPATCH_ERR: AtomicU64 = AtomicU64::new(0);
static FIRST_ERR_CODE: AtomicU32 = AtomicU32::new(0);
static FIRST_MISSING_LOGGED: AtomicU8 = AtomicU8::new(0);
static REPORTED_VRAM_TOTAL: AtomicU64 = AtomicU64::new(0);
static REPORTED_VRAM_ALIAS: AtomicU64 = AtomicU64::new(0);

/// Pure helper classifying AMD RDNA 4 GPUs (RX 9000 / Radeon AI PRO R9000 series) from PCI ID & name.
pub fn is_rdna4_gpu(vendor_id: u32, device_id: u32, adapter_name: &str) -> bool {
    if vendor_id != VENDOR_AMD {
        return false;
    }
    if (0x7550..=0x759F).contains(&device_id) {
        return true;
    }
    let up = adapter_name.to_ascii_uppercase();
    up.contains("RX 90") || up.contains("R9700") || up.contains("R9600")
}

fn candidate_search_dirs() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("GTA6_FSR_DLL_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            if matches!(t.to_ascii_lowercase().as_str(), "none" | "off" | "0" | "disabled") {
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
    push_unique(PathBuf::from(r"redist\ffx"));
    push_unique(PathBuf::from(r"redist\fsr"));
    push_unique(PathBuf::from("."));
    dirs
}

/// Checks on-disk presence of BOTH `amd_fidelityfx_loader_dx12.dll` and `amd_fidelityfx_denoiser_dx12.dll`
/// in the same directory WITHOUT calling `LoadLibrary`.
fn find_loader_with_denoiser_on_disk() -> Option<PathBuf> {
    for dir in candidate_search_dirs() {
        let loader = dir.join(LOADER_DLL_NAME);
        let denoiser = dir.join(DENOISER_DLL_NAME);
        if loader.is_file() && denoiser.is_file() {
            return Some(loader);
        }
    }
    None
}

/// Zero-DLL-load capability snapshot for UI & `pc_settings` validation.
pub fn status_snapshot() -> RayRegenStatus {
    let Some(g) = device::try_gpu() else {
        return RayRegenStatus {
            available: false,
            vendor: 0,
            unavail_reason: 3,
            ver_str: String::new(),
        };
    };
    if g.caps.is_warp {
        return RayRegenStatus {
            available: false,
            vendor: 0,
            unavail_reason: 2,
            ver_str: String::new(),
        };
    }
    let vendor = g.caps.effective_vendor_id();
    if vendor == VENDOR_AMD {
        if !is_rdna4_gpu(vendor, g.caps.device_id, &g.caps.name) {
            return RayRegenStatus {
                available: false,
                vendor: 1,
                unavail_reason: 3,
                ver_str: String::new(),
            };
        }
        if find_loader_with_denoiser_on_disk().is_none() {
            return RayRegenStatus {
                available: false,
                vendor: 1,
                unavail_reason: 1,
                ver_str: String::new(),
            };
        }
        let rt_fail = RUNTIME_UNAVAIL_REASON.load(Ordering::Acquire);
        if rt_fail != 0 {
            return RayRegenStatus {
                available: false,
                vendor: 1,
                unavail_reason: rt_fail,
                ver_str: String::new(),
            };
        }
        let ver = DETECTED_VER
            .get()
            .cloned()
            .unwrap_or_else(|| "1.2.1".to_string());
        return RayRegenStatus {
            available: true,
            vendor: 1,
            unavail_reason: 0,
            ver_str: ver,
        };
    }
    if vendor == VENDOR_NVIDIA {
        // Phase 2 NDRR (`sl.dlss_d.dll` + optional launcher `nvngx_dlssd.dll`) not yet wired in Phase 1.
        return RayRegenStatus {
            available: false,
            vendor: 2,
            unavail_reason: 5,
            ver_str: String::new(),
        };
    }
    RayRegenStatus {
        available: false,
        vendor: 0,
        unavail_reason: 3,
        ver_str: String::new(),
    }
}

pub fn selectable() -> (bool, u8) {
    let s = status_snapshot();
    (s.available, s.unavail_reason)
}

unsafe fn load_loader_dll(path: &Path) -> Option<AfrrDll> {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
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
        safety::log_line(&format!("[NativeAFRR] LoadLibraryExW failed for {clean}"));
        return None;
    }
    let (c, d, dp, q) = unsafe {
        (
            GetProcAddress(hmod, b"ffxCreateContext\0".as_ptr()),
            GetProcAddress(hmod, b"ffxDestroyContext\0".as_ptr()),
            GetProcAddress(hmod, b"ffxDispatch\0".as_ptr()),
            GetProcAddress(hmod, b"ffxQuery\0".as_ptr()),
        )
    };
    if let (Some(c), Some(d), Some(dp), Some(q)) = (c, d, dp, q) {
        safety::log_line(&format!(
            "[NativeAFRR] lazily loaded official FFX SDK 2.4 loader (+ sibling {DENOISER_DLL_NAME}): {clean}"
        ));
        return Some(AfrrDll {
            _hmod: hmod,
            create: unsafe { std::mem::transmute::<_, FnCreate>(c) },
            destroy: unsafe { std::mem::transmute::<_, FnDestroy>(d) },
            dispatch: unsafe { std::mem::transmute::<_, FnDispatch>(dp) },
            query: unsafe { std::mem::transmute::<_, FnQuery>(q) },
        });
    }
    unsafe { FreeLibrary(hmod) };
    safety::log_line(&format!("[NativeAFRR] {clean} missing required ffx* exports"));
    None
}

fn afrr_dll() -> Option<&'static AfrrDll> {
    AFRR_DLL
        .get_or_init(|| {
            let loader = find_loader_with_denoiser_on_disk()?;
            let dll = unsafe { load_loader_dll(&loader) }?;
            let (_, ver_name) = crate::fsr::query_ffx_top_version(
                dll.query,
                FFX_API_CREATE_CONTEXT_DESC_TYPE_DENOISER,
                "[NativeAFRR]",
            )?;
            if ver_name.is_empty() {
                safety::log_line(
                    "[NativeAFRR] ffxQuery(GETVERSIONS, DENOISER) returned 0 providers — driver too old or unsupported GPU; falling back to stock SR",
                );
                RUNTIME_UNAVAIL_REASON.store(4, Ordering::Release);
                return None;
            }
            let _ = DETECTED_VER.set(ver_name);
            Some(dll)
        })
        .as_ref()
}

// =============================================================================
// Mathematical Helpers (Row-Major Row-Vector View & Projection Matrices)
// =============================================================================

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Row-major row-vector world-to-view matrix (`v_view = v_world * M`, `+Z` forward),
/// matching `ffx_denoiser.h:265-286` and `denoising.md`.
pub(crate) fn build_view_matrix_row_major(cam: &CameraBasis) -> [[f32; 4]; 4] {
    let r = cam.right;
    let u = cam.up;
    let f = cam.forward;
    let p = cam.pos;
    [
        [r[0], u[0], f[0], 0.0],
        [r[1], u[1], f[1], 0.0],
        [r[2], u[2], f[2], 0.0],
        [-dot3(p, r), -dot3(p, u), -dot3(p, f), 1.0],
    ]
}

/// Row-major row-vector unjittered reversed-Z projection matrix (`v_clip = v_view * M`, `+Z` forward),
/// matching `streamline.rs:1986-1994` (`clip.w = +v_view.z`, near -> 1, far -> 0).
pub(crate) fn build_proj_matrix_row_major(
    fov_y: f32,
    aspect: f32,
    near: f32,
    far: f32,
) -> [[f32; 4]; 4] {
    let sy = 1.0 / (fov_y * 0.5).tan();
    let sx = sy / aspect.max(0.1);
    let d = (far - near).max(0.01);
    let a = -near / d;
    let b = (far * near) / d;
    [
        [sx, 0.0, 0.0, 0.0],
        [0.0, sy, 0.0, 0.0],
        [0.0, 0.0, a, 1.0],
        [0.0, 0.0, b, 0.0],
    ]
}

// =============================================================================
// Live AFRR Context State & GPU-Drain-Safe Lifecycle
// =============================================================================

struct AfrrLiveState {
    ctx: *mut c_void,
    max_w: u32,
    max_h: u32,
    frame_index: u32,
    prev_cam: Option<(CameraBasis, f32)>,
    force_reset_next: bool,
}
unsafe impl Send for AfrrLiveState {}

static LIVE_STATE: Mutex<AfrrLiveState> = Mutex::new(AfrrLiveState {
    ctx: std::ptr::null_mut(),
    max_w: 0,
    max_h: 0,
    frame_index: 0,
    prev_cam: None,
    force_reset_next: true,
});

fn drain_direct_queue_for_teardown() {
    if safety::is_submission_frozen() || device::try_gpu().is_none() {
        return;
    }
    let fv = device::signal_main_fence();
    if fv > 0 {
        let _ = device::wait_queue_fence_inner(0, fv, false);
    }
}

fn destroy_context_locked(st: &mut AfrrLiveState, reason: &str) {
    AFRR_LIVE_ACTIVE.store(0, Ordering::Release);
    if !st.ctx.is_null() {
        drain_direct_queue_for_teardown();
        if let Some(dll) = AFRR_DLL.get().and_then(|o| o.as_ref()) {
            let rc = unsafe { (dll.destroy)(&mut st.ctx, std::ptr::null()) };
            safety::log_line(&format!(
                "[NativeAFRR] ffxDestroyContext({reason}): rc={rc} prev_res={}x{}",
                st.max_w, st.max_h
            ));
        }
        st.ctx = std::ptr::null_mut();
    }
    st.max_w = 0;
    st.max_h = 0;
    st.prev_cam = None;
    st.force_reset_next = true;
    REPORTED_VRAM_TOTAL.store(0, Ordering::Release);
    REPORTED_VRAM_ALIAS.store(0, Ordering::Release);
    rr_guides::destroy_after_gpu_drain();
}

/// Called from `pc_settings::reset_with_render_thread_drained` (after RAGE flushes render thread)
/// and on live settings toggle / swapchain teardown. Strictly drains GPU before freeing context + guides.
pub fn on_device_reset() {
    let mut st = LIVE_STATE.lock();
    if !st.ctx.is_null() || rr_guides::allocated_vram_bytes() != 0 {
        destroy_context_locked(&mut st, "device_reset");
    } else {
        st.prev_cam = None;
        st.force_reset_next = true;
    }
}

/// Called when user toggles `ray_regen_mode` live in PC Settings UI.
pub fn set_live_requested(enabled: bool) {
    if !enabled {
        AFRR_LIVE_ACTIVE.store(0, Ordering::Release);
    }
    let mut st = LIVE_STATE.lock();
    st.force_reset_next = true;
}

pub fn log_summary() {
    let ok = DISPATCH_OK.load(Ordering::Relaxed);
    let err = DISPATCH_ERR.load(Ordering::Relaxed);
    if ok == 0 && err == 0 && !crate::pc_settings::ray_regen_requested() {
        return;
    }
    let tot_mb = REPORTED_VRAM_TOTAL.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let alias_mb = REPORTED_VRAM_ALIAS.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let guide_mb = rr_guides::allocated_vram_bytes() as f64 / (1024.0 * 1024.0);
    safety::log_line(&format!(
        "[NativeAFRR] summary: req={} live={} dispatch_ok={ok} dispatch_err={err} first_err={} ffx_vram={tot_mb:.1}MiB(alias={alias_mb:.1}MiB) guides_vram={guide_mb:.1}MiB",
        crate::pc_settings::ray_regen_requested(),
        AFRR_LIVE_ACTIVE.load(Ordering::Relaxed),
        FIRST_ERR_CODE.load(Ordering::Relaxed),
    ));
}

// =============================================================================
// RAGE9 Native Resource & Camera Helpers (Zero Translation, Zero Alloc)
// =============================================================================

struct RageTexInfo {
    img: *mut u8,
    subres_6b: [u8; 6],
    slot: u32,
    w: u32,
    h: u32,
    dxgi_fmt: i32,
}

#[inline]
fn map_srv_format_for_resource(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt {
        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
            DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
        }
        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT => {
            DXGI_FORMAT_R24_UNORM_X8_TYPELESS
        }
        DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_D16_UNORM => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        other => other,
    }
}

unsafe fn read_rt_default_srv(rt_ptr: *const u8) -> Option<RageTexInfo> {
    if (rt_ptr as usize) < 0x10000 {
        return None;
    }
    unsafe {
        let img = *(rt_ptr.add(0x08) as *const *mut u8);
        if (img as usize) < 0x10000 {
            return None;
        }
        let srv = *(img.add(0x28) as *const *const u8);
        if (srv as usize) < 0x10000 {
            return None;
        }
        let handle = *(srv.add(0x18) as *const u64);
        let slot = descriptors::persistent_srv_slot(handle)?;
        let w = u32::from(*(img.add(0x38) as *const u16));
        let h = u32::from(*(img.add(0x3a) as *const u16));
        if w == 0 || h == 0 {
            return None;
        }
        let mut subres = [0u8; 6];
        std::ptr::copy_nonoverlapping(rt_ptr.add(0x18), subres.as_mut_ptr(), 6);
        let res_raw = *(img.add(0x20) as *const *mut c_void);
        let dxgi_fmt = if (res_raw as usize) >= 0x10000 {
            <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw)
                .map_or(0, |r| r.GetDesc().Format.0)
        } else {
            0
        };
        Some(RageTexInfo {
            img,
            subres_6b: subres,
            slot,
            w,
            h,
            dxgi_fmt,
        })
    }
}

unsafe fn read_view_info(view_ptr: *const u8) -> Option<RageTexInfo> {
    if (view_ptr as usize) < 0x10000 {
        return None;
    }
    unsafe {
        let img = *(view_ptr.add(0x08) as *const *mut u8);
        if (img as usize) < 0x10000 {
            return None;
        }
        let handle = *(view_ptr.add(0x18) as *const u64);
        let slot = descriptors::persistent_srv_slot(handle)?;
        let w = u32::from(*(img.add(0x38) as *const u16));
        let h = u32::from(*(img.add(0x3a) as *const u16));
        if w == 0 || h == 0 {
            return None;
        }
        let mut subres = [0u8; 6];
        std::ptr::copy_nonoverlapping(view_ptr.add(0x12), subres.as_mut_ptr(), 6);
        let res_raw = *(img.add(0x20) as *const *mut c_void);
        let dxgi_fmt = if (res_raw as usize) >= 0x10000 {
            <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw)
                .map_or(0, |r| r.GetDesc().Format.0)
        } else {
            0
        };
        Some(RageTexInfo {
            img,
            subres_6b: subres,
            slot,
            w,
            h,
            dxgi_fmt,
        })
    }
}

/// Reads a native RAGE `sga::ImageView*` (`depth`, `mv`, `gb3`), using its persistent `HEAP0`
/// slot when available or caching a persistent SRV over its underlying `ID3D12Resource*`
/// (`*(img + 0x20)`) inside the reserved `VIEW_HEAP` RR tail (0 per-frame descriptors).
unsafe fn read_view_or_native_srv(
    g: &device::NativeGpu,
    view_ptr: *const u8,
    rr_srv_idx: usize,
) -> Option<RageTexInfo> {
    if (view_ptr as usize) < 0x10000 {
        return None;
    }
    unsafe {
        let img = *(view_ptr.add(0x08) as *const *mut u8);
        if (img as usize) < 0x10000 {
            return None;
        }
        let w = u32::from(*(img.add(0x38) as *const u16));
        let h = u32::from(*(img.add(0x3a) as *const u16));
        if w == 0 || h == 0 {
            return None;
        }
        let mut subres = [0u8; 6];
        std::ptr::copy_nonoverlapping(view_ptr.add(0x12), subres.as_mut_ptr(), 6);

        let res_raw = *(img.add(0x20) as *const *mut c_void);
        let handle = *(view_ptr.add(0x18) as *const u64);
        let (dxgi_fmt, slot) = if let Some(s) = descriptors::persistent_srv_slot(handle) {
            let f = if (res_raw as usize) >= 0x10000 {
                <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw)
                    .map_or(0, |r| map_srv_format_for_resource(r.GetDesc().Format).0)
            } else {
                0
            };
            (f, s)
        } else {
            if (res_raw as usize) < 0x10000 {
                return None;
            }
            let res = <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw)?;
            let srv_fmt = map_srv_format_for_resource(res.GetDesc().Format);
            let s = descriptors::ensure_rr_srv_slot(g, rr_srv_idx, srv_fmt, res)?;
            (srv_fmt.0, s)
        };
        Some(RageTexInfo {
            img,
            subres_6b: subres,
            slot,
            w,
            h,
            dxgi_fmt,
        })
    }
}

unsafe fn read_exp_cb_slot(sga_ctx: *mut u8) -> Option<u32> {
    if (sga_ctx as usize) < 0x10000 {
        return None;
    }
    unsafe {
        let ud0_gpu = *(sga_ctx.add(SGA_CTX_GLOBAL_GROUP0_OFF) as *const u64);
        let ud0_base = descriptors::global_gpu_slot(ud0_gpu)?;
        ud0_base.checked_add(SR_UD0_SLOT_EXP_CB)
    }
}

fn diag_bypass_ffx_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("GTA6_DIAG_AFRR_BYPASS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    })
}

unsafe fn transition_rage_img(
    base: usize,
    sga_ctx: *mut u8,
    is_write: u8,
    img: *mut u8,
    subres: &[u8; 6],
    rage_state: u16,
) {
    unsafe {
        let tid = *(img.add(0x12) as *const u16);
        let limit = *((base + RVA_RAGE_POOL_COUNT) as *const u16);
        if tid.wrapping_sub(1) < limit {
            *sga_ctx.add(0x121a4) = 1;
            let f: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const u8, u16) =
                std::mem::transmute(base + RVA_RAGE_TRANSITION_IMG);
            f(sga_ctx, is_write, img, subres.as_ptr(), rage_state);
        }
    }
}

unsafe fn read_current_viewport_proj(base: usize, tls0: *mut u8) -> (f32, f32, f32) {
    if base == 0 || tls0.is_null() {
        return (0.15, 10_000.0, 0.8726646);
    }
    unsafe {
        let flags = *(tls0.add(0x12d8) as *const u32);
        let off = if (flags & 0x26) != 0 { 0x5c } else { 0x58 };
        let vp_idx = *((base + RVA_VP_IDX_BASE + off) as *const i32);
        if !(0..=15).contains(&vp_idx) {
            return (0.15, 10_000.0, 0.8726646);
        }
        let vp = (base + RVA_VP_ARRAY_BASE + (vp_idx as usize) * 0x730) as *const u8;
        let c0 = *(vp.add(0x6d0) as *const f32);
        let c1 = *(vp.add(0x6d4) as *const f32);
        let fov_deg = *(vp.add(0x6d8) as *const f32);
        let deg2rad = *((base + RVA_DEG_TO_RAD) as *const f32);
        let (near, far) = sorted_near_far(c0, c1);
        let fov_rad = clamp_fov(fov_deg * deg2rad);
        (near, far, fov_rad)
    }
}

unsafe fn bind_rage_heaps(base: usize, cl: &ID3D12GraphicsCommandList) -> bool {
    unsafe {
        let vh = *((base + RVA_HEAP_VIEW_RAW) as *const *mut c_void);
        let sh = *((base + RVA_HEAP_SAMP_RAW) as *const *mut c_void);
        if vh.is_null() || sh.is_null() {
            return false;
        }
        let heaps = [vh, sh];
        (Interface::vtable(cl).SetDescriptorHeaps)(cl.as_raw(), 2, heaps.as_ptr());
        true
    }
}

// =============================================================================
// Build-Time EXE Exports (`pe_relinker` sites `0x03596564` & `0x004d583c`)
// =============================================================================

/// Called from `SR_SpatialFilter` (`0x03596564`) ONLY for Opaque (`layer == 0`).
/// Phase 1 keeps `SR_SpatialFilter` running so RAGE9's sparse ray-budgeting (`CS_RayBudgeting_Cull`,
/// bit 29 of `0x0876e3a0`) reconstructs dense radiance (`0x0876e310[0]`) & hit distance
/// (`0x0876e880[0]`) with zero missing chrome/interior reflections; Phase 3 raw-ray dual PSOs
/// will enable skipping `SR_SpatialFilter` once every SR pixel traces a stochastic ray.
#[inline]
pub fn is_active() -> u32 {
    0
}

/// Called from `SR_Denoise_Orchestrator` (`0x004d583c`) ONLY for Opaque (`layer == 0`).
/// Returns `1` when AFRR succeeded and wrote `0x0876e8f0[0][pp]` + transitioned it to `0x103`;
/// returns `0` when OFF, unavailable, `gi == 0`, or on any error (seamlessly running stock SR).
pub unsafe fn try_dispatch(sga_ctx: *mut u8) -> u32 {
    // 1. Strict 0-cost OFF fast path (1 atomic load, 0 DLL load, 0 VRAM, 0 barriers!)
    if !crate::pc_settings::ray_regen_requested() {
        if AFRR_LIVE_ACTIVE.load(Ordering::Relaxed) != 0 {
            on_device_reset();
        }
        return 0;
    }
    if sga_ctx.is_null() {
        return 0;
    }
    let Some(g) = device::try_gpu() else {
        return 0;
    };
    if g.caps.is_warp || !is_rdna4_gpu(g.caps.effective_vendor_id(), g.caps.device_id, &g.caps.name)
    {
        return 0;
    }
    if RUNTIME_UNAVAIL_REASON.load(Ordering::Acquire) != 0 {
        return 0;
    }
    let base = crate::big0::exe_base();
    if base == 0 {
        return 0;
    }

    // 2. Verify RAGE Opaque SR is active this frame (`gi >= 1`)
    unsafe {
        if *((base + RVA_SR_ENABLED_A) as *const u8) != 1
            || *((base + RVA_SR_ENABLED_B) as *const u8) != 1
        {
            return 0;
        }
    }

    let Some(dll) = afrr_dll() else {
        return 0;
    };
    let Some(pipes) = rr_guides::pipelines() else {
        return 0;
    };

    // 3. Read native RAGE resource pointers & descriptor slots (0 allocations, 0 per-frame descriptors)
    let pp = unsafe { *((base + RVA_SR_PINGPONG_LAYER0) as *const u32) };
    if pp > 1 {
        return 0;
    }
    let pp_idx = pp as usize;
    let (dst_uav, rt_rad, ray_hit, rt_flags, cur_norm, depth_srv, mv_srv, gb3_opt, exp_slot_opt) = unsafe {
        let p_dst = *((base + RVA_SR_OUT_UAV_LAYER0 + pp_idx * 8) as *const *const u8);
        let p_rad = *((base + RVA_SR_DENSE_RAD_LAYER0) as *const *const u8);
        let p_hit = *((base + RVA_SR_DENSE_HIT_LAYER0) as *const *const u8);
        let p_flg = *((base + RVA_SR_RT_FLAGS_LAYER0) as *const *const u8);
        let p_nrm = *((base + RVA_SR_CUR_NORM_ARRAY + pp_idx * 8) as *const *const u8);
        let p_dep = *((base + RVA_DEPTH_SRV_VIEW) as *const *const u8);
        let p_mv = *((base + RVA_MV_VIEW) as *const *const u8);
        let p_gb3 = *((base + RVA_GB3_VIEW) as *const *const u8);

        let dst_uav = read_view_info(p_dst);
        let rt_rad = read_rt_default_srv(p_rad);
        let ray_hit = read_rt_default_srv(p_hit);
        let rt_flags = read_rt_default_srv(p_flg);
        let cur_norm = read_rt_default_srv(p_nrm);
        let depth_srv = read_view_or_native_srv(g, p_dep, 4);
        let mv_srv = read_view_or_native_srv(g, p_mv, 5);
        let gb3_opt = read_view_or_native_srv(g, p_gb3, 6).filter(|x| {
            // Only bind GB3 if float/unorm color format (exclude uint/depth)
            matches!(x.dxgi_fmt, 2 | 10 | 11 | 24 | 26 | 28 | 29 | 87)
        });
        let exp_slot_opt = read_exp_cb_slot(sga_ctx);

        let (Some(dst_uav), Some(rt_rad), Some(ray_hit), Some(rt_flags), Some(cur_norm), Some(depth_srv), Some(mv_srv)) =
            (dst_uav, rt_rad, ray_hit, rt_flags, cur_norm, depth_srv, mv_srv)
        else {
            if FIRST_MISSING_LOGGED.swap(1, Ordering::Relaxed) == 0 {
                safety::log_line(&format!(
                    "[NativeAFRR] WARN: first fallback missing RAGE resource (pp={pp}): dst={:#x}({}) rad={:#x}({}) hit={:#x}({}) flg={:#x}({}) nrm={:#x}({}) dep={:#x}({}) mv={:#x}({}) gb3={:#x}({}) exp={}",
                    p_dst as usize, read_view_info(p_dst).is_some(),
                    p_rad as usize, read_rt_default_srv(p_rad).is_some(),
                    p_hit as usize, read_rt_default_srv(p_hit).is_some(),
                    p_flg as usize, read_rt_default_srv(p_flg).is_some(),
                    p_nrm as usize, read_rt_default_srv(p_nrm).is_some(),
                    p_dep as usize, read_view_or_native_srv(g, p_dep, 4).is_some(),
                    p_mv as usize, read_view_or_native_srv(g, p_mv, 5).is_some(),
                    p_gb3 as usize, gb3_opt.is_some(),
                    exp_slot_opt.is_some(),
                ));
            }
            return 0;
        };
        (dst_uav, rt_rad, ray_hit, rt_flags, cur_norm, depth_srv, mv_srv, gb3_opt, exp_slot_opt)
    };

    let (full_w, full_h) = (dst_uav.w, dst_uav.h);
    let (sr_w, sr_h) = (rt_flags.w, rt_flags.h);
    if full_w < 320 || full_h < 180 || sr_w < 160 || sr_h < 90 {
        return 0;
    }

    // 4. Read exact current-frame camera basis, near/far/fov, jitter
    let tls0 = unsafe { read_rage_tls_slot0() };
    let Some(cam) = (unsafe { read_rage_camera_basis(base) }) else {
        return 0;
    };
    let (cam_near, cam_far, fov_y) = unsafe { read_current_viewport_proj(base, tls0) };
    let jitter = unsafe { read_rage_jitter(base, tls0) };
    let aspect = (full_w as f32) / (full_h.max(1) as f32);

    // 5. Ensure AFRR FFX context matches `(sr_w, sr_h)` & compute camera delta / reset
    let mut st = LIVE_STATE.lock();
    if st.ctx.is_null() || st.max_w != sr_w || st.max_h != sr_h {
        if !st.ctx.is_null() {
            destroy_context_locked(&mut st, "resize");
        }
        let mut backend_desc = FfxCreateBackendDx12Desc {
            header: FfxApiHeader {
                r#type: FFX_API_CREATE_BACKEND_DX12,
                p_next: std::ptr::null_mut(),
            },
            device: g.device.as_raw(),
        };
        let mut create_desc = FfxCreateContextDescDenoiser {
            header: FfxApiHeader {
                r#type: FFX_API_CREATE_CONTEXT_DESC_TYPE_DENOISER,
                p_next: &mut backend_desc.header,
            },
            version: FFX_DENOISER_VERSION,
            max_render_size: FfxApiDimensions2D {
                width: sr_w,
                height: sr_h,
            },
            signal_flags: FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR,
            checkerboard_signal_flags: 0,
            flags: 0,
        };
        let mut new_ctx: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { (dll.create)(&mut new_ctx, &mut create_desc.header, std::ptr::null()) };
        if rc != FFX_API_RETURN_OK || new_ctx.is_null() {
            safety::log_line(&format!(
                "[NativeAFRR] ffxCreateContext(INDIRECT_SPECULAR, {sr_w}x{sr_h}) failed: rc={rc} -> disabling AFRR"
            ));
            RUNTIME_UNAVAIL_REASON.store(4, Ordering::Release);
            AFRR_LIVE_ACTIVE.store(0, Ordering::Release);
            return 0;
        }
        // Query official GPU VRAM usage for telemetry
        let mut mem_usage = FfxApiEffectMemoryUsage::default();
        let mut q_mem = FfxQueryDescDenoiserGetGpuMemoryUsage {
            header: FfxApiHeader {
                r#type: FFX_API_QUERY_DESC_TYPE_DENOISER_GPU_MEMORY_USAGE,
                p_next: std::ptr::null_mut(),
            },
            device: g.device.as_raw(),
            max_render_size: FfxApiDimensions2D {
                width: sr_w,
                height: sr_h,
            },
            signal_flags: FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR,
            checkerboard_signal_flags: 0,
            flags: 0,
            _pad: 0,
            gpu_memory_usage: &mut mem_usage,
        };
        let qrc = unsafe { (dll.query)(&mut new_ctx, &mut q_mem.header) };
        if qrc == FFX_API_RETURN_OK {
            REPORTED_VRAM_TOTAL.store(mem_usage.total_usage_in_bytes, Ordering::Release);
            REPORTED_VRAM_ALIAS.store(mem_usage.aliasable_usage_in_bytes, Ordering::Release);
        }
        st.ctx = new_ctx;
        st.max_w = sr_w;
        st.max_h = sr_h;
        st.frame_index = 0;
        st.prev_cam = None;
        st.force_reset_next = true;
        safety::log_line(&format!(
            "[NativeAFRR] ffxCreateContext OK: ctx={:#x} ver={} sr={sr_w}x{sr_h} full={full_w}x{full_h}(dst_fmt={}) rad={}x{}(fmt={}) hit={}x{}(fmt={}) dep={}x{}(fmt={}) mv={}x{}(fmt={}) gb3={}x{}(fmt={}) exp_slot={:?} ffx_vram={:.1}MiB(alias={:.1}MiB)",
            new_ctx as usize,
            DETECTED_VER.get().map(String::as_str).unwrap_or("?"),
            dst_uav.dxgi_fmt,
            rt_rad.w,
            rt_rad.h,
            rt_rad.dxgi_fmt,
            ray_hit.w,
            ray_hit.h,
            ray_hit.dxgi_fmt,
            depth_srv.w,
            depth_srv.h,
            depth_srv.dxgi_fmt,
            mv_srv.w,
            mv_srv.h,
            mv_srv.dxgi_fmt,
            gb3_opt.as_ref().map_or(0, |x| x.w),
            gb3_opt.as_ref().map_or(0, |x| x.h),
            gb3_opt.as_ref().map_or(0, |x| x.dxgi_fmt),
            exp_slot_opt,
            mem_usage.total_usage_in_bytes as f64 / (1024.0 * 1024.0),
            mem_usage.aliasable_usage_in_bytes as f64 / (1024.0 * 1024.0),
        ));
    }

    let cam_cut = st.prev_cam.is_none() || detect_camera_discontinuity(st.prev_cam, cam, fov_y);
    let prev_cam_basis = st.prev_cam.map(|(c, _)| c).unwrap_or(cam);
    let reset = st.force_reset_next || cam_cut;
    st.prev_cam = Some((cam, fov_y));
    st.force_reset_next = false;
    st.frame_index = st.frame_index.wrapping_add(1);
    let frame_idx = st.frame_index;
    let mut ctx_handle = st.ctx;

    // 6. Transition RAGE inputs -> NON_PIXEL_SR and destination Opaque SR target -> UAV, flush & acquire CL
    unsafe {
        transition_rage_img(base, sga_ctx, 0, rt_rad.img, &rt_rad.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        transition_rage_img(base, sga_ctx, 0, ray_hit.img, &ray_hit.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        transition_rage_img(base, sga_ctx, 0, rt_flags.img, &rt_flags.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        transition_rage_img(base, sga_ctx, 0, cur_norm.img, &cur_norm.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        transition_rage_img(base, sga_ctx, 0, depth_srv.img, &depth_srv.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        transition_rage_img(base, sga_ctx, 0, mv_srv.img, &mv_srv.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        if let Some(ref gb3) = gb3_opt {
            transition_rage_img(base, sga_ctx, 0, gb3.img, &gb3.subres_6b, RAGE_STATE_NON_PIXEL_SR);
        }
        transition_rage_img(base, sga_ctx, 1, dst_uav.img, &dst_uav.subres_6b, RAGE_STATE_UAV);

        let subctx = sga_ctx.add(0x12780);
        *sga_ctx.add(0x121a4) = 1;
        let flush_barriers: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_SUBCTX_FLUSH_BARRIERS);
        flush_barriers(subctx);
        let mut cl_raw = *(sga_ctx.add(0x127c8) as *const *mut c_void);
        if cl_raw.is_null() {
            let ensure_cl: unsafe extern "C" fn(*mut u8) =
                std::mem::transmute(base + RVA_SUBCTX_ENSURE_CL);
            ensure_cl(subctx);
            cl_raw = *(sga_ctx.add(0x127c8) as *const *mut c_void);
        }
        if cl_raw.is_null() {
            DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        let Some(cl) = <ID3D12GraphicsCommandList as Interface>::from_raw_borrowed(&cl_raw) else {
            return 0;
        };

        // 7. Execute PackGuides -> Legacy barriers -> ffxDispatch(AFRR) -> Rebind -> AfrrWriteback
        let tan_half_y = (fov_y * 0.5).tan();
        let tan_half_x = tan_half_y * aspect;
        let half_res_sr = full_w > sr_w || full_h > sr_h;
        let pack_flags = u32::from(half_res_sr)
            | (u32::from(gb3_opt.is_some()) << 1)
            | (u32::from(exp_slot_opt.is_some()) << 2)
            | (1u32 << 3) // has_rt_flags
            | (u32::from(rt_rad.w == full_w && rt_rad.h == full_h) << 4)
            | (u32::from(ray_hit.w == full_w && ray_hit.h == full_h) << 5);

        let ffx_rc = rr_guides::with_guides(g, sr_w, sr_h, |guides| {
            if !bind_rage_heaps(base, cl) {
                return u32::MAX;
            }
            let pack_params = RrPackParams {
                depth_srv: depth_srv.slot,
                norm_rough_srv: cur_norm.slot,
                gb3_srv: gb3_opt.as_ref().map_or(0, |x| x.slot),
                mv_srv: mv_srv.slot,
                rt_rad_srv: rt_rad.slot,
                ray_hit_srv: ray_hit.slot,
                rt_flags_srv: rt_flags.slot,
                exp_raw_srv: exp_slot_opt.unwrap_or(0),
                out_lin_depth_uav: guides.uav_lin_depth,
                out_mv_uav: guides.uav_mv,
                out_norm_rough_uav: guides.uav_normals,
                out_spec_albedo_uav: guides.uav_spec_albedo,
                out_spec_in_uav: guides.uav_spec_in,
                out_w: sr_w,
                out_h: sr_h,
                full_w,
                full_h,
                flags: pack_flags,
                cam_pos: cam.pos,
                cam_near,
                cam_right_scaled: [
                    cam.right[0] * tan_half_x,
                    cam.right[1] * tan_half_x,
                    cam.right[2] * tan_half_x,
                ],
                cam_far,
                cam_up_scaled: [
                    cam.up[0] * tan_half_y,
                    cam.up[1] * tan_half_y,
                    cam.up[2] * tan_half_y,
                ],
                inv_full_w: 1.0 / (full_w as f32),
                cam_fwd: cam.forward,
                inv_full_h: 1.0 / (full_h as f32),
                prev_cam_pos: prev_cam_basis.pos,
                jitter_x: jitter.0,
                prev_cam_fwd: prev_cam_basis.forward,
                jitter_y: jitter.1,
                mv_scale_xy: [1.0 / (full_w as f32), 1.0 / (full_h as f32)],
                _pad0: [0.0; 2],
            };
            cl.SetComputeRootSignature(&pipes.rs_pack);
            cl.SetPipelineState(&pipes.pso_pack);
            cl.SetComputeRoot32BitConstants(
                0,
                rr_guides::PACK_ROOT_DWORDS,
                (&pack_params as *const RrPackParams).cast(),
                0,
            );
            cl.Dispatch(sr_w.div_ceil(8), sr_h.div_ceil(8), 1);

            // Transition 5 packed guide inputs UAV -> NON_PIXEL_SR (indirect_spec_out stays UAV)
            rr_guides::transition_inputs_uav_to_srv(cl, guides);

            // Build official FFX Denoiser v1.2.1 dispatch chain
            let mut spec_desc = FfxDispatchDescDenoiserIndirectSpecular {
                header: FfxApiHeader {
                    r#type: FFX_API_DISPATCH_DESC_TYPE_DENOISER_INDIRECT_SPECULAR,
                    p_next: std::ptr::null_mut(),
                },
                signal: FfxApiDenoiserSignal {
                    input: FfxApiResource::tex2d(
                        guides.indirect_spec_in.as_raw(),
                        FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT,
                        sr_w,
                        sr_h,
                        FFX_API_RESOURCE_USAGE_READ_ONLY,
                        FFX_API_RESOURCE_STATE_COMPUTE_READ,
                    ),
                    output: FfxApiResource::tex2d(
                        guides.indirect_spec_out.as_raw(),
                        FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT,
                        sr_w,
                        sr_h,
                        FFX_API_RESOURCE_USAGE_UAV,
                        FFX_API_RESOURCE_STATE_UNORDERED_ACCESS,
                    ),
                    checkerboard_origin: 0,
                    _pad: 0,
                },
            };

            let jitter_scale_x = (sr_w as f32) / (full_w as f32);
            let jitter_scale_y = (sr_h as f32) / (full_h as f32);
            let disp_desc = FfxDispatchDescDenoiser {
                header: FfxApiHeader {
                    r#type: FFX_API_DISPATCH_DESC_TYPE_DENOISER,
                    p_next: &mut spec_desc.header,
                },
                command_list: cl_raw,
                linear_depth: FfxApiResource::tex2d(
                    guides.linear_depth.as_raw(),
                    FFX_API_SURFACE_FORMAT_R32_FLOAT,
                    sr_w,
                    sr_h,
                    FFX_API_RESOURCE_USAGE_READ_ONLY,
                    FFX_API_RESOURCE_STATE_COMPUTE_READ,
                ),
                motion_vectors: FfxApiResource::tex2d(
                    guides.motion_vectors.as_raw(),
                    FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT,
                    sr_w,
                    sr_h,
                    FFX_API_RESOURCE_USAGE_READ_ONLY,
                    FFX_API_RESOURCE_STATE_COMPUTE_READ,
                ),
                normals: FfxApiResource::tex2d(
                    guides.normals.as_raw(),
                    FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT,
                    sr_w,
                    sr_h,
                    FFX_API_RESOURCE_USAGE_READ_ONLY,
                    FFX_API_RESOURCE_STATE_COMPUTE_READ,
                ),
                specular_albedo: FfxApiResource::tex2d(
                    guides.specular_albedo.as_raw(),
                    FFX_API_SURFACE_FORMAT_R11G11B10_FLOAT,
                    sr_w,
                    sr_h,
                    FFX_API_RESOURCE_USAGE_READ_ONLY,
                    FFX_API_RESOURCE_STATE_COMPUTE_READ,
                ),
                diffuse_albedo: FfxApiResource::zeroed(),
                motion_vector_scale: [1.0, 1.0, 1.0],
                jitter_offsets: [jitter.0 * jitter_scale_x, jitter.1 * jitter_scale_y],
                camera_position_delta: [
                    prev_cam_basis.pos[0] - cam.pos[0],
                    prev_cam_basis.pos[1] - cam.pos[1],
                    prev_cam_basis.pos[2] - cam.pos[2],
                ],
                view: build_view_matrix_row_major(&cam),
                projection: build_proj_matrix_row_major(fov_y, aspect, cam_near, cam_far),
                linear_depth_bounds: [cam_near * 0.5, cam_far * 0.9],
                render_size: FfxApiDimensions2D {
                    width: sr_w,
                    height: sr_h,
                },
                frame_index: frame_idx,
                flags: if reset { FFX_DENOISER_DISPATCH_RESET } else { 0 },
            };

            let bypass_ffx = diag_bypass_ffx_enabled();
            let rc = if bypass_ffx {
                FFX_API_RETURN_OK
            } else {
                (dll.dispatch)(&mut ctx_handle, &disp_desc.header)
            };

            // Rebind RAGE descriptor heaps immediately (ffxDispatch overwrites them!)
            let _ = bind_rage_heaps(base, cl);
            rr_guides::transition_out_uav_to_srv(cl, guides);

            if rc == FFX_API_RETURN_OK {
                // `0x0876e8c0[0][pp]` is R9G9B9E5_SHAREDEXP (67) aliased to R32_UINT (42) on Xbox/PC;
                // dynamically select RWTexture2D<float4> only if engine ever allocates a float format.
                let dst_is_float4 = matches!(dst_uav.dxgi_fmt, 2 | 10 | 26);
                let wb_params = RrWritebackParams {
                    wb_afrr_out_srv: if bypass_ffx { guides.srv_spec_in } else { guides.srv_spec_out },
                    wb_sr_depth_srv: guides.srv_lin_depth,
                    wb_sr_norm_srv: guides.srv_normals,
                    wb_full_depth_srv: depth_srv.slot,
                    wb_full_norm_srv: cur_norm.slot,
                    wb_exp_raw_srv: exp_slot_opt.unwrap_or(0),
                    wb_dst_r9_uav: dst_uav.slot,
                    wb_full_w: full_w,
                    wb_full_h: full_h,
                    wb_sr_w: sr_w,
                    wb_sr_h: sr_h,
                    wb_flags: u32::from(half_res_sr)
                        | (u32::from(exp_slot_opt.is_some()) << 1)
                        | (u32::from(dst_is_float4) << 2),
                    wb_cam_near: cam_near,
                    wb_cam_far: cam_far,
                    wb_pad0: 0.0,
                    wb_pad1: 0.0,
                };
                cl.SetComputeRootSignature(&pipes.rs_writeback);
                cl.SetPipelineState(&pipes.pso_writeback);
                cl.SetComputeRoot32BitConstants(
                    0,
                    rr_guides::WRITEBACK_ROOT_DWORDS,
                    (&wb_params as *const RrWritebackParams).cast(),
                    0,
                );
                cl.Dispatch(full_w.div_ceil(8), full_h.div_ceil(8), 1);
            }

            // Transition all 6 Legacy-isolated guide textures back to UAV for next frame
            rr_guides::transition_all_srv_to_uav(cl, guides);
            rc
        });

        // 8. Restore RAGE command list state & transition destination Opaque SR target -> NON_PIXEL_SR
        let restore: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_CTX_RESTORE_STATE);
        restore(sga_ctx);
        *sga_ctx.add(0x32148).cast::<u64>() = 0;
        *sga_ctx.add(0x32150).cast::<u64>() = 0;
        crate::cmdlist::invalidate_cl_pipeline_cache(cl_raw);

        let rc = ffx_rc.unwrap_or(u32::MAX);
        if rc == FFX_API_RETURN_OK {
            transition_rage_img(base, sga_ctx, 1, dst_uav.img, &dst_uav.subres_6b, RAGE_STATE_NON_PIXEL_SR);
            AFRR_LIVE_ACTIVE.store(1, Ordering::Release);
            let ok_n = DISPATCH_OK.fetch_add(1, Ordering::Relaxed) + 1;
            if ok_n <= 3 || ok_n == 120 || ok_n == 2000 {
                safety::log_line(&format!(
                    "[NativeAFRR] ffxDispatch #{ok_n} OK: sr={sr_w}x{sr_h} full={full_w}x{full_h} half_res={half_res_sr} gb3={} exp={} reset={reset} near={cam_near:.2} far={cam_far:.1} fov={fov_y:.3}rad",
                    gb3_opt.is_some(),
                    exp_slot_opt.is_some()
                ));
            }
            return 1;
        }

        AFRR_LIVE_ACTIVE.store(0, Ordering::Release);
        let err_n = DISPATCH_ERR.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = FIRST_ERR_CODE.compare_exchange(0, rc, Ordering::Relaxed, Ordering::Relaxed);
        if err_n <= 8 {
            safety::log_line(&format!(
                "[NativeAFRR] WARN: ffxDispatch failed (rc={rc}, err #{err_n}) — falling back to stock Opaque SR"
            ));
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn ffx_denoiser_v1_2_1_abi_layout_pinned() {
        assert_eq!(FFX_DENOISER_VERSION, 0x0040_2001);
        assert_eq!(FFX_API_CREATE_CONTEXT_DESC_TYPE_DENOISER, 0x0005_0001);
        assert_eq!(FFX_API_DISPATCH_DESC_TYPE_DENOISER, 0x0005_0041);
        assert_eq!(FFX_API_DISPATCH_DESC_TYPE_DENOISER_INDIRECT_SPECULAR, 0x0005_0048);
        assert_eq!(FFX_API_QUERY_DESC_TYPE_DENOISER_GPU_MEMORY_USAGE, 0x0005_0082);
        assert_eq!(FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR, 0x20);

        assert_eq!(size_of::<FfxApiResource>(), 48);
        assert_eq!(size_of::<FfxApiDenoiserSignal>(), 104);
        assert_eq!(offset_of!(FfxApiDenoiserSignal, output), 48);
        assert_eq!(offset_of!(FfxApiDenoiserSignal, checkerboard_origin), 96);

        assert_eq!(size_of::<FfxCreateContextDescDenoiser>(), 40);
        assert_eq!(offset_of!(FfxCreateContextDescDenoiser, version), 16);
        assert_eq!(offset_of!(FfxCreateContextDescDenoiser, max_render_size), 20);
        assert_eq!(offset_of!(FfxCreateContextDescDenoiser, signal_flags), 28);
        assert_eq!(offset_of!(FfxCreateContextDescDenoiser, checkerboard_signal_flags), 32);
        assert_eq!(offset_of!(FfxCreateContextDescDenoiser, flags), 36);

        assert_eq!(size_of::<FfxDispatchDescDenoiser>(), 448);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, command_list), 16);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, linear_depth), 24);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, motion_vectors), 72);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, normals), 120);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, specular_albedo), 168);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, diffuse_albedo), 216);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, motion_vector_scale), 264);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, jitter_offsets), 276);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, camera_position_delta), 284);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, view), 296);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, projection), 360);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, linear_depth_bounds), 424);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, render_size), 432);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, frame_index), 440);
        assert_eq!(offset_of!(FfxDispatchDescDenoiser, flags), 444);

        assert_eq!(size_of::<FfxDispatchDescDenoiserIndirectSpecular>(), 120);
        assert_eq!(size_of::<FfxQueryDescDenoiserGetGpuMemoryUsage>(), 56);
        assert_eq!(offset_of!(FfxQueryDescDenoiserGetGpuMemoryUsage, gpu_memory_usage), 48);
    }

    #[test]
    fn rdna4_hardware_classification() {
        assert!(is_rdna4_gpu(VENDOR_AMD, 0x7550, "AMD Radeon RX 9070"));
        assert!(is_rdna4_gpu(VENDOR_AMD, 0x7590, "AMD Radeon RX 9060 XT"));
        assert!(!is_rdna4_gpu(VENDOR_AMD, 0x744C, "AMD Radeon RX 7900 XTX"));
        assert!(!is_rdna4_gpu(VENDOR_NVIDIA, 0x2803, "NVIDIA GeForce RTX 4060 Ti"));
        assert!(!is_rdna4_gpu(0x8086, 0x56A0, "Intel Arc A770"));
    }

    #[test]
    fn row_major_view_and_reversed_z_proj_match_amd_convention() {
        let cam = CameraBasis {
            pos: [10.0, 20.0, 30.0],
            right: [1.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            forward: [0.0, 1.0, 0.0],
        };
        let v = build_view_matrix_row_major(&cam);
        let mul4 = |vec: [f32; 4], m: [[f32; 4]; 4]| -> [f32; 4] {
            let mut out = [0.0f32; 4];
            for col in 0..4 {
                out[col] = vec[0] * m[0][col]
                    + vec[1] * m[1][col]
                    + vec[2] * m[2][col]
                    + vec[3] * m[3][col];
            }
            out
        };
        // World point 5m in front, 2m right, 1m up -> view = [2, 1, 5, 1]
        let p_world = [12.0, 25.0, 31.0, 1.0];
        let p_view = mul4(p_world, v);
        assert!((p_view[0] - 2.0).abs() < 1e-5);
        assert!((p_view[1] - 1.0).abs() < 1e-5);
        assert!((p_view[2] - 5.0).abs() < 1e-5);
        assert!((p_view[3] - 1.0).abs() < 1e-5);

        let proj = build_proj_matrix_row_major(std::f32::consts::FRAC_PI_2, 16.0 / 9.0, 0.25, 1000.0);
        let c_near = mul4([0.0, 0.0, 0.25, 1.0], proj);
        assert!((c_near[3] - 0.25).abs() < 1e-5);
        assert!((c_near[2] / c_near[3] - 1.0).abs() < 1e-5); // reversed-Z near == 1.0
        let c_far = mul4([0.0, 0.0, 1000.0, 1.0], proj);
        assert!((c_far[3] - 1000.0).abs() < 1e-4);
        assert!((c_far[2] / c_far[3]).abs() < 1e-5); // reversed-Z far == 0.0
    }
}
