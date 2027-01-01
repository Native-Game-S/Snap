//! Native PC AMD FidelityFX FSR (auto-detecting FSR 4 / FSR 3.1) loader and render-scale controller.
//!
//! Invokes official PC FidelityFX SDK 2.0 (`amd_fidelityfx_loader_dx12.dll` +
//! sibling `amd_fidelityfx_upscaler_dx12.dll`, with fallback to legacy
//! `amd_fidelityfx_dx12.dll`) directly using RAGE's native PC `ID3D12Device*`,
//! `ID3D12GraphicsCommandList*`, and `ID3D12Resource*` pointers. When the
//! official PC DLLs are absent, honestly reports unavailable (`0` fake
//! contexts, `0` silent no-op dispatches) and falls back to native TAA2.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::{c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;

use windows::core::Interface;
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LoadLibraryW,
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

use crate::safety;

pub const FFX_API_RETURN_OK: u32 = 0;
pub const FFX_API_RETURN_ERROR_PARAMETER: u32 = 1;
pub const FFX_API_RETURN_ERROR_RUNTIME_ERROR: u32 = 2;

const FFX_API_QUERY_DESC_TYPE_GETVERSIONS: u64 = 0x0000_0004;
const FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE: u64 = 0x0001_0000;
const FFX_API_DISPATCH_DESC_TYPE_UPSCALE: u64 = 0x0001_0001;

pub const RAGE_UPSCALER_TAA2: u32 = 6;
pub const RAGE_UPSCALER_FSR: u32 = 7;
const AVAIL_BIT_FSR: u8 = 0x40;

const LOADER_DLL_NAME: &str = "amd_fidelityfx_loader_dx12.dll";
const UPSCALER_DLL_NAME: &str = "amd_fidelityfx_upscaler_dx12.dll";
const LEGACY_DLL_NAME: &str = "amd_fidelityfx_dx12.dll";

/// Retail `0x03e3fbf0` `scalingMode` fraction table for modes `0..=10` (50%..=100%).
/// Modes `11..=15` (`125%..250%` SSAA) are intentionally excluded.
pub const RETAIL_SCALING_MODES: [(u32, u32); 11] = [
    (1, 1),   // 0: 100.00%
    (1, 2),   // 1: 50.00%
    (2, 3),   // 2: 66.67%
    (3, 4),   // 3: 75.00%
    (4, 5),   // 4: 80.00%
    (5, 6),   // 5: 83.33%
    (7, 8),   // 6: 87.50%
    (9, 10),  // 7: 90.00%
    (11, 12), // 8: 91.67%
    (14, 15), // 9: 93.33%
    (29, 30), // 10: 96.67%
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleMode {
    Taa2,
    Fsr,
    /// NVIDIA DLSS Super Resolution / DLAA dispatched directly from RAGE's native upscaler slot.
    Dlss,
    /// Intel XeSS 3 Super Resolution dispatched directly from RAGE's native upscaler slot.
    Xess,
    /// Opt-in External PC NGX (`nvngx.dll` / OptiScaler) Super Resolution channel (default OFF).
    ExtNgx,
}

impl UpscaleMode {
    /// Value stored in settings.json.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Taa2 => "native_taa",
            Self::Fsr => "fsr3",
            Self::Dlss => "dlss",
            Self::Xess => "xess",
            Self::ExtNgx => "ext_ngx",
        }
    }

    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Fsr,
            2 => Self::Dlss,
            3 => Self::Xess,
            4 => Self::ExtNgx,
            _ => Self::Taa2,
        }
    }
}

/// Backend behind the live RAGE external-upscaler slot (`0` = no context).
static LIVE_BACKEND: AtomicU32 = AtomicU32::new(BACKEND_NONE);
const BACKEND_NONE: u32 = 0;
const BACKEND_FFX: u32 = 1;
const BACKEND_DLSS: u32 = 2;
const BACKEND_XESS: u32 = 3;
const BACKEND_EXT_NGX: u32 = 4;

/// True while RAGE's live external-upscaler slot currently holds an active DLSS context
/// (remains true across in-flight frames after `set_live_config(Taa2/Fsr/Xess)` until
/// `ExecuteDeviceReset` invokes `upscaler_destroy_ctx`).
#[inline]
pub fn is_dlss_live() -> bool {
    LIVE_BACKEND.load(Ordering::Acquire) == BACKEND_DLSS
}

/// Non-null sentinel handle stored in `[fsr_obj + 0x128]` while DLSS drives RAGE's external slot.
static DLSS_CONTEXT_TAG: u8 = 0;
/// Non-null sentinel handle stored in `[fsr_obj + 0x128]` while XeSS-SR drives RAGE's external slot.
static XESS_CONTEXT_TAG: u8 = 0;
/// Non-null sentinel handle stored in `[fsr_obj + 0x128]` while External NGX drives RAGE's external slot.
static EXT_NGX_CONTEXT_TAG: u8 = 0;

fn dlss_context() -> *mut c_void {
    (&raw const DLSS_CONTEXT_TAG).cast_mut().cast()
}

fn xess_context() -> *mut c_void {
    (&raw const XESS_CONTEXT_TAG).cast_mut().cast()
}

fn ext_ngx_context() -> *mut c_void {
    (&raw const EXT_NGX_CONTEXT_TAG).cast_mut().cast()
}

unsafe fn is_dlss_context_ptr(ptr: *mut c_void) -> bool {
    ptr == dlss_context()
}

unsafe fn is_xess_context_ptr(ptr: *mut c_void) -> bool {
    ptr == xess_context()
}

unsafe fn is_ext_ngx_context_ptr(ptr: *mut c_void) -> bool {
    ptr == ext_ngx_context()
}

const RVA_RAGE_IMG_BARRIER_LIMIT: usize = 0x0a94_3ab8;
const RVA_RAGE_TRANSITION_IMG: usize = 0x04db_ce00;
const RVA_RAGE_MIP_LOD_BIAS: usize = 0x013f_44a0;
const RVA_RAGE_SUBCTX_FLUSH: usize = 0x04e3_4010;
const RVA_RAGE_SUBCTX_ENSURE_CL: usize = 0x0018_8430;
const D3D12_STATE_UAV: u32 = 0x08;
const D3D12_STATE_NON_PIXEL_SR: u32 = 0x40;
const D3D12_STATE_PIXEL_NON_PIXEL_SR: u32 = 0xC0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderScaleConfig {
    pub scale: f32,
    pub scaling_mode: i32,
    pub label: &'static str,
    pub is_default: bool,
}

impl RenderScaleConfig {
    pub const NATIVE_DEFAULT: Self = Self {
        scale: 1.0,
        scaling_mode: 0,
        label: "native_100",
        is_default: true,
    };
}

#[repr(C)]
pub struct FfxApiHeader {
    pub r#type: u64,
    pub p_next: *mut FfxApiHeader,
}

#[repr(C)]
struct FfxQueryVersions {
    header: FfxApiHeader,
    create_desc_type: u64,
    device: *mut c_void,
    output_count: *mut u64,
    version_ids: *mut u64,
    version_names: *mut *const i8,
}

/// Read-only view of `ffxCreateContextDescUpscale` (`type = 0x0001_0000`) for diagnostics.
#[repr(C)]
struct FfxCreateContextDescUpscalePrefix {
    header: FfxApiHeader,
    flags: u32,
    max_render_w: u32,
    max_render_h: u32,
    max_upscale_w: u32,
    max_upscale_h: u32,
}

#[repr(C)]
struct FfxApiResourceView {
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

/// Read-only view of `ffxDispatchDescUpscale` (`type = 0x0001_0001`) for diagnostics.
#[repr(C)]
struct FfxDispatchDescUpscaleView {
    header: FfxApiHeader,
    command_list: *mut c_void,
    color: FfxApiResourceView,
    depth: FfxApiResourceView,
    motion_vectors: FfxApiResourceView,
    exposure: FfxApiResourceView,
    reactive: FfxApiResourceView,
    transparency_and_composition: FfxApiResourceView,
    output: FfxApiResourceView,
    jitter_x: f32,
    jitter_y: f32,
    mv_scale_x: f32,
    mv_scale_y: f32,
    render_w: u32,
    render_h: u32,
    upscale_w: u32,
    upscale_h: u32,
    enable_sharpening: u8,
    _pad_sharp: [u8; 3],
    sharpness: f32,
    frame_time_delta: f32,
    pre_exposure: f32,
    reset: u8,
    _pad_reset: [u8; 3],
}

type FnCreate = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const c_void) -> u32;
type FnDestroy = unsafe extern "system" fn(*mut *mut c_void, *const c_void) -> u32;
type FnDispatch = unsafe extern "system" fn(*mut *mut c_void, *const FfxApiHeader) -> u32;
pub(crate) type FnQuery = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader) -> u32;

struct PcFfxDll {
    _hmod: HMODULE,
    create: FnCreate,
    destroy: FnDestroy,
    dispatch: FnDispatch,
    query: FnQuery,
    is_sdk2_loader: bool,
}
unsafe impl Send for PcFfxDll {}
unsafe impl Sync for PcFfxDll {}

static PC_FFX: OnceLock<Option<PcFfxDll>> = OnceLock::new();
static DETECTED_UPSCALER_VER: OnceLock<(u8, String)> = OnceLock::new();
static UPSCALE_MODE_CFG: OnceLock<Mutex<UpscaleMode>> = OnceLock::new();
static RENDER_SCALE_CFG: OnceLock<Mutex<RenderScaleConfig>> = OnceLock::new();
static FSR_SHARPNESS_CFG: OnceLock<Mutex<f32>> = OnceLock::new();

