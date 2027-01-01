//! Opt-in Direct PC NGX (`nvngx.dll` / `_nvngx.dll`) External Upscaler Channel.
//!
//! Architecture rules:
//! - **Strictly opt-in & default OFF (zero overhead)**: when `allow_external_ngx` is OFF (the
//!   default), this module performs ZERO DLL probes, ZERO DLL loads, and ZERO per-frame work.
//! - **Zero hardware-safety compromise**: `adapter.rs::effective_vendor_id()` stays true to the
//!   physical GPU (e.g. AMD Wave64 `0x1002`), so Snap's own shaders, PSOs, Anti-Lag 2, and GPU
//!   diagnostics are NEVER tricked into running NVIDIA Wave32 paths even when an external
//!   interposer (such as OptiScaler) is active.
//! - **Standard PC NVIDIA NGX D3D12 ABI (`nvsdk_ngx.h` / `nvsdk_ngx_defs.h`)**: calls standard
//!   `NVSDK_NGX_D3D12_{Init_ProjectID|Init_Ext|Init}`, `AllocateParameters`, `CreateFeature`,
//!   `EvaluateFeature`, `ReleaseFeature`, `DestroyParameters`, and `Shutdown1` directly on RAGE's
//!   native D3D12 device, command list, and resources.
//! - **Auto-probed `NVSDK_NGX_Parameter` vtable**: dynamically verifies MSVC vs Itanium overload
//!   ordering on a scratch parameter block at init time so any compliant PC `nvngx.dll` works.
//! - **Main-EXE IAT `GetProcAddress` compatibility**: resolves `NVSDK_NGX_D3D12_*` symbols via
//!   the primary executable's `GetProcAddress` IAT slot (falling back to Win32 `GetProcAddress`).
//!   When unhooked this is identical to `kernelbase!GetProcAddress`; when a user loads a community
//!   mod that intercepts `GetProcAddress` on `nvngx.dll` (e.g. photo-studio mods), the NGX stream
//!   naturally passes through without any mod-specific hardcoding.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::core::Interface;
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW, LoadLibraryW,
};

use crate::safety;

// =============================================================================
// Standard NVIDIA NGX D3D12 Constants & ABI
// =============================================================================

const NVSDK_NGX_VERSION_API: i32 = 0x0000_0015;
const NVSDK_NGX_ENGINE_TYPE_CUSTOM: i32 = 0;
const NVSDK_NGX_FEATURE_SUPER_SAMPLING: i32 = 1;
const SNAP_NGX_APP_ID: u64 = 0x0000_0000_534E_4150; // "SNAP"
const SNAP_NGX_PROJECT_ID: &CStr = c"6f0a5e0e-3b1c-4c7e-9a42-5d1f7c2b8e90";

// `NVSDK_NGX_DLSS_Feature_Flags` (`nvsdk_ngx_defs.h`)
const DLSS_FLAG_IS_HDR: i32 = 1 << 0;
const DLSS_FLAG_MV_LOW_RES: i32 = 1 << 1;
const DLSS_FLAG_DEPTH_INVERTED: i32 = 1 << 3;
const DLSS_FLAG_AUTO_EXPOSURE: i32 = 1 << 5;

// `NVSDK_NGX_PerfQuality_Value` (`nvsdk_ngx_defs.h`)
const PQ_MAX_PERF: i32 = 0;
const PQ_BALANCED: i32 = 1;
const PQ_MAX_QUALITY: i32 = 2;
const PQ_ULTRA_QUALITY: i32 = 4;
const PQ_DLAA: i32 = 5;

#[inline]
pub fn ngx_succeeded(res: u32) -> bool {
    (res & 0xFFF0_0000) != 0xBAD0_0000
}

#[repr(C)]
struct FeatureCommonInfoInternal {
    path_list_paths: *const *const u16,
    path_list_len: u32,
    _pad0: u32,
    internal_data: *const u16,
    logging_callback: *const c_void,
    min_logging_level: u32,
    disable_other_logging_sinks: u8,
    _pad1: [u8; 3],
}

#[repr(C)]
struct FeatureCommonInfo {
    path_list_paths: *const *const u16,
    path_list_len: u32,
    _pad0: u32,
    logging_callback: *const c_void,
    min_logging_level: u32,
    disable_other_logging_sinks: u8,
    _pad1: [u8; 3],
}

type FnGetProcAddress = unsafe extern "system" fn(HMODULE, *const u8) -> usize;

type FnInitProjectId = unsafe extern "C" fn(
    *const c_char,
    i32,
    *const c_char,
    *const u16,
    *mut c_void,
    i32,
    *const FeatureCommonInfoInternal,
) -> u32;
type FnInitExt = unsafe extern "C" fn(
    u64,
    *const u16,
    *mut c_void,
    i32,
    *const FeatureCommonInfoInternal,
) -> u32;
type FnInitLegacy =
    unsafe extern "C" fn(u64, *const u16, *mut c_void, *const FeatureCommonInfo, i32) -> u32;
type FnShutdown1 = unsafe extern "C" fn(*mut c_void) -> u32;
type FnAllocateParameters = unsafe extern "C" fn(*mut *mut c_void) -> u32;
type FnDestroyParameters = unsafe extern "C" fn(*mut c_void) -> u32;
type FnCreateFeature =
    unsafe extern "C" fn(*mut c_void, i32, *mut c_void, *mut *mut c_void) -> u32;
