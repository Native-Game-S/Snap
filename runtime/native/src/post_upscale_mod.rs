//! Native Post-Upscale D3D12 Mod Render Hook (`snap_mod_api.h` ABI v2).
//!
//! Invoked immediately after RAGE's unified upscaler dispatch (`0x0290_b0a0`) completes for ANY
//! upscaler backend (Native TAA2, AMD FSR 3.1/4.1, Intel XeSS 3, NVIDIA DLSS 4.5, or External NGX),
//! BEFORE HUD/UI composition and BEFORE Frame Generation.
//!
//! Invariants:
//! - **Zero overhead when unused**: when no mod has registered a callback (`ACTIVE_CB_COUNT == 0`),
//!   `has_callbacks()` is a single relaxed atomic load (~1 ns): zero locks, zero barriers, zero
//!   command-list work.
//! - **Strict Enhanced Barrier hygiene**: RAGE owns its scene color (`output`) and `depth` textures
//!   under RAGE's Enhanced Barrier tracker (`0x04db_ce00`). This module transitions `output` to
//!   `UNORDERED_ACCESS` (`0x105`) via `0x04db_ce00`, flushes pending barriers (`0x04e3_4010`), runs
//!   registered callbacks with `output` in `UAV` and `depth` in `ALL_SHADER_RESOURCE`, always
//!   restores RAGE CL state (`0x04e8_a9e0`), and transitions `output` back to `ALL_SHADER_RESOURCE`
//!   (`0x103`) via `0x04db_ce00` — zero Legacy/Enhanced barrier mixing.
//! - **Fault isolation**: panics inside a callback are caught; invalid arguments fail cleanly.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows_core::Interface;

use crate::framegen::CameraBasis;
use crate::safety;

pub const POST_UPSCALE_FRAME_ABI_VER: u32 = 1;

pub const UPSCALER_KIND_TAA2: u32 = 0;
pub const UPSCALER_KIND_FSR: u32 = 1;
pub const UPSCALER_KIND_DLSS: u32 = 2;
pub const UPSCALER_KIND_XESS: u32 = 3;
pub const UPSCALER_KIND_EXT_NGX: u32 = 4;

pub const POST_UPSCALE_FLAG_HDR: u32 = 1 << 0;
pub const POST_UPSCALE_FLAG_RESET: u32 = 1 << 1;
pub const POST_UPSCALE_FLAG_DEPTH_INVERTED: u32 = 1 << 2;

const RAGE_STATE_SHADER_RESOURCE: u16 = 0x0103;
const RAGE_STATE_UNORDERED_ACCESS: u16 = 0x0105;
const RVA_RAGE_IMG_BARRIER_LIMIT: usize = 0x0a94_3ab8;
const RVA_RAGE_TRANSITION_IMG: usize = 0x04db_ce00;
const RVA_SUBCTX_FLUSH_BARRIERS: usize = 0x04e3_4010;
const RVA_SUBCTX_ENSURE_CL: usize = 0x0018_8430;
const RVA_CTX_RESTORE_STATE: usize = 0x04e8_a9e0;

/// Exact C-ABI mirror of `Gta6ModPostUpscaleFrameV1` in `mods_sdk/snap_mod_api.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Gta6ModPostUpscaleFrameV1 {
    pub struct_size: u32,
    pub abi_version: u32,
    /// Open Direct `ID3D12GraphicsCommandList*` (`D3D12_COMMAND_LIST_TYPE_DIRECT`).
    pub command_list: *mut c_void,
    /// Post-upscale HDR scene color `ID3D12Resource*` in `D3D12_RESOURCE_STATE_UNORDERED_ACCESS`.
    /// Callbacks MUST leave this resource in `UNORDERED_ACCESS` upon return.
    pub output_resource: *mut c_void,
    /// Render-resolution depth `ID3D12Resource*` in `NON_PIXEL_SHADER_RESOURCE | PIXEL_SHADER_RESOURCE`.
    pub depth_resource: *mut c_void,
    /// Render-resolution motion vectors `ID3D12Resource*` in `NON_PIXEL_SHADER_RESOURCE | PIXEL_SHADER_RESOURCE` (nullable).
    pub motion_vectors_resource: *mut c_void,
    pub render_width: u32,
    pub render_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub jitter_x: f32,
    pub jitter_y: f32,
    pub camera_pos: [f32; 3],
    pub camera_right: [f32; 3],
    pub camera_up: [f32; 3],
    pub camera_forward: [f32; 3],
    pub camera_near: f32,
    pub camera_far: f32,
    pub camera_fov_y: f32,
    pub camera_aspect: f32,
    /// `0=TAA2, 1=FSR, 2=DLSS, 3=XeSS, 4=ExternalNGX`.
    pub upscaler_kind: u32,
    /// Bitmask: `1<<0 = HDR`, `1<<1 = Reset`, `1<<2 = DepthInverted`.
    pub flags: u32,
}