static CREATE_CALLS: AtomicU32 = AtomicU32::new(0);
static CREATE_OK: AtomicU32 = AtomicU32::new(0);
static CREATE_ERR: AtomicU32 = AtomicU32::new(0);
static DESTROY_CALLS: AtomicU32 = AtomicU32::new(0);
static DISPATCH_TOTAL: AtomicU64 = AtomicU64::new(0);
static DISPATCH_OK: AtomicU64 = AtomicU64::new(0);
static DISPATCH_ERR: AtomicU64 = AtomicU64::new(0);
static FIRST_DISPATCH_ERR: AtomicU32 = AtomicU32::new(0);
static LAST_SELECTED_MODE: AtomicU32 = AtomicU32::new(RAGE_UPSCALER_TAA2);

pub fn parse_upscale_mode_str(raw: &str) -> Option<UpscaleMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "taa2" | "taa" | "native" | "off" | "default" | "6" => Some(UpscaleMode::Taa2),
        "fsr" | "fsr3" | "fsr31" | "fsr3.1" | "fsr4" | "7" => Some(UpscaleMode::Fsr),
        "dlss" | "dlaa" => Some(UpscaleMode::Dlss),
        "xess" | "xess2" | "xess3" | "xess_sr" | "xess-sr" | "xess_aa" | "3" => {
            Some(UpscaleMode::Xess)
        }
        "ext_ngx" | "ext-ngx" | "ngx" | "external_ngx" | "optiscaler" | "4" => {
            Some(UpscaleMode::ExtNgx)
        }
        _ => None,
    }
}

pub fn parse_scaling_mode_str(raw: &str) -> Option<RenderScaleConfig> {
    let mode = raw.trim().parse::<usize>().ok()?;
    let &(num, den) = RETAIL_SCALING_MODES.get(mode)?;
    let scale = (num as f32) / (den as f32);
    Some(RenderScaleConfig {
        scale,
        scaling_mode: mode as i32,
        label: if mode == 0 { "scaling_mode_0" } else { "scaling_mode" },
        is_default: false,
    })
}

pub fn parse_render_scale_str(raw: &str) -> Option<RenderScaleConfig> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let norm = t.replace(['-', ' '], "_");
    match norm.as_str() {
        "native" | "native_aa" | "nativeaa" | "off" => {
            return Some(RenderScaleConfig {
                scale: 1.0,
                scaling_mode: 0,
                label: "native_100",
                is_default: false,
            });
        }
        "ultra_quality" | "ultraquality" | "uq" => {
            return Some(RenderScaleConfig {
                scale: 3.0 / 4.0,
                scaling_mode: 3,
                label: "ultra_quality_75",
                is_default: false,
            });
        }
        "quality" | "q" => {
            return Some(RenderScaleConfig {
                scale: 2.0 / 3.0,
                scaling_mode: 2,
                label: "quality_67",
                is_default: false,
            });
        }
        "balanced" | "bal" | "b" => {
            return Some(RenderScaleConfig {
                scale: 10.0 / 17.0,
                scaling_mode: 0,
                label: "balanced_59",
                is_default: false,
            });
        }
        "performance" | "perf" | "p" => {
            return Some(RenderScaleConfig {
                scale: 0.5,
                scaling_mode: 1,
                label: "performance_50",
                is_default: false,
            });
        }
        _ => {}
    }

    let stripped = t.strip_suffix('%').unwrap_or(&t).trim();
    if stripped.contains('.') && !t.ends_with('%') {
        let f = stripped.parse::<f32>().ok()?;
        if !f.is_finite() || !(0.50..=1.00).contains(&f) {
            return None;
        }
        return Some(RenderScaleConfig {
            scale: f,
            scaling_mode: matching_retail_scaling_mode(f),
            label: "custom_float",
            is_default: false,
        });
    }

    let pct = stripped.parse::<u32>().ok()?;
    if !(50..=100).contains(&pct) {
        return None;
    }
    let (scale, sm, label) = match pct {
        100 => (1.0, 0, "pct_100"),
        75 => (3.0 / 4.0, 3, "pct_75"),
        67 => (2.0 / 3.0, 2, "pct_67"),
        59 => (10.0 / 17.0, 0, "pct_59"),
        50 => (0.5, 1, "pct_50"),
        _ => {
            let s = (pct as f32) / 100.0;
            (s, matching_retail_scaling_mode(s), "custom_pct")
        }
    };
    Some(RenderScaleConfig {
        scale,
        scaling_mode: sm,
        label,
        is_default: false,
    })
}

fn matching_retail_scaling_mode(scale: f32) -> i32 {
    for (idx, &(num, den)) in RETAIL_SCALING_MODES.iter().enumerate() {
        let frac = (num as f32) / (den as f32);
        if (scale - frac).abs() < 0.0005 {
            return idx as i32;
        }
    }
    0
}

pub fn parse_sharpness_str(raw: &str) -> Option<f32> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let has_pct = t.ends_with('%');
    let stripped = t.strip_suffix('%').unwrap_or(t).trim();
    if stripped.contains('.') && !has_pct {
        let f = stripped.parse::<f32>().ok()?;
        if !f.is_finite() || !(0.0..=1.0).contains(&f) {
            return None;
        }
        return Some(f);
    }
    let pct = stripped.parse::<u32>().ok()?;
    if pct > 100 {
        return None;
    }
    Some((pct as f32) / 100.0)
}

pub fn compute_render_dims(display_w: u32, display_h: u32, scale: f32) -> (u32, u32) {
    if display_w == 0 || display_h == 0 {
        return (display_w, display_h);
    }
    if !scale.is_finite() || scale >= 0.9999 {
        return (display_w, display_h);
    }
    let s = scale.clamp(0.50, 1.00);
    let min_w = 320u32.min(display_w);
    let min_h = 180u32.min(display_h);
    let rw = (((display_w as f32) * s).round() as u32).clamp(min_w, display_w) & !1;
    let rh = (((display_h as f32) * s).round() as u32).clamp(min_h, display_h) & !1;
    (rw.max(2), rh.max(2))
}

/// `backend_ready`: the native PC backend for `requested` can run (FFX DLLs or live DLSS session).
pub fn select_mode_from_inputs(requested: UpscaleMode, avail_mask: u8, backend_ready: bool) -> u32 {
    match requested {
        UpscaleMode::Taa2 => RAGE_UPSCALER_TAA2,
        UpscaleMode::Fsr | UpscaleMode::Dlss | UpscaleMode::Xess | UpscaleMode::ExtNgx => {
            if (avail_mask & AVAIL_BIT_FSR) != 0 && backend_ready {
                RAGE_UPSCALER_FSR
            } else {
                RAGE_UPSCALER_TAA2
            }
        }
    }
}

/// FSR, DLSS, XeSS, and External NGX share RAGE's external-upscaler slot, so switching directly
/// between them routes through one TAA2 teardown frame so RAGE destroys the old context first.
fn must_recreate_context(requested: UpscaleMode, live_backend: u32) -> bool {
    match requested {
        UpscaleMode::Taa2 => false,
        UpscaleMode::Fsr => live_backend != BACKEND_NONE && live_backend != BACKEND_FFX,
        UpscaleMode::Dlss => live_backend != BACKEND_NONE && live_backend != BACKEND_DLSS,
        UpscaleMode::Xess => live_backend != BACKEND_NONE && live_backend != BACKEND_XESS,
        UpscaleMode::ExtNgx => live_backend != BACKEND_NONE && live_backend != BACKEND_EXT_NGX,
    }
}

pub fn requested_upscale_mode() -> UpscaleMode {
    *UPSCALE_MODE_CFG
        .get_or_init(|| {
            let mode = match std::env::var("GTA6_UPSCALE_MODE") {
                Ok(v) if !v.trim().is_empty() => match parse_upscale_mode_str(&v) {
                    Some(mode) => {
                        safety::log_line(&format!(
                            "[NativeUpscale] GTA6_UPSCALE_MODE='{}' -> {:?}",
                            v.trim(),
                            mode
                        ));
                        mode
                    }
                    None => {
                        safety::log_line(&format!(
                            "[NativeUpscale] WARNING: invalid GTA6_UPSCALE_MODE='{}', falling back to Taa2",
                            v.trim()
                        ));
                        UpscaleMode::Taa2
                    }
                },
                _ => {
                    if let Some(m) = crate::pc_settings::upscaling_mode_from_settings() {
                        safety::log_line(&format!(
                            "[NativeUpscale] settings.json upscaling.mode -> {m:?}"
                        ));
                        m
                    } else {
                        UpscaleMode::Taa2
                    }
                }
            };
            Mutex::new(mode)
        })
        .lock()
}