type FnEvaluateFeature =
    unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void, *const c_void) -> u32;
type FnReleaseFeature = unsafe extern "C" fn(*mut c_void) -> u32;

/// `NVSDK_NGX_Parameter` C++ virtual method table slot indices.
/// MSVC reverses overloaded virtuals within a name group; Itanium preserves declaration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ParamVtableLayout {
    pub set_u64: usize,
    pub set_f32: usize,
    pub set_u32: usize,
    pub set_i32: usize,
    pub set_d3d12: usize,
    pub set_void: usize,
    pub get_u32: usize,
    pub get_f32: usize,
    pub reset: usize,
}

const LAYOUT_MSVC: ParamVtableLayout = ParamVtableLayout {
    set_void: 0,
    set_d3d12: 1,
    set_i32: 3,
    set_u32: 4,
    set_f32: 6,
    set_u64: 7,
    get_u32: 12,
    get_f32: 14,
    reset: 16,
};

const LAYOUT_ITANIUM: ParamVtableLayout = ParamVtableLayout {
    set_u64: 0,
    set_f32: 1,
    set_u32: 3,
    set_i32: 4,
    set_d3d12: 6,
    set_void: 7,
    get_f32: 9,
    get_u32: 11,
    reset: 16,
};

struct NgxParamWrap {
    raw: *mut c_void,
    layout: ParamVtableLayout,
}

impl NgxParamWrap {
    #[inline]
    unsafe fn slot(&self, idx: usize) -> usize {
        unsafe { self.raw.cast::<*const usize>().read().add(idx).read() }
    }

    unsafe fn set_u32(&self, name: &CStr, val: u32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, u32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_u32)) };
        unsafe { f(self.raw, name.as_ptr(), val) };
    }

    unsafe fn set_i32(&self, name: &CStr, val: i32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, i32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_i32)) };
        unsafe { f(self.raw, name.as_ptr(), val) };
    }

    unsafe fn set_f32(&self, name: &CStr, val: f32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, f32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_f32)) };
        unsafe { f(self.raw, name.as_ptr(), val) };
    }

    unsafe fn set_d3d12(&self, name: &CStr, res: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_d3d12)) };
        unsafe { f(self.raw, name.as_ptr(), res) };
    }

    unsafe fn get_u32(&self, name: &CStr) -> Option<u32> {
        let mut out = 0u32;
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32) -> u32 =
            unsafe { std::mem::transmute(self.slot(self.layout.get_u32)) };
        ngx_succeeded(unsafe { f(self.raw, name.as_ptr(), &mut out) }).then_some(out)
    }

    unsafe fn get_f32(&self, name: &CStr) -> Option<f32> {
        let mut out = 0.0f32;
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut f32) -> u32 =
            unsafe { std::mem::transmute(self.slot(self.layout.get_f32)) };
        ngx_succeeded(unsafe { f(self.raw, name.as_ptr(), &mut out) }).then_some(out)
    }

    unsafe fn reset(&self) {
        let f: unsafe extern "C" fn(*mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.reset)) };
        unsafe { f(self.raw) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Unavail {
    None = 0,
    Disabled = 1,
    MissingFiles = 2,
    Warp = 3,
    InitFailed = 4,
}

impl Unavail {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Disabled,
            2 => Self::MissingFiles,
            3 => Self::Warp,
            4 => Self::InitFailed,
            _ => Self::None,
        }
    }
}

struct NgxApi {
    hmod: HMODULE,
    dll_path: String,
    init_project_id: Option<FnInitProjectId>,
    init_ext: Option<FnInitExt>,
    init_legacy: Option<FnInitLegacy>,
    _shutdown1: Option<FnShutdown1>,
    allocate_params: FnAllocateParameters,
    destroy_params: FnDestroyParameters,
    create_feature: FnCreateFeature,
    evaluate_feature: FnEvaluateFeature,
    release_feature: FnReleaseFeature,
}
unsafe impl Send for NgxApi {}
unsafe impl Sync for NgxApi {}

struct NgxSession {
    api: NgxApi,
    layout: ParamVtableLayout,
    params: *mut c_void,
    feature: *mut c_void,
    active_cfg: Option<((u32, u32), (u32, u32), bool, bool)>,
}
unsafe impl Send for NgxSession {}

static ALLOW_EXT_NGX: AtomicU8 = AtomicU8::new(u8::MAX);
static EXPLICIT_DLL_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static IS_WARP_DEVICE: AtomicBool = AtomicBool::new(false);
static UNAVAIL_REASON: AtomicU32 = AtomicU32::new(Unavail::Disabled as u32);
static EXT_NGX_FAILED: AtomicBool = AtomicBool::new(false);
static SESSION: Mutex<Option<NgxSession>> = Mutex::new(None);
static SESSION_INIT_ATTEMPTED: AtomicBool = AtomicBool::new(false);

static STAT_EVAL_OK: AtomicU64 = AtomicU64::new(0);
static STAT_EVAL_ERR: AtomicU64 = AtomicU64::new(0);
static STAT_CREATE_OK: AtomicU32 = AtomicU32::new(0);