pub type Gta6ModPostUpscaleFn =
    unsafe extern "C" fn(user_data: *mut c_void, frame: *const Gta6ModPostUpscaleFrameV1);

#[derive(Clone, Copy)]
struct CallbackEntry {
    handle: u64,
    func: Gta6ModPostUpscaleFn,
    user_data: usize,
}

static CALLBACKS: Mutex<Vec<CallbackEntry>> = Mutex::new(Vec::new());
static ACTIVE_CB_COUNT: AtomicU32 = AtomicU32::new(0);
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
static DISPATCH_COUNT: AtomicU64 = AtomicU64::new(0);
static PANIC_COUNT: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn has_callbacks() -> bool {
    ACTIVE_CB_COUNT.load(Ordering::Relaxed) != 0
}

pub fn register_callback(
    func: Option<Gta6ModPostUpscaleFn>,
    user_data: *mut c_void,
    out_handle: *mut u64,
) -> i32 {
    let (Some(cb), false) = (func, out_handle.is_null()) else {
        return -1; // GTA6_MOD_ERR_INVALID_ARG
    };
    let h = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed).max(1);
    let mut list = CALLBACKS.lock();
    list.push(CallbackEntry {
        handle: h,
        func: cb,
        user_data: user_data as usize,
    });
    let count = list.len() as u32;
    ACTIVE_CB_COUNT.store(count, Ordering::Release);
    drop(list);
    unsafe {
        *out_handle = h;
    }
    safety::log_line(&format!(
        "[PostUpscaleMod] registered callback handle={h} (active={count})"
    ));
    0 // GTA6_MOD_OK
}

pub fn unregister_callback(handle: u64) -> i32 {
    if handle == 0 {
        return -1;
    }
    let mut list = CALLBACKS.lock();
    let before = list.len();
    list.retain(|e| e.handle != handle);
    let after = list.len();
    ACTIVE_CB_COUNT.store(after as u32, Ordering::Release);
    drop(list);
    if after < before {
        safety::log_line(&format!(
            "[PostUpscaleMod] unregistered callback handle={handle} (active={after})"
        ));
        0
    } else {
        -1
    }
}

#[inline]
unsafe fn image_view_parts(view: *const u8) -> (*mut u8, *mut c_void, (u32, u32)) {
    if (view as usize) < 0x10000 {
        return (std::ptr::null_mut(), std::ptr::null_mut(), (0, 0));
    }
    unsafe {
        let img = *(view.add(0x08) as *const *mut u8);
        if (img as usize) < 0x10000 {
            return (std::ptr::null_mut(), std::ptr::null_mut(), (0, 0));
        }
        let res = *(img.add(0x20) as *const *mut c_void);
        if res.is_null() {
            return (img, std::ptr::null_mut(), (0, 0));
        }
        let base_w = *(img.add(0x38) as *const u16);
        let base_h = *(img.add(0x3a) as *const u16);
        let vflags = *view.add(0x12);
        let mip = (vflags >> 1) & 0x0f;
        let w = (u32::from(base_w) >> mip).max(1);
        let h = (u32::from(base_h) >> mip).max(1);
        (img, res, (w, h))
    }
}

unsafe fn rage_transition_img(base: usize, sga_ctx: *mut u8, img: *mut u8, rage_state: u16) {
    if (img as usize) < 0x10000 || (sga_ctx as usize) < 0x10000 {
        return;
    }
    unsafe {
        let tid = *(img.add(0x12) as *const u16);
        let limit = *((base + RVA_RAGE_IMG_BARRIER_LIMIT) as *const u16);
        if tid.wrapping_sub(1) < limit {
            *sga_ctx.add(0x121a4) = 1;
            let subres_all = [0xffu8; 6];
            let transition_img: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const u8, u16) =
                std::mem::transmute(base + RVA_RAGE_TRANSITION_IMG);
            transition_img(sga_ctx, 0, img, subres_all.as_ptr(), rage_state);
        }
    }
}