pub fn render_scale_config() -> RenderScaleConfig {
    *RENDER_SCALE_CFG
        .get_or_init(|| {
            let cfg = if let Ok(v) = std::env::var("GTA6_SCALING_MODE") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    if let Some(cfg) = parse_scaling_mode_str(trimmed) {
                        safety::log_line(&format!(
                            "[NativeUpscale] GTA6_SCALING_MODE={trimmed} -> scale={:.4} (scalingMode={})",
                            cfg.scale, cfg.scaling_mode
                        ));
                        cfg
                    } else {
                        safety::log_line(&format!(
                            "[NativeUpscale] WARNING: invalid/out-of-range GTA6_SCALING_MODE='{trimmed}' (valid 0..=10, >100% SSAA disabled); using 100%"
                        ));
                        RenderScaleConfig::NATIVE_DEFAULT
                    }
                } else {
                    RenderScaleConfig::NATIVE_DEFAULT
                }
            } else if let Ok(v) = std::env::var("GTA6_RENDER_SCALE") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    if let Some(cfg) = parse_render_scale_str(trimmed) {
                        safety::log_line(&format!(
                            "[NativeUpscale] GTA6_RENDER_SCALE='{trimmed}' -> {} scale={:.4} (scalingMode={})",
                            cfg.label, cfg.scale, cfg.scaling_mode
                        ));
                        cfg
                    } else {
                        safety::log_line(&format!(
                            "[NativeUpscale] WARNING: invalid/out-of-range GTA6_RENDER_SCALE='{trimmed}' (valid presets or 50..=100%); using 100%"
                        ));
                        RenderScaleConfig::NATIVE_DEFAULT
                    }
                } else {
                    RenderScaleConfig::NATIVE_DEFAULT
                }
            } else if let Ok(v) = std::env::var("GTA6_DIAG_RENDER_SCALE_PCT") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    if let Ok(pct) = trimmed.parse::<u32>() {
                        if (50..100).contains(&pct) {
                            let s = (pct as f32) / 100.0;
                            let sm = matching_retail_scaling_mode(s);
                            safety::log_line(&format!(
                                "[DIAG_RENDER_SCALE] GTA6_DIAG_RENDER_SCALE_PCT={pct}% -> render_scale={s:.4} (scalingMode={sm})"
                            ));
                            RenderScaleConfig {
                                scale: s,
                                scaling_mode: sm,
                                label: "diag_pct",
                                is_default: false,
                            }
                        } else {
                            RenderScaleConfig::NATIVE_DEFAULT
                        }
                    } else {
                        RenderScaleConfig::NATIVE_DEFAULT
                    }
                } else {
                    RenderScaleConfig::NATIVE_DEFAULT
                }
            } else if let Some(cfg) = crate::pc_settings::render_scale_from_settings() {
                safety::log_line(&format!(
                    "[NativeUpscale] settings.json render_scale -> {} scale={:.4} (scalingMode={})",
                    cfg.label, cfg.scale, cfg.scaling_mode
                ));
                cfg
            } else {
                RenderScaleConfig::NATIVE_DEFAULT
            };
            Mutex::new(cfg)
        })
        .lock()
}

pub fn csettings_scaling_mode() -> i32 {
    render_scale_config().scaling_mode
}

pub fn fsr_sharpness() -> f32 {
    *FSR_SHARPNESS_CFG
        .get_or_init(|| {
            let s = match std::env::var("GTA6_FSR_SHARPNESS") {
                Ok(v) if !v.trim().is_empty() => match parse_sharpness_str(&v) {
                    Some(s) => {
                        safety::log_line(&format!(
                            "[NativeUpscale] GTA6_FSR_SHARPNESS='{}' -> RCAS sharpness={s:.3} (enabled={})",
                            v.trim(),
                            s > 0.0
                        ));
                        s
                    }
                    None => {
                        safety::log_line(&format!(
                            "[NativeUpscale] WARNING: invalid GTA6_FSR_SHARPNESS='{}' (valid 0..=100 or 0.0..=1.0); RCAS disabled",
                            v.trim()
                        ));
                        0.0
                    }
                },
                _ => {
                    if let Some(s) = crate::pc_settings::fsr_sharpness_from_settings() {
                        safety::log_line(&format!(
                            "[NativeUpscale] settings.json fsr_sharpness -> RCAS={s:.3}"
                        ));
                        s
                    } else {
                        0.0
                    }
                }
            };
            Mutex::new(s)
        })
        .lock()
}

/// Live-updates the active upscaler mode, render scale, and RCAS sharpness from the native
/// PC Settings UI. RAGE's native upscaler tick (`0x0290b2a0`) + `ApplyPendingSettings (0x022429d0)`
/// picks up the updated values cleanly on the next frame boundary.
pub fn update_live_upscale_config(mode: UpscaleMode, scale: RenderScaleConfig, sharpness: f32) {
    let clamped_scale = RenderScaleConfig {
        scale: scale.scale.clamp(0.50, 1.00),
        scaling_mode: scale.scaling_mode.clamp(0, 10),
        label: scale.label,
        is_default: scale.is_default,
    };
    let clamped_sharp = if sharpness.is_finite() {
        sharpness.clamp(0.0, 1.0)
    } else {
        0.0
    };
    // Ensure initialized before overwriting so env/boot logs never race later.
    let _ = requested_upscale_mode();
    let _ = render_scale_config();
    let _ = fsr_sharpness();
    if let Some(m) = UPSCALE_MODE_CFG.get() {
        *m.lock() = mode;
    }
    if let Some(r) = RENDER_SCALE_CFG.get() {
        *r.lock() = clamped_scale;
    }
    if let Some(s) = FSR_SHARPNESS_CFG.get() {
        *s.lock() = clamped_sharp;
    }
    crate::streamline::on_dlss_config_changed("upscale_config");
    safety::log_line(&format!(
        "[NativeUpscale] live config updated: mode={mode:?} scale={:.4}({}) sm={} rcas={clamped_sharp:.3}",
        clamped_scale.scale, clamped_scale.label, clamped_scale.scaling_mode
    ));
}

/// Returns `(active_mode, render_w, render_h, scale_pct, rcas_pct)` for the native OSD & UI.
pub fn active_upscaler_osd_info(display_w: u32, display_h: u32) -> (UpscaleMode, u32, u32, u32, u32) {
    let mode = LAST_SELECTED_MODE.load(Ordering::Relaxed);
    let active = match mode {
        RAGE_UPSCALER_FSR => active_external_mode(),
        0 => match requested_upscale_mode() {
            UpscaleMode::Fsr if is_available() => UpscaleMode::Fsr,
            UpscaleMode::Dlss if crate::streamline::dlss_ready() => UpscaleMode::Dlss,
            UpscaleMode::Dlss if !crate::streamline::is_nvidia_gpu() && crate::ngx::sr_ready() => {
                UpscaleMode::ExtNgx
            }
            UpscaleMode::Xess if crate::xess::sr_ready() => UpscaleMode::Xess,
            UpscaleMode::ExtNgx if crate::ngx::sr_ready() => UpscaleMode::ExtNgx,
            _ => UpscaleMode::Taa2,
        },
        _ => UpscaleMode::Taa2,
    };
    let cfg = render_scale_config();
    let (rw, rh) = compute_render_dims(display_w, display_h, cfg.scale);
    let scale_pct = (cfg.scale * 100.0).round().clamp(50.0, 100.0) as u32;
    let rcas_pct = (fsr_sharpness() * 100.0).round().clamp(0.0, 100.0) as u32;
    (active, rw, rh, scale_pct, rcas_pct)
}

pub(crate) fn active_external_mode() -> UpscaleMode {
    match LIVE_BACKEND.load(Ordering::Relaxed) {
        BACKEND_DLSS => UpscaleMode::Dlss,
        BACKEND_XESS => UpscaleMode::Xess,
        BACKEND_EXT_NGX => UpscaleMode::ExtNgx,
        BACKEND_FFX => UpscaleMode::Fsr,
        _ => requested_upscale_mode(),
    }
}

fn candidate_search_dirs() -> Vec<PathBuf> {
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

unsafe fn try_load_ffx_dll(path: &Path, is_sdk2_loader: bool) -> Option<PcFfxDll> {
    if !path.is_file() {
        return None;
    }
    if is_sdk2_loader {
        let sibling = path.parent().map(|d| d.join(UPSCALER_DLL_NAME));
        if !sibling.as_ref().is_some_and(|s| s.is_file()) {
            safety::log_line(&format!(
                "NativeFSR: skipped loader {} because sibling {UPSCALER_DLL_NAME} is absent",
                path.display()
            ));
            return None;
        }
    }

    let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // Strip Win32 extended-length prefix `\\?\` when possible so LoadLibraryExW handles DLL search cleanly.
    let load_path_str = abs_path.to_string_lossy();
    let clean_str = load_path_str.strip_prefix(r"\\?\").unwrap_or(&load_path_str);
    let mut wide: Vec<u16> = clean_str.encode_utf16().collect();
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
        safety::log_line(&format!(
            "NativeFSR: LoadLibraryExW failed for {}",
            clean_str
        ));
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
        let kind = if is_sdk2_loader {
            "FFX SDK 2.0 loader (+ sibling upscaler)"
        } else {
            "legacy single-DLL DX12"
        };
        safety::log_line(&format!(
            "NativeFSR loaded official PC AMD FidelityFX ({kind}): {clean_str}"
        ));
        return Some(PcFfxDll {
            _hmod: hmod,
            create: unsafe { std::mem::transmute::<_, FnCreate>(c) },
            destroy: unsafe { std::mem::transmute::<_, FnDestroy>(d) },
            dispatch: unsafe { std::mem::transmute::<_, FnDispatch>(dp) },
            query: unsafe { std::mem::transmute::<_, FnQuery>(q) },
            is_sdk2_loader,
        });
    }

    unsafe { FreeLibrary(hmod) };
    safety::log_line(&format!(
        "NativeFSR: {} missing required ffx*Context/Dispatch/Query exports",
        clean_str
    ));
    None
}

fn pc_ffx() -> Option<&'static PcFfxDll> {
    PC_FFX
        .get_or_init(|| unsafe {
            let dirs = candidate_search_dirs();
            if dirs.is_empty() {
                safety::log_line(
                    "NativeFSR: disabled via GTA6_FSR_DLL_DIR — external FSR unavailable",
                );
                return None;
            }
            for dir in &dirs {
                let p = dir.join(LOADER_DLL_NAME);
                if let Some(dll) = try_load_ffx_dll(&p, true) {
                    return Some(dll);
                }
            }
            for dir in &dirs {
                let p = dir.join(LEGACY_DLL_NAME);
                if let Some(dll) = try_load_ffx_dll(&p, false) {
                    return Some(dll);
                }
            }
            safety::log_line(&format!(
                "NativeFSR: neither {LOADER_DLL_NAME} (+{UPSCALER_DLL_NAME}) nor {LEGACY_DLL_NAME} found — external FSR unavailable"
            ));
            None
        })
        .as_ref()
}