// =============================================================================
// Opt-in Configuration & Discovery (Zero DLL Loads When Off)
// =============================================================================

fn parse_env_opt_in(raw: &str) -> (bool, Option<PathBuf>) {
    let t = raw.trim();
    if t.is_empty() {
        return (false, None);
    }
    match t.to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" | "none" | "disabled" => (false, None),
        "1" | "true" | "on" | "yes" | "auto" => (true, None),
        _ => {
            let p = PathBuf::from(t);
            if p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
            {
                (true, Some(p))
            } else {
                (true, None)
            }
        }
    }
}

/// True ONLY when the user explicitly opted into the External NGX channel via env
/// (`GTA6_EXT_NGX=1` / `GTA6_ALLOW_EXT_DLSS=1`) or `settings.json` / Graphics Settings UI.
pub fn is_opt_in_enabled() -> bool {
    let v = ALLOW_EXT_NGX.load(Ordering::Acquire);
    if v != u8::MAX {
        return v != 0;
    }
    let (enabled, explicit) = match std::env::var("GTA6_EXT_NGX")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("GTA6_ALLOW_EXT_DLSS")
                .ok()
                .filter(|s| !s.trim().is_empty())
        }) {
        Some(raw) => parse_env_opt_in(&raw),
        None => (
            crate::pc_settings::allow_external_ngx_from_settings().unwrap_or(false),
            None,
        ),
    };
    let _ = EXPLICIT_DLL_PATH.set(explicit);
    let _ = ALLOW_EXT_NGX.compare_exchange(
        u8::MAX,
        u8::from(enabled),
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    ALLOW_EXT_NGX.load(Ordering::Acquire) != 0
}

pub fn set_live_opt_in_enabled(enabled: bool) {
    let _ = is_opt_in_enabled();
    ALLOW_EXT_NGX.store(u8::from(enabled), Ordering::Release);
    if !enabled {
        UNAVAIL_REASON.store(Unavail::Disabled as u32, Ordering::Release);
    } else if UNAVAIL_REASON.load(Ordering::Acquire) == Unavail::Disabled as u32 {
        UNAVAIL_REASON.store(Unavail::None as u32, Ordering::Release);
    }
}

