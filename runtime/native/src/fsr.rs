//! Native PC AMD FidelityFX / FSR 3.1+ loader (`amd_fidelityfx_dx12.dll`).
//!
//! Invokes official PC `amd_fidelityfx_dx12.dll` (`ffxCreateContext` / `ffxDestroyContext` /
//! `ffxDispatch` / `ffxQuery`) directly with RAGE's native PC `ID3D12Device*`,
//! `ID3D12GraphicsCommandList*`, and `ID3D12Resource*` pointers. When `amd_fidelityfx_dx12.dll`
//! is absent, honestly reports `FFX_API_RETURN_ERROR_RUNTIME_ERROR` (`0` fake contexts,
//! `0` silent no-op dispatches).

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::safety;

pub const FFX_API_RETURN_OK: u32 = 0;
pub const FFX_API_RETURN_ERROR_PARAMETER: u32 = 1;
pub const FFX_API_RETURN_ERROR_RUNTIME_ERROR: u32 = 2;

const FFX_API_QUERY_DESC_TYPE_GETVERSIONS: u64 = 0x0000_0004;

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

type FnCreate = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader, *const c_void) -> u32;
type FnDestroy = unsafe extern "system" fn(*mut *mut c_void, *const c_void) -> u32;
type FnDispatch = unsafe extern "system" fn(*mut *mut c_void, *const FfxApiHeader) -> u32;
type FnQuery = unsafe extern "system" fn(*mut *mut c_void, *mut FfxApiHeader) -> u32;

struct PcFfxDll {
    _hmod: HMODULE,
    create: FnCreate,
    destroy: FnDestroy,
    dispatch: FnDispatch,
    query: FnQuery,
}
unsafe impl Send for PcFfxDll {}
unsafe impl Sync for PcFfxDll {}

static PC_FFX: OnceLock<Option<PcFfxDll>> = OnceLock::new();

fn pc_ffx() -> Option<&'static PcFfxDll> {
    PC_FFX
        .get_or_init(|| unsafe {
            let build_dir = safety::build_dir();
            let assets_dir = std::env::var("GTA6_ASSETS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(r"assets"));
            let candidates = [
                build_dir.join("amd_fidelityfx_dx12.dll"),
                assets_dir.join("amd_fidelityfx_dx12.dll"),
                PathBuf::from("amd_fidelityfx_dx12.dll"),
            ];
            for p in &candidates {
                let mut wide: Vec<u16> = p.as_os_str().to_string_lossy().encode_utf16().collect();
                wide.push(0);
                let hmod = LoadLibraryW(wide.as_ptr());
                if hmod.is_null() {
                    continue;
                }
                let (c, d, dp, q) = (
                    GetProcAddress(hmod, b"ffxCreateContext\0".as_ptr()),
                    GetProcAddress(hmod, b"ffxDestroyContext\0".as_ptr()),
                    GetProcAddress(hmod, b"ffxDispatch\0".as_ptr()),
                    GetProcAddress(hmod, b"ffxQuery\0".as_ptr()),
                );
                if let (Some(c), Some(d), Some(dp), Some(q)) = (c, d, dp, q) {
                    safety::log_line(&format!(
                        "NativeFSR loaded official PC AMD FidelityFX DX12: {}",
                        p.display()
                    ));
                    return Some(PcFfxDll {
                        _hmod: hmod,
                        create: std::mem::transmute::<_, FnCreate>(c),
                        destroy: std::mem::transmute::<_, FnDestroy>(d),
                        dispatch: std::mem::transmute::<_, FnDispatch>(dp),
                        query: std::mem::transmute::<_, FnQuery>(q),
                    });
                }
            }
            safety::log_line("NativeFSR: amd_fidelityfx_dx12.dll not installed — external FSR unavailable");
            None
        })
        .as_ref()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_create(
    context: *mut *mut c_void,
    desc: *mut FfxApiHeader,
    mem_cb: *const c_void,
) -> u32 {
    if context.is_null() || desc.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        return unsafe { (dll.create)(context, desc, mem_cb) };
    }
    unsafe { *context = std::ptr::null_mut() };
    FFX_API_RETURN_ERROR_RUNTIME_ERROR
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_fsr_destroy(
    context: *mut *mut c_void,
    mem_cb: *const c_void,
) -> u32 {
    if context.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        return unsafe { (dll.destroy)(context, mem_cb) };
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
    if context.is_null() || desc.is_null() {
        return FFX_API_RETURN_ERROR_PARAMETER;
    }
    if let Some(dll) = pc_ffx() {
        return unsafe { (dll.dispatch)(context, desc) };
    }
    FFX_API_RETURN_ERROR_RUNTIME_ERROR
}