pub fn is_available() -> bool {
    pc_ffx().is_some()
}

/// Parses the major FSR / FidelityFX generation number from a provider version string
/// returned by `ffxQuery(FFX_API_QUERY_DESC_TYPE_GETVERSIONS)` (e.g. `"4.1.2"` -> `4`,
/// `"4.0.2"` -> `4`, `"FSR4-i8"` -> `4`, `"3.1.6"` -> `3`, `"2.3.4"` -> `2`).
pub fn parse_ffx_major_version(raw: &str) -> u8 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    let lead_digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if let Ok(v) = lead_digits.parse::<u8>() {
        if v > 0 {
            return v;
        }
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("fsr") {
        let digits: String = rest
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(v) = digits.parse::<u8>() {
            return v;
        }
    }
    0
}

/// Queries the official FFX SDK 2.0 `ffxQuery(FFX_API_QUERY_DESC_TYPE_GETVERSIONS)` API
/// against the live PC `ID3D12Device*` and returns the highest-priority supported provider
/// `(major, version_name)` (index `0`, matching `GetProviderImpl` selection order).
/// Returns `None` if the D3D12 device is not initialized yet so callers can retry later.
pub(crate) fn query_ffx_top_version(
    query_fn: FnQuery,
    create_desc_type: u64,
    log_tag: &str,
) -> Option<(u8, String)> {
    let g = crate::device::try_gpu()?;
    let device_raw = g.device.as_raw();
    if device_raw.is_null() {
        return None;
    }

    let mut count: u64 = 0;
    let mut q_count = FfxQueryVersions {
        header: FfxApiHeader {
            r#type: FFX_API_QUERY_DESC_TYPE_GETVERSIONS,
            p_next: std::ptr::null_mut(),
        },
        create_desc_type,
        device: device_raw,
        output_count: &mut count,
        version_ids: std::ptr::null_mut(),
        version_names: std::ptr::null_mut(),
    };
    let rc1 = unsafe { query_fn(std::ptr::null_mut(), &mut q_count.header) };
    if rc1 != FFX_API_RETURN_OK || count == 0 {
        safety::log_line(&format!(
            "{log_tag} ffxQuery(GETVERSIONS, desc={create_desc_type:#x}) count query returned rc={rc1} count={count}"
        ));
        return Some((0, String::new()));
    }

    let cap = (count as usize).min(32);
    let mut ids = vec![0u64; cap];
    let mut names: Vec<*const i8> = vec![std::ptr::null(); cap];
    let mut out_count: u64 = cap as u64;
    let mut q_fill = FfxQueryVersions {
        header: FfxApiHeader {
            r#type: FFX_API_QUERY_DESC_TYPE_GETVERSIONS,
            p_next: std::ptr::null_mut(),
        },
        create_desc_type,
        device: device_raw,
        output_count: &mut out_count,
        version_ids: ids.as_mut_ptr(),
        version_names: names.as_mut_ptr(),
    };
    let rc2 = unsafe { query_fn(std::ptr::null_mut(), &mut q_fill.header) };
    if rc2 != FFX_API_RETURN_OK || out_count == 0 {
        safety::log_line(&format!(
            "{log_tag} ffxQuery(GETVERSIONS, desc={create_desc_type:#x}) fill query returned rc={rc2} count={out_count}"
        ));
        return Some((0, String::new()));
    }

    let n = (out_count as usize).min(cap);
    let mut all_names = Vec::with_capacity(n);
    for &p in &names[..n] {
        let s = if p.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string()
        };
        all_names.push(s);
    }
    let top_name = all_names.first().cloned().unwrap_or_default();
    let top_id = ids.first().copied().unwrap_or(0);
    let major = parse_ffx_major_version(&top_name);
    safety::log_line(&format!(
        "{log_tag} detected runtime provider: {top_name} (major={major}, id={top_id:#x}, candidates=[{}])",
        all_names.join(", ")
    ));
    Some((major, top_name))
}

/// Returns `(major, version_name)` for the active PC GPU's highest-priority supported
/// FFX Upscaler provider (e.g. `(4, "4.1.2")` on RDNA4 / RX 9070, `(3, "3.1.6")` on
/// FSR 3.1 GPUs). Cached once the D3D12 device is live; zero DLL loads unless called.
pub fn detected_upscaler_version() -> (u8, String) {
    if let Some(cached) = DETECTED_UPSCALER_VER.get() {
        return cached.clone();
    }
    let Some(dll) = pc_ffx() else {
        return (0, String::new());
    };
    let Some(detected) =
        query_ffx_top_version(dll.query, FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE, "[NativeFSR]")
    else {
        return (0, String::new());
    };
    DETECTED_UPSCALER_VER.get_or_init(|| detected).clone()
}

pub fn upscaler_short_tag_for_major(major: u8) -> &'static str {
    match major {
        4..=9 => "FSR4",
        3 => "FSR3",
        2 => "FSR2",
        _ => "FSR",
    }
}

pub fn detected_upscaler_short_tag() -> &'static str {
    let (major, _) = detected_upscaler_version();
    upscaler_short_tag_for_major(major)
}

/// Replaces `0x007e9411..0x007e9429` inside `SelectUpscalerMode` (`0x007e93f0`).
/// Returns `6` (TAA2) by default, or `7` (FSR) only when explicitly requested,
/// advertised in `avail_mask` (`bit 0x40`), and backed by official PC FFX DLLs.
fn effective_requested_mode() -> UpscaleMode {
    let req = requested_upscale_mode();
    if req == UpscaleMode::Dlss
        && !crate::streamline::is_nvidia_gpu()
        && crate::ngx::is_opt_in_enabled()
    {
        UpscaleMode::ExtNgx
    } else {
        req
    }
}

pub fn select_upscaler_mode(avail_mask: u8) -> u32 {
    let req = effective_requested_mode();
    let backend_ok = match req {
        UpscaleMode::Taa2 => false, // Avoid loading FSR/Streamline/XeSS/NGX DLLs on default native TAA2 runs.
        UpscaleMode::Fsr => is_available(),
        UpscaleMode::Dlss => crate::streamline::dlss_ready(),
        UpscaleMode::Xess => crate::xess::sr_ready(),
        UpscaleMode::ExtNgx => crate::ngx::sr_ready(),
    };
    let chosen = if must_recreate_context(req, LIVE_BACKEND.load(Ordering::Acquire)) {
        RAGE_UPSCALER_TAA2
    } else {
        select_mode_from_inputs(req, avail_mask, backend_ok)
    };
    let prev = LAST_SELECTED_MODE.swap(chosen, Ordering::Relaxed);
    static LOG_COUNT: AtomicU32 = AtomicU32::new(0);
    if prev != chosen || (req != UpscaleMode::Taa2 && LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 4) {
        safety::log_line(&format!(
            "[NativeUpscale] select_upscaler_mode: req={req:?} avail_mask={avail_mask:#04x} backend_ok={backend_ok} -> mode={chosen} ({})",
            match (chosen == RAGE_UPSCALER_FSR, req) {
                (true, UpscaleMode::Dlss) => "DLSS",
                (true, UpscaleMode::Xess) => "XeSS",
                (true, UpscaleMode::ExtNgx) => "ExtNGX",
                (true, _) => "FSR",
                _ => "TAA2",
            }
        ));
    }
    chosen
}

/// Replaces `FSR::vt[10]` (`0x028ef680`, `GetRenderRes`): computes internal render
/// dimensions from the unified PC render-scale config and configures native RAGE
/// RCAS sharpness (`[fsr_obj + 0x130]`).
pub unsafe fn fsr_get_render_res(
    fsr_obj: *mut u8,
    out_w: *mut u32,
    out_h: *mut u32,
    display_w: u32,
    display_h: u32,
) {
    let cfg = render_scale_config();
    let (rw, rh) = compute_render_dims(display_w, display_h, cfg.scale);
    let scaled = rw < display_w || rh < display_h;
    let sharp = fsr_sharpness();

    if !fsr_obj.is_null() {
        unsafe {
            *(fsr_obj.add(0x90) as *mut u32) = u32::from(scaled);
            *(fsr_obj.add(0x130) as *mut u32) = sharp.to_bits();
        }
    }
    if !out_w.is_null() {
        unsafe { *out_w = rw };
    }
    if !out_h.is_null() {
        unsafe { *out_h = rh };
    }

    static LAST_SIG: AtomicU64 = AtomicU64::new(0);
    let sig = ((rw as u64) << 48)
        | ((rh as u64) << 32)
        | ((display_w as u64) << 16)
        | (display_h as u64);
    if LAST_SIG.swap(sig, Ordering::Relaxed) != sig {
        safety::log_line(&format!(
            "[NativeFSR] GetRenderRes: render={rw}x{rh} display={display_w}x{display_h} scale={:.4} ({}) rcas_sharpness={sharp:.3} (fsr+0x90={} fsr+0x130={sharp:.3})",
            cfg.scale,
            cfg.label,
            u32::from(scaled)
        ));
    }
}