fn candidate_search_dirs() -> Vec<PathBuf> {
    if let Ok(custom) = std::env::var("GTA6_NGX_DIR") {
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
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            push(parent.to_path_buf());
            push(parent.join("ngx"));
        }
    }
    let build = safety::build_dir();
    push(build.clone());
    push(build.join("ngx"));
    let assets = std::env::var("GTA6_ASSETS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("assets"));
    push(assets.clone());
    push(assets.join("ngx"));
    dirs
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

fn loaded_module_path(name: &str) -> Option<(HMODULE, String)> {
    let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let h = unsafe { GetModuleHandleW(w.as_ptr()) };
    if h.is_null() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(h, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = if n > 0 && n < buf.len() {
        String::from_utf16_lossy(&buf[..n])
    } else {
        name.to_owned()
    };
    Some((h, path))
}

fn discover_ngx_dll_path() -> Option<PathBuf> {
    if let Some(Some(explicit)) = EXPLICIT_DLL_PATH.get() {
        return explicit.is_file().then(|| explicit.clone());
    }
    for dir in candidate_search_dirs() {
        for name in ["nvngx.dll", "_nvngx.dll"] {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Checks whether the External NGX channel is selectable right now (zero DLL loads when OFF).
pub fn selectable() -> (bool, Unavail) {
    if !is_opt_in_enabled() {
        return (false, Unavail::Disabled);
    }
    if IS_WARP_DEVICE.load(Ordering::Acquire) {
        return (false, Unavail::Warp);
    }
    if EXT_NGX_FAILED.load(Ordering::Acquire) {
        return (false, Unavail::InitFailed);
    }
    if SESSION.lock().is_some() {
        return (true, Unavail::None);
    }
    if SESSION_INIT_ATTEMPTED.load(Ordering::Acquire) {
        let r = Unavail::from_u32(UNAVAIL_REASON.load(Ordering::Acquire));
        return (
            false,
            if r == Unavail::None {
                Unavail::InitFailed
            } else {
                r
            },
        );
    }
    if loaded_module_path("nvngx.dll").is_some()
        || loaded_module_path("_nvngx.dll").is_some()
        || discover_ngx_dll_path().is_some()
    {
        (true, Unavail::None)
    } else {
        (false, Unavail::MissingFiles)
    }
}

pub fn boot(is_warp: bool) {
    IS_WARP_DEVICE.store(is_warp, Ordering::Release);
    if !is_opt_in_enabled() {
        return;
    }
    // Intentionally defer `LoadLibrary` + `NVSDK_NGX_D3D12_*` resolution until the first 3D
    // upscaler creation (`sr_ready()`), so user-loaded mods initialized during `post_init` /
    // `world_ready` can hook `snap.exe`'s `GetProcAddress` IAT before NGX exports are resolved.
    if is_warp {
        UNAVAIL_REASON.store(Unavail::Warp as u32, Ordering::Release);
        safety::log_line("[ExtNGX] opt-in enabled, but running on WARP -> channel disabled");
    } else if let Some(p) = discover_ngx_dll_path() {
        safety::log_line(&format!(
            "[ExtNGX] opt-in enabled; discovered external NGX DLL at {} (deferred init until first 3D upscaler create)",
            p.display()
        ));
    } else if let Some((_, p)) = loaded_module_path("nvngx.dll").or_else(|| loaded_module_path("_nvngx.dll")) {
        safety::log_line(&format!(
            "[ExtNGX] opt-in enabled; detected preloaded NGX DLL at {p} (deferred init until first 3D upscaler create)"
        ));
    } else {
        UNAVAIL_REASON.store(Unavail::MissingFiles as u32, Ordering::Release);
        safety::log_line(
            "[ExtNGX] opt-in enabled, but no user-provided nvngx.dll / _nvngx.dll found (honest fallback to native TAA2)",
        );
    }
}

/// True when the External NGX channel is opt-in enabled, not WARP, not faulted, and an external
/// `nvngx.dll` / `_nvngx.dll` is present or preloaded. Intentionally avoids calling
/// `ensure_session_initialized()` during early boot `select_upscaler_mode()` so `post_init` /
/// `world_ready` mods hooking `snap.exe`'s IAT `GetProcAddress` run BEFORE NGX exports are bound.
pub fn sr_ready() -> bool {
    selectable().0
}

/// Reads the current `GetProcAddress` function pointer from the primary executable's PE IAT.
/// When unhooked this equals `kernelbase!GetProcAddress`; if a user-loaded mod hooked the main
/// executable's `GetProcAddress` IAT to observe `nvngx.dll` exports, resolving through it lets
/// both direct-export and main-IAT hooks observe NGX calls cleanly.
unsafe fn main_exe_iat_get_proc_address() -> Option<FnGetProcAddress> {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base < 0x1_0000 {
        return None;
    }
    unsafe {
        let r32 = |at: usize| (at as *const u32).read_unaligned() as usize;
        if (base as *const u16).read_unaligned() != 0x5A4D {
            return None;
        }
        let nt = base + r32(base + 0x3C);
        if r32(nt) != 0x0000_4550 {
            return None;
        }
        // PE32+ OptionalHeader magic 0x20b; Import Directory is DataDirectory[1] at +24+112+8 = +144.
        if ((nt + 24) as *const u16).read_unaligned() != 0x020B {
            return None;
        }
        let imp_rva = r32(nt + 24 + 112 + 8);
        if imp_rva == 0 {
            return None;
        }
        let mut desc = base + imp_rva;
        for _ in 0..256 {
            let name_rva = r32(desc + 12);
            if name_rva == 0 {
                break;
            }
            let ilt_rva = r32(desc);
            let iat_rva = r32(desc + 16);
            if ilt_rva != 0 && iat_rva != 0 {
                for idx in 0..4096usize {
                    let thunk = ((base + ilt_rva + idx * 8) as *const u64).read_unaligned();
                    if thunk == 0 {
                        break;
                    }
                    if (thunk >> 63) != 0 {
                        continue; // import by ordinal
                    }
                    let sym = CStr::from_ptr((base + thunk as usize + 2) as *const c_char);
                    if sym.to_bytes() == b"GetProcAddress" {
                        let ptr = ((base + iat_rva + idx * 8) as *const usize).read_unaligned();
                        if ptr >= 0x1_0000 {
                            return Some(std::mem::transmute::<usize, FnGetProcAddress>(ptr));
                        }
                    }
                }
            }
            desc += 20;
        }
    }
    None
}

unsafe fn resolve_symbol(hmod: HMODULE, name: &CStr) -> Option<usize> {
    if let Some(iat_gpa) = unsafe { main_exe_iat_get_proc_address() } {
        let addr = unsafe { iat_gpa(hmod, name.as_ptr().cast()) };
        if addr != 0 {
            return Some(addr);
        }
    }
    unsafe { GetProcAddress(hmod, name.as_ptr().cast()) }.map(|p| p as usize)
}

unsafe fn load_ngx_api() -> Result<NgxApi, Unavail> {
    let (hmod, dll_path) = if let Some(loaded) = loaded_module_path("nvngx.dll") {
        loaded
    } else if let Some(path) = discover_ngx_dll_path() {
        let w = wide_path(&path);
        let mut h = unsafe {
            LoadLibraryExW(
                w.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        if h.is_null() {
            h = unsafe { LoadLibraryW(w.as_ptr()) };
        }
        if h.is_null() {
            safety::log_line(&format!(
                "[ExtNGX] LoadLibrary failed for {}",
                path.display()
            ));
            return Err(Unavail::InitFailed);
        }
        (h, path.display().to_string())
    } else if let Some(loaded) = loaded_module_path("_nvngx.dll") {
        loaded
    } else {
        return Err(Unavail::MissingFiles);
    };

    macro_rules! opt_sym {
        ($name:literal) => {
            unsafe { resolve_symbol(hmod, $name) }.map(|p| unsafe { std::mem::transmute(p) })
        };
    }
    macro_rules! req_sym {
        ($name:literal) => {
            match unsafe { resolve_symbol(hmod, $name) } {
                Some(p) => unsafe { std::mem::transmute(p) },
                None => {
                    safety::log_line(&format!(
                        "[ExtNGX] missing required export {} in {dll_path}",
                        $name.to_string_lossy()
                    ));
                    return Err(Unavail::InitFailed);
                }
            }
        };
    }

    let init_project_id: Option<FnInitProjectId> = opt_sym!(c"NVSDK_NGX_D3D12_Init_ProjectID");
    let init_ext: Option<FnInitExt> = opt_sym!(c"NVSDK_NGX_D3D12_Init_Ext");
    let init_legacy: Option<FnInitLegacy> = opt_sym!(c"NVSDK_NGX_D3D12_Init");
    if init_project_id.is_none() && init_ext.is_none() && init_legacy.is_none() {
        safety::log_line(&format!(
            "[ExtNGX] {dll_path} exports none of NVSDK_NGX_D3D12_Init(_Ext/_ProjectID)"
        ));
        return Err(Unavail::InitFailed);
    }

    let allocate_params: FnAllocateParameters = match opt_sym!(c"NVSDK_NGX_D3D12_AllocateParameters") {
        Some(f) => f,
        None => req_sym!(c"NVSDK_NGX_D3D12_GetCapabilityParameters"),
    };
    let destroy_params: FnDestroyParameters = req_sym!(c"NVSDK_NGX_D3D12_DestroyParameters");
    let create_feature: FnCreateFeature = req_sym!(c"NVSDK_NGX_D3D12_CreateFeature");
    let evaluate_feature: FnEvaluateFeature = req_sym!(c"NVSDK_NGX_D3D12_EvaluateFeature");
    let release_feature: FnReleaseFeature = req_sym!(c"NVSDK_NGX_D3D12_ReleaseFeature");
    let shutdown1: Option<FnShutdown1> = opt_sym!(c"NVSDK_NGX_D3D12_Shutdown1");

    Ok(NgxApi {
        hmod,
        dll_path,
        init_project_id,
        init_ext,
        init_legacy,
        _shutdown1: shutdown1,
        allocate_params,
        destroy_params,
        create_feature,
        evaluate_feature,
        release_feature,
    })
}

unsafe fn probe_param_layout(api: &NgxApi) -> Option<ParamVtableLayout> {
    for layout in [LAYOUT_MSVC, LAYOUT_ITANIUM] {
        let mut raw = std::ptr::null_mut();
        let rc = unsafe { (api.allocate_params)(&mut raw) };
        if !ngx_succeeded(rc) || raw.is_null() {
            return None;
        }
        let wrap = NgxParamWrap { raw, layout };
        unsafe {
            wrap.set_u32(c"snap.probe.u32", 0x534E_4150);
            wrap.set_f32(c"snap.probe.f32", 2.25);
        }
        let ok = unsafe {
            wrap.get_u32(c"snap.probe.u32") == Some(0x534E_4150)
                && wrap.get_f32(c"snap.probe.f32") == Some(2.25)
        };
        let _ = unsafe { (api.destroy_params)(raw) };
        if ok {
            return Some(layout);
        }
    }
    None
}

unsafe fn init_ngx_context(api: &NgxApi, device: &ID3D12Device) -> Result<(), u32> {
    let data_dir_w = wide_path(&safety::build_dir());
    let empty_w: [u16; 1] = [0];
    let mut search_w: Vec<Vec<u16>> = candidate_search_dirs()
        .iter()
        .map(|d| wide_path(d))
        .collect();
    if search_w.is_empty() {
        search_w.push(data_dir_w.clone());
    }
    let ptrs: Vec<*const u16> = search_w.iter().map(|w| w.as_ptr()).collect();
    let fci_int = FeatureCommonInfoInternal {
        path_list_paths: ptrs.as_ptr(),
        path_list_len: ptrs.len() as u32,
        _pad0: 0,
        internal_data: empty_w.as_ptr(),
        logging_callback: std::ptr::null(),
        min_logging_level: 0,
        disable_other_logging_sinks: 0,
        _pad1: [0; 3],
    };
    let fci = FeatureCommonInfo {
        path_list_paths: ptrs.as_ptr(),
        path_list_len: ptrs.len() as u32,
        _pad0: 0,
        logging_callback: std::ptr::null(),
        min_logging_level: 0,
        disable_other_logging_sinks: 0,
        _pad1: [0; 3],
    };
    let mut last_err = 0xBAD0_0001u32;
    if let Some(f) = api.init_project_id {
        let rc = unsafe {
            f(
                SNAP_NGX_PROJECT_ID.as_ptr(),
                NVSDK_NGX_ENGINE_TYPE_CUSTOM,
                c"1.0".as_ptr(),
                data_dir_w.as_ptr(),
                device.as_raw(),
                NVSDK_NGX_VERSION_API,
                &fci_int,
            )
        };
        if ngx_succeeded(rc) {
            return Ok(());
        }
        last_err = rc;
    }
    if let Some(f) = api.init_ext {
        let rc = unsafe {
            f(
                SNAP_NGX_APP_ID,
                data_dir_w.as_ptr(),
                device.as_raw(),
                NVSDK_NGX_VERSION_API,
                &fci_int,
            )
        };
        if ngx_succeeded(rc) {
            return Ok(());
        }
        last_err = rc;
    }
    if let Some(f) = api.init_legacy {
        let rc = unsafe {
            f(
                SNAP_NGX_APP_ID,
                data_dir_w.as_ptr(),
                device.as_raw(),
                &fci,
                NVSDK_NGX_VERSION_API,
            )
        };
        if ngx_succeeded(rc) {
            return Ok(());
        }
        last_err = rc;
    }
    Err(last_err)
}

fn ensure_session_initialized() -> bool {
    let mut guard = SESSION.lock();
    if guard.is_some() {
        return true;
    }
    if SESSION_INIT_ATTEMPTED.load(Ordering::Acquire) {
        return false;
    }
    let Some(g) = crate::device::try_gpu() else {
        return false;
    };
    if g.caps.is_warp {
        IS_WARP_DEVICE.store(true, Ordering::Release);
        UNAVAIL_REASON.store(Unavail::Warp as u32, Ordering::Release);
        SESSION_INIT_ATTEMPTED.store(true, Ordering::Release);
        return false;
    }
    SESSION_INIT_ATTEMPTED.store(true, Ordering::Release);
    let _decomp_guard = safety::CpuDecompGuard::enter();
    let api = match unsafe { load_ngx_api() } {
        Ok(a) => a,
        Err(reason) => {
            UNAVAIL_REASON.store(reason as u32, Ordering::Release);
            safety::log_line(&format!(
                "[ExtNGX] external NGX unavailable ({reason:?}); staying on native upscaler"
            ));
            return false;
        }
    };
    if let Err(rc) = unsafe { init_ngx_context(&api, &g.device) } {
        UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
        safety::log_line(&format!(
            "[ExtNGX] NGX init failed for {} (NVSDK_NGX_Result={rc:#010x})",
            api.dll_path
        ));
        return false;
    }
    let Some(layout) = (unsafe { probe_param_layout(&api) }) else {
        UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
        safety::log_line(&format!(
            "[ExtNGX] failed to verify NVSDK_NGX_Parameter vtable layout in {}",
            api.dll_path
        ));
        return false;
    };
    let mut params = std::ptr::null_mut();
    let rc = unsafe { (api.allocate_params)(&mut params) };
    if !ngx_succeeded(rc) || params.is_null() {
        UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
        safety::log_line(&format!(
            "[ExtNGX] AllocateParameters failed (NVSDK_NGX_Result={rc:#010x})"
        ));
        return false;
    }
    UNAVAIL_REASON.store(Unavail::None as u32, Ordering::Release);
    safety::log_line(&format!(
        "[ExtNGX] session initialized from {} (layout={:?}, true_vendor={:#06x})",
        api.dll_path,
        if layout == LAYOUT_MSVC { "MSVC" } else { "Itanium" },
        g.caps.effective_vendor_id(),
    ));
    *guard = Some(NgxSession {
        api,
        layout,
        params,
        feature: std::ptr::null_mut(),
        active_cfg: None,
    });
    true
}

// =============================================================================
// Super Resolution Lifecycle & Dispatch
// =============================================================================

pub fn perf_quality_for(render: (u32, u32), output: (u32, u32)) -> i32 {
    if render == output {
        return PQ_DLAA;
    }
    let scale = render.0 as f32 / output.0.max(1) as f32;
    if scale >= 0.72 {
        PQ_ULTRA_QUALITY
    } else if scale >= 0.625 {
        PQ_MAX_QUALITY
    } else if scale >= 0.54 {
        PQ_BALANCED
    } else {
        PQ_MAX_PERF
    }
}

pub fn feature_create_flags(hdr: bool, auto_exposure: bool) -> i32 {
    let mut flags = DLSS_FLAG_MV_LOW_RES | DLSS_FLAG_DEPTH_INVERTED;
    if hdr {
        flags |= DLSS_FLAG_IS_HDR;
    }
    if auto_exposure {
        flags |= DLSS_FLAG_AUTO_EXPOSURE;
    }
    flags
}

fn drain_direct_queue_before_release() {
    if !safety::is_submission_frozen() && crate::device::try_gpu().is_some() {
        let fv = crate::device::signal_main_fence();
        if fv > 0 {
            let _ = crate::device::wait_queue_fence_inner(0, fv, false);
        }
    }
}

pub fn destroy_sr_context() {
    let mut guard = SESSION.lock();
    let Some(s) = guard.as_mut() else {
        return;
    };
    if !s.feature.is_null() {
        drain_direct_queue_before_release();
        let rc = unsafe { (s.api.release_feature)(s.feature) };
        safety::log_line(&format!(
            "[ExtNGX] ReleaseFeature(SuperSampling): res={rc:#010x}"
        ));
        s.feature = std::ptr::null_mut();
        s.active_cfg = None;
    }
}

pub struct ExtNgxInputs {
    pub command_list: *mut c_void,
    pub color: *mut c_void,
    pub depth: *mut c_void,
    pub motion_vectors: *mut c_void,
    pub exposure: *mut c_void,
    pub output: *mut c_void,
    pub render: (u32, u32),
    pub upscale: (u32, u32),
    pub jitter: (f32, f32),
    pub mv_scale: (f32, f32),
    pub pre_exposure: f32,
    pub hdr: bool,
    pub reset: bool,
}

pub fn evaluate_sr(i: &ExtNgxInputs) -> bool {
    if EXT_NGX_FAILED.load(Ordering::Acquire)
        || i.command_list.is_null()
        || i.color.is_null()
        || i.depth.is_null()
        || i.motion_vectors.is_null()
        || i.output.is_null()
        || i.render.0 == 0
        || i.render.1 == 0
        || i.upscale.0 < i.render.0
        || i.upscale.1 < i.render.1
    {
        return false;
    }
    if !ensure_session_initialized() {
        return false;
    }
    let mut guard = SESSION.lock();
    let Some(s) = guard.as_mut() else {
        return false;
    };

    let auto_exp = i.exposure.is_null();
    let cfg = (i.render, i.upscale, i.hdr, auto_exp);
    let p = NgxParamWrap {
        raw: s.params,
        layout: s.layout,
    };

    if s.feature.is_null() || s.active_cfg != Some(cfg) {
        if !s.feature.is_null() {
            drain_direct_queue_before_release();
            let _ = unsafe { (s.api.release_feature)(s.feature) };
            s.feature = std::ptr::null_mut();
            s.active_cfg = None;
        }
        let _decomp_guard = safety::CpuDecompGuard::enter();
        // Refresh feature entry points through main-EXE IAT `GetProcAddress` once per feature
        // creation so any mod that hooked `GetProcAddress` after session init (e.g. hot-enabled
        // or world-ready photography mods) observes CreateFeature / EvaluateFeature / ReleaseFeature.
        if let Some(p_create) = unsafe { resolve_symbol(s.api.hmod, c"NVSDK_NGX_D3D12_CreateFeature") } {
            s.api.create_feature = unsafe { std::mem::transmute(p_create) };
        }
        if let Some(p_eval) = unsafe { resolve_symbol(s.api.hmod, c"NVSDK_NGX_D3D12_EvaluateFeature") } {
            s.api.evaluate_feature = unsafe { std::mem::transmute(p_eval) };
        }
        if let Some(p_rel) = unsafe { resolve_symbol(s.api.hmod, c"NVSDK_NGX_D3D12_ReleaseFeature") } {
            s.api.release_feature = unsafe { std::mem::transmute(p_rel) };
        }
        unsafe {
            p.reset();
            p.set_u32(c"CreationNodeMask", 1);
            p.set_u32(c"VisibilityNodeMask", 1);
            p.set_u32(c"Width", i.render.0);
            p.set_u32(c"Height", i.render.1);
            p.set_u32(c"OutWidth", i.upscale.0);
            p.set_u32(c"OutHeight", i.upscale.1);
            p.set_i32(c"PerfQualityValue", perf_quality_for(i.render, i.upscale));
            p.set_i32(
                c"DLSS.Feature.Create.Flags",
                feature_create_flags(i.hdr, auto_exp),
            );
            p.set_i32(c"RTXValue", 0);
        }
        let mut handle = std::ptr::null_mut();
        let rc = unsafe {
            (s.api.create_feature)(
                i.command_list,
                NVSDK_NGX_FEATURE_SUPER_SAMPLING,
                s.params,
                &mut handle,
            )
        };
        if !ngx_succeeded(rc) || handle.is_null() {
            let errs = STAT_EVAL_ERR.fetch_add(1, Ordering::Relaxed) + 1;
            if errs <= 4 {
                safety::log_line(&format!(
                    "[ExtNGX] CreateFeature(SuperSampling) failed: res={rc:#010x} render={}x{} out={}x{} hdr={}",
                    i.render.0, i.render.1, i.upscale.0, i.upscale.1, i.hdr
                ));
            }
            if errs >= 3 {
                EXT_NGX_FAILED.store(true, Ordering::Release);
                UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
            }
            return false;
        }
        s.feature = handle;
        s.active_cfg = Some(cfg);
        let n = STAT_CREATE_OK.fetch_add(1, Ordering::Relaxed) + 1;
        safety::log_line(&format!(
            "[ExtNGX] CreateFeature #{n} OK: render={}x{} out={}x{} pq={} hdr={} auto_exp={auto_exp}",
            i.render.0,
            i.render.1,
            i.upscale.0,
            i.upscale.1,
            perf_quality_for(i.render, i.upscale),
            i.hdr,
        ));
    }

    let pre_exp = if i.pre_exposure.is_finite() && i.pre_exposure > 0.0 {
        i.pre_exposure
    } else {
        1.0
    };
    unsafe {
        p.set_d3d12(c"Color", i.color);
        p.set_d3d12(c"Output", i.output);
        p.set_d3d12(c"Depth", i.depth);
        p.set_d3d12(c"MotionVectors", i.motion_vectors);
        p.set_d3d12(c"ExposureTexture", i.exposure);
        p.set_u32(c"Width", i.render.0);
        p.set_u32(c"Height", i.render.1);
        p.set_u32(c"OutWidth", i.upscale.0);
        p.set_u32(c"OutHeight", i.upscale.1);
        p.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", i.render.0);
        p.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", i.render.1);
        p.set_u32(c"DLSS.Input.Color.Subrect.Base.X", 0);
        p.set_u32(c"DLSS.Input.Color.Subrect.Base.Y", 0);
        p.set_u32(c"DLSS.Input.Depth.Subrect.Base.X", 0);
        p.set_u32(c"DLSS.Input.Depth.Subrect.Base.Y", 0);
        p.set_u32(c"DLSS.Input.MV.Subrect.Base.X", 0);
        p.set_u32(c"DLSS.Input.MV.Subrect.Base.Y", 0);
        p.set_u32(c"DLSS.Output.Subrect.Base.X", 0);
        p.set_u32(c"DLSS.Output.Subrect.Base.Y", 0);
        p.set_f32(c"Jitter.Offset.X", i.jitter.0);
        p.set_f32(c"Jitter.Offset.Y", i.jitter.1);
        p.set_f32(c"MV.Scale.X", i.mv_scale.0);
        p.set_f32(c"MV.Scale.Y", i.mv_scale.1);
        p.set_i32(c"Reset", i32::from(i.reset));
        p.set_f32(c"Sharpness", 0.0);
        p.set_f32(c"DLSS.Pre.Exposure", pre_exp);
        p.set_f32(c"DLSS.Exposure.Scale", 1.0);
    }

    let rc = unsafe {
        (s.api.evaluate_feature)(i.command_list, s.feature, s.params, std::ptr::null())
    };
    if ngx_succeeded(rc) {
        let ok = STAT_EVAL_OK.fetch_add(1, Ordering::Relaxed) + 1;
        if ok == 1 {
            safety::log_line(&format!(
                "[ExtNGX] first EvaluateFeature OK via {} (render={}x{} -> out={}x{})",
                s.api.dll_path, i.render.0, i.render.1, i.upscale.0, i.upscale.1
            ));
        }
        true
    } else {
        let errs = STAT_EVAL_ERR.fetch_add(1, Ordering::Relaxed) + 1;
        if errs <= 4 {
            safety::log_line(&format!(
                "[ExtNGX] EvaluateFeature failed #{errs}: res={rc:#010x}"
            ));
        }
        if errs >= 3 {
            EXT_NGX_FAILED.store(true, Ordering::Release);
            UNAVAIL_REASON.store(Unavail::InitFailed as u32, Ordering::Release);
            safety::log_line("[ExtNGX] failed 3 times; falling back to native TAA2");
        }
        false
    }
}

pub fn log_summary() {
    let ok = STAT_EVAL_OK.load(Ordering::Relaxed);
    let err = STAT_EVAL_ERR.load(Ordering::Relaxed);
    let creates = STAT_CREATE_OK.load(Ordering::Relaxed);
    if ok == 0 && err == 0 && creates == 0 {
        return;
    }
    safety::log_line(&format!(
        "[ExtNGX] summary: create_ok={creates} eval_ok={ok} eval_err={err}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ngx_result_flags_and_quality_mapping() {
        assert!(ngx_succeeded(1));
        assert!(ngx_succeeded(0x0000_0001));
        assert!(!ngx_succeeded(0xBAD0_0001));
        assert!(!ngx_succeeded(0xBAD0_0007));

        assert_eq!(perf_quality_for((2560, 1440), (2560, 1440)), PQ_DLAA);
        assert_eq!(perf_quality_for((1920, 1080), (2560, 1440)), PQ_ULTRA_QUALITY);
        assert_eq!(perf_quality_for((1706, 960), (2560, 1440)), PQ_MAX_QUALITY);
        assert_eq!(perf_quality_for((1506, 846), (2560, 1440)), PQ_BALANCED);
        assert_eq!(perf_quality_for((1280, 720), (2560, 1440)), PQ_MAX_PERF);

        assert_eq!(
            feature_create_flags(true, true),
            DLSS_FLAG_IS_HDR | DLSS_FLAG_MV_LOW_RES | DLSS_FLAG_DEPTH_INVERTED | DLSS_FLAG_AUTO_EXPOSURE
        );
        assert_eq!(
            feature_create_flags(false, false),
            DLSS_FLAG_MV_LOW_RES | DLSS_FLAG_DEPTH_INVERTED
        );
    }

    #[test]
    fn ngx_env_opt_in_parser_handles_flags_and_dll_paths() {
        assert_eq!(parse_env_opt_in(""), (false, None));
        assert_eq!(parse_env_opt_in("0"), (false, None));
        assert_eq!(parse_env_opt_in("off"), (false, None));
        assert_eq!(parse_env_opt_in("1"), (true, None));
        assert_eq!(parse_env_opt_in("true"), (true, None));
        let (en, p) = parse_env_opt_in(r"D:\Tools\OptiScaler\nvngx.dll");
        assert!(en);
        assert_eq!(p.as_deref(), Some(Path::new(r"D:\Tools\OptiScaler\nvngx.dll")));
    }

    #[test]
    fn ngx_struct_layouts_match_sdk_abi() {
        assert_eq!(std::mem::size_of::<FeatureCommonInfo>(), 32);
        assert_eq!(std::mem::size_of::<FeatureCommonInfoInternal>(), 40);
        assert_eq!(LAYOUT_MSVC.set_u32, 4);
        assert_eq!(LAYOUT_MSVC.set_f32, 6);
        assert_eq!(LAYOUT_MSVC.set_d3d12, 1);
        assert_eq!(LAYOUT_MSVC.get_u32, 12);
        assert_eq!(LAYOUT_MSVC.get_f32, 14);
    }
}