fn current_upscaler_kind() -> u32 {
    if crate::fsr::last_selected_mode() != crate::fsr::RAGE_UPSCALER_FSR {
        return UPSCALER_KIND_TAA2;
    }
    match crate::fsr::active_external_mode() {
        crate::fsr::UpscaleMode::Fsr => UPSCALER_KIND_FSR,
        crate::fsr::UpscaleMode::Dlss => UPSCALER_KIND_DLSS,
        crate::fsr::UpscaleMode::Xess => UPSCALER_KIND_XESS,
        crate::fsr::UpscaleMode::ExtNgx => UPSCALER_KIND_EXT_NGX,
        crate::fsr::UpscaleMode::Taa2 => UPSCALER_KIND_TAA2,
    }
}

/// Dispatches all registered post-upscale callbacks on RAGE's open Direct command list.
/// Caller guarantees `orig(out_result, params)` (`0x0290_b0a0`) has already finished.
pub unsafe fn invoke_after_upscaler(
    base: usize,
    tls0: *mut u8,
    out_result: *const u8,
    params: *const u8,
    jitter: (f32, f32),
    camera: Option<CameraBasis>,
    near_far: (f32, f32),
    fov_y: f32,
    aspect: f32,
    reset: bool,
) {
    if !has_callbacks()
        || base == 0
        || tls0.is_null()
        || out_result.is_null()
        || params.is_null()
    {
        return;
    }
    let snapshot: Vec<CallbackEntry> = {
        let list = CALLBACKS.lock();
        if list.is_empty() {
            return;
        }
        list.clone()
    };

    unsafe {
        // Resolve output `sga::ImageView*` matching RAGE `0x017bf070` / `0x00ddc560`:
        // prefer `[out_result + 0x30]` (upscaled output view), fall back to `[out_result + 0x00]`.
        let mut out_view = *(out_result.add(0x30) as *const *const u8);
        if (out_view as usize) < 0x10000 {
            out_view = *(out_result as *const *const u8);
        }
        let (out_img, out_res, mut out_dims) = image_view_parts(out_view);
        if out_res.is_null() {
            return;
        }
        // Validate dimensions against actual D3D12 resource desc when view dims are unavailable.
        if out_dims.0 == 0 || out_dims.1 == 0 {
            let md = std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(out_res));
            let d = md.GetDesc();
            out_dims = (d.Width as u32, d.Height);
        }
        if out_dims.0 < 64 || out_dims.1 < 64 {
            return;
        }

        let depth_view = *(params.add(0x08) as *const *const u8);
        let mv_view = *(params.add(0x28) as *const *const u8);
        let (_depth_img, depth_res, mut render_dims) = image_view_parts(depth_view);
        let (_mv_img, mv_res, _) = image_view_parts(mv_view);
        if (render_dims.0 == 0 || render_dims.1 == 0) && !depth_res.is_null() {
            let md = std::mem::ManuallyDrop::new(ID3D12Resource::from_raw(depth_res));
            let d = md.GetDesc();
            render_dims = (d.Width as u32, d.Height);
        }
        if render_dims.0 == 0 || render_dims.1 == 0 {
            render_dims = out_dims;
        }

        let sga_ctx = *(tls0.add(0x12a8) as *const *mut u8);
        if (sga_ctx as usize) < 0x10000 {
            return;
        }

        // 1. Transition RAGE's output texture to UNORDERED_ACCESS via RAGE's own Enhanced Barrier
        //    tracker (`0x04db_ce00`, `0x105`), flush barriers, and obtain the open Direct CL.
        rage_transition_img(base, sga_ctx, out_img, RAGE_STATE_UNORDERED_ACCESS);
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
            rage_transition_img(base, sga_ctx, out_img, RAGE_STATE_SHADER_RESOURCE);
            return;
        }

        let cam = camera.unwrap_or(CameraBasis {
            pos: [0.0; 3],
            right: [1.0, 0.0, 0.0],
            up: [0.0, 0.0, 1.0],
            forward: [0.0, 1.0, 0.0],
        });
        let mut flags = POST_UPSCALE_FLAG_HDR | POST_UPSCALE_FLAG_DEPTH_INVERTED;
        if reset {
            flags |= POST_UPSCALE_FLAG_RESET;
        }
        let frame = Gta6ModPostUpscaleFrameV1 {
            struct_size: std::mem::size_of::<Gta6ModPostUpscaleFrameV1>() as u32,
            abi_version: POST_UPSCALE_FRAME_ABI_VER,
            command_list: cl_raw,
            output_resource: out_res,
            depth_resource: depth_res,
            motion_vectors_resource: mv_res,
            render_width: render_dims.0,
            render_height: render_dims.1,
            output_width: out_dims.0,
            output_height: out_dims.1,
            jitter_x: jitter.0,
            jitter_y: jitter.1,
            camera_pos: cam.pos,
            camera_right: cam.right,
            camera_up: cam.up,
            camera_forward: cam.forward,
            camera_near: near_far.0,
            camera_far: near_far.1,
            camera_fov_y: fov_y,
            camera_aspect: aspect,
            upscaler_kind: current_upscaler_kind(),
            flags,
        };

        // 2. Invoke registered callbacks inside unwind isolation.
        for entry in &snapshot {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (entry.func)(entry.user_data as *mut c_void, &frame);
            }));
            if res.is_err() && PANIC_COUNT.fetch_add(1, Ordering::Relaxed) < 8 {
                safety::log_line(&format!(
                    "[PostUpscaleMod] WARN: callback handle={} panicked; isolated",
                    entry.handle
                ));
            }
        }
        let n = DISPATCH_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 {
            safety::log_line(&format!(
                "[PostUpscaleMod] first dispatch OK: callbacks={} upscaler={} render={}x{} output={}x{} depth={} mv={}",
                snapshot.len(),
                frame.upscaler_kind,
                frame.render_width,
                frame.render_height,
                frame.output_width,
                frame.output_height,
                !frame.depth_resource.is_null(),
                !frame.motion_vectors_resource.is_null(),
            ));
        }

        // 3. Always restore RAGE CL descriptor heaps & PSO state, then return output to SRV state.
        let restore_state: unsafe extern "C" fn(*mut u8) =
            std::mem::transmute(base + RVA_CTX_RESTORE_STATE);
        restore_state(sga_ctx);
        rage_transition_img(base, sga_ctx, out_img, RAGE_STATE_SHADER_RESOURCE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    unsafe extern "C" fn test_cb(user_data: *mut c_void, frame: *const Gta6ModPostUpscaleFrameV1) {
        if !user_data.is_null() && !frame.is_null() {
            let ctr = unsafe { &*(user_data as *const AtomicUsize) };
            ctr.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn post_upscale_frame_abi_layout_is_pinned() {
        assert_eq!(std::mem::size_of::<Gta6ModPostUpscaleFrameV1>(), 136);
        assert_eq!(std::mem::align_of::<Gta6ModPostUpscaleFrameV1>(), 8);
    }

    #[test]
    fn post_upscale_register_unregister_roundtrip() {
        let mut h1: u64 = 0;
        let mut h2: u64 = 0;
        let ctr = AtomicUsize::new(0);
        // Invalid args fail cleanly.
        assert_eq!(register_callback(None, std::ptr::null_mut(), &mut h1), -1);
        assert_eq!(register_callback(Some(test_cb), std::ptr::null_mut(), std::ptr::null_mut()), -1);
        assert_eq!(unregister_callback(0), -1);

        assert_eq!(
            register_callback(Some(test_cb), (&raw const ctr).cast_mut().cast(), &mut h1),
            0
        );
        assert_ne!(h1, 0);
        assert!(has_callbacks());

        assert_eq!(
            register_callback(Some(test_cb), (&raw const ctr).cast_mut().cast(), &mut h2),
            0
        );
        assert_ne!(h2, h1);

        assert_eq!(unregister_callback(h1), 0);
        assert_eq!(unregister_callback(h1), -1); // double unregister rejected
        assert_eq!(unregister_callback(h2), 0);
    }
}