pub fn last_selected_mode() -> u32 {
    LAST_SELECTED_MODE.load(Ordering::Relaxed)
}

pub fn active_upscaler_summary(display_w: u32, display_h: u32) -> String {
    let mode = LAST_SELECTED_MODE.load(Ordering::Relaxed);
    let cfg = render_scale_config();
    let fg_mode = crate::framegen::requested_mode();
    let fg_str = if fg_mode.is_dlssg() {
        let state = if crate::streamline::dlssg_live().0 {
            "ON"
        } else if crate::streamline::dlssg_loaded() {
            "ARMED"
        } else {
            "UNAVAILABLE"
        };
        format!("{state}({})", fg_mode.as_str())
    } else if fg_mode.is_xefg() {
        let state = if crate::xess::xefg_live().0 {
            "ON"
        } else if crate::xess::xefg_swapchain_active() {
            "ARMED"
        } else {
            "UNAVAILABLE"
        };
        format!("{state}({})", fg_mode.as_str())
    } else if crate::framegen::is_actively_generating() {
        let (fg_maj, fg_ver) = crate::framegen::detected_fg_version();
        match (fg_maj, fg_ver.is_empty()) {
            (4..=9, false) => format!("ON(FSR4_ML_FG {fg_ver})"),
            (4..=9, true) => "ON(FSR4_ML_FG)".to_string(),
            (3, false) => format!("ON(FSR3_FG {fg_ver})"),
            (3, true) => "ON(FSR3_FG)".to_string(),
            (_, false) => format!("ON(FSR_FG {fg_ver})"),
            (_, true) => "ON(FSR_FG)".to_string(),
        }
    } else if fg_mode == crate::framegen::FrameGenMode::Fsr3Fg {
        if crate::framegen::is_available() {
            let (fg_maj, fg_ver) = crate::framegen::detected_fg_version();
            match (fg_maj, fg_ver.is_empty()) {
                (4..=9, false) => format!("ARMED(FSR4_ML_FG {fg_ver})"),
                (3, false) => format!("ARMED(FSR3_FG {fg_ver})"),
                _ => "ARMED(FSR_FG)".to_string(),
            }
        } else {
            "UNAVAILABLE".to_string()
        }
    } else {
        "OFF".to_string()
    };
    if mode != RAGE_UPSCALER_FSR && cfg.scaling_mode == 0 && cfg.scale >= 0.9999 {
        return format!("1:1 Native, External Upscaler=OFF, FrameGen={fg_str}");
    }
    let (rw, rh) = compute_render_dims(display_w, display_h, cfg.scale);
    if mode == RAGE_UPSCALER_FSR && active_external_mode() == UpscaleMode::Dlss {
        let tag = if (rw, rh) == (display_w, display_h) { "DLAA" } else { "DLSS" };
        format!(
            "Render={rw}x{rh} ({}, {:.2}%), Upscaler={tag}, FrameGen={fg_str}",
            cfg.label,
            cfg.scale * 100.0
        )
    } else if mode == RAGE_UPSCALER_FSR && active_external_mode() == UpscaleMode::Xess {
        let tag = if (rw, rh) == (display_w, display_h) { "XeSS-AA" } else { "XeSS" };
        format!(
            "Render={rw}x{rh} ({}, {:.2}%), Upscaler={tag}({}), FrameGen={fg_str}",
            cfg.label,
            cfg.scale * 100.0,
            crate::xess::sr_version_str()
        )
    } else if mode == RAGE_UPSCALER_FSR && active_external_mode() == UpscaleMode::ExtNgx {
        format!(
            "Render={rw}x{rh} ({}, {:.2}%), Upscaler=ExtNGX, FrameGen={fg_str}",
            cfg.label,
            cfg.scale * 100.0
        )
    } else if mode == RAGE_UPSCALER_FSR {
        let (fsr_maj, fsr_ver) = detected_upscaler_version();
        let tag = upscaler_short_tag_for_major(fsr_maj);
        if fsr_ver.is_empty() {
            format!(
                "Render={rw}x{rh} ({}, {:.2}%), Upscaler={tag}(RCAS={:.2}), FrameGen={fg_str}",
                cfg.label,
                cfg.scale * 100.0,
                fsr_sharpness()
            )
        } else {
            format!(
                "Render={rw}x{rh} ({}, {:.2}%), Upscaler={tag}({fsr_ver}, RCAS={:.2}), FrameGen={fg_str}",
                cfg.label,
                cfg.scale * 100.0,
                fsr_sharpness()
            )
        }
    } else {
        format!(
            "Render={rw}x{rh} ({}, {:.2}%), Upscaler=TAA2, FrameGen={fg_str}",
            cfg.label,
            cfg.scale * 100.0
        )
    }
}

pub fn log_summary() {
    let req = requested_upscale_mode();
    let creates = CREATE_CALLS.load(Ordering::Relaxed);
    let dispatches = DISPATCH_TOTAL.load(Ordering::Relaxed);
    if req == UpscaleMode::Taa2 && creates == 0 && dispatches == 0 {
        return;
    }
    let cfg = render_scale_config();
    let sharp = fsr_sharpness();
    safety::log_line(&format!(
        "[NativeFSR] summary: req={req:?} active_mode={} scale={:.4}({}) rcas={sharp:.3} create={}/{}(err={}) destroy={} dispatch_ok={}/{} dispatch_err={} first_err={}",
        LAST_SELECTED_MODE.load(Ordering::Relaxed),
        cfg.scale,
        cfg.label,
        CREATE_OK.load(Ordering::Relaxed),
        creates,
        CREATE_ERR.load(Ordering::Relaxed),
        DESTROY_CALLS.load(Ordering::Relaxed),
        DISPATCH_OK.load(Ordering::Relaxed),
        dispatches,
        DISPATCH_ERR.load(Ordering::Relaxed),
        FIRST_DISPATCH_ERR.load(Ordering::Relaxed),
    ));
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_create(
    context: *mut *mut c_void,
    desc: *mut FfxApiHeader,
    mem_cb: *const c_void,
) -> u32 {
    CREATE_CALLS.fetch_add(1, Ordering::Relaxed);
    if context.is_null() || desc.is_null() {
        CREATE_ERR.fetch_add(1, Ordering::Relaxed);
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        let mut chain_types = Vec::new();
        let mut cur = desc as *const FfxApiHeader;
        let mut depth = 0usize;
        while !cur.is_null() && depth < 8 {
            chain_types.push(format!("{:#x}", unsafe { (*cur).r#type }));
            cur = unsafe { (*cur).p_next };
            depth += 1;
        }
        let (flags, mrw, mrh, muw, muh) = if unsafe { (*desc).r#type } == FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE {
            let u = unsafe { &*(desc as *const FfxCreateContextDescUpscalePrefix) };
            (u.flags, u.max_render_w, u.max_render_h, u.max_upscale_w, u.max_upscale_h)
        } else {
            (0, 0, 0, 0, 0)
        };
        let res = unsafe { (dll.create)(context, desc, mem_cb) };
        if res == FFX_API_RETURN_OK {
            CREATE_OK.fetch_add(1, Ordering::Relaxed);
            LIVE_BACKEND.store(BACKEND_FFX, Ordering::Release);
        } else {
            CREATE_ERR.fetch_add(1, Ordering::Relaxed);
        }
        let ctx_ptr = unsafe { *context } as usize;
        let (det_maj, det_ver) = detected_upscaler_version();
        let det_tag = upscaler_short_tag_for_major(det_maj);
        safety::log_line(&format!(
            "[NativeFSR] ffxCreateContext: res={res} ctx={ctx_ptr:#x} provider={det_tag}({det_ver}) sdk2_loader={} flags={flags:#x} maxRender={mrw}x{mrh} maxUpscale={muw}x{muh} chain=[{}]",
            dll.is_sdk2_loader,
            chain_types.join(" -> ")
        ));
        return res;
    }
    CREATE_ERR.fetch_add(1, Ordering::Relaxed);
    unsafe { *context = std::ptr::null_mut() };
    FFX_API_RETURN_ERROR_RUNTIME_ERROR
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_destroy(
    context: *mut *mut c_void,
    mem_cb: *const c_void,
) -> u32 {
    DESTROY_CALLS.fetch_add(1, Ordering::Relaxed);
    if context.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    LIVE_BACKEND.store(BACKEND_NONE, Ordering::Release);
    if let Some(dll) = pc_ffx() {
        // Ensure all already-submitted Direct CLs referencing this FSR context finish on GPU
        // before `ffxDestroyContext` frees internal D3D12 heaps/textures (prevents 0x887A0006
        // `DXGI_ERROR_DEVICE_HUNG` on live FSR -> TAA2 / scale switches).
        let ctx_non_null = !unsafe { (*context).is_null() };
        if ctx_non_null && !safety::is_submission_frozen() && crate::device::try_gpu().is_some() {
            let fv = crate::device::signal_main_fence();
            if fv > 0 {
                let _ = crate::device::wait_queue_fence_inner(0, fv, false);
            }
        }
        let res = unsafe { (dll.destroy)(context, mem_cb) };
        safety::log_line(&format!("[NativeFSR] ffxDestroyContext: res={res}"));
        return res;
    }
    unsafe { *context = std::ptr::null_mut() };
    FFX_API_RETURN_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_query(
    context: *mut *mut c_void,
    desc: *mut FfxApiHeader,
) -> u32 {
    if desc.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        return unsafe { (dll.query)(context, desc) };
    }
    if unsafe { (*desc).r#type } == FFX_API_QUERY_DESC_TYPE_GETVERSIONS {
        let q = unsafe { &mut *desc.cast::<FfxQueryVersions>() };
        if !q.output_count.is_null() {
            unsafe { *q.output_count = 0 };
        }
    }
    FFX_API_RETURN_ERROR_RUNTIME_ERROR
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_dispatch(
    context: *mut *mut c_void,
    desc: *const FfxApiHeader,
) -> u32 {
    let idx = DISPATCH_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    if context.is_null() || desc.is_null() {
        DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        let res = unsafe { (dll.dispatch)(context, desc) };
        if res == FFX_API_RETURN_OK {
            DISPATCH_OK.fetch_add(1, Ordering::Relaxed);
        } else {
            DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
            let _ = FIRST_DISPATCH_ERR.compare_exchange(
                0,
                res,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        if idx == 1 || (res != FFX_API_RETURN_OK && DISPATCH_ERR.load(Ordering::Relaxed) <= 4) {
            if unsafe { (*desc).r#type } == FFX_API_DISPATCH_DESC_TYPE_UPSCALE {
                let d = unsafe { &*(desc as *const FfxDispatchDescUpscaleView) };
                safety::log_line(&format!(
                    "[NativeFSR] ffxDispatch #{idx}: res={res} render={}x{} upscale={}x{} sharp=({},{:.3}) reset={} reactive=({},st={}) trans=({},st={}) color_st={} depth_st={} mv_st={} out_st={}",
                    d.render_w,
                    d.render_h,
                    d.upscale_w,
                    d.upscale_h,
                    d.enable_sharpening,
                    d.sharpness,
                    d.reset,
                    !d.reactive.resource.is_null(),
                    d.reactive.state,
                    !d.transparency_and_composition.resource.is_null(),
                    d.transparency_and_composition.state,
                    d.color.state,
                    d.depth.state,
                    d.motion_vectors.state,
                    d.output.state,
                ));
            } else {
                safety::log_line(&format!(
                    "[NativeFSR] ffxDispatch #{idx}: res={res} desc_type={:#x}",
                    unsafe { (*desc).r#type }
                ));
            }
        }
        return res;
    }
    DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
    FFX_API_RETURN_ERROR_RUNTIME_ERROR
}

// =============================================================================
// Direct Native RAGE -> DLSS Dispatch (zero FFX descriptor translation)
// =============================================================================

#[inline]
fn mip_shifted_dims(base_w: u16, base_h: u16, view_flags_byte: u8) -> (u32, u32) {
    let mip = (view_flags_byte >> 1) & 0x0f;
    let w = (u32::from(base_w) >> mip).max(1);
    let h = (u32::from(base_h) >> mip).max(1);
    (w, h)
}

unsafe fn rage_view_res_and_dims(view: *const u8) -> (*mut c_void, (u32, u32)) {
    if (view as usize) < 0x10000 {
        return (std::ptr::null_mut(), (0, 0));
    }
    unsafe {
        let img = *(view.add(0x08) as *const *const u8);
        if (img as usize) < 0x10000 {
            return (std::ptr::null_mut(), (0, 0));
        }
        let res = *(img.add(0x20) as *const *mut c_void);
        let base_w = *(img.add(0x38) as *const u16);
        let base_h = *(img.add(0x3a) as *const u16);
        let vflags = *view.add(0x12);
        (res, mip_shifted_dims(base_w, base_h, vflags))
    }
}

/// Build-time hook at `FSR::Create` (`0x028ef22f`): creates a native DLSS or Intel XeSS-SR
/// upscaler context directly inside RAGE's `FSR` object without constructing any FFX descriptors.
/// Returns `1` if handled by DLSS/XeSS, `0` to continue into stock AMD FSR creation.
pub unsafe fn dlss_try_create(fsr_obj: *mut u8) -> u32 {
    if fsr_obj.is_null() {
        return 0;
    }
    let req = effective_requested_mode();
    if req == UpscaleMode::Dlss && crate::streamline::dlss_ready() {
        CREATE_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe {
            let rw = *(fsr_obj.add(0xf8) as *const u32);
            let rh = *(fsr_obj.add(0xfc) as *const u32);
            let dw = *(fsr_obj.add(0x100) as *const u32);
            let dh = *(fsr_obj.add(0x104) as *const u32);
            let hdr = *fsr_obj.add(0x145) != 0;
            let phases = crate::streamline::jitter_phase_count(rw, dw);
            *(fsr_obj.add(0x10c) as *mut i32) = phases;
            *(fsr_obj.add(0x128) as *mut *mut c_void) = dlss_context();
            LIVE_BACKEND.store(BACKEND_DLSS, Ordering::Release);
            CREATE_OK.fetch_add(1, Ordering::Relaxed);
            safety::log_line(&format!(
                "[NativeUpscale] DLSS native context created: render={rw}x{rh} display={dw}x{dh} phases={phases} hdr={hdr}"
            ));
        }
        return 1;
    }
    if req == UpscaleMode::ExtNgx && crate::ngx::sr_ready() {
        CREATE_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe {
            let rw = *(fsr_obj.add(0xf8) as *const u32);
            let rh = *(fsr_obj.add(0xfc) as *const u32);
            let dw = *(fsr_obj.add(0x100) as *const u32);
            let dh = *(fsr_obj.add(0x104) as *const u32);
            let hdr = *fsr_obj.add(0x145) != 0;
            let phases = crate::streamline::jitter_phase_count(rw, dw);
            *(fsr_obj.add(0x10c) as *mut i32) = phases;
            *(fsr_obj.add(0x128) as *mut *mut c_void) = ext_ngx_context();
            LIVE_BACKEND.store(BACKEND_EXT_NGX, Ordering::Release);
            CREATE_OK.fetch_add(1, Ordering::Relaxed);
            safety::log_line(&format!(
                "[NativeUpscale] External NGX context armed: render={rw}x{rh} display={dw}x{dh} phases={phases} hdr={hdr}"
            ));
        }
        return 1;
    }
    if req == UpscaleMode::Xess && crate::xess::sr_ready() {
        CREATE_CALLS.fetch_add(1, Ordering::Relaxed);
        unsafe {
            let rw = *(fsr_obj.add(0xf8) as *const u32);
            let rh = *(fsr_obj.add(0xfc) as *const u32);
            let dw = *(fsr_obj.add(0x100) as *const u32);
            let dh = *(fsr_obj.add(0x104) as *const u32);
            let hdr = *fsr_obj.add(0x145) != 0;
            if crate::xess::create_sr_context((rw, rh), (dw, dh), hdr) {
                let phases = crate::streamline::jitter_phase_count(rw, dw);
                *(fsr_obj.add(0x10c) as *mut i32) = phases;
                *(fsr_obj.add(0x128) as *mut *mut c_void) = xess_context();
                LIVE_BACKEND.store(BACKEND_XESS, Ordering::Release);
                CREATE_OK.fetch_add(1, Ordering::Relaxed);
                safety::log_line(&format!(
                    "[NativeUpscale] XeSS-SR native context created: render={rw}x{rh} display={dw}x{dh} phases={phases} hdr={hdr}"
                ));
                return 1;
            }
            CREATE_ERR.fetch_add(1, Ordering::Relaxed);
        }
    }
    0
}

/// Build-time router at `FSR::Destroy` (`0x028ef512`): destroys DLSS/XeSS sentinel contexts natively
/// or forwards FFX contexts to pure `gta6_native_fsr_destroy`.
pub unsafe fn upscaler_destroy_ctx(context: *mut *mut c_void, mem_cb: *const c_void) -> u32 {
    if context.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if unsafe { is_dlss_context_ptr(*context) } {
        DESTROY_CALLS.fetch_add(1, Ordering::Relaxed);
        LIVE_BACKEND.store(BACKEND_NONE, Ordering::Release);
        unsafe { *context = std::ptr::null_mut() };
        crate::streamline::on_dlss_context_destroyed();
        safety::log_line("[NativeUpscale] DLSS native context destroyed");
        return FFX_API_RETURN_OK;
    }
    if unsafe { is_xess_context_ptr(*context) } {
        DESTROY_CALLS.fetch_add(1, Ordering::Relaxed);
        LIVE_BACKEND.store(BACKEND_NONE, Ordering::Release);
        unsafe { *context = std::ptr::null_mut() };
        crate::xess::destroy_sr_context();
        safety::log_line("[NativeUpscale] XeSS-SR native context destroyed");
        return FFX_API_RETURN_OK;
    }
    if unsafe { is_ext_ngx_context_ptr(*context) } {
        DESTROY_CALLS.fetch_add(1, Ordering::Relaxed);
        LIVE_BACKEND.store(BACKEND_NONE, Ordering::Release);
        unsafe { *context = std::ptr::null_mut() };
        crate::ngx::destroy_sr_context();
        safety::log_line("[NativeUpscale] External NGX context destroyed");
        return FFX_API_RETURN_OK;
    }
    unsafe { gta6_native_fsr_destroy(context, mem_cb) }
}

/// Build-time hook at `FSR::UpdateJitter` (`0x028ef5db`): writes Halton(2,3) jitter directly for
/// DLSS and XeSS-SR without constructing FFX jitter query structs. Returns `1` if handled, `0` for FSR.
pub unsafe fn dlss_try_jitter(
    fsr_obj: *const u8,
    index: i32,
    out_x: *mut f32,
    out_y: *mut f32,
) -> u32 {
    if fsr_obj.is_null() || out_x.is_null() || out_y.is_null() {
        return 0;
    }
    let ctx_ptr = unsafe { *(fsr_obj.add(0x128) as *const *mut c_void) };
    if !unsafe {
        is_dlss_context_ptr(ctx_ptr)
            || is_xess_context_ptr(ctx_ptr)
            || is_ext_ngx_context_ptr(ctx_ptr)
    } {
        return 0;
    }
    let phases = unsafe { *(fsr_obj.add(0x10c) as *const i32) };
    let (x, y) = crate::streamline::jitter_offset(index, phases);
    unsafe {
        *out_x = x;
        *out_y = y;
    }
    1
}

/// Build-time hook at `FSR::Dispatch` (`0x028eff80`): dispatches DLSS or XeSS-SR directly from RAGE's
/// native `sga::ImageView*` / `ID3D12Resource*` pointers and native D3D12 states (ZERO FFX descriptors).
/// Returns `1` if handled by DLSS/XeSS (stub then jumps to `0x028f03e0`), `0` to continue AMD FSR.
pub unsafe fn dlss_try_dispatch(
    fsr_obj: *mut u8,
    params: *const u8,
    sga_ctx: *mut u8,
    jitter_xy: *const f32,
) -> u32 {
    if fsr_obj.is_null() || params.is_null() || sga_ctx.is_null() || jitter_xy.is_null() {
        return 0;
    }
    let ctx_ptr = unsafe { *(fsr_obj.add(0x128) as *const *mut c_void) };
    let is_dlss = unsafe { is_dlss_context_ptr(ctx_ptr) };
    let is_xess = !is_dlss && unsafe { is_xess_context_ptr(ctx_ptr) };
    let is_ext_ngx = !is_dlss && !is_xess && unsafe { is_ext_ngx_context_ptr(ctx_ptr) };
    if !is_dlss && !is_xess && !is_ext_ngx {
        return 0;
    }
    let base = crate::big0::exe_base();
    if base == 0 {
        return 1;
    }
    // Single-frame deactivation grace: Streamline already deactivated on Present thread while RAGE
    // is about to tear down the external upscaler slot on the next tick.
    if is_dlss && !crate::streamline::session_live() {
        return 1;
    }

    DISPATCH_TOTAL.fetch_add(1, Ordering::Relaxed);
    unsafe {
        // 1. Optional exposure texture (`params + 0x30` is direct `sga::Image*`, matching 0x028f008c).
        let exp_img = *(params.add(0x30) as *const *mut u8);
        let auto_exp = *fsr_obj.add(0x146) != 0;
        let exposure = if (is_dlss || is_ext_ngx) && !exp_img.is_null() && !auto_exp {
            let tid = *(exp_img.add(0x12) as *const u16);
            let limit = *((base + RVA_RAGE_IMG_BARRIER_LIMIT) as *const u16);
            if tid.wrapping_sub(1) < limit {
                *sga_ctx.add(0x121a4) = 1;
                let subres_all = [0xffu8; 6];
                let transition_img: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const u8, u16) =
                    std::mem::transmute(base + RVA_RAGE_TRANSITION_IMG);
                transition_img(sga_ctx, 0, exp_img, subres_all.as_ptr(), 0x102);
            }
            let res = *(exp_img.add(0x20) as *const *mut c_void);
            (!res.is_null()).then_some(crate::streamline::Texture {
                resource: res,
                state: D3D12_STATE_NON_PIXEL_SR,
            })
        } else {
            None
        };

        // 2. Update RAGE's native mip LOD bias (`0x013f44a0`, exact match to 0x028f0326..0x028f035a).
        let rw_cfg = *(fsr_obj.add(0xf8) as *const u32);
        let dw_cfg = *(fsr_obj.add(0x100) as *const u32);
        let update_lod: unsafe extern "C" fn(*mut u8, u32, u32) =
            std::mem::transmute(base + RVA_RAGE_MIP_LOD_BIAS);
        update_lod(fsr_obj.add(0x134), rw_cfg, dw_cfg);

        // 3. Flush RAGE subctx barriers & acquire open Direct CL (exact match to 0x028f0380..0x028f03ba).
        let subctx = sga_ctx.add(0x12780);
        *sga_ctx.add(0x121a4) = 1;
        let flush_barriers: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_RAGE_SUBCTX_FLUSH);
        flush_barriers(subctx);
        let mut cl_raw = *(sga_ctx.add(0x127c8) as *const *mut c_void);
        if cl_raw.is_null() {
            let ensure_cl: unsafe extern "C" fn(*mut u8) =
                std::mem::transmute(base + RVA_RAGE_SUBCTX_ENSURE_CL);
            ensure_cl(subctx);
            cl_raw = *(sga_ctx.add(0x127c8) as *const *mut c_void);
        }
        if cl_raw.is_null() {
            DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
            return 1;
        }

        // 4. Read native RAGE `sga::ImageView*` resources & mip-shifted dims directly.
        let (color_res, render_dims) =
            rage_view_res_and_dims(*(params as *const *const u8));
        let (depth_res, depth_dims) =
            rage_view_res_and_dims(*(params.add(0x08) as *const *const u8));
        let (mvec_res, mvec_dims) =
            rage_view_res_and_dims(*(params.add(0x28) as *const *const u8));
        let mut out_view = *(fsr_obj.add(0x88) as *const *const u8);
        if out_view.is_null() {
            out_view = *(fsr_obj.add(0x58) as *const *const u8);
        }
        let (output_res, upscale_dims) = rage_view_res_and_dims(out_view);

        // RAGE negates jitter before upscaling (0x028f00ea: vxorps with -0.0f).
        let jitter = (-*jitter_xy, -*jitter_xy.add(1));
        let hdr = *fsr_obj.add(0x145) != 0;
        let reset = *params.add(0x3d) != 0;

        let ok = if is_dlss {
            crate::streamline::evaluate_dlss(&crate::streamline::DlssInputs {
                command_list: cl_raw,
                color: crate::streamline::Texture {
                    resource: color_res,
                    state: D3D12_STATE_PIXEL_NON_PIXEL_SR,
                },
                depth: crate::streamline::Texture {
                    resource: depth_res,
                    state: D3D12_STATE_PIXEL_NON_PIXEL_SR,
                },
                motion_vectors: crate::streamline::Texture {
                    resource: mvec_res,
                    state: D3D12_STATE_PIXEL_NON_PIXEL_SR,
                },
                exposure,
                output: crate::streamline::Texture {
                    resource: output_res,
                    state: D3D12_STATE_UAV,
                },
                render: render_dims,
                depth_dims,
                mvec_dims,
                upscale: upscale_dims,
                jitter,
                mv_scale: (1.0, 1.0),
                mv_jittered: false,
                pre_exposure: 1.0,
                hdr,
                reset,
            })
        } else if is_ext_ngx {
            crate::ngx::evaluate_sr(&crate::ngx::ExtNgxInputs {
                command_list: cl_raw,
                color: color_res,
                depth: depth_res,
                motion_vectors: mvec_res,
                exposure: exposure.map_or(std::ptr::null_mut(), |e| e.resource),
                output: output_res,
                render: render_dims,
                upscale: upscale_dims,
                jitter,
                mv_scale: (1.0, 1.0),
                pre_exposure: 1.0,
                hdr,
                reset,
            })
        } else {
            crate::xess::evaluate_sr(&crate::xess::XeSrInputs {
                command_list: cl_raw,
                color: color_res,
                depth: depth_res,
                motion_vectors: mvec_res,
                output: output_res,
                render: render_dims,
                jitter,
                reset,
            })
        };
        if ok {
            DISPATCH_OK.fetch_add(1, Ordering::Relaxed);
        } else {
            DISPATCH_ERR.fetch_add(1, Ordering::Relaxed);
        }
    }
    1
}

/// Build-time hook at `FSR::GetGpuMemoryUsage` (`0x028f061f`): reports `slDLSSGetState` or
/// `xessGetProperties` VRAM usage cleanly (never leaving RAGE's `[rsp+0x28]` uninitialized).
pub unsafe fn dlss_try_gpu_mem(fsr_obj: *const u8, out_bytes: *mut u64) -> u32 {
    if fsr_obj.is_null() {
        return 0;
    }
    let ctx_ptr = unsafe { *(fsr_obj.add(0x128) as *const *mut c_void) };
    if unsafe { is_dlss_context_ptr(ctx_ptr) } {
        if !out_bytes.is_null() {
            unsafe { *out_bytes = crate::streamline::dlss_vram_bytes() };
        }
        return 1;
    }
    if unsafe { is_xess_context_ptr(ctx_ptr) } {
        if !out_bytes.is_null() {
            unsafe { *out_bytes = crate::xess::sr_vram_bytes() };
        }
        return 1;
    }
    if unsafe { is_ext_ngx_context_ptr(ctx_ptr) } {
        if !out_bytes.is_null() {
            unsafe { *out_bytes = 0 };
        }
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upscale_mode_parsing_and_fallback() {
        assert_eq!(parse_upscale_mode_str(""), Some(UpscaleMode::Taa2));
        assert_eq!(parse_upscale_mode_str("taa2"), Some(UpscaleMode::Taa2));
        assert_eq!(parse_upscale_mode_str("native"), Some(UpscaleMode::Taa2));
        assert_eq!(parse_upscale_mode_str("off"), Some(UpscaleMode::Taa2));
        assert_eq!(parse_upscale_mode_str("FSR"), Some(UpscaleMode::Fsr));
        assert_eq!(parse_upscale_mode_str("fsr31"), Some(UpscaleMode::Fsr));
        assert_eq!(parse_upscale_mode_str("fsr4"), Some(UpscaleMode::Fsr));
        assert_eq!(parse_upscale_mode_str("dlss"), Some(UpscaleMode::Dlss));
        assert_eq!(parse_upscale_mode_str("dlaa"), Some(UpscaleMode::Dlss));
        assert_eq!(parse_upscale_mode_str("xess"), Some(UpscaleMode::Xess));
        assert_eq!(parse_upscale_mode_str("xess3"), Some(UpscaleMode::Xess));
        assert_eq!(parse_upscale_mode_str("ext_ngx"), Some(UpscaleMode::ExtNgx));
        assert_eq!(parse_upscale_mode_str("ngx"), Some(UpscaleMode::ExtNgx));
        assert_eq!(parse_upscale_mode_str("optiscaler"), Some(UpscaleMode::ExtNgx));
        assert_eq!(parse_upscale_mode_str("bogus_up"), None);
        for v in 0..=4 {
            let m = UpscaleMode::from_u32(v);
            assert_eq!(m as u32, v);
        }

        // Mode selection honors both RAGE avail_mask bit 0x40 and backend readiness.
        assert_eq!(select_mode_from_inputs(UpscaleMode::Taa2, 0x60, true), RAGE_UPSCALER_TAA2);
        assert_eq!(select_mode_from_inputs(UpscaleMode::Fsr, 0x60, true), RAGE_UPSCALER_FSR);
        assert_eq!(select_mode_from_inputs(UpscaleMode::Fsr, 0x60, false), RAGE_UPSCALER_TAA2);
        assert_eq!(select_mode_from_inputs(UpscaleMode::Fsr, 0x20, true), RAGE_UPSCALER_TAA2);
        assert_eq!(select_mode_from_inputs(UpscaleMode::Dlss, 0x60, true), RAGE_UPSCALER_FSR);
        assert_eq!(select_mode_from_inputs(UpscaleMode::Dlss, 0x60, false), RAGE_UPSCALER_TAA2);

        // FSR <-> DLSS must pass through a context teardown frame; everything else is direct.
        assert!(must_recreate_context(UpscaleMode::Dlss, BACKEND_FFX));
        assert!(must_recreate_context(UpscaleMode::Fsr, BACKEND_DLSS));
        assert!(!must_recreate_context(UpscaleMode::Dlss, BACKEND_DLSS));
        assert!(!must_recreate_context(UpscaleMode::Dlss, BACKEND_NONE));
        assert!(!must_recreate_context(UpscaleMode::Taa2, BACKEND_DLSS));
    }

    #[test]
    fn dlss_native_rage_jitter_gpumem_and_mip_dims() {
        assert_eq!(mip_shifted_dims(2560, 1440, 0x00), (2560, 1440));
        assert_eq!(mip_shifted_dims(2560, 1440, 0x02), (1280, 720));
        assert_eq!(mip_shifted_dims(1706, 960, 0x00), (1706, 960));

        // Fake minimal FSR object layout ([+0x10c] = phases, [+0x128] = ctx tag).
        let mut fake_fsr = vec![0u8; 0x230];
        let (mut jx, mut jy) = (9.0f32, 9.0f32);
        let mut mem_out = 0xdead_beef_u64;
        // Without DLSS sentinel -> returns 0 (leaves FSR path untouched).
        assert_eq!(unsafe { dlss_try_jitter(fake_fsr.as_ptr(), 0, &mut jx, &mut jy) }, 0);
        assert_eq!(unsafe { dlss_try_gpu_mem(fake_fsr.as_ptr(), &mut mem_out) }, 0);
        assert_eq!(mem_out, 0xdead_beef_u64);

        // With DLSS sentinel -> fills Halton(2,3) jitter & initializes gpu_mem cleanly to 0 (no session).
        unsafe {
            *(fake_fsr.as_mut_ptr().add(0x10c) as *mut i32) = 32;
            *(fake_fsr.as_mut_ptr().add(0x128) as *mut *mut c_void) = dlss_context();
        }
        assert_eq!(unsafe { dlss_try_jitter(fake_fsr.as_ptr(), 0, &mut jx, &mut jy) }, 1);
        assert_eq!((jx, jy), crate::streamline::jitter_offset(0, 32));
        assert_eq!(unsafe { dlss_try_gpu_mem(fake_fsr.as_ptr(), &mut mem_out) }, 1);
        assert_eq!(mem_out, 0);
    }

    #[test]
    fn scaling_mode_and_render_scale_presets_and_clamping() {
        // Retail scalingMode 0..=10 accepted; 11..=15 (>100% SSAA) strictly rejected.
        let m0 = parse_scaling_mode_str("0").unwrap();
        assert!((m0.scale - 1.0).abs() < 1e-6 && m0.scaling_mode == 0);
        let m2 = parse_scaling_mode_str("2").unwrap();
        assert!((m2.scale - 2.0 / 3.0).abs() < 1e-6 && m2.scaling_mode == 2);
        let m10 = parse_scaling_mode_str("10").unwrap();
        assert!((m10.scale - 29.0 / 30.0).abs() < 1e-6 && m10.scaling_mode == 10);
        assert!(parse_scaling_mode_str("11").is_none());
        assert!(parse_scaling_mode_str("12").is_none());
        assert!(parse_scaling_mode_str("-1").is_none());

        // Presets
        assert_eq!(parse_render_scale_str("native").unwrap().scaling_mode, 0);
        assert_eq!(parse_render_scale_str("ultra_quality").unwrap().scaling_mode, 3);
        assert_eq!(parse_render_scale_str("quality").unwrap().scaling_mode, 2);
        assert!((parse_render_scale_str("balanced").unwrap().scale - (10.0 / 17.0)).abs() < 1e-6);
        assert_eq!(parse_render_scale_str("performance").unwrap().scaling_mode, 1);

        // Custom percentages & floats within 50..=100%
        assert!((parse_render_scale_str("85%").unwrap().scale - 0.85).abs() < 1e-6);
        assert!((parse_render_scale_str("0.60").unwrap().scale - 0.60).abs() < 1e-6);
        // Out of range rejected (<50% or >100% SSAA)
        assert!(parse_render_scale_str("49").is_none());
        assert!(parse_render_scale_str("101").is_none());
        assert!(parse_render_scale_str("125%").is_none());
        assert!(parse_render_scale_str("1.25").is_none());
        assert!(parse_render_scale_str("0.40").is_none());
    }

    #[test]
    fn sharpness_and_even_render_dims() {
        assert_eq!(parse_sharpness_str("0"), Some(0.0));
        assert_eq!(parse_sharpness_str("50"), Some(0.5));
        assert_eq!(parse_sharpness_str("50%"), Some(0.5));
        assert_eq!(parse_sharpness_str("100"), Some(1.0));
        assert_eq!(parse_sharpness_str("0.25"), Some(0.25));
        assert_eq!(parse_sharpness_str("1.0"), Some(1.0));
        assert!(parse_sharpness_str("101").is_none());
        assert!(parse_sharpness_str("1.5").is_none());
        assert!(parse_sharpness_str("-0.2").is_none());

        // 2560x1440 presets
        assert_eq!(compute_render_dims(2560, 1440, 1.0), (2560, 1440));
        assert_eq!(compute_render_dims(2560, 1440, 3.0 / 4.0), (1920, 1080));
        assert_eq!(compute_render_dims(2560, 1440, 2.0 / 3.0), (1706, 960));
        assert_eq!(compute_render_dims(2560, 1440, 10.0 / 17.0), (1506, 846));
        assert_eq!(compute_render_dims(2560, 1440, 0.5), (1280, 720));

        // 3840x2160 presets
        assert_eq!(compute_render_dims(3840, 2160, 1.0), (3840, 2160));
        assert_eq!(compute_render_dims(3840, 2160, 3.0 / 4.0), (2880, 1620));
        assert_eq!(compute_render_dims(3840, 2160, 2.0 / 3.0), (2560, 1440));
        assert_eq!(compute_render_dims(3840, 2160, 0.5), (1920, 1080));
    }

    #[test]
    fn ffx_version_parser_and_short_tags() {
        assert_eq!(parse_ffx_major_version("4.1.2"), 4);
        assert_eq!(parse_ffx_major_version("4.0.2"), 4);
        assert_eq!(parse_ffx_major_version("FSR4-i8"), 4);
        assert_eq!(parse_ffx_major_version("3.1.6"), 3);
        assert_eq!(parse_ffx_major_version("FSR 3.1.5"), 3);
        assert_eq!(parse_ffx_major_version("2.3.4"), 2);
        assert_eq!(parse_ffx_major_version(""), 0);
        assert_eq!(parse_ffx_major_version("unknown"), 0);

        assert_eq!(upscaler_short_tag_for_major(4), "FSR4");
        assert_eq!(upscaler_short_tag_for_major(3), "FSR3");
        assert_eq!(upscaler_short_tag_for_major(2), "FSR2");
        assert_eq!(upscaler_short_tag_for_major(0), "FSR");
    }
}
