//! Phase 2.2 / R2-05 Native Windows D3D12 Descriptor Heaps, Views & Copies.
//!
//! Pure native PC D3D12 descriptor architecture (R2-05 bridge demolished):
//! - Global shader-visible view heap (`HEAP0`): 327,680 persistent `POOL0` slots +
//!   32,768 write-only global-block slots + 637,472 transient snapshot slots +
//!   32 typed NULL + 2,048 raw SRV slots.
//! - `POOL0` (`0..327,680`) uses a CPU-only staging heap (identical to native samplers):
//!   each persistent view is created **once** into its CPU staging handle and published
//!   via `CopyDescriptorsSimple(1, gpu_vis, cpu_stg)` (zero double `Create*View`, zero
//!   global-block mirror, zero `HEAP_SLOTS` lookup).
//! - All transient `BIG0` CBVs/SRVs/UAVs (`cbv_inline1..4`, `big0_lazy_srv_gfx/comp`,
//!   `big0_srv_gfx/comp`, `big0_uav_gfx/comp`) and persistent Structured->RAW sites
//!   (`buf_srv3`, `uav_buf1`, `uav_buf3`) build final PC views directly in `.gta6pc`
//!   at creation time with zero runtime CBV/Structured->RAW translation.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_LAYOUT_SHADER_RESOURCE, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS, D3D12_BUFFER_SRV,
    D3D12_BUFFER_SRV_FLAG_RAW, D3D12_BUFFER_UAV, D3D12_BUFFER_UAV_FLAG_RAW,
    D3D12_CONSTANT_BUFFER_VIEW_DESC, D3D12_CPU_DESCRIPTOR_HANDLE,
    D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, D3D12_DEPTH_STENCIL_VIEW_DESC,
    D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_HEAP_TYPE_DSV, D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
    D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, D3D12_FILTER_MIN_MAG_MIP_LINEAR,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT,
    D3D12_MIP_REGION, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV,
    D3D12_RENDER_TARGET_VIEW_DESC, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DESC1, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE1D, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_DIMENSION_TEXTURE3D,
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_SAMPLER_DESC,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_SHADER_RESOURCE_VIEW_DESC_0,
    D3D12_SRV_DIMENSION_BUFFER, D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
    D3D12_SRV_DIMENSION_TEXTURE1D, D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
    D3D12_SRV_DIMENSION_TEXTURE2D, D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
    D3D12_SRV_DIMENSION_TEXTURE2DMS, D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY,
    D3D12_SRV_DIMENSION_TEXTURE3D, D3D12_SRV_DIMENSION_TEXTURECUBE,
    D3D12_SRV_DIMENSION_TEXTURECUBEARRAY, D3D12_TEX1D_ARRAY_SRV, D3D12_TEX1D_ARRAY_UAV,
    D3D12_TEX1D_SRV, D3D12_TEX1D_UAV, D3D12_TEX2D_ARRAY_SRV, D3D12_TEX2D_ARRAY_UAV,
    D3D12_TEX2D_SRV, D3D12_TEX2D_UAV, D3D12_TEX2DMS_ARRAY_SRV, D3D12_TEX2DMS_SRV,
    D3D12_TEX3D_SRV, D3D12_TEX3D_UAV, D3D12_TEXCUBE_ARRAY_SRV,
    D3D12_TEXCUBE_SRV, D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
    D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN,
    D3D12_UAV_DIMENSION_BUFFER, D3D12_UAV_DIMENSION_TEXTURE1D,
    D3D12_UAV_DIMENSION_TEXTURE1DARRAY, D3D12_UAV_DIMENSION_TEXTURE2D,
    D3D12_UAV_DIMENSION_TEXTURE2DARRAY, D3D12_UAV_DIMENSION_TEXTURE3D,
    D3D12_UNORDERED_ACCESS_VIEW_DESC, D3D12_UNORDERED_ACCESS_VIEW_DESC_0, ID3D12DescriptorHeap,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows_core::Interface;

use crate::{big0, buffer, device, image, safety};

pub const POOL0_SLOTS: u32 = 327_680;
pub const HEAP0_PERSISTENT_SLOTS: u32 = 360_448;
pub const TYPED_NULL_SLOTS: u32 = 32;
pub const SYS_RAW_SRV_SLOTS: u32 = 2048;
pub const VIEW_SLOTS: u32 = 1_000_000 - TYPED_NULL_SLOTS - SYS_RAW_SRV_SLOTS;

const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;

const RVA_SAMP_DELTA: usize = 0x075e_7010;
const RVA_NULL_SRV_TBL: usize = 0x075e_7540;
const RVA_NULL_UAV_TBL: usize = 0x075e_7570;
const RVA_NULL_CBV_PTR: usize = 0x075e_7598;

// Telemetry counters (read by BD-009 FRAME_PERF / Frame #N diagnostics)
static PC_SNAPSHOTS: AtomicU64 = AtomicU64::new(0);
static PC_COPIED: AtomicU64 = AtomicU64::new(0);
static CNT_RAW_UNRESOLVED: AtomicU64 = AtomicU64::new(0);
static CNT_UNALIGNED_STRUCT_SRV: AtomicU64 = AtomicU64::new(0);
static CNT_UNALIGNED_STRUCT_UAV: AtomicU64 = AtomicU64::new(0);
static PERF_SNAPSHOT_NS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn unaligned_struct_counts() -> (u64, u64) {
    (
        CNT_UNALIGNED_STRUCT_SRV.load(Ordering::Relaxed),
        CNT_UNALIGNED_STRUCT_UAV.load(Ordering::Relaxed),
    )
}

#[inline]
pub(crate) fn flush_cl_snapshot_stats(snaps: u64, copied: u64, ns: u64) {
    if snaps != 0 {
        PC_SNAPSHOTS.fetch_add(snaps, Ordering::Relaxed);
    }
    if copied != 0 {
        PC_COPIED.fetch_add(copied, Ordering::Relaxed);
    }
    if ns != 0 {
        PERF_SNAPSHOT_NS.fetch_add(ns, Ordering::Relaxed);
    }
    crate::stutter::note_snapshot_batch(snaps, ns);
}
static DESC_CPU_META_RAM_BYTES: AtomicU64 = AtomicU64::new(0);
static DESC_CPU_MIRROR_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn cpu_ram_breakdown() -> (u64, u64) {
    (
        DESC_CPU_META_RAM_BYTES.load(Ordering::Relaxed),
        DESC_CPU_MIRROR_BYTES.load(Ordering::Relaxed),
    )
}

// =============================================================================
// C-ABI Mirror Structs (shared with pe_relinker EXE calls & BD-009 queries)
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NativeDescriptorHeapDesc {
    pub kind: u32,
    pub count: u32,
    pub flags: u32,
    pub nodes: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NativeDescStats {
    pub snapshots: u64,
    pub copied: u64,
    pub raw_unresolved: u64,
    pub pop_us_delta: u64,
    pub dyncbv_ns_delta: u64,
    pub dyncbv_cnt_delta: u64,
    pub dyncbv_r0_cnt_delta: u64,
}

/// Native PC descriptor CPU-handle stride handed to RAGE (`GetDescriptorHandleIncrementSize`).
#[inline]
pub fn cpu_handle_step(kind: u32) -> u32 {
    let Some(g) = device::gpu() else {
        return if kind == 1 { 16 } else { 32 };
    };
    match kind {
        0 => unsafe { g.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) },
        1 => unsafe {
            g.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)
        },
        2 => unsafe { g.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) },
        3 => unsafe {
            g.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV)
        },
        _ => 32,
    }
}

// =============================================================================
// NativeDescriptorHeap Metadata (ZERO COM vtable — RAGE holds real PC ID3D12DescriptorHeap*)
// =============================================================================

#[allow(dead_code)]
pub struct NativeDescriptorHeap {
    pub native_raw: usize,
    pub desc: NativeDescriptorHeapDesc,
    pub native_heap: Option<ID3D12DescriptorHeap>,
    pub native_cpu_start: usize,
    pub native_gpu_start: u64,
    pub native_inc: u32,
    pub cpu_step: u32,
    pub native_count: u32,
    pub staging_count: u32,
    pub persistent_slots: u32,
    pub cpu_staging_heap: Option<ID3D12DescriptorHeap>,
    pub cpu_staging_start: usize,
    pub slot_res_raw: Option<Box<[AtomicUsize]>>,
    pub slot_null_info: Option<Box<[AtomicU32]>>,
}
unsafe impl Send for NativeDescriptorHeap {}
unsafe impl Sync for NativeDescriptorHeap {}

impl NativeDescriptorHeap {
    #[inline]
    fn gpu_visible_cpu_handle(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.native_cpu_start + (slot as usize) * (self.native_inc as usize),
        }
    }

    #[inline]
    fn cpu_staging_handle(&self, slot: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        if self.cpu_staging_start != 0 && slot < self.staging_count {
            Some(D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: self.cpu_staging_start + (slot as usize) * (self.native_inc as usize),
            })
        } else {
            None
        }
    }

    #[inline]
    fn publish_pool0_slot(&self, g: &device::NativeGpu, slot: u32, stg: D3D12_CPU_DESCRIPTOR_HANDLE) {
        let vis = self.gpu_visible_cpu_handle(slot);
        unsafe {
            g.device.CopyDescriptorsSimple(
                1,
                vis,
                stg,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }
        if crate::diag_shader_capture::enabled() {
            crate::diag_shader_capture::note_desc_mirror(stg.ptr, slot);
        }
        crate::diag_desc_audit::bump_pool0_slot(slot);
    }

    #[inline]
    fn persistent_slot(&self, handle: u64) -> u32 {
        let base = self.cpu_staging_start as u64;
        let step = u64::from(self.native_inc);
        let rel = handle.wrapping_sub(base);
        assert!(
            rel < u64::from(HEAP0_PERSISTENT_SLOTS) * step && rel % step == 0,
            "invalid HEAP0 persistent handle {handle:#x} base={base:#x} step={step}"
        );
        (rel / step) as u32
    }
}

// =============================================================================
// Heap Lifetime Cleanup + O(1) Global View Heap Access
// =============================================================================

static HEAP_LIFETIME: OnceLock<Mutex<Vec<(usize, usize)>>> = OnceLock::new();
static VIEW_HEAP: AtomicPtr<NativeDescriptorHeap> = AtomicPtr::new(std::ptr::null_mut());
static SAMPLER_SV_CPU_START: AtomicUsize = AtomicUsize::new(0);
static SAMPLER_SV_INC: AtomicU32 = AtomicU32::new(0);
// Packed `(wrap_epoch << 32) | cursor`: both ring wrap-around and heap re-init atomically
// advance `wrap_epoch` and reset `cursor`, invalidating every thread-local chunk immediately.
static TRANSIENT_R0_STATE: AtomicU64 = AtomicU64::new(1u64 << 32);

#[inline]
fn reset_transient_r0_ring() {
    let _ = TRANSIENT_R0_STATE.fetch_update(Ordering::AcqRel, Ordering::Acquire, |st| {
        let next_ep = ((st >> 32) as u32).wrapping_add(1).max(1);
        Some(u64::from(next_ep) << 32)
    });
}

#[inline]
fn heap_lifetime() -> &'static Mutex<Vec<(usize, usize)>> {
    HEAP_LIFETIME.get_or_init(|| Mutex::new(Vec::with_capacity(16)))
}

/// Called from `retire::release_raw_com` when an `IUnknown::Release` drops a COM object's
/// refcount to `1` — if it matches a tracked `ID3D12DescriptorHeap*`, that last ref is our
/// own `NativeDescriptorHeap::native_heap` clone, so drop the metadata cleanly.
pub fn maybe_unregister_last_heap_ref(native_raw: usize) {
    if native_raw == 0 {
        return;
    }
    let Some(lock) = HEAP_LIFETIME.get() else {
        return;
    };
    let meta = {
        let mut list = lock.lock();
        list.iter()
            .position(|&(r, _)| r == native_raw)
            .map(|i| list.swap_remove(i).1 as *mut NativeDescriptorHeap)
    };
    if let Some(meta_ptr) = meta {
        let boxed = unsafe { Box::from_raw(meta_ptr) };
        if boxed.desc.kind == 0 && boxed.native_gpu_start != 0 {
            assert_eq!(VIEW_HEAP.swap(std::ptr::null_mut(), Ordering::AcqRel), meta_ptr);
        }
        let meta_b = (boxed.persistent_slots as u64) * 12;
        let stg_b = (boxed.staging_count as u64) * (boxed.native_inc as u64);
        let _ = DESC_CPU_META_RAM_BYTES.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |c| Some(c.saturating_sub(meta_b)),
        );
        let _ = DESC_CPU_MIRROR_BYTES.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |c| Some(c.saturating_sub(stg_b)),
        );
        drop(boxed);
    }
}

/// O(1) classifier checking if `handle` lies in `VIEW_HEAP`'s persistent range (`0..360,448`).
#[inline]
fn view_heap_slot(handle: u64) -> Option<(&'static NativeDescriptorHeap, u32)> {
    if handle < 0x10000 {
        return None;
    }
    let vp = VIEW_HEAP.load(Ordering::Acquire);
    if vp.is_null() {
        return None;
    }
    let vh = unsafe { &*vp };
    let base = vh.cpu_staging_start as u64;
    let step = u64::from(vh.native_inc);
    let span = u64::from(HEAP0_PERSISTENT_SLOTS) * step;
    let rel = handle.wrapping_sub(base);
    if rel < span {
        assert_eq!(rel % step, 0, "misaligned view descriptor {handle:#x} base={base:#x} step={step}");
        Some((vh, (rel / step) as u32))
    } else {
        None
    }
}

/// O(1) lookup of a persistent `HEAP0` (`POOL0` + global-block) shader-visible descriptor index
/// from its CPU staging handle (`sga::ShaderResourceView + 0x18`).
#[inline]
pub(crate) fn persistent_srv_slot(handle: u64) -> Option<u32> {
    view_heap_slot(handle).map(|(_, slot)| slot)
}

// =============================================================================
// O(1) Destroyable-Resource Descriptor Slot Scrubbing (Zero Stale Bindless Page Faults!)
// =============================================================================

const NULL_KIND_RAW_BUF_SRV: u8 = 1;
const NULL_KIND_TYPED_BUF_SRV: u8 = 2;
const NULL_KIND_STRUCT_BUF_SRV: u8 = 3;
const NULL_KIND_TEX1D_SRV: u8 = 4;
const NULL_KIND_TEX1D_ARR_SRV: u8 = 5;
const NULL_KIND_TEX2D_SRV: u8 = 6;
const NULL_KIND_TEX2D_ARR_SRV: u8 = 7;
const NULL_KIND_TEXCUBE_SRV: u8 = 8;
const NULL_KIND_TEXCUBE_ARR_SRV: u8 = 9;
const NULL_KIND_TEX3D_SRV: u8 = 10;
const NULL_KIND_RAW_BUF_UAV: u8 = 11;
const NULL_KIND_TYPED_BUF_UAV: u8 = 12;
const NULL_KIND_STRUCT_BUF_UAV: u8 = 13;
const NULL_KIND_TEX2D_UAV: u8 = 14;
const NULL_KIND_TEX2D_ARR_UAV: u8 = 15;
const NULL_KIND_TEX3D_UAV: u8 = 16;
const NULL_KIND_TEX1D_UAV: u8 = 17;
const NULL_KIND_TEX1D_ARR_UAV: u8 = 18;
const NULL_KIND_TEX2DMS_SRV: u8 = 19;
const NULL_KIND_TEX2DMS_ARR_SRV: u8 = 20;
const NULL_KIND_RTAS_SRV: u8 = 21;
const NULL_KIND_CBV: u8 = 22;
static RES_TO_SLOTS: OnceLock<[Mutex<FxHashMap<usize, Vec<(usize, u32)>>>; 64]> = OnceLock::new();

#[inline]
fn res_slot_stripe(res_raw: usize) -> &'static Mutex<FxHashMap<usize, Vec<(usize, u32)>>> {
    let arr = RES_TO_SLOTS.get_or_init(|| std::array::from_fn(|_| Mutex::new(FxHashMap::default())));
    &arr[(res_raw >> 6) & 63]
}

#[inline]
fn is_trackable_res_raw(res_raw: usize) -> bool {
    res_raw != 0 && !big0::is_big0_res_raw(res_raw) && !buffer::is_slab_res_raw(res_raw)
}

#[inline]
fn pack_null_info(kind: u8, dxgi_fmt: DXGI_FORMAT) -> u32 {
    pack_null_info_with_stride(kind, dxgi_fmt, 0)
}

#[inline]
fn pack_null_info_with_stride(kind: u8, dxgi_fmt: DXGI_FORMAT, stride: u32) -> u32 {
    (kind as u32) | (((dxgi_fmt.0 as u32) & 0xFF) << 8) | (stride.min(0xFFFF) << 16)
}

#[inline]
fn encode_srv_null_info(d: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>) -> u32 {
    let Some(d) = d else {
        return pack_null_info(NULL_KIND_TEX2D_SRV, DXGI_FORMAT(28));
    };
    let stride = 0u32;
    let kind = match d.ViewDimension {
        D3D12_SRV_DIMENSION_BUFFER => {
            let is_raw = unsafe { (d.Anonymous.Buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0 };
            let s = unsafe { d.Anonymous.Buffer.StructureByteStride };
            if is_raw || s > 0 {
                NULL_KIND_RAW_BUF_SRV
            } else {
                NULL_KIND_TYPED_BUF_SRV
            }
        }
        D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE => {
            return pack_null_info(NULL_KIND_RTAS_SRV, DXGI_FORMAT_UNKNOWN);
        }
        D3D12_SRV_DIMENSION_TEXTURE1D => NULL_KIND_TEX1D_SRV,
        D3D12_SRV_DIMENSION_TEXTURE1DARRAY => NULL_KIND_TEX1D_ARR_SRV,
        D3D12_SRV_DIMENSION_TEXTURE2DARRAY => NULL_KIND_TEX2D_ARR_SRV,
        D3D12_SRV_DIMENSION_TEXTURE2DMS if safety::adapter_is_warp() => NULL_KIND_TEX2DMS_SRV,
        D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY if safety::adapter_is_warp() => {
            NULL_KIND_TEX2DMS_ARR_SRV
        }
        D3D12_SRV_DIMENSION_TEXTURECUBE => NULL_KIND_TEXCUBE_SRV,
        D3D12_SRV_DIMENSION_TEXTURECUBEARRAY => NULL_KIND_TEXCUBE_ARR_SRV,
        D3D12_SRV_DIMENSION_TEXTURE3D => NULL_KIND_TEX3D_SRV,
        _ => NULL_KIND_TEX2D_SRV,
    };
    pack_null_info_with_stride(kind, d.Format, stride)
}

#[inline]
fn is_typeless_or_unknown_dxgi_fmt(raw_fmt: u32) -> bool {
    matches!(
        raw_fmt,
        0 | 1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 44 | 48 | 53 | 60 | 70 | 73 | 76 | 79
            | 82 | 90 | 92 | 94 | 97
    )
}

#[inline]
fn safe_null_uav_fmt(raw_fmt: u32) -> DXGI_FORMAT {
    let is_float_or_norm = matches!(
        raw_fmt,
        2 | 6 | 10 | 11 | 13 | 16 | 20 | 21 | 24 | 26 | 28 | 29 | 31 | 34 | 35 | 37 | 40 | 41
            | 45 | 46 | 49 | 51 | 54 | 55 | 56 | 58 | 61 | 63 | 65 | 66 | 67 | 85..=89 | 91 | 93
            | 115
    );
    if is_float_or_norm {
        DXGI_FORMAT(41) // DXGI_FORMAT_R32_FLOAT
    } else if raw_fmt == 3 {
        DXGI_FORMAT(3) // DXGI_FORMAT_R32G32B32A32_UINT
    } else {
        DXGI_FORMAT(42) // DXGI_FORMAT_R32_UINT
    }
}

#[inline]
fn encode_uav_null_info(d: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>) -> u32 {
    let Some(d) = d else {
        return pack_null_info(NULL_KIND_RAW_BUF_UAV, DXGI_FORMAT_R32_TYPELESS);
    };
    let fmt_u32 = d.Format.0 as u32;
    let kind = match d.ViewDimension {
        D3D12_UAV_DIMENSION_BUFFER => {
            let is_raw = unsafe { (d.Anonymous.Buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0) != 0 };
            let s = unsafe { d.Anonymous.Buffer.StructureByteStride };
            if is_raw || s > 0 || is_typeless_or_unknown_dxgi_fmt(fmt_u32) {
                return pack_null_info(NULL_KIND_RAW_BUF_UAV, DXGI_FORMAT_R32_TYPELESS);
            }
            NULL_KIND_TYPED_BUF_UAV
        }
        D3D12_UAV_DIMENSION_TEXTURE1D => NULL_KIND_TEX1D_UAV,
        D3D12_UAV_DIMENSION_TEXTURE1DARRAY => NULL_KIND_TEX1D_ARR_UAV,
        D3D12_UAV_DIMENSION_TEXTURE2D => NULL_KIND_TEX2D_UAV,
        D3D12_UAV_DIMENSION_TEXTURE2DARRAY => NULL_KIND_TEX2D_ARR_UAV,
        D3D12_UAV_DIMENSION_TEXTURE3D => NULL_KIND_TEX3D_UAV,
        _ => return pack_null_info(NULL_KIND_RAW_BUF_UAV, DXGI_FORMAT_R32_TYPELESS),
    };
    pack_null_info(kind, d.Format)
}

#[inline]
fn safe_null_srv_fmt(raw_fmt: u32) -> DXGI_FORMAT {
    if safety::adapter_is_warp() {
        let f = match raw_fmt {
            0 | 1 | 9 | 15 | 19 | 20 | 21 | 23 | 27 | 32 | 33 | 39 | 40 | 44 | 45 | 46 => 41,
            22 | 47 => 62,
            48 | 52 | 53 | 55 => 56,
            60 => 61,
            70 => 71,
            73 => 74,
            76 => 77,
            79 => 80,
            82 => 83,
            94 => 95,
            97 => 98,
            other => other,
        };
        return DXGI_FORMAT(f as i32);
    }
    let f = match raw_fmt {
        0 | 1 | 9 | 15 | 19 | 23 | 27 | 32 | 33 | 39 | 40 => 41,
        22 | 44 | 45 => 46,
        47 => 62,
        48 | 52 | 53 | 55 => 56,
        60 => 61,
        70 => 71,
        73 => 74,
        76 => 77,
        79 => 80,
        82 => 83,
        94 => 95,
        97 => 98,
        other => other,
    };
    DXGI_FORMAT(f as i32)
}

#[inline]
fn track_slot_resource(heap: &NativeDescriptorHeap, slot: u32, res_raw: usize, null_info: u32) {
    if heap.desc.kind != 0 || slot >= heap.persistent_slots {
        return;
    }
    let idx = slot as usize;
    let track_new = if is_trackable_res_raw(res_raw) {
        res_raw
    } else {
        0
    };
    let Some(ref sr) = heap.slot_res_raw else {
        return;
    };
    let Some(cell) = sr.get(idx) else {
        return;
    };
    if track_new == 0 && cell.load(Ordering::Relaxed) == 0 {
        return;
    }
    if track_new != 0 {
        if let Some(ref ni) = heap.slot_null_info {
            if let Some(a) = ni.get(idx) {
                a.store(null_info, Ordering::Relaxed);
            }
        }
    }
    let old_raw = cell.swap(track_new, Ordering::AcqRel);
    if old_raw == track_new {
        return;
    }
    let hptr = heap as *const NativeDescriptorHeap as usize;
    if old_raw != 0 {
        let mut g = res_slot_stripe(old_raw).lock();
        if let Some(list) = g.get_mut(&old_raw) {
            list.retain(|&p| p != (hptr, slot));
            if list.is_empty() {
                g.remove(&old_raw);
            }
        }
    }
    if track_new != 0 {
        let mut g = res_slot_stripe(track_new).lock();
        let list = g.entry(track_new).or_default();
        if !list.contains(&(hptr, slot)) {
            list.push((hptr, slot));
        }
    }
}

/// WARP-only (`g.caps.is_warp == true`) non-NULL zeroed 1x1/64B resource backing for NULL
/// descriptors: `d3d10warp.dll`'s SM 6.6 `ResourceDescriptorHeap[idx]` JIT code dereferences
/// `[CWarpResource + 0x388]` without null-checking `pResource = None`, crashing with `0xC0000005`
/// (`READ addr=0x388`) and removing the WARP device (`0x887A0005`). Hardware GPUs continue using
/// true `pResource = None` hardware NULL descriptors with zero VRAM allocation.
fn warp_null_backing_resource(
    g: &device::NativeGpu,
    kind: u8,
    view_fmt: DXGI_FORMAT,
    stride: u32,
) -> Option<(ID3D12Resource, DXGI_FORMAT)> {
    if !g.caps.is_warp {
        return None;
    }
    static CACHE: OnceLock<Mutex<FxHashMap<(u8, i32, u32), (ID3D12Resource, DXGI_FORMAT)>>> =
        OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(FxHashMap::default()));
    let norm_stride = if kind == NULL_KIND_STRUCT_BUF_SRV {
        stride.max(4)
    } else {
        0
    };
    let key = (kind, view_fmt.0, norm_stride);
    if let Some(r) = map.lock().get(&key).cloned() {
        return Some(r);
    }

    let is_uav = matches!(
        kind,
        NULL_KIND_RAW_BUF_UAV
            | NULL_KIND_TYPED_BUF_UAV
            | NULL_KIND_STRUCT_BUF_UAV
            | NULL_KIND_TEX1D_UAV
            | NULL_KIND_TEX1D_ARR_UAV
            | NULL_KIND_TEX2D_UAV
            | NULL_KIND_TEX2D_ARR_UAV
            | NULL_KIND_TEX3D_UAV
    );
    let is_buf = matches!(
        kind,
        NULL_KIND_RAW_BUF_SRV
            | NULL_KIND_TYPED_BUF_SRV
            | NULL_KIND_STRUCT_BUF_SRV
            | NULL_KIND_RAW_BUF_UAV
            | NULL_KIND_TYPED_BUF_UAV
            | NULL_KIND_STRUCT_BUF_UAV
    );
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut created: Option<ID3D12Resource> = None;
    let mut actual_view_fmt = view_fmt;

    if is_buf {
        let width = ((norm_stride as u64).max(16) * 16).max(256);
        let bdesc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if is_uav {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
        };
        let _ = unsafe {
            g.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &bdesc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut created,
            )
        };
        if crate::diag_ar::prio_enabled() {
            if let Some(r) = created.as_ref() {
                crate::diag_ar::maybe_prio(&g.device, r, &hp, bdesc.Flags);
            }
        }
        if crate::vram_ledger::enabled() {
            if let Some(r) = created.as_ref() {
                crate::vram_ledger::track_resource(
                    &g.device,
                    r,
                    crate::vram_ledger::Cat::DescNullBacking,
                );
            }
        }
    } else {
        let try_create_tex = |rfmt: DXGI_FORMAT| -> Option<ID3D12Resource> {
            let is_bc = matches!(rfmt.0, 70..=84 | 94..=99);
            let wh = if is_bc { 4u32 } else { 1u32 };
            let is_ms = matches!(kind, NULL_KIND_TEX2DMS_SRV | NULL_KIND_TEX2DMS_ARR_SRV);
            let (dim, h, depth_or_slices) = match kind {
                NULL_KIND_TEX1D_SRV
                | NULL_KIND_TEX1D_ARR_SRV
                | NULL_KIND_TEX1D_UAV
                | NULL_KIND_TEX1D_ARR_UAV => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1, 1),
                NULL_KIND_TEX3D_SRV | NULL_KIND_TEX3D_UAV => {
                    (D3D12_RESOURCE_DIMENSION_TEXTURE3D, wh, 1)
                }
                NULL_KIND_TEXCUBE_SRV | NULL_KIND_TEXCUBE_ARR_SRV => {
                    (D3D12_RESOURCE_DIMENSION_TEXTURE2D, wh, 6)
                }
                _ => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, wh, 1),
            };
            let flags = if is_ms {
                D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
            } else if is_uav {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            };
            let sample_count = if is_ms { 2 } else { 1 };
            let mut out: Option<ID3D12Resource> = None;
            if let Some(ref dev10) = g.device10 {
                let rd1 = D3D12_RESOURCE_DESC1 {
                    Dimension: dim,
                    Alignment: 0,
                    Width: wh as u64,
                    Height: h,
                    DepthOrArraySize: depth_or_slices,
                    MipLevels: 1,
                    Format: rfmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: sample_count,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: flags,
                    SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
                };
                let lay = if is_uav {
                    D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS
                } else {
                    D3D12_BARRIER_LAYOUT_SHADER_RESOURCE
                };
                let _ = unsafe {
                    dev10.CreateCommittedResource3(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &rd1,
                        lay,
                        None,
                        None,
                        None,
                        &mut out,
                    )
                };
                if crate::diag_ar::prio_enabled() {
                    if let Some(r) = out.as_ref() {
                        crate::diag_ar::maybe_prio(&g.device, r, &hp, flags);
                    }
                }
                if crate::vram_ledger::enabled() {
                    if let Some(r) = out.as_ref() {
                        crate::vram_ledger::track_resource(
                            &g.device,
                            r,
                            crate::vram_ledger::Cat::DescNullBacking,
                        );
                    }
                }
            }
            if out.is_none() {
                let rd = D3D12_RESOURCE_DESC {
                    Dimension: dim,
                    Alignment: 0,
                    Width: wh as u64,
                    Height: h,
                    DepthOrArraySize: depth_or_slices,
                    MipLevels: 1,
                    Format: rfmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: sample_count,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: flags,
                };
                let st = if is_uav {
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                } else {
                    D3D12_RESOURCE_STATE_GENERIC_READ
                };
                let _ = unsafe {
                    g.device.CreateCommittedResource(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &rd,
                        st,
                        None,
                        &mut out,
                    )
                };
                if crate::diag_ar::prio_enabled() {
                    if let Some(r) = out.as_ref() {
                        crate::diag_ar::maybe_prio(&g.device, r, &hp, flags);
                    }
                }
                if crate::vram_ledger::enabled() {
                    if let Some(r) = out.as_ref() {
                        crate::vram_ledger::track_resource(
                            &g.device,
                            r,
                            crate::vram_ledger::Cat::DescNullBacking,
                        );
                    }
                }
            }
            out
        };
        let res_fmt = match view_fmt.0 {
            41 => DXGI_FORMAT(39),
            56 => DXGI_FORMAT(53),
            0 => DXGI_FORMAT(28),
            other => DXGI_FORMAT(other),
        };
        created = try_create_tex(res_fmt);
        if created.is_none() {
            actual_view_fmt = DXGI_FORMAT(28);
            created = try_create_tex(DXGI_FORMAT(28));
        }
    }

    if let Some(r) = created {
        let pair = (r, actual_view_fmt);
        map.lock().insert(key, pair.clone());
        return Some(pair);
    }
    None
}

fn write_null_descriptor_handles(
    g: &device::NativeGpu,
    cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    mir: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    null_info: u32,
) {
    let kind = (null_info & 0xFF) as u8;
    let raw_fmt = (null_info >> 8) & 0xFF;
    let stride = (null_info >> 16) & 0xFFFF;
    if kind == NULL_KIND_CBV { write_null_cbv_handles(g, cpu, mir); return; }
    if kind == NULL_KIND_RTAS_SRV {
        let loc = crate::dxr::empty_tlas_va();
        let rtas_sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV {
                    Location: loc,
                },
            },
        };
        unsafe {
            g.device.CreateShaderResourceView(None, Some(&rtas_sd), cpu);
            if let Some(m) = mir {
                g.device.CreateShaderResourceView(None, Some(&rtas_sd), m);
            }
        }
        return;
    }

    if matches!(
        kind,
        NULL_KIND_RAW_BUF_UAV
            | NULL_KIND_TYPED_BUF_UAV
            | NULL_KIND_STRUCT_BUF_UAV
            | NULL_KIND_TEX1D_UAV
            | NULL_KIND_TEX1D_ARR_UAV
            | NULL_KIND_TEX2D_UAV
            | NULL_KIND_TEX2D_ARR_UAV
            | NULL_KIND_TEX3D_UAV
    ) {
        let mut ud = match kind {
            NULL_KIND_TYPED_BUF_UAV if !is_typeless_or_unknown_dxgi_fmt(raw_fmt) => {
                D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: safe_null_uav_fmt(raw_fmt),
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: 1,
                            StructureByteStride: 0,
                            CounterOffsetInBytes: 0,
                            Flags: Default::default(),
                        },
                    },
                }
            }
            NULL_KIND_TEX1D_UAV => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: safe_null_uav_fmt(raw_fmt),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE1D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture1D: D3D12_TEX1D_UAV { MipSlice: 0 },
                },
            },
            NULL_KIND_TEX1D_ARR_UAV => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: safe_null_uav_fmt(raw_fmt),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE1DARRAY,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture1DArray: D3D12_TEX1D_ARRAY_UAV {
                        MipSlice: 0,
                        FirstArraySlice: 0,
                        ArraySize: 1,
                    },
                },
            },
            NULL_KIND_TEX2D_UAV => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: safe_null_uav_fmt(raw_fmt),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_UAV {
                        MipSlice: 0,
                        PlaneSlice: 0,
                    },
                },
            },
            NULL_KIND_TEX2D_ARR_UAV => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: safe_null_uav_fmt(raw_fmt),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_UAV {
                        MipSlice: 0,
                        FirstArraySlice: 0,
                        ArraySize: 1,
                        PlaneSlice: 0,
                    },
                },
            },
            NULL_KIND_TEX3D_UAV => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: safe_null_uav_fmt(raw_fmt),
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE3D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Texture3D: D3D12_TEX3D_UAV {
                        MipSlice: 0,
                        FirstWSlice: 0,
                        WSize: 1,
                    },
                },
            },
            _ => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: 1,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            },
        };
        let warp_res = warp_null_backing_resource(g, kind, ud.Format, stride).map(|(r, af)| {
            if ud.Format != DXGI_FORMAT_UNKNOWN && ud.Format != DXGI_FORMAT_R32_TYPELESS {
                ud.Format = af;
            }
            r
        });
        unsafe {
            g.device
                .CreateUnorderedAccessView(warp_res.as_ref(), None, Some(&ud), cpu);
            if let Some(m) = mir {
                g.device
                    .CreateUnorderedAccessView(warp_res.as_ref(), None, Some(&ud), m);
            }
        }
        return;
    }

    let fmt = safe_null_srv_fmt(if raw_fmt != 0 { raw_fmt } else { 28 });
    let mut sd = match kind {
        NULL_KIND_TYPED_BUF_SRV if raw_fmt != 0 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 0,
                    NumElements: 1,
                    StructureByteStride: 0,
                    Flags: Default::default(),
                },
            },
        },
        // P3: All StructuredBuffer shaders read via `rawBufferLoad` on PC; emit RAW NULL SRV
        // (matching `NULL_KIND_STRUCT_BUF_UAV`) so NVIDIA never sees a Structured/Raw mismatch.
        NULL_KIND_TEX1D_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1D: D3D12_TEX1D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEX1D_ARR_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D12_TEX1D_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    FirstArraySlice: 0,
                    ArraySize: 1,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEX2D_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEX2D_ARR_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    FirstArraySlice: 0,
                    ArraySize: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEX2DMS_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DMS,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DMS: D3D12_TEX2DMS_SRV::default(),
            },
        },
        NULL_KIND_TEX2DMS_ARR_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DMSArray: D3D12_TEX2DMS_ARRAY_SRV {
                    FirstArraySlice: 0,
                    ArraySize: 1,
                },
            },
        },
        NULL_KIND_TEXCUBE_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCube: D3D12_TEXCUBE_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEXCUBE_ARR_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    First2DArrayFace: 0,
                    NumCubes: 1,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        NULL_KIND_TEX3D_SRV => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        _ => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 0,
                    NumElements: 1,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        },
    };
    let warp_res = warp_null_backing_resource(g, kind, sd.Format, stride).map(|(r, af)| {
        if sd.Format != DXGI_FORMAT_UNKNOWN && sd.Format != DXGI_FORMAT_R32_TYPELESS {
            sd.Format = af;
        }
        r
    });
    unsafe {
        g.device
            .CreateShaderResourceView(warp_res.as_ref(), Some(&sd), cpu);
        if let Some(m) = mir {
            g.device
                .CreateShaderResourceView(warp_res.as_ref(), Some(&sd), m);
        }
    }
}

#[inline]
fn device_create_srv(
    g: &device::NativeGpu,
    res: Option<&ID3D12Resource>,
    desc: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>,
    cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    if res.is_none()
        && g.caps.is_warp
        && !desc.is_some_and(|d| {
            d.ViewDimension == D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE
        })
    {
        write_null_descriptor_handles(g, cpu, None, encode_srv_null_info(desc));
        return;
    }
    unsafe {
        g.device
            .CreateShaderResourceView(res, desc.map(|d| d as *const _), cpu);
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_srv_cpu(
            cpu.ptr,
            res.map_or(0, |r| r.as_raw() as usize),
            desc,
        );
    }
}

#[inline]
fn device_create_uav(
    g: &device::NativeGpu,
    res: Option<&ID3D12Resource>,
    ctr: Option<&ID3D12Resource>,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
    cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    if res.is_none() {
        write_null_descriptor_handles(g, cpu, None, encode_uav_null_info(desc));
        if crate::diag_shader_capture::enabled() {
            crate::diag_shader_capture::note_uav_cpu(cpu.ptr, 0, desc);
        }
        return;
    }
    unsafe {
        g.device
            .CreateUnorderedAccessView(res, ctr, desc.map(|d| d as *const _), cpu);
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_uav_cpu(
            cpu.ptr,
            res.map_or(0, |r| r.as_raw() as usize),
            desc,
        );
    }
}

fn write_null_descriptor_to_slot(heap: &NativeDescriptorHeap, slot: u32, null_info: u32) {
    let Some(g) = device::gpu() else { return };
    if slot >= heap.native_count || heap.native_cpu_start == 0 {
        return;
    }
    if let Some(stg) = heap.cpu_staging_handle(slot) {
        write_null_descriptor_handles(g, stg, None, null_info);
        heap.publish_pool0_slot(g, slot, stg);
    } else {
        write_null_descriptor_handles(g, heap.gpu_visible_cpu_handle(slot), None, null_info);
    }
}

/// Populates the 32 typed NULL fallback descriptors (`0..16` SRV DXIL resource kinds,
/// `16..32` UAV DXIL resource kinds) starting at `base_slot` inside `heap`.
pub fn populate_typed_null_range_raw(
    g: &device::NativeGpu,
    heap_cpu_start: usize,
    inc: usize,
    base_slot: u32,
) {
    for dxil_kind in 0..16u32 {
        let srv_ni = match dxil_kind {
            0 => pack_null_info(NULL_KIND_TYPED_BUF_SRV, DXGI_FORMAT(3)), // TypedBuffer<UINT> NULL
            1 => pack_null_info(NULL_KIND_TEX1D_SRV, DXGI_FORMAT(2)),
            2 => pack_null_info(NULL_KIND_TEX2D_SRV, DXGI_FORMAT(28)),
            3 if g.caps.is_warp => pack_null_info(NULL_KIND_TEX2DMS_SRV, DXGI_FORMAT(28)),
            3 => pack_null_info(NULL_KIND_TEX2D_SRV, DXGI_FORMAT(28)),
            4 => pack_null_info(NULL_KIND_TEX3D_SRV, DXGI_FORMAT(28)),
            5 => pack_null_info(NULL_KIND_TEXCUBE_SRV, DXGI_FORMAT(28)),
            6 => pack_null_info(NULL_KIND_TEX1D_ARR_SRV, DXGI_FORMAT(2)),
            7 => pack_null_info(NULL_KIND_TEX2D_ARR_SRV, DXGI_FORMAT(28)),
            8 if g.caps.is_warp => pack_null_info(NULL_KIND_TEX2DMS_ARR_SRV, DXGI_FORMAT(28)),
            8 => pack_null_info(NULL_KIND_TEX2D_ARR_SRV, DXGI_FORMAT(28)),
            9 => pack_null_info(NULL_KIND_TEXCUBE_ARR_SRV, DXGI_FORMAT(28)),
            10 => pack_null_info(NULL_KIND_TYPED_BUF_SRV, DXGI_FORMAT(2)),
            13 => pack_null_info(NULL_KIND_CBV, DXGI_FORMAT_UNKNOWN),
            15 if g.caps.raytracing_tier >= 10 || g.caps.is_warp =>
                pack_null_info(NULL_KIND_RTAS_SRV, DXGI_FORMAT_UNKNOWN),
            _ => pack_null_info(NULL_KIND_RAW_BUF_SRV, DXGI_FORMAT_R32_TYPELESS),
        };
        let h_srv = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: heap_cpu_start + ((base_slot + dxil_kind) as usize) * inc,
        };
        write_null_descriptor_handles(g, h_srv, None, srv_ni);

        let uav_ni = match dxil_kind {
            0 => pack_null_info(NULL_KIND_TYPED_BUF_UAV, DXGI_FORMAT(3)), // RWTypedBuffer<UINT> NULL
            1 => pack_null_info(NULL_KIND_TEX1D_UAV, DXGI_FORMAT(2)),
            2 | 3 => pack_null_info(NULL_KIND_TEX2D_UAV, DXGI_FORMAT(2)),
            4 => pack_null_info(NULL_KIND_TEX3D_UAV, DXGI_FORMAT(2)),
            6 => pack_null_info(NULL_KIND_TEX1D_ARR_UAV, DXGI_FORMAT(2)),
            7 | 8 => pack_null_info(NULL_KIND_TEX2D_ARR_UAV, DXGI_FORMAT(2)),
            10 => pack_null_info(NULL_KIND_TYPED_BUF_UAV, DXGI_FORMAT(2)),
            _ => pack_null_info(NULL_KIND_RAW_BUF_UAV, DXGI_FORMAT_R32_TYPELESS),
        };
        let h_uav = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: heap_cpu_start + ((base_slot + 16 + dxil_kind) as usize) * inc,
        };
        write_null_descriptor_handles(g, h_uav, None, uav_ni);
    }
}

/// Immediately overwrites any persistent bindless or CPU-staging descriptor slots referencing
/// `res_raw` with matching D3D12 NULL descriptors (`pResource = None`) BEFORE `res` enters
/// the fence-gated `RetireRing`, preventing RDNA4 `0x887A0005` page faults on stale bindless slots!
pub fn scrub_retired_resource(res_raw: usize) {
    if !is_trackable_res_raw(res_raw) {
        return;
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::on_resource_retired(res_raw);
    }
    let Some(slots) = res_slot_stripe(res_raw).lock().remove(&res_raw) else {
        return;
    };
    for (hptr, slot) in slots {
        if hptr == 0 {
            continue;
        }
        let heap = unsafe { &*(hptr as *const NativeDescriptorHeap) };
        let idx = slot as usize;
        let still_matches = heap
            .slot_res_raw
            .as_ref()
            .and_then(|a| a.get(idx))
            .is_some_and(|a| {
                a.compare_exchange(res_raw, 0, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            });
        if still_matches {
            let ni = heap
                .slot_null_info
                .as_ref()
                .and_then(|a| a.get(idx))
                .map_or(0, |a| a.load(Ordering::Relaxed));
            write_null_descriptor_to_slot(heap, slot, ni);
        }
    }
}

// =============================================================================
// Native Heap Creation (`CreateDescriptorHeap`)
// =============================================================================

fn create_heap_internal(
    d: NativeDescriptorHeapDesc,
) -> Result<(*mut c_void, u64, u64, u32), i32> {
    if d.count == 0 {
        return Err(E_INVALIDARG);
    }
    let d3d_type = match d.kind {
        0 => D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        1 => D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
        2 => D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
        3 => D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
        _ => return Err(E_INVALIDARG),
    };
    let d3d_flags = if (d.flags & 1) != 0 && matches!(d.kind, 0 | 1) {
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE
    } else {
        D3D12_DESCRIPTOR_HEAP_FLAG_NONE
    };
    let is_shader_visible_views = d.kind == 0 && (d.flags & 1) != 0;
    let native_count = match d.kind {
        0 if is_shader_visible_views => d.count.checked_add(TYPED_NULL_SLOTS + SYS_RAW_SRV_SLOTS)
            .ok_or(E_INVALIDARG)?,
        1 if (d.flags & 1) != 0 && d.count <= 2048 => 2048,
        _ => d.count,
    };

    let mut native_heap = None;
    let mut native_cpu_start = 0usize;
    let mut native_gpu_start = 0u64;
    let mut native_inc = 32u32;
    let mut cpu_staging_heap = None;
    let mut cpu_staging_start = 0usize;
    let mut staging_count = 0u32;

    if let Some(g) = device::gpu() {
        let create = |role: &str, count, flags| {
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: d3d_type, NumDescriptors: count, Flags: flags, NodeMask: 0,
            };
            let result = unsafe { g.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&desc) };
            let hr = result.as_ref().err().map_or(0, |e| e.code().0);
            safety::log_line(&format!("CreateDescriptorHeap {role} kind={} requested={count} HRESULT={hr:#010x}", d.kind));
            if crate::vram_ledger::enabled() && let Ok(h) = &result {
                crate::vram_ledger::track_desc_heap(&g.device, h, crate::vram_ledger::Cat::DescHeap);
            }
            result.map_err(|e| e.code().0)
        };
        let h = create("native", native_count, d3d_flags)?;
        {
            unsafe {
                native_cpu_start = h.GetCPUDescriptorHandleForHeapStart().ptr;
                if d3d_flags == D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE {
                    native_gpu_start = h.GetGPUDescriptorHandleForHeapStart().ptr;
                }
                native_inc = g.device.GetDescriptorHandleIncrementSize(d3d_type);
            }
            native_heap = Some(h);

            // Only `POOL0` (`0..327,680`) views are sources of descriptor copies.
            // Global blocks (`327,680..360,448`) and transient snapshots (`360,448..`) are GPU-only write destinations.
            if is_shader_visible_views {
                staging_count = POOL0_SLOTS;
                let mh = create("cpu_staging", staging_count, D3D12_DESCRIPTOR_HEAP_FLAG_NONE)?;
                cpu_staging_start = unsafe { mh.GetCPUDescriptorHandleForHeapStart().ptr };
                cpu_staging_heap = Some(mh);
                if d.kind == 0 && cpu_staging_start != 0 {
                    let null_srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_TYPELESS,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: 0,
                                NumElements: 1,
                                StructureByteStride: 0,
                                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                            },
                        },
                    };
                    let warp_init_buf = warp_null_backing_resource(
                        g,
                        NULL_KIND_RAW_BUF_SRV,
                        DXGI_FORMAT_R32_TYPELESS,
                        0,
                    )
                    .map(|(r, _)| r);
                    let chunk = staging_count.min(4096);
                    for s in 0..chunk {
                        let h_stg = D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: cpu_staging_start + (s as usize) * (native_inc as usize),
                        };
                        unsafe {
                            g.device.CreateShaderResourceView(
                                warp_init_buf.as_ref(),
                                Some(&null_srv),
                                h_stg,
                            )
                        };
                    }
                    let src0 = D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: cpu_staging_start,
                    };
                    let mut off = 0u32;
                    while off < native_count {
                        let n = chunk.min(native_count - off);
                        let dst_vis = D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: native_cpu_start + (off as usize) * (native_inc as usize),
                        };
                        unsafe {
                            g.device.CopyDescriptorsSimple(
                                n,
                                dst_vis,
                                src0,
                                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            );
                            if off > 0 && off < staging_count {
                                let nm = n.min(staging_count - off);
                                let dst_stg = D3D12_CPU_DESCRIPTOR_HANDLE {
                                    ptr: cpu_staging_start + (off as usize) * (native_inc as usize),
                                };
                                g.device.CopyDescriptorsSimple(
                                    nm,
                                    dst_stg,
                                    src0,
                                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                                );
                            }
                        }
                        off += n;
                    }
                }
            } else if d.kind == 1 && d3d_flags == D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE {
                    let def_samp = D3D12_SAMPLER_DESC {
                        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    for s in 0..native_count {
                        let h_vis = D3D12_CPU_DESCRIPTOR_HANDLE {
                            ptr: native_cpu_start + (s as usize) * (native_inc as usize),
                        };
                        unsafe {
                            g.device.CreateSampler(&def_samp, h_vis);
                        }
                    }
            } else if d.kind == 0 && native_cpu_start != 0 {
                let null_srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: 0,
                            NumElements: 1,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                let warp_init_buf = warp_null_backing_resource(
                    g,
                    NULL_KIND_RAW_BUF_SRV,
                    DXGI_FORMAT_R32_TYPELESS,
                    0,
                )
                .map(|(r, _)| r);
                for s in 0..native_count {
                    let h_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: native_cpu_start + (s as usize) * (native_inc as usize),
                    };
                    unsafe {
                        g.device
                            .CreateShaderResourceView(warp_init_buf.as_ref(), Some(&null_srv), h_cpu)
                    };
                }
            }
        }
    }

    let cpu_step = cpu_handle_step(d.kind);
    // Engine `POOL0` view objects own CPU-readable staging handles (`0..327,680`).
    // Global blocks (`327,680..360,448`) and transient snapshots (`360,448..`) write directly to `HEAP0_GPU`.
    let cpu_base = if is_shader_visible_views { cpu_staging_start } else { native_cpu_start } as u64;
    if cpu_base == 0 {
        return Err(E_INVALIDARG);
    }
    let gpu_delta: u64 = if d3d_flags == D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE {
        if cpu_step == native_inc {
            native_gpu_start.wrapping_sub(cpu_base)
        } else {
            0
        }
    } else {
        0xbadadd00_0000_0000
    };

    let persistent_slots = if is_shader_visible_views { staging_count } else { 0 };
    let slot_res_raw = if persistent_slots > 0 {
        Some(
            (0..persistent_slots as usize)
                .map(|_| AtomicUsize::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        )
    } else {
        None
    };
    let slot_null_info = if persistent_slots > 0 {
        Some(
            (0..persistent_slots as usize)
                .map(|_| AtomicU32::new(pack_null_info(NULL_KIND_RAW_BUF_SRV, DXGI_FORMAT_R32_TYPELESS)))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        )
    } else {
        None
    };
    let Some(ref nh) = native_heap else {
        return Err(E_INVALIDARG);
    };
    // Hand one real PC ID3D12DescriptorHeap COM reference directly to RAGE.
    let native_raw = nh.clone().into_raw();

    let obj = Box::new(NativeDescriptorHeap {
        native_raw: native_raw as usize,
        desc: d,
        native_heap,
        native_cpu_start,
        native_gpu_start,
        native_inc,
        cpu_step,
        native_count,
        staging_count,
        persistent_slots,
        cpu_staging_heap,
        cpu_staging_start,
        slot_res_raw,
        slot_null_info,
    });
    let raw = Box::into_raw(obj);
    if persistent_slots > 0 {
        DESC_CPU_META_RAM_BYTES.fetch_add((persistent_slots as u64) * 12, Ordering::Relaxed);
    }
    if staging_count > 0 {
        DESC_CPU_MIRROR_BYTES.fetch_add(
            (staging_count as u64) * (native_inc as u64),
            Ordering::Relaxed,
        );
    }
    heap_lifetime().lock().push((native_raw as usize, raw as usize));

    // Populate the 32 dedicated typed NULL descriptors at `d.count .. d.count + 32`
    // (`0..16` SRV DXIL resource kinds, `16..32` UAV DXIL resource kinds) so OOB and
    // null bindless reads (`0` on `ResourceHeap`) always match the shader's exact type!
    if is_shader_visible_views && native_cpu_start != 0 {
        if d.count.saturating_add(TYPED_NULL_SLOTS) <= native_count {
            if let Some(g) = device::gpu() {
                populate_typed_null_range_raw(g, native_cpu_start, native_inc as usize, d.count);
            }
        }
        assert_eq!(cpu_step, native_inc, "view table increment for heap {native_raw:p}");
        assert_eq!(d.count, VIEW_SLOTS, "unexpected EXE view heap budget at 0x02478e9d");
        reset_transient_r0_ring();
        VIEW_HEAP.store(raw, Ordering::Release);
        crate::diag_desc_audit::on_pool0_init(cpu_staging_start as u64, staging_count, native_inc);
    } else if d.kind == 1 && d3d_flags == D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE && native_cpu_start != 0 {
        SAMPLER_SV_CPU_START.store(native_cpu_start, Ordering::Release);
        SAMPLER_SV_INC.store(native_inc, Ordering::Release);
    }

    safety::log_line(&format!(
        "NativeDesc CreateHeap (real PC handles, 0 backing_ram): kind={}, count={}, native={}, inc={}B, step={}B, flags={:#x}, staging={} -> cpu={cpu_base:#x} gpu={native_gpu_start:#x} raw={:#x}",
        d.kind, d.count, native_count, native_inc, cpu_step, d.flags, staging_count, native_raw as usize
    ));
    Ok((native_raw, cpu_base, gpu_delta, cpu_step))
}

/// Whole-function replacement for `0x01cf3280` (`sga::DescriptorHeap::Init`).
/// Stores real PC `ID3D12DescriptorHeap*` into `[this + 0x18]` and real PC CPU/GPU handles
/// into `[this + 0x08..0x38]` (zero fake vtable, zero `xbox_base`, zero `backing_ram`).
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_desc_heap_init(
    this: *mut u8,
    kind: u32,
    placed_addr: u64,
    count: u64,
    flags: u32,
) {
    assert!(!this.is_null() && count != 0, "descriptor heap this={this:p} kind={kind} count={count}");
    let desc = NativeDescriptorHeapDesc {
        kind,
        count: count.try_into().expect("descriptor heap count exceeds u32"),
        flags,
        nodes: 1,
    };
    let (native_raw, cpu_base, gpu_delta, inc) = create_heap_internal(desc)
        .unwrap_or_else(|hr| panic!("descriptor heap kind={kind} count={count} flags={flags:#x}: {hr:?}"));
    let end = cpu_base + count * u64::from(inc);
    // The CPU allocator owns only the persistent mirror. Snapshot tables are GPU-only.
    let cpu_end = if kind == 0 && flags & 1 != 0 {
        cpu_base + u64::from(HEAP0_PERSISTENT_SLOTS) * u64::from(inc)
    } else { end };
    unsafe {
        // Replicates both 0x01cf334c..0x01cf339e and 0x05eb2760(this, this)
        *(this.add(0x00) as *mut u64) = this as u64;
        *(this.add(0x08) as *mut u64) = cpu_base;
        *(this.add(0x10) as *mut u64) = cpu_end;
        *(this.add(0x18) as *mut u64) = native_raw as u64;
        *(this.add(0x20) as *mut u64) = cpu_base;
        *(this.add(0x28) as *mut u64) = end;
        *(this.add(0x30) as *mut u64) = inc as u64;
        *(this.add(0x38) as *mut u64) = gpu_delta;
        *this.add(0x40) = if placed_addr != 0 { 1 } else { 0 };
    }
}

/// Fast 4096-chunk NULL RAW SRV fill for large CPU-only descriptor heaps (e.g. `MASTER_CTX_HEAP`).
pub(crate) fn fill_cpu_heap_null_raw_fast(
    g: &device::NativeGpu,
    cpu_start: usize,
    inc: u32,
    count: u32,
) {
    if cpu_start == 0 || count == 0 {
        return;
    }
    let null_srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 0,
                NumElements: 1,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    let warp_init_buf = warp_null_backing_resource(
        g,
        NULL_KIND_RAW_BUF_SRV,
        DXGI_FORMAT_R32_TYPELESS,
        0,
    )
    .map(|(r, _)| r);
    let chunk = count.min(4096);
    for s in 0..chunk {
        let h_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: cpu_start + (s as usize) * (inc as usize),
        };
        unsafe {
            g.device
                .CreateShaderResourceView(warp_init_buf.as_ref(), Some(&null_srv), h_cpu);
        }
    }
    let src0 = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu_start };
    let mut off = chunk;
    while off < count {
        let n = chunk.min(count - off);
        let dst = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: cpu_start + (off as usize) * (inc as usize),
        };
        unsafe {
            g.device.CopyDescriptorsSimple(
                n,
                dst,
                src0,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }
        off += n;
    }
}

/// Inline replacement for `0x01c74513..0x01c7456e` (`GfxCmdCtx::Init`) and
/// `0x01f75f85..0x01f75fe0` (`CompCmdCtx::Init`): allocates a 4096-slot aligned sub-slice
/// inside the unified contiguous `MASTER_CTX_HEAP` (fallback standalone 3128-slot heap if >64),
/// writes real PC `ID3D12DescriptorHeap*` to `*out_heap` and real `D3D12_CPU_DESCRIPTOR_HANDLE`
/// start to `*out_cpu_start`, and returns the driver's descriptor increment.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_ctx_desc_heap_init(
    out_heap: *mut *mut c_void,
    out_cpu_start: *mut u64,
) -> u32 {
    assert!(!out_heap.is_null() && !out_cpu_start.is_null(), "ctx heap={out_heap:p} start={out_cpu_start:p}");
    if let Some(g) = device::gpu() {
        if let Some((native_raw, cpu_base, inc)) = crate::desc_pool::alloc_master_ctx_subslice(g) {
            unsafe {
                *out_heap = native_raw;
                *out_cpu_start = cpu_base;
            }
            crate::diag_desc_audit::on_ctx_heap_init(cpu_base, 3128, inc);
            return inc;
        }
    }
    let desc = NativeDescriptorHeapDesc {
        kind: 0,
        count: 3128,
        flags: 0,
        nodes: 1,
    };
    let (native_raw, cpu_base, _, inc) = create_heap_internal(desc)
        .unwrap_or_else(|hr| panic!("create context heap (3128 views): {hr:?}"));
    unsafe {
        *out_heap = native_raw;
        *out_cpu_start = cpu_base;
    }
    crate::diag_desc_audit::on_ctx_heap_init(cpu_base, 3128, inc);
    inc
}

// =============================================================================
// Direct Native PC Descriptor Writes (SRV / UAV / RTV / DSV / Sampler)
// =============================================================================

#[inline]
fn fast_buffer_width(r: &ID3D12Resource) -> Option<u64> {
    if let Some(w) = crate::big0::res_width_fast(r.as_raw() as usize) {
        return Some(w);
    }
    let d = unsafe { r.GetDesc() };
    (d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER).then_some(d.Width)
}

#[inline]
fn buffer_view_elem_bytes(fmt: DXGI_FORMAT, struct_stride: u32, is_raw: bool) -> u64 {
    if struct_stride > 0 {
        return struct_stride as u64;
    }
    if is_raw {
        return 4;
    }
    if matches!(fmt.0 as u32, 5..=8) {
        return 12;
    }
    crate::pc_v2_tex::dxgi_format_bytes_block(fmt.0 as u32)
        .map(|(b, _)| (b as u64).max(1))
        .unwrap_or(4)
}

pub fn create_srv(
    res_raw: *mut c_void,
    desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
    _orig_res_tag: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_SRV);
    }
    let Some(g) = device::gpu() else { return };
    let mut borrowed_res: Option<&ID3D12Resource> = if !res_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }
    } else {
        None
    };
    let desc_copy = unsafe { desc.as_ref() }.copied().map(|mut d| {
        if d.ViewDimension == D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE {
            let raw_loc = unsafe { d.Anonymous.RaytracingAccelerationStructure.Location };
            d.Anonymous.RaytracingAccelerationStructure.Location = if raw_loc != 0 {
                raw_loc
            } else {
                crate::dxr::empty_tlas_va()
            };
            borrowed_res = None;
            return d;
        }
        if d.ViewDimension == D3D12_SRV_DIMENSION_BUFFER {
            let s = unsafe { d.Anonymous.Buffer.StructureByteStride };
            let is_raw = unsafe { (d.Anonymous.Buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0 };
            if s > 0 {
                CNT_UNALIGNED_STRUCT_SRV.fetch_add(1, Ordering::Relaxed);
            }
            if g.caps.is_warp && s > 0 {
                let boff = unsafe { d.Anonymous.Buffer.FirstElement }.saturating_mul(s as u64);
                assert!(
                    boff % 16 != 0,
                    "create_srv received unconverted 16B-aligned StructuredBuffer stride={s} off={boff:#x} dest={dest:#x}"
                );
            }
            let elem_sz = buffer_view_elem_bytes(d.Format, s, is_raw);
            if let Some(nr) = borrowed_res {
                if let Some(width) = fast_buffer_width(nr) {
                    let total_elems = (width / elem_sz).max(1);
                    unsafe {
                        let first = if is_raw {
                            d.Anonymous
                                .Buffer
                                .FirstElement
                                .min(total_elems.saturating_sub(1) & !3)
                                & !3
                        } else {
                            d.Anonymous.Buffer.FirstElement.min(total_elems - 1)
                        };
                        let max_n = ((total_elems - first) as u32).max(1);
                        d.Anonymous.Buffer.FirstElement = first;
                        d.Anonymous.Buffer.NumElements =
                            d.Anonymous.Buffer.NumElements.max(1).min(max_n);
                    }
                }
            } else {
                unsafe {
                    d.Anonymous.Buffer.NumElements = d.Anonymous.Buffer.NumElements.max(1);
                }
            }
        }
        d
    });
    if let Some((heap, slot)) = view_heap_slot(dest) {
        if let Some(stg) = heap.cpu_staging_handle(slot) {
            device_create_srv(g, borrowed_res, desc_copy.as_ref(), stg);
            heap.publish_pool0_slot(g, slot, stg);
            track_slot_resource(
                heap,
                slot,
                borrowed_res.map_or(0, |r| r.as_raw() as usize),
                encode_srv_null_info(desc_copy.as_ref()),
            );
        } else {
            device_create_srv(g, borrowed_res, desc_copy.as_ref(), heap.gpu_visible_cpu_handle(slot));
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_srv_gpu_direct(
                    slot,
                    borrowed_res.map_or(0, |r| r.as_raw() as usize),
                    desc_copy.as_ref(),
                );
            }
        }
    } else {
        device_create_srv(
            g,
            borrowed_res,
            desc_copy.as_ref(),
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
        );
        crate::desc_pool::clear_ctx_slot_fast(dest);
        crate::diag_desc_audit::bump_handle_write(dest);
    }
    if let Some(t0) = audit_t0 {
        let is_tlas = desc_copy
            .as_ref()
            .is_some_and(|d| d.ViewDimension == D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE);
        crate::diag_desc_audit::on_persistent_create(
            if is_tlas {
                crate::diag_desc_audit::PERS_CREATE_TLAS_SRV
            } else {
                crate::diag_desc_audit::PERS_CREATE_SRV
            },
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

pub fn create_uav(
    res_raw: *mut c_void,
    ctr_raw: *mut c_void,
    desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
    dest: u64,
    _orig_res_tag: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_UAV);
    }
    let Some(g) = device::gpu() else { return };
    let native_res: Option<&ID3D12Resource> = if !res_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }
    } else {
        None
    };
    let native_ctr: Option<&ID3D12Resource> = if !ctr_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&ctr_raw) }
    } else {
        None
    };
    let desc_copy = unsafe { desc.as_ref() }.copied().map(|mut d| {
        if d.ViewDimension == D3D12_UAV_DIMENSION_BUFFER {
            let s = unsafe { d.Anonymous.Buffer.StructureByteStride };
            let is_raw = unsafe { (d.Anonymous.Buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0) != 0 };
            if s > 0 {
                CNT_UNALIGNED_STRUCT_UAV.fetch_add(1, Ordering::Relaxed);
            }
            if native_ctr.is_none() {
                d.Anonymous.Buffer.CounterOffsetInBytes = 0;
            }
            if g.caps.is_warp && s > 0 && native_ctr.is_none() {
                let boff = unsafe { d.Anonymous.Buffer.FirstElement }.saturating_mul(s as u64);
                assert!(
                    boff % 16 != 0,
                    "create_uav received unconverted 16B-aligned StructuredBuffer stride={s} off={boff:#x} dest={dest:#x}"
                );
            }
            let elem_sz = buffer_view_elem_bytes(d.Format, s, is_raw);
            if let Some(nr) = native_res {
                if let Some(width) = fast_buffer_width(nr) {
                    let total_elems = (width / elem_sz).max(1);
                    unsafe {
                        let first = if is_raw {
                            d.Anonymous
                                .Buffer
                                .FirstElement
                                .min(total_elems.saturating_sub(1) & !3)
                                & !3
                        } else {
                            d.Anonymous.Buffer.FirstElement.min(total_elems - 1)
                        };
                        let max_n = ((total_elems - first) as u32).max(1);
                        d.Anonymous.Buffer.FirstElement = first;
                        d.Anonymous.Buffer.NumElements =
                            d.Anonymous.Buffer.NumElements.max(1).min(max_n);
                    }
                }
            } else {
                unsafe {
                    d.Anonymous.Buffer.NumElements = d.Anonymous.Buffer.NumElements.max(1);
                }
            }
        }
        d
    });

    if g.caps.is_warp {
        if let Some(nr) = native_res {
            if !crate::big0::is_big0_res_raw(nr.as_raw() as usize) {
                let rdesc = unsafe { nr.GetDesc() };
                assert!(
                    (rdesc.Flags & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
                        != D3D12_RESOURCE_FLAG_NONE,
                    "create_uav on resource without ALLOW_UNORDERED_ACCESS dim={:?} fmt={:?} w={} h={} dest={dest:#x}",
                    rdesc.Dimension,
                    rdesc.Format,
                    rdesc.Width,
                    rdesc.Height
                );
            }
        }
    }

    if let Some((heap, slot)) = view_heap_slot(dest) {
        if let Some(stg) = heap.cpu_staging_handle(slot) {
            device_create_uav(g, native_res, native_ctr, desc_copy.as_ref(), stg);
            heap.publish_pool0_slot(g, slot, stg);
            track_slot_resource(
                heap,
                slot,
                native_res.map_or(0, |r| r.as_raw() as usize),
                encode_uav_null_info(desc_copy.as_ref()),
            );
        } else {
            device_create_uav(
                g,
                native_res,
                native_ctr,
                desc_copy.as_ref(),
                heap.gpu_visible_cpu_handle(slot),
            );
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_uav_gpu_direct(
                    slot,
                    native_res.map_or(0, |r| r.as_raw() as usize),
                    desc_copy.as_ref(),
                );
            }
        }
    } else {
        device_create_uav(
            g,
            native_res,
            native_ctr,
            desc_copy.as_ref(),
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
        );
        crate::desc_pool::clear_ctx_slot_fast(dest);
        crate::diag_desc_audit::bump_handle_write(dest);
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_CREATE_UAV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

#[cold]
fn invalid_buffer_srv(slot: u32, stride: u32, target: Option<u64>, base: Option<u64>, off: Option<u64>) -> ! {
    CNT_RAW_UNRESOLVED.fetch_add(1, Ordering::Relaxed);
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlCaptureStackBackTrace(skip: u32, count: u32, frames: *mut usize, hash: *mut u32) -> u16;
    }
    let mut frames = [0; 32];
    let n = unsafe { RtlCaptureStackBackTrace(0, 32, frames.as_mut_ptr(), std::ptr::null_mut()) };
    let exe = big0::exe_base();
    let callers: Vec<_> = frames[..n as usize].iter()
        .filter_map(|pc| pc.checked_sub(exe).filter(|&rva| rva < 0x0c00_0000)).collect();
    panic!("buffer SRV slot={slot} target={target:#x?} base={base:#x?} offset={off:#x?} stride={stride} EXE return RVAs={callers:x?}");
}

/// Direct `sga::Buffer*` SRV creation (`buf_srv1..4`: `buf_obj` -> `(ID3D12Resource, slab_off)`).
/// Expects final PC `RAW` or typed/unaligned-structured descriptor directly from the EXE creation site.
pub fn create_buf_srv_res(
    buf_obj: *mut c_void,
    target_gpu_va: u64,
    srv_desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_SRV);
    }
    let Some(g) = device::gpu() else { return };
    let Some(mut sd) = (unsafe { srv_desc.as_ref() }).copied() else {
        return;
    };
    let vh_slot = view_heap_slot(dest);
    let slot_dbg = vh_slot.map_or(0, |(_, s)| s);
    let (res, off) = buffer::get_buf_obj_res_and_off(buf_obj, target_gpu_va).unwrap_or_else(|| {
        invalid_buffer_srv(
            slot_dbg,
            unsafe { sd.Anonymous.Buffer.StructureByteStride },
            Some(target_gpu_va),
            None,
            None,
        )
    });
    let s = unsafe { sd.Anonymous.Buffer.StructureByteStride };
    let is_raw = unsafe { (sd.Anonymous.Buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0 };
    if s > 0 {
        CNT_UNALIGNED_STRUCT_SRV.fetch_add(1, Ordering::Relaxed);
    }
    let elem_sz = buffer_view_elem_bytes(sd.Format, s, is_raw);
    let base_first = unsafe { sd.Anonymous.Buffer.FirstElement };
    let offset = off + base_first.saturating_mul(elem_sz);
    if g.caps.is_warp && s > 0 {
        assert!(
            offset % 16 != 0,
            "create_buf_srv_res received unconverted 16B-aligned StructuredBuffer stride={s} off={offset:#x} dest={dest:#x}"
        );
    }
    let aligned = if is_raw {
        offset % 16 == 0
    } else {
        off % elem_sz == 0
    };
    if !aligned {
        let base = unsafe { res.GetGPUVirtualAddress() };
        invalid_buffer_srv(slot_dbg, elem_sz as u32, Some(base + offset), Some(base), Some(offset));
    }
    let width = fast_buffer_width(&res).unwrap_or(4).max(4);
    let total_elems = (width / elem_sz).max(1);
    unsafe {
        let raw_first = if is_raw {
            offset / 4
        } else {
            (off / elem_sz) + base_first
        };
        let first = if is_raw {
            raw_first.min(total_elems.saturating_sub(1) & !3) & !3
        } else {
            raw_first.min(total_elems - 1)
        };
        let max_elems = ((total_elems - first) as u32).max(1);
        sd.Anonymous.Buffer.FirstElement = first;
        sd.Anonymous.Buffer.NumElements = sd.Anonymous.Buffer.NumElements.max(1).min(max_elems);
    }
    if let Some((heap, slot)) = vh_slot {
        if let Some(stg) = heap.cpu_staging_handle(slot) {
            unsafe { g.device.CreateShaderResourceView(Some(&res), Some(&sd), stg) };
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_srv_cpu(stg.ptr, res.as_raw() as usize, Some(&sd));
            }
            heap.publish_pool0_slot(g, slot, stg);
            track_slot_resource(
                heap,
                slot,
                res.as_raw() as usize,
                encode_srv_null_info(Some(&sd)),
            );
        } else {
            unsafe {
                g.device.CreateShaderResourceView(
                    Some(&res),
                    Some(&sd),
                    heap.gpu_visible_cpu_handle(slot),
                );
            }
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_srv_gpu_direct(slot, res.as_raw() as usize, Some(&sd));
            }
        }
    } else {
        unsafe {
            g.device.CreateShaderResourceView(
                Some(&res),
                Some(&sd),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
            );
        }
        if crate::diag_shader_capture::enabled() {
            crate::diag_shader_capture::note_srv_cpu(dest as usize, res.as_raw() as usize, Some(&sd));
        }
        crate::desc_pool::clear_ctx_slot_fast(dest);
        crate::diag_desc_audit::bump_handle_write(dest);
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_CREATE_BUF_SRV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

/// Direct `sga::Image*` SRV writer (`0x0501f66e` `write_view` & `0x04ecc5d9` `RewriteMipRange`).
/// Zero CPU-address lookup table, zero `CreatePlacedSRV_X` bridge, zero stencil redirect.
pub fn write_direct_image_srv(
    vram_tex_opt: Option<ID3D12Resource>,
    srv_desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    fallback_dim: u32,
    fallback_fmt: u32,
    mip_shift: u32,
    dest: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_SRV);
    }
    let Some(g) = device::gpu() else { return };
    let req_view_fmt = unsafe { srv_desc.as_ref() }.map_or(0u32, |d| d.Format.0 as u32);
    let eff_view_fmt = if req_view_fmt != 0 {
        req_view_fmt
    } else {
        fallback_fmt
    };

    if let Some(vram_tex) = vram_tex_opt {
        let td = unsafe { vram_tex.GetDesc() };
        let mut d = unsafe { srv_desc.as_ref() }.copied().unwrap_or_else(|| {
            let mut s = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(eff_view_fmt as i32),
                ViewDimension: match fallback_dim {
                    2 => D3D12_SRV_DIMENSION_TEXTURE1D,
                    4 => D3D12_SRV_DIMENSION_TEXTURE3D,
                    _ => D3D12_SRV_DIMENSION_TEXTURE2D,
                },
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                ..Default::default()
            };
            match s.ViewDimension {
                D3D12_SRV_DIMENSION_TEXTURE1D => {
                    s.Anonymous.Texture1D = D3D12_TEX1D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: td.MipLevels as u32,
                        ResourceMinLODClamp: 0.0,
                    };
                }
                D3D12_SRV_DIMENSION_TEXTURE3D => {
                    s.Anonymous.Texture3D = D3D12_TEX3D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: td.MipLevels as u32,
                        ResourceMinLODClamp: 0.0,
                    };
                }
                _ => {
                    s.Anonymous.Texture2D = D3D12_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: td.MipLevels as u32,
                        PlaneSlice: 0,
                        ResourceMinLODClamp: 0.0,
                    };
                }
            }
            s
        });
        if d.Format.0 == 0 {
            d.Format = DXGI_FORMAT(eff_view_fmt as i32);
        }
        if matches!(d.ViewDimension.0, 2 | 3 | 4 | 5 | 8 | 9 | 10) {
            unsafe {
                let td_mips = (td.MipLevels as u32).max(1);
                if mip_shift > 0 || d.Anonymous.Texture2D.MostDetailedMip >= td_mips {
                    let m0 = d
                        .Anonymous
                        .Texture2D
                        .MostDetailedMip
                        .saturating_sub(mip_shift)
                        .min(td_mips - 1);
                    let rem = td_mips.saturating_sub(m0).max(1);
                    d.Anonymous.Texture2D.MostDetailedMip = m0;
                    if d.Anonymous.Texture2D.MipLevels == 0
                        || d.Anonymous.Texture2D.MipLevels == u32::MAX
                        || d.Anonymous.Texture2D.MipLevels > rem
                    {
                        d.Anonymous.Texture2D.MipLevels = rem;
                    }
                } else {
                    let m0 = d.Anonymous.Texture2D.MostDetailedMip;
                    let rem = td_mips.saturating_sub(m0).max(1);
                    if d.Anonymous.Texture2D.MipLevels == 0
                        || d.Anonymous.Texture2D.MipLevels > rem
                    {
                        d.Anonymous.Texture2D.MipLevels = rem;
                    }
                }
                if mip_shift == 0
                    && g.caps.is_warp
                    && td.Layout == D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE
                    && td.MipLevels > 4
                    && (td.Width as u32).max(td.Height) >= 1024
                    && d.ViewDimension == D3D12_SRV_DIMENSION_TEXTURE2D
                {
                    let warp_floor = ((td.Width as u32).max(td.Height) / 512)
                        .ilog2()
                        .min((td.MipLevels as u32) - 4);
                    d.Anonymous.Texture2D.ResourceMinLODClamp =
                        d.Anonymous.Texture2D.ResourceMinLODClamp.max(warp_floor as f32);
                }
            }
        }
        if let Some((heap, slot)) = view_heap_slot(dest) {
            if let Some(stg) = heap.cpu_staging_handle(slot) {
                unsafe { g.device.CreateShaderResourceView(Some(&vram_tex), Some(&d), stg) };
                if crate::diag_shader_capture::enabled() {
                    crate::diag_shader_capture::note_srv_cpu(stg.ptr, vram_tex.as_raw() as usize, Some(&d));
                }
                heap.publish_pool0_slot(g, slot, stg);
                track_slot_resource(
                    heap,
                    slot,
                    vram_tex.as_raw() as usize,
                    encode_srv_null_info(Some(&d)),
                );
            } else {
                unsafe {
                    g.device.CreateShaderResourceView(
                        Some(&vram_tex),
                        Some(&d),
                        heap.gpu_visible_cpu_handle(slot),
                    );
                }
                if crate::diag_shader_capture::enabled() {
                    crate::diag_shader_capture::note_srv_gpu_direct(slot, vram_tex.as_raw() as usize, Some(&d));
                }
            }
        } else {
            unsafe {
                g.device.CreateShaderResourceView(
                    Some(&vram_tex),
                    Some(&d),
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
                );
            }
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_srv_cpu(dest as usize, vram_tex.as_raw() as usize, Some(&d));
            }
            crate::desc_pool::clear_ctx_slot_fast(dest);
            crate::diag_desc_audit::bump_handle_write(dest);
        }
    } else {
        let fallback_ni = if let Some(mut d) = unsafe { srv_desc.as_ref() }.copied() {
            if d.Format.0 == 0 {
                d.Format = DXGI_FORMAT(eff_view_fmt as i32);
            }
            encode_srv_null_info(Some(&d))
        } else {
            let k = match fallback_dim {
                2 => NULL_KIND_TEX1D_SRV,
                4 => NULL_KIND_TEX3D_SRV,
                _ => NULL_KIND_TEX2D_SRV,
            };
            pack_null_info(k, DXGI_FORMAT(eff_view_fmt as i32))
        };
        if let Some((heap, slot)) = view_heap_slot(dest) {
            track_slot_resource(heap, slot, 0, fallback_ni);
            write_null_descriptor_to_slot(heap, slot, fallback_ni);
        } else {
            write_null_descriptor_handles(
                g,
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
                None,
                fallback_ni,
            );
            crate::desc_pool::clear_ctx_slot_fast(dest);
            crate::diag_desc_audit::bump_handle_write(dest);
        }
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_DIRECT_IMG_SRV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

// =============================================================================
// RTV / DSV / Sampler Creation
// =============================================================================

pub fn create_rtv(
    res_raw: *mut c_void,
    desc: *const D3D12_RENDER_TARGET_VIEW_DESC,
    dest: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_RTV);
    }
    let Some(g) = device::gpu() else { return };
    let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize };
    let native_res: Option<&ID3D12Resource> = if !res_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }
    } else {
        None
    };
    unsafe {
        g.device.CreateRenderTargetView(
            native_res,
            (!desc.is_null()).then_some(desc),
            cpu,
        );
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_rtv_created(
            cpu.ptr,
            res_raw as usize,
            unsafe { (!desc.is_null()).then(|| *desc) },
        );
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_CREATE_RTV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

pub fn create_dsv(
    res_raw: *mut c_void,
    desc: *const D3D12_DEPTH_STENCIL_VIEW_DESC,
    dest: u64,
) {
    if dest < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_DSV);
    }
    let Some(g) = device::gpu() else { return };
    let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize };
    let native_res: Option<&ID3D12Resource> = if !res_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }
    } else {
        None
    };
    unsafe {
        g.device.CreateDepthStencilView(
            native_res,
            (!desc.is_null()).then_some(desc),
            cpu,
        );
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_dsv_created(
            cpu.ptr,
            res_raw as usize,
            unsafe { (!desc.is_null()).then(|| *desc) },
        );
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_CREATE_DSV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

pub fn create_sampler(desc: *const D3D12_SAMPLER_DESC, dest: u64) {
    assert!(dest >= 0x10000, "CreateSampler: invalid handle {dest:#x}");
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_SAMPLER);
    }
    let g = device::gpu().expect("CreateSampler: missing device");
    let d = unsafe { desc.as_ref() }.expect("0x012b9800: missing PC sampler descriptor");
    let af_override = crate::pc_settings::maybe_override_sampler_af(d);
    let d_eff = af_override.as_ref().unwrap_or(d);
    let src = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize };
    unsafe { g.device.CreateSampler(d_eff, src) };
    // 012b982b publishes the CPU sampler to its paired shader-visible slot.
    let delta = unsafe { *((big0::exe_base() + RVA_SAMP_DELTA) as *const u64) };
    let dst = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest.wrapping_add(delta) as usize };
    crate::profile::note_d3d_copy_descs(1);
    unsafe {
        g.device
            .CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
    }
    if crate::diag_shader_capture::enabled() {
        let sbase = SAMPLER_SV_CPU_START.load(Ordering::Relaxed);
        let sinc = SAMPLER_SV_INC.load(Ordering::Relaxed) as usize;
        if sbase != 0 && sinc != 0 && dst.ptr >= sbase {
            let sslot = ((dst.ptr - sbase) / sinc) as u32;
            crate::diag_shader_capture::note_sampler(sslot, d);
        }
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_CREATE_SAMPLER,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

// =============================================================================

// The material loader owns eight bytes per named resource. Link these in
// place, before any command list exists. No shader register map or layout
// cache survives separately from the material.
#[repr(C)]
#[derive(Clone, Copy)]
struct PcSlot {
    source: u16,
    dest: u16,
    null_offset: u16,
    handle: u8,
    tlas: u8,
}
const _: () = assert!(size_of::<PcSlot>() == 8);

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_link_material(material: *mut u8) {
    unsafe {
        let exe = big0::exe_base();
        let intern: extern "system" fn(u32, u8) -> u16 = std::mem::transmute(exe + 0x008e_8930);
        let dimension: extern "system" fn(u8, u8) -> u8 = std::mem::transmute(exe + 0x008e_88f0);
        let srv = u16::from(*material.add(10)) + u16::from(*material.add(11));
        let uav = u16::from(*material.add(12)) + u16::from(*material.add(13));
        let count = srv + uav + u16::from(*material.add(15));
        let capacity = material.add(8).cast::<u16>().read_unaligned();
        assert_eq!(count, capacity, "material {material:p} PC slot count");
        for i in 0..count {
            let p = material.add(24 + usize::from(i) * 8);
            let name = p.cast::<u32>().read_unaligned();
            let kind = *p.add(4);
            let dim = dimension(kind, *p.add(5) & 63);
            let dest = p.add(6).cast::<u16>().read_unaligned();
            let null = if dim & 8 != 0 { 4 } else { usize::from(dim & 3) };
            let (class, array, handle, null_addr) = if i < srv {
                (0, 0x40, 0x18, RVA_NULL_SRV_TBL + 8 * null)
            } else if i < srv + uav {
                (1, 0x39c0, 0x18, RVA_NULL_UAV_TBL + 8 * null)
            } else {
                (3, 0x5540, 0x38, RVA_NULL_CBV_PTR)
            };
            let index = (intern(name, class) >> 2) & 2047;
            assert!(dest < capacity, "material={material:p} resource={name:#x} dest={dest}/{capacity} class={class}");
            p.cast::<PcSlot>().write_unaligned(PcSlot {
                source: array + index * 8, dest, handle,
                null_offset: (null_addr - RVA_NULL_SRV_TBL) as u16,
                tlas: u8::from(kind == 14),
            });
        }
        let slots = std::slice::from_raw_parts_mut(material.add(24).cast::<PcSlot>(), usize::from(count));
        slots.sort_unstable_by_key(|s| s.dest);
        let contiguous = slots.iter().enumerate().all(|(i, s)| usize::from(s.dest) == i);
        let has_tlas = slots.iter().any(|s| s.tlas != 0);
        *material.add(14) = (if contiguous { 2 } else { 1 }) | (if has_tlas { 4 } else { 0 });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_create_tlas_view(view: *mut u8, va: u64) {
    let va = if va == 0 { crate::dxr::empty_tlas_va() } else { va };
    let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
        ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
        Shader4ComponentMapping: 0x1688,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: va },
        }, ..Default::default()
    };
    unsafe {
        view.add(32).cast::<u64>().write(va);
        create_srv(std::ptr::null_mut(), &sd, view.add(24).cast::<u64>().read(), 0);
    }
}

impl PcSlot {
    #[inline(always)]
    unsafe fn cpu_with_null_base(self, view: *const u8, null_tbl_base: usize) -> u64 {
        unsafe {
            if view.is_null() {
                ((null_tbl_base + usize::from(self.null_offset)) as *const u64).read()
            } else {
                view.add(usize::from(self.handle)).cast::<u64>().read()
            }
        }
    }

    unsafe fn cpu(self, view: *const u8) -> u64 {
        unsafe { self.cpu_with_null_base(view, big0::exe_base() + RVA_NULL_SRV_TBL) }
    }
}

unsafe fn pc_slots<'a>(material: *const u8) -> &'a [PcSlot] {
    unsafe {
        let tag = *material.add(14) & 3;
        assert!(tag == 1 || tag == 2, "unlinked PC material {material:p} tag={tag}");
        let n = material.add(8).cast::<u16>().read();
        std::slice::from_raw_parts(material.add(24).cast(), n.into())
    }
}

static DIAG_GLOBAL_SLOT_BOUND: OnceLock<Box<[AtomicU8]>> = OnceLock::new();

#[inline]
fn diag_global_slot_bitmap() -> &'static [AtomicU8] {
    DIAG_GLOBAL_SLOT_BOUND.get_or_init(|| {
        let len = (HEAP0_PERSISTENT_SLOTS - POOL0_SLOTS) as usize;
        (0..len).map(|_| AtomicU8::new(0)).collect::<Vec<_>>().into_boxed_slice()
    })
}

#[inline]
fn diag_note_global_slot(slot: u32, non_null: bool) {
    if !crate::diag_hair_tick::enabled() {
        return;
    }
    if slot >= POOL0_SLOTS && slot < HEAP0_PERSISTENT_SLOTS {
        let idx = (slot - POOL0_SLOTS) as usize;
        let val = if non_null {
            crate::diag_hair_tick::SLOT22_GLOBAL_BOUND
        } else {
            crate::diag_hair_tick::SLOT22_GLOBAL_NULL
        };
        diag_global_slot_bitmap()[idx].store(val, Ordering::Relaxed);
    }
}

/// Read-only diagnostic helper (ONLY called when `diag_hair_tick::enabled()`):
/// Inspects whether descriptor slot `target_dest` (e.g. slot 22 = SMH collider/capsule SRV)
/// in compute root group `word == 0` is bound to a non-null view vs typed NULL.
pub unsafe fn diag_inspect_group_slot(
    ctx: *const u8,
    global: u64,
    material: *const u8,
    target_dest: u16,
) -> u8 {
    if global != 0 {
        let heap = view_heap();
        let base_slot = (global.wrapping_sub(heap.native_gpu_start)) / u64::from(heap.native_inc);
        let slot = (base_slot as u32).saturating_add(u32::from(target_dest));
        if slot >= POOL0_SLOTS && slot < HEAP0_PERSISTENT_SLOTS {
            return diag_global_slot_bitmap()[(slot - POOL0_SLOTS) as usize].load(Ordering::Relaxed);
        }
        if slot < POOL0_SLOTS {
            if let Some(ref sr) = heap.slot_res_raw {
                if let Some(cell) = sr.get(slot as usize) {
                    return if cell.load(Ordering::Relaxed) != 0 {
                        crate::diag_hair_tick::SLOT22_GLOBAL_BOUND
                    } else {
                        crate::diag_hair_tick::SLOT22_GLOBAL_NULL
                    };
                }
            }
        }
        return crate::diag_hair_tick::SLOT22_UNKNOWN;
    }
    if material.is_null() {
        return crate::diag_hair_tick::SLOT22_UNKNOWN;
    }
    let slots = unsafe { pc_slots(material) };
    for &s in slots {
        if s.dest == target_dest {
            let view = unsafe { ctx.add(s.source.into()).cast::<*const u8>().read() };
            return if view.is_null() {
                crate::diag_hair_tick::SLOT22_TRANSIENT_NULL
            } else {
                crate::diag_hair_tick::SLOT22_TRANSIENT_BOUND
            };
        }
    }
    crate::diag_hair_tick::SLOT22_UNKNOWN
}

unsafe fn global_block(obj: *const u8) -> (*const u8, u64) {
    unsafe { ((obj.add(8).cast::<usize>().read() & !3) as *const u8, obj.add(16).cast::<u64>().read()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_write_global_block(ctx: *const u8, obj: *const u8) {
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    unsafe {
        let (material, base) = global_block(obj);
        let slots = pc_slots(material);
        if slots.is_empty() {
            return;
        }
        let heap = view_heap();
        let base_slot = heap.persistent_slot(base);
        let contiguous = (*material.add(14) & 3) == 2;
        let device = &device::gpu().expect("write_global_block: missing device").device;
        let mut src = [std::mem::MaybeUninit::<D3D12_CPU_DESCRIPTOR_HANDLE>::uninit(); 256];
        let mut audit_handles = if audit_t0.is_some() {
            Vec::with_capacity(slots.len())
        } else {
            Vec::new()
        };
        if contiguous {
            let hair_diag_on = crate::diag_hair_tick::enabled();
            let cap_on = crate::diag_shader_capture::enabled();
            for (chunk_idx, batch) in slots.chunks(src.len()).enumerate() {
                for (i, &s) in batch.iter().enumerate() {
                    let view = ctx.add(s.source.into()).cast::<*const u8>().read();
                    let ch = s.cpu(view);
                    if hair_diag_on {
                        diag_note_global_slot(base_slot + u32::from(s.dest), !view.is_null());
                    }
                    if audit_t0.is_some() { audit_handles.push(ch); }
                    let src_ptr = crate::desc_pool::resolve_any_cpu_handle(ch);
                    if cap_on {
                        crate::diag_shader_capture::note_desc_mirror(src_ptr, base_slot + u32::from(s.dest));
                    }
                    src[i].write(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr });
                }
                let n = batch.len() as u32;
                let dst_base = heap.gpu_visible_cpu_handle(base_slot + (chunk_idx * src.len()) as u32);
                device.CopyDescriptors(
                    1,
                    &dst_base,
                    Some(&n),
                    n,
                    src.as_ptr().cast(),
                    None,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
                crate::profile::note_d3d_copy_descs(u64::from(n));
            }
        } else {
            let hair_diag_on = crate::diag_hair_tick::enabled();
            let cap_on = crate::diag_shader_capture::enabled();
            let mut dst = src;
            for batch in slots.chunks(src.len()) {
                for (i, &s) in batch.iter().enumerate() {
                    let view = ctx.add(s.source.into()).cast::<*const u8>().read();
                    let ch = s.cpu(view);
                    if hair_diag_on {
                        diag_note_global_slot(base_slot + u32::from(s.dest), !view.is_null());
                    }
                    if audit_t0.is_some() { audit_handles.push(ch); }
                    let src_ptr = crate::desc_pool::resolve_any_cpu_handle(ch);
                    if cap_on {
                        crate::diag_shader_capture::note_desc_mirror(src_ptr, base_slot + u32::from(s.dest));
                    }
                    src[i].write(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr });
                    dst[i].write(heap.gpu_visible_cpu_handle(base_slot + u32::from(s.dest)));
                }
                let n = batch.len() as u32;
                device.CopyDescriptors(
                    n,
                    dst.as_ptr().cast(),
                    None,
                    n,
                    src.as_ptr().cast(),
                    None,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
                crate::profile::note_d3d_copy_descs(u64::from(n));
            }
        }
        if let Some(t0) = audit_t0 {
            crate::diag_desc_audit::on_write_global_block(
                base_slot,
                &audit_handles,
                crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
            );
        }
    }
}

unsafe fn global_srv_slot(obj: *const u8, id: u16, buffer_only: bool) -> Option<(u32, PcSlot)> {
    unsafe {
        let (material, base) = global_block(obj);
        let base_slot = view_heap().persistent_slot(base);
        let source = 64 + usize::from(id >> 2) * 8;
        pc_slots(material)
            .iter()
            .copied()
            .filter(|s| s.source < 0x39c0)
            .find(|s| usize::from(s.source) == source && (!buffer_only || s.null_offset == 4 * 8))
            .map(|s| (base_slot + u32::from(s.dest), s))
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_write_global_srv(obj: *const u8, id: u16, view: *const u8) {
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    unsafe {
        if let Some((dst_slot, s)) = global_srv_slot(obj, id, false) {
            let heap = view_heap();
            let device = &device::gpu().expect("write_global_srv: missing device").device;
            let ch = s.cpu(view);
            let src = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: crate::desc_pool::resolve_any_cpu_handle(ch) };
            let dst = heap.gpu_visible_cpu_handle(dst_slot);
            device.CopyDescriptorsSimple(1, dst, src, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_desc_mirror(src.ptr, dst_slot);
            }
            diag_note_global_slot(dst_slot, !view.is_null());
            crate::profile::note_d3d_copy_descs(1);
            if let Some(t0) = audit_t0 {
                crate::diag_desc_audit::on_write_global_srv(
                    dst_slot,
                    ch,
                    crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
                );
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_write_global_buffer(obj: *const u8, id: u16, data: *const u8) {
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    unsafe {
        if let Some((dst_slot, _)) = global_srv_slot(obj, id, true) {
            let heap = view_heap();
            let b0 = big0::state().expect("write_global_buffer: BIG0 not initialized");
            let g = device::gpu().expect("write_global_buffer: missing device");
            let byte_off = (data as u64).wrapping_sub(b0.big0_vbase);
            assert!(
                byte_off < b0.gpu_total_sz,
                "write_global_buffer: data={data:p} outside BIG0 [{:#x}..+{:#x}]",
                b0.big0_vbase,
                b0.gpu_total_sz
            );
            let aligned_off = byte_off & !15;
            let max_dw = ((b0.gpu_total_sz - aligned_off) / 4).max(1) as u32;
            let num_dw = (0x7fc / 4).min(max_dw);
            let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: aligned_off / 4,
                        NumElements: num_dw,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            g.device.CreateShaderResourceView(
                Some(&b0.gpu_res),
                Some(&sd),
                heap.gpu_visible_cpu_handle(dst_slot),
            );
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_srv_gpu_direct(
                    dst_slot,
                    b0.gpu_res.as_raw() as usize,
                    Some(&sd),
                );
            }
            diag_note_global_slot(dst_slot, true);
            if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
                crate::profile::note_new_desc_created(crate::profile::DESC_NEW_BIG0_SRV);
            }
            if let Some(t0) = audit_t0 {
                crate::diag_desc_audit::on_write_global_buffer(
                    dst_slot,
                    aligned_off,
                    num_dw,
                    (b0.big0_vbase + aligned_off) as *const u8,
                    crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
                );
            }
        }
    }
}

pub fn global_offset(gpu: u64) -> u32 {
    let heap = view_heap();
    let slot = (gpu - heap.native_gpu_start) / u64::from(heap.native_inc);
    assert!(slot < u64::from(HEAP0_PERSISTENT_SLOTS), "global GPU handle={gpu:#x} heap={:#x}", heap.native_gpu_start);
    slot as u32 * 32
}

/// Safely converts a GPU descriptor handle stored in `sga_ctx + 0x32160` (`ud0`..`ud3`) into
/// its base persistent `VIEW_HEAP` slot index (`None` if null or out of range).
pub(crate) fn global_gpu_slot(gpu: u64) -> Option<u32> {
    let h = unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }?;
    if gpu < h.native_gpu_start || h.native_inc == 0 {
        return None;
    }
    let delta = gpu - h.native_gpu_start;
    let inc = u64::from(h.native_inc);
    if delta % inc != 0 {
        return None;
    }
    let slot = delta / inc;
    (slot < u64::from(HEAP0_PERSISTENT_SLOTS)).then_some(slot as u32)
}

// Pure-native PC descriptor root binder (Stage 4):
// - 1-slot (`g2` / single-slot `g1`) bindings resolve directly to `POOL0` or compact `P380`
//   `BIG0_STATIC_GPU` (`HEAP0[360,448..425,984]`, zero `reserve`, zero `CopyDescriptors`).
// - Multi-slot contiguous `g1` tables hoist `MasterCtxSnap` into registers, materialize lazy
//   dynamic `R0/R1/R2` views once in-place inside L2-hot `MASTER_CTX_HEAP[cslot]`, and invoke
//   `CopyDescriptors` synchronously while L1/L2-hot (zero `cl_close` burst, zero `R0` staging ring).
/// Appends `src_ptr` into contiguous `(src_starts, src_sizes)` descriptor runs stepped by `inc`.
#[inline(always)]
fn push_coalesced_src_handle(
    src_ptr: usize,
    inc: usize,
    src_starts: &mut [std::mem::MaybeUninit<D3D12_CPU_DESCRIPTOR_HANDLE>],
    src_sizes: &mut [std::mem::MaybeUninit<u32>],
    n_runs: &mut usize,
    run_next_ptr: &mut usize,
    run_len: &mut u32,
) {
    if *n_runs > 0 && src_ptr == *run_next_ptr {
        *run_len += 1;
        *run_next_ptr = run_next_ptr.wrapping_add(inc);
    } else {
        if *n_runs > 0 {
            src_sizes[*n_runs - 1].write(*run_len);
        }
        src_starts[*n_runs].write(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr });
        *n_runs += 1;
        *run_len = 1;
        *run_next_ptr = src_ptr.wrapping_add(inc);
    }
}

#[allow(clippy::too_many_arguments)]
pub unsafe fn snapshot_batched(
    ctx: *const u8,
    material: *const u8,
    mut tlas: Option<&mut [u64; 16]>,
    cl_prof: &mut crate::desc_pool::ClDescProfStats,
    audit_path_kind: usize,
    audit_group_idx: usize,
    audit_trigger: u8,
) -> u32 {
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    let spike_t0 = crate::diag_desc_audit::spike_active().then(crate::diag_desc_audit::rdtsc);
    let prof_win = crate::profile::in_window();
    let timer = (prof_win || crate::stutter::diag_deep_enabled()).then(Instant::now);
    let count = unsafe { material.add(8).cast::<u16>().read() } as u32;
    if count == 0 {
        return 0;
    }
    let heap = view_heap();
    let tag_raw = unsafe { *material.add(14) };
    let contiguous = (tag_raw & 3) == 2;
    let has_tlas = (tag_raw & 4) != 0;
    let null_tbl_base = big0::exe_base() + RVA_NULL_SRV_TBL;
    let ring_cap = heap.desc.count - crate::desc_pool::TRANSIENT_RING_BASE;
    let inc_shift = if heap.native_inc.is_power_of_two() {
        heap.native_inc.trailing_zeros()
    } else {
        0
    };

    // FAST PATH 1: 1-slot table (`g2` & single-slot `g1`, ~36-37% of all calls) with no TLAS!
    if count == 1 && contiguous && !has_tlas && audit_t0.is_none() {
        let s0 = unsafe { material.add(24).cast::<PcSlot>().read() };
        let view = unsafe { ctx.add(s0.source.into()).cast::<*const u8>().read() };
        let ch = unsafe { s0.cpu_with_null_base(view, null_tbl_base) };
        let pool0_stg_base = heap.cpu_staging_start as u64;
        let pool0_stg_span = u64::from(POOL0_SLOTS) * u64::from(heap.native_inc);
        match crate::desc_pool::try_direct_1slot_offset(
            ch,
            pool0_stg_base,
            pool0_stg_span,
            inc_shift,
            u64::from(heap.native_inc),
        ) {
            crate::desc_pool::Direct1SlotResult::DirectOffset(off) => {
                if let Some(t) = timer {
                    cl_prof.note_cl_direct_1slot_ns(t.elapsed().as_nanos() as u64);
                }
                if let Some(st0) = spike_t0 {
                    let tot = crate::diag_desc_audit::rdtsc().wrapping_sub(st0);
                    crate::diag_desc_audit::on_snapshot_spike(
                        audit_path_kind,
                        audit_group_idx,
                        1,
                        true,
                        false,
                        false,
                        tot,
                        0,
                        tot,
                        0,
                    );
                }
                return off;
            }
            crate::desc_pool::Direct1SlotResult::NeedCopy(src_ptr) => {
                let (base, did_refill, did_wrap) = reserve_view_slots_ex(ring_cap, 1);
                let spike_after_res = spike_t0.map(|_| crate::diag_desc_audit::rdtsc());
                let device = &device::gpu().expect("PC descriptor snapshot without device").device;
                let dst_h = heap.gpu_visible_cpu_handle(base);
                let ct0 = spike_t0.map(|_| crate::diag_desc_audit::rdtsc());
                let copy_t = prof_win.then(Instant::now);
                unsafe {
                    device.CopyDescriptorsSimple(
                        1,
                        dst_h,
                        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr },
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
                if crate::diag_shader_capture::enabled() {
                    crate::diag_shader_capture::note_desc_mirror(src_ptr, base);
                }
                let copy_ticks = ct0
                    .map(|c0| crate::diag_desc_audit::rdtsc().wrapping_sub(c0))
                    .unwrap_or(0);
                if let Some(t) = copy_t {
                    crate::profile::note_pc_table_copy(t.elapsed().as_nanos() as u64);
                }
                if prof_win {
                    crate::profile::note_d3d_copy_descs(1);
                }
                if let Some(t) = timer {
                    cl_prof.note_cl_snapshot(1, 1, t.elapsed().as_nanos() as u64);
                }
                if let Some(st0) = spike_t0 {
                    let tot = crate::diag_desc_audit::rdtsc().wrapping_sub(st0);
                    let res = spike_after_res.unwrap_or(st0).wrapping_sub(st0);
                    crate::diag_desc_audit::on_snapshot_spike(
                        audit_path_kind,
                        audit_group_idx,
                        1,
                        true,
                        did_refill,
                        did_wrap,
                        tot,
                        res,
                        tot.saturating_sub(res).saturating_sub(copy_ticks),
                        copy_ticks,
                    );
                }
                return base * 32;
            }
        }
    }

    // FAST PATH 2: Contiguous multi-slot (`g1`, ~63% of calls, 94% of slots) with no TLAS and no audit!
    // Hoist `MasterCtxSnap` once into registers; materialize dynamic `R0/R1/R2` once in-place in L2-hot
    // `MASTER_CTX_HEAP[cslot]`, coalesce contiguous `src_ptr == prev + inc` runs, and invoke
    // `CopyDescriptorsSimple` (single run) or `CopyDescriptors` synchronously while L1/L2-hot!
    if contiguous && !has_tlas && audit_t0.is_none() && count <= 256 {
        let (base, did_refill, did_wrap) = reserve_view_slots_ex(ring_cap, count);
        let spike_after_res = spike_t0.map(|_| crate::diag_desc_audit::rdtsc());
        let slots = unsafe { pc_slots(material) };
        let device = &device::gpu().expect("PC descriptor snapshot without device").device;
        let ctx_snap = crate::desc_pool::MasterCtxSnap::load();
        let cap_on = crate::diag_shader_capture::enabled();
        let inc = heap.native_inc as usize;
        let mut src_starts = [std::mem::MaybeUninit::<D3D12_CPU_DESCRIPTOR_HANDLE>::uninit(); 256];
        let mut src_sizes = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        let mut n_runs = 0usize;
        let mut run_next_ptr = 0usize;
        let mut run_len = 0u32;
        for (i, &s) in slots.iter().enumerate() {
            let view = unsafe { ctx.add(s.source.into()).cast::<*const u8>().read() };
            let ch = unsafe { s.cpu_with_null_base(view, null_tbl_base) };
            let src_ptr = ctx_snap.resolve_slot_ptr_fast(ch, prof_win);
            if cap_on {
                crate::diag_shader_capture::note_desc_mirror(src_ptr, base + (i as u32));
            }
            push_coalesced_src_handle(
                src_ptr,
                inc,
                &mut src_starts,
                &mut src_sizes,
                &mut n_runs,
                &mut run_next_ptr,
                &mut run_len,
            );
        }
        if n_runs > 0 {
            src_sizes[n_runs - 1].write(run_len);
        }
        let dst_base = heap.gpu_visible_cpu_handle(base);
        let ct0 = spike_t0.map(|_| crate::diag_desc_audit::rdtsc());
        let copy_t = prof_win.then(Instant::now);
        unsafe {
            if n_runs == 1 {
                device.CopyDescriptorsSimple(
                    count,
                    dst_base,
                    src_starts[0].assume_init(),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            } else if n_runs == count as usize {
                device.CopyDescriptors(
                    1,
                    &dst_base,
                    Some(&count),
                    count,
                    src_starts.as_ptr().cast(),
                    None,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            } else {
                device.CopyDescriptors(
                    1,
                    &dst_base,
                    Some(&count),
                    n_runs as u32,
                    src_starts.as_ptr().cast(),
                    Some(src_sizes.as_ptr().cast()),
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        }
        let spike_copy_ticks = ct0
            .map(|c0| crate::diag_desc_audit::rdtsc().wrapping_sub(c0))
            .unwrap_or(0);
        if let Some(t) = copy_t {
            crate::profile::note_pc_table_copy(t.elapsed().as_nanos() as u64);
        }
        if prof_win {
            crate::profile::note_d3d_copy_descs(u64::from(count));
        }
        if let Some(t) = timer {
            cl_prof.note_cl_snapshot(1, u64::from(count), t.elapsed().as_nanos() as u64);
        }
        if let Some(st0) = spike_t0 {
            let tot = crate::diag_desc_audit::rdtsc().wrapping_sub(st0);
            let res = spike_after_res.unwrap_or(st0).wrapping_sub(st0);
            let setup = tot.saturating_sub(res).saturating_sub(spike_copy_ticks);
            crate::diag_desc_audit::on_snapshot_spike(
                audit_path_kind,
                audit_group_idx,
                count,
                true,
                did_refill,
                did_wrap,
                tot,
                res,
                setup,
                spike_copy_ticks,
            );
        }
        return base * 32;
    }

    // SLOW / GENERAL PATH: TLAS tables (~16/f), scattered layouts (0/f), >256 slots (0/f), or DESC_AUDIT=1.
    let (base, did_refill, did_wrap) = reserve_view_slots_ex(ring_cap, count);
    let spike_after_res = spike_t0.map(|_| crate::diag_desc_audit::rdtsc());
    let slots = unsafe { pc_slots(material) };
    let device = &device::gpu().expect("PC descriptor snapshot without device").device;
    let mut src = [std::mem::MaybeUninit::<D3D12_CPU_DESCRIPTOR_HANDLE>::uninit(); 256];
    let mut audit_slots = if audit_t0.is_some() {
        Vec::with_capacity(slots.len())
    } else {
        Vec::new()
    };
    let mut audit_copy_ticks = 0u64;
    let mut spike_copy_ticks = 0u64;
    let mut audit_dst_ranges = 0u32;
    let cap_on = crate::diag_shader_capture::enabled();
    if contiguous {
        for (chunk_idx, batch_sl) in slots.chunks(src.len()).enumerate() {
            for (i, &s) in batch_sl.iter().enumerate() {
                unsafe {
                    let view = ctx.add(s.source.into()).cast::<*const u8>().read();
                    let ch = s.cpu_with_null_base(view, null_tbl_base);
                    let src_ptr = crate::desc_pool::resolve_any_cpu_handle(ch);
                    if cap_on {
                        crate::diag_shader_capture::note_desc_mirror(
                            src_ptr,
                            base + (chunk_idx * src.len() + i) as u32,
                        );
                    }
                    src[i].write(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr });
                    let tlas_va = if s.tlas != 0 {
                        let va = if view.is_null() { 0 } else { view.add(32).cast::<u64>().read() };
                        if let Some(roots) = tlas.as_deref_mut() {
                            roots[usize::from(s.dest)] = va;
                        }
                        va
                    } else {
                        0
                    };
                    if audit_t0.is_some() {
                        audit_slots.push(crate::diag_desc_audit::SnapSlotInfo {
                            dest: s.dest,
                            source: s.source,
                            is_null: view.is_null(),
                            is_tlas: s.tlas != 0,
                            cpu_handle: ch,
                            tlas_va,
                        });
                    }
                }
            }
            let n = batch_sl.len() as u32;
            let dst_base = heap.gpu_visible_cpu_handle(base + (chunk_idx * src.len()) as u32);
            let copy = prof_win.then(Instant::now);
            let ct0 = (audit_t0.is_some() || spike_t0.is_some()).then(crate::diag_desc_audit::rdtsc);
            unsafe {
                if n == 1 {
                    device.CopyDescriptorsSimple(
                        1,
                        dst_base,
                        src[0].assume_init(),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                } else {
                    device.CopyDescriptors(
                        1,
                        &dst_base,
                        Some(&n),
                        n,
                        src.as_ptr().cast(),
                        None,
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            }
            if let Some(c0) = ct0 {
                let dt = crate::diag_desc_audit::rdtsc().wrapping_sub(c0);
                if audit_t0.is_some() {
                    audit_copy_ticks = audit_copy_ticks.wrapping_add(dt);
                }
                if spike_t0.is_some() {
                    spike_copy_ticks = spike_copy_ticks.wrapping_add(dt);
                }
            }
            if let Some(t) = copy { crate::profile::note_pc_table_copy(t.elapsed().as_nanos() as u64); }
            if prof_win { crate::profile::note_d3d_copy_descs(u64::from(n)); }
        }
    } else {
        let mut dst = [std::mem::MaybeUninit::<D3D12_CPU_DESCRIPTOR_HANDLE>::uninit(); 256];
        let mut dst_sizes = [std::mem::MaybeUninit::<u32>::uninit(); 256];
        for batch_sl in slots.chunks(src.len()) {
            let mut n_dst_ranges = 0usize;
            let mut prev_dest = u32::MAX;
            let mut cur_run = 0u32;
            for (i, &s) in batch_sl.iter().enumerate() {
                unsafe {
                    let view = ctx.add(s.source.into()).cast::<*const u8>().read();
                    let ch = s.cpu_with_null_base(view, null_tbl_base);
                    let src_ptr = crate::desc_pool::resolve_any_cpu_handle(ch);
                    if cap_on {
                        crate::diag_shader_capture::note_desc_mirror(
                            src_ptr,
                            base + u32::from(s.dest),
                        );
                    }
                    src[i].write(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_ptr });
                    let cur_dest = u32::from(s.dest);
                    if n_dst_ranges > 0 && cur_dest == prev_dest.wrapping_add(1) {
                        cur_run += 1;
                    } else {
                        if n_dst_ranges > 0 {
                            dst_sizes[n_dst_ranges - 1].write(cur_run);
                        }
                        dst[n_dst_ranges].write(heap.gpu_visible_cpu_handle(base + cur_dest));
                        cur_run = 1;
                        n_dst_ranges += 1;
                    }
                    prev_dest = cur_dest;
                    let tlas_va = if s.tlas != 0 {
                        let va = if view.is_null() { 0 } else { view.add(32).cast::<u64>().read() };
                        if let Some(roots) = tlas.as_deref_mut() {
                            roots[usize::from(s.dest)] = va;
                        }
                        va
                    } else {
                        0
                    };
                    if audit_t0.is_some() {
                        audit_slots.push(crate::diag_desc_audit::SnapSlotInfo {
                            dest: s.dest,
                            source: s.source,
                            is_null: view.is_null(),
                            is_tlas: s.tlas != 0,
                            cpu_handle: ch,
                            tlas_va,
                        });
                    }
                }
            }
            if n_dst_ranges > 0 {
                dst_sizes[n_dst_ranges - 1].write(cur_run);
            }
            let n = batch_sl.len() as u32;
            audit_dst_ranges += n_dst_ranges as u32;
            let copy = prof_win.then(Instant::now);
            let ct0 = (audit_t0.is_some() || spike_t0.is_some()).then(crate::diag_desc_audit::rdtsc);
            unsafe {
                if n == 1 {
                    device.CopyDescriptorsSimple(
                        1,
                        dst[0].assume_init(),
                        src[0].assume_init(),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                } else {
                    device.CopyDescriptors(
                        n_dst_ranges as u32,
                        dst.as_ptr().cast(),
                        Some(dst_sizes.as_ptr().cast()),
                        n,
                        src.as_ptr().cast(),
                        None,
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            }
            if let Some(c0) = ct0 {
                let dt = crate::diag_desc_audit::rdtsc().wrapping_sub(c0);
                if audit_t0.is_some() {
                    audit_copy_ticks = audit_copy_ticks.wrapping_add(dt);
                }
                if spike_t0.is_some() {
                    spike_copy_ticks = spike_copy_ticks.wrapping_add(dt);
                }
            }
            if let Some(t) = copy { crate::profile::note_pc_table_copy(t.elapsed().as_nanos() as u64); }
            if prof_win { crate::profile::note_d3d_copy_descs(u64::from(n)); }
        }
    }
    if let Some(t) = timer {
        let ns = t.elapsed().as_nanos() as u64;
        PC_SNAPSHOTS.fetch_add(1, Ordering::Relaxed);
        PC_COPIED.fetch_add(slots.len() as u64, Ordering::Relaxed);
        PERF_SNAPSHOT_NS.fetch_add(ns, Ordering::Relaxed);
        crate::stutter::note_snapshot_ns(ns);
    }
    if let Some(st0) = spike_t0 {
        let tot_ticks = crate::diag_desc_audit::rdtsc().wrapping_sub(st0);
        let res_ticks = spike_after_res.unwrap_or(st0).wrapping_sub(st0);
        let setup_ticks = tot_ticks.saturating_sub(res_ticks).saturating_sub(spike_copy_ticks);
        crate::diag_desc_audit::on_snapshot_spike(
            audit_path_kind,
            audit_group_idx,
            slots.len() as u32,
            contiguous,
            did_refill,
            did_wrap,
            tot_ticks,
            res_ticks,
            setup_ticks,
            spike_copy_ticks,
        );
    }
    if let Some(t0) = audit_t0 {
        let tot_ticks = crate::diag_desc_audit::rdtsc().wrapping_sub(t0);
        crate::diag_desc_audit::on_snapshot(
            ctx,
            material,
            audit_path_kind,
            audit_group_idx,
            audit_trigger,
            contiguous,
            audit_dst_ranges,
            &audit_slots,
            tot_ticks,
            audit_copy_ticks,
        );
    }
    base * 32
}

/// Replaces `0x00164ee0` (`CreateSRV(res, desc, dest)` + tail `clwb`).
pub extern "C" fn create_srv_rage(
    res: *mut c_void,
    desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
) {
    create_srv(res, desc, dest, res as u64);
}

/// Replaces `0x016475f0` (`CreateUAV(res, desc, dest)` + tail `clwb`).
pub extern "C" fn create_uav_rage(
    res: *mut c_void,
    desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
    dest: u64,
) {
    create_uav(res, std::ptr::null_mut(), desc, dest, res as u64);
}


/// Replaces `0x0555eb94` (`CopyNullSrv(dst_handle, null_srv_idx)` inside `0x0555eb70`).
pub extern "C" fn copy_null_srv_rage(dst_handle: u64, null_idx: u32) {
    if dst_handle < 0x10000 {
        return;
    }
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    let base = big0::exe_base();
    let src_handle = unsafe { *((base + RVA_NULL_SRV_TBL) as *const u64).add(null_idx as usize) };
    let g = device::gpu().expect("copy_null_srv_rage: missing device");
    let src = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: src_handle as usize };
    crate::profile::note_d3d_copy_descs(1);
    if let Some((vh, slot)) = view_heap_slot(dst_handle) {
        if let Some(stg) = vh.cpu_staging_handle(slot) {
            unsafe {
                g.device.CopyDescriptorsSimple(
                    1,
                    stg,
                    src,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
            vh.publish_pool0_slot(g, slot, stg);
            track_slot_resource(vh, slot, 0, 0);
        } else {
            unsafe {
                g.device.CopyDescriptorsSimple(
                    1,
                    vh.gpu_visible_cpu_handle(slot),
                    src,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        }
    } else {
        unsafe {
            g.device.CopyDescriptorsSimple(
                1,
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dst_handle as usize },
                src,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }
        crate::desc_pool::clear_ctx_slot_fast(dst_handle);
        crate::diag_desc_audit::bump_handle_write(dst_handle);
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_COPY_NULL_SRV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
}

// =============================================================================
// Native Transient Ring, Slot-Aligned Subrange Allocator & Sidecar Free-Lists
// (Eliminates 38 MiB `VirtualAlloc` `DescSpace`, `backing_ram`, & CPU deref of handles)
// =============================================================================

const TLS_VIEW_CHUNK_SLOTS: u32 = 1024;

thread_local! {
    // `(wrap_epoch, next_rel, end_rel)`
    static TLS_VIEW_CHUNK: Cell<(u32, u32, u32)> = const { Cell::new((0, 0, 0)) };
}

#[inline]
fn reserve_view_slots_global(cap: u32, req: u32) -> (u32, u32, bool) {
    loop {
        let st = TRANSIENT_R0_STATE.load(Ordering::Acquire);
        let ep = (st >> 32) as u32;
        let cur = st as u32;
        let (next_ep, alloc_slot, next_cur, wrapped) = if cur <= cap - req {
            (ep, cur, cur + req, false)
        } else {
            (ep.wrapping_add(1).max(1), 0, req, true)
        };
        let next_st = (u64::from(next_ep) << 32) | u64::from(next_cur);
        if TRANSIENT_R0_STATE
            .compare_exchange_weak(st, next_st, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return (next_ep, alloc_slot, wrapped);
        }
    }
}

#[inline]
fn reserve_view_slots_ex(cap: u32, req: u32) -> (u32, bool, bool) {
    assert!(req != 0 && req <= cap, "transient table count={req} capacity={cap}");
    let ring_base = crate::desc_pool::TRANSIENT_RING_BASE;
    if req <= TLS_VIEW_CHUNK_SLOTS && cap >= TLS_VIEW_CHUNK_SLOTS {
        let st = TRANSIENT_R0_STATE.load(Ordering::Acquire);
        let cur_ep = (st >> 32) as u32;
        let cur_cursor = st as u32;
        let (ep, next, end) = TLS_VIEW_CHUNK.with(Cell::get);
        if ep == cur_ep
            && end.saturating_sub(next) >= req
            && cur_cursor.saturating_sub(end) <= (cap >> 2)
        {
            TLS_VIEW_CHUNK.with(|c| c.set((ep, next + req, end)));
            return (ring_base + next, false, false);
        }
        let chunk = TLS_VIEW_CHUNK_SLOTS.min(cap).max(req);
        let (new_ep, base_rel, wrapped) = reserve_view_slots_global(cap, chunk);
        TLS_VIEW_CHUNK.with(|c| c.set((new_ep, base_rel + req, base_rel + chunk)));
        return (ring_base + base_rel, true, wrapped);
    }
    let (_, base_rel, wrapped) = reserve_view_slots_global(cap, req);
    (ring_base + base_rel, true, wrapped)
}

#[cfg(test)]
#[inline]
fn reserve_view_slots(cap: u32, req: u32) -> u32 {
    reserve_view_slots_ex(cap, req).0
}

/// Replaces `0x0156c240` (`0x0156c220` jump target):
/// Aligns the subrange cursor by **slot index** `((cur - heap_start) / inc)` rather than raw
/// pointer bits `(cur + align - 1) & !(align - 1)` so `align_bytes = 0x80` (`128` = 4 slots)
/// never lands mid-descriptor when the driver's real `GetCPUDescriptorHandleForHeapStart()`
/// is 32B/64B aligned rather than 128B aligned.
pub extern "C" fn desc_subrange_alloc(
    subrange: *mut u8,
    out_handle: *mut u64,
    count: u64,
    align_bytes: u64,
) {
    if out_handle.is_null() {
        return;
    }
    if subrange.is_null() {
        unsafe { *out_handle = 0 };
        return;
    }
    unsafe {
        let heap = *(subrange as *const *const u8);
        if heap.is_null() {
            *out_handle = 0;
            return;
        }
        let heap_start = *(heap.add(0x20) as *const u64);
        let inc = (*(heap.add(0x30) as *const u64)).max(1);
        let end = *(subrange.add(0x10) as *const u64);
        let cursor_atom = &*(subrange.add(0x08) as *const AtomicU64);
        let align_slots = if align_bytes <= inc {
            1u64
        } else {
            ((align_bytes + inc - 1) / inc).next_power_of_two()
        };
        let req_bytes = count.saturating_mul(inc);
        loop {
            let cur = cursor_atom.load(Ordering::Acquire);
            let cur_slot = cur.saturating_sub(heap_start) / inc;
            let aligned_slot = (cur_slot + (align_slots - 1)) & !(align_slots - 1);
            let aligned_addr = heap_start.saturating_add(aligned_slot.saturating_mul(inc));
            let next_addr = aligned_addr.saturating_add(req_bytes);
            if next_addr > end {
                *out_handle = 0;
                return;
            }
            if cursor_atom
                .compare_exchange_weak(cur, next_addr, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                *out_handle = aligned_addr;
                return;
            }
        }
    }
}

struct DescFreeListPool {
    base: AtomicU64,
    step: AtomicU64,
    count: AtomicU32,
    head: AtomicU64,
    next: OnceLock<Box<[AtomicU32]>>,
    max_cap: usize,
}

impl DescFreeListPool {
    const fn new(max_cap: usize) -> Self {
        Self {
            base: AtomicU64::new(0),
            step: AtomicU64::new(32),
            count: AtomicU32::new(0),
            head: AtomicU64::new(u32::MAX as u64),
            next: OnceLock::new(),
            max_cap,
        }
    }

    fn init(&self, base: u64, step: u64, req_count: u64) {
        assert!(base != 0 && (1..=self.max_cap as u64).contains(&req_count),
            "descriptor pool base={base:#x} requested={req_count} capacity={}", self.max_cap);
        let cap = req_count as usize;
        let arr = self.next.get_or_init(|| {
            (0..self.max_cap)
                .map(|_| AtomicU32::new(u32::MAX))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        for (i, slot) in arr[..cap].iter().enumerate() {
            let nxt = if i + 1 < cap { (i + 1) as u32 } else { u32::MAX };
            slot.store(nxt, Ordering::Relaxed);
        }
        self.base.store(base, Ordering::Release);
        self.step.store(step.max(1), Ordering::Release);
        self.count.store(cap as u32, Ordering::Release);
        self.head.store(0, Ordering::Release);
    }

    #[inline]
    fn alloc(&self, out: *mut u64) {
        if out.is_null() {
            return;
        }
        let Some(arr) = self.next.get() else {
            unsafe { *out = 0 };
            return;
        };
        let base = self.base.load(Ordering::Acquire);
        let step = self.step.load(Ordering::Acquire);
        let cap = self.count.load(Ordering::Acquire);
        loop {
            let cur = self.head.load(Ordering::Acquire);
            let idx = cur as u32;
            if idx == u32::MAX || idx >= cap {
                unsafe { *out = 0 };
                return;
            }
            let next_idx = arr[idx as usize].load(Ordering::Acquire);
            let new_head = (cur & 0xffff_ffff_0000_0000) | (next_idx as u64);
            if self
                .head
                .compare_exchange_weak(cur, new_head, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                unsafe { *out = base.saturating_add((idx as u64).saturating_mul(step)) };
                return;
            }
        }
    }

    #[inline]
    fn free(&self, handle: u64) {
        if handle == 0 {
            return;
        }
        let Some(arr) = self.next.get() else {
            return;
        };
        let base = self.base.load(Ordering::Acquire);
        let step = self.step.load(Ordering::Acquire).max(1);
        let cap = self.count.load(Ordering::Acquire);
        if handle < base {
            return;
        }
        let off = handle - base;
        if off % step != 0 {
            return;
        }
        let idx = (off / step) as u32;
        if idx >= cap {
            return;
        }
        loop {
            let cur = self.head.load(Ordering::Acquire);
            let old_idx = cur as u32;
            arr[idx as usize].store(old_idx, Ordering::Release);
            let next_tag = (cur & 0xffff_ffff_0000_0000).wrapping_add(0x0000_0001_0000_0000);
            let new_head = next_tag | (idx as u64);
            if self
                .head
                .compare_exchange_weak(cur, new_head, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }
}

static POOL0_VIEW: DescFreeListPool = DescFreeListPool::new(HEAP0_PERSISTENT_SLOTS as usize);
static POOL2_RTV: DescFreeListPool = DescFreeListPool::new(0x1000);
static POOL3_DSV: DescFreeListPool = DescFreeListPool::new(0x800);

/// Replaces `0x0555e340`: View Heap 0 persistent descriptor free-list init (zero CPU writes into D3D12 heap).
pub extern "C" fn pool0_init(count: u64) {
    let eb = big0::exe_base();
    let subrange = (eb + 0x075e_7378) as *mut u8;
    let mut base: u64 = 0;
    desc_subrange_alloc(subrange, &mut base, count, 1);
    assert_ne!(base, 0, "view pool allocation failed: requested={count} capacity={HEAP0_PERSISTENT_SLOTS}");
    safety::log_line(&format!("ViewPool persistent={count} transient={} engine={VIEW_SLOTS}", VIEW_SLOTS - HEAP0_PERSISTENT_SLOTS));
    unsafe {
        let heap = *(subrange as *const *const u8);
        *((eb + 0x075e_74e0) as *mut usize) = heap as usize;
        *((eb + 0x075e_74e8) as *mut u64) = base;
        *((eb + 0x075e_74f0) as *mut u64) = 0;
        let step = *(heap.add(0x30) as *const u64);
        POOL0_VIEW.init(base, step, count);
    }
}

/// Replaces `0x055ac240` (`0x0006de60` jump target): View Heap 0 free-list alloc.
pub extern "C" fn pool0_alloc(out: *mut u64) {
    POOL0_VIEW.alloc(out);
}

/// Replaces `0x04fb0580` (`0x04fb0570` jump target): View Heap 0 free-list free.
pub extern "C" fn pool0_free(handle: u64) {
    image::cancel_mip_change(handle);
    POOL0_VIEW.free(handle);
}

/// Replaces `0x01f76f20`: CPU Sampler Heap (`0x80` slots) subrange init without writing free-list links into D3D12 sampler memory.
pub extern "C" fn pool1_init() {
    let eb = big0::exe_base();
    let subrange = (eb + 0x075e_7408) as *mut u8;
    let mut base: u64 = 0;
    desc_subrange_alloc(subrange, &mut base, 0x80, 1);
    if base == 0 {
        return;
    }
    unsafe {
        let heap = *(subrange as *const *const u8);
        *((eb + 0x075e_74f8) as *mut usize) = heap as usize;
        *((eb + 0x075e_7500) as *mut u64) = base;
    }
}

/// Replaces `0x01f76fb0`: RTV Heap (`0x1000` slots) sidecar free-list init.
pub extern "C" fn pool2_init() {
    let eb = big0::exe_base();
    let subrange = (eb + 0x075e_7450) as *mut u8;
    let mut base: u64 = 0;
    desc_subrange_alloc(subrange, &mut base, 0x1000, 1);
    if base == 0 {
        return;
    }
    unsafe {
        let heap = *(subrange as *const *const u8);
        *((eb + 0x075e_7510) as *mut usize) = heap as usize;
        *((eb + 0x075e_7518) as *mut u64) = base;
        *((eb + 0x075e_7520) as *mut u64) = 0;
        let step = *(heap.add(0x30) as *const u64);
        POOL2_RTV.init(base, step, 0x1000);
    }
}

/// Replaces `0x02474350`: RTV Heap sidecar free-list alloc.
pub extern "C" fn pool2_alloc(out: *mut u64) {
    POOL2_RTV.alloc(out);
}

/// Replaces `0x0047c960` (`0x0047c950` jump target): RTV Heap sidecar free-list free.
pub extern "C" fn pool2_free(handle: u64) {
    POOL2_RTV.free(handle);
}

/// Replaces `0x01f77040`: DSV Heap (`0x800` slots) sidecar free-list init.
pub extern "C" fn pool3_init() {
    let eb = big0::exe_base();
    let subrange = (eb + 0x075e_7498) as *mut u8;
    let mut base: u64 = 0;
    desc_subrange_alloc(subrange, &mut base, 0x800, 1);
    if base == 0 {
        return;
    }
    unsafe {
        let heap = *(subrange as *const *const u8);
        *((eb + 0x075e_7528) as *mut usize) = heap as usize;
        *((eb + 0x075e_7530) as *mut u64) = base;
        *((eb + 0x075e_7538) as *mut u64) = 0;
        let step = *(heap.add(0x30) as *const u64);
        POOL3_DSV.init(base, step, 0x800);
    }
}

/// Replaces `0x024743c0`: DSV Heap sidecar free-list alloc.
pub extern "C" fn pool3_alloc(out: *mut u64) {
    POOL3_DSV.alloc(out);
}

/// Replaces `0x056c2f20` (`0x056c2f10` jump target): DSV Heap sidecar free-list free.
pub extern "C" fn pool3_free(handle: u64) {
    POOL3_DSV.free(handle);
}

// =============================================================================
// Global Heap & Root Table Slot Index Queries
// =============================================================================

#[inline]
pub(crate) fn try_view_heap() -> Option<&'static NativeDescriptorHeap> {
    unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }
}

#[inline]
fn view_heap() -> &'static NativeDescriptorHeap {
    try_view_heap().expect("main view heap not initialized")
}

pub fn fill_stats(out: *mut NativeDescStats, swap_perf: bool) {
    if out.is_null() {
        return;
    }
    let ns = if swap_perf {
        PERF_SNAPSHOT_NS.swap(0, Ordering::Relaxed)
    } else {
        PERF_SNAPSHOT_NS.load(Ordering::Relaxed)
    };
    unsafe {
        *out = NativeDescStats {
            snapshots: PC_SNAPSHOTS.load(Ordering::Relaxed),
            copied: PC_COPIED.load(Ordering::Relaxed),
            raw_unresolved: CNT_RAW_UNRESOLVED.load(Ordering::Relaxed),
            pop_us_delta: ns / 1000,
            dyncbv_ns_delta: 0,
            dyncbv_cnt_delta: 0,
            dyncbv_r0_cnt_delta: 0,
        };
    }
}


// =============================================================================
// System Tail `ByteAddressBuffer` (`R32_TYPELESS`, `RAW`) SRV Slots for `R-04`
// =============================================================================
//
// Each slab / dedicated RTAS buffer / BVH upload arena gets a permanent 1-based
// `rel` index (`1..=SYS_RAW_SRV_SLOTS`) at allocation time. Its GPU VA base and
// width are recorded in `SYS_RAW_SRV_BASE_VA` / `SYS_RAW_SRV_WIDTH`, so
// `BlasGeomMeta` resolution is an O(1) direct array index with ZERO GPU-VA scan.

struct SysRawSrvAllocator {
    slots_by_id: FxHashMap<usize, u16>, // `res_raw -> 1-based rel`
    free_rels: Vec<u16>,
    next_rel: u16, // 0-based count of allocated slots
}

static SYS_RAW_SRVS: OnceLock<Mutex<SysRawSrvAllocator>> = OnceLock::new();
static SYS_RAW_SRV_BASE_SLOT: AtomicU32 = AtomicU32::new(0);
static SYS_RAW_SRV_BASE_VA: [AtomicU64; SYS_RAW_SRV_SLOTS as usize] =
    [const { AtomicU64::new(0) }; SYS_RAW_SRV_SLOTS as usize];
static SYS_RAW_SRV_WIDTH: [AtomicU64; SYS_RAW_SRV_SLOTS as usize] =
    [const { AtomicU64::new(0) }; SYS_RAW_SRV_SLOTS as usize];

#[inline]
fn sys_raw_srvs() -> &'static Mutex<SysRawSrvAllocator> {
    SYS_RAW_SRVS.get_or_init(|| {
        Mutex::new(SysRawSrvAllocator {
            slots_by_id: FxHashMap::default(),
            free_rels: Vec::with_capacity(256),
            next_rel: 0,
        })
    })
}

static SYS_RAW_SRV_RELEASE_GEN: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn sys_raw_srv_release_gen() -> u64 {
    SYS_RAW_SRV_RELEASE_GEN.load(Ordering::Acquire)
}

/// Releases any system-tail raw SRV slot cached for `res_raw` when that slab/buffer is retired.
pub(crate) fn release_sys_raw_srvs_for_res(res_raw: usize) {
    if res_raw == 0 {
        return;
    }
    let Some(lock) = SYS_RAW_SRVS.get() else {
        return;
    };
    let mut alloc = lock.lock();
    if let Some(rel) = alloc.slots_by_id.remove(&res_raw) {
        if rel > 0 && (rel as usize) <= SYS_RAW_SRV_SLOTS as usize {
            let idx = (rel - 1) as usize;
            SYS_RAW_SRV_BASE_VA[idx].store(0, Ordering::Release);
            SYS_RAW_SRV_WIDTH[idx].store(0, Ordering::Relaxed);
            SYS_RAW_SRV_RELEASE_GEN.fetch_add(1, Ordering::Release);
            alloc.free_rels.push(rel);
        }
    }
}

/// Allocates or retrieves the 1-based system-tail `RAW` `ByteAddressBuffer` SRV index
/// (`1..=SYS_RAW_SRV_SLOTS`, `0` on failure / not yet initialized) for a whole native
/// resource (`<= 256 MiB`) at resource/slab creation time.
pub(crate) fn alloc_whole_res_sys_raw_srv_rel(
    res_raw: usize,
    gpu_va: u64,
    res_width: u64,
) -> u16 {
    const MAX_RAW_SRV_BYTES: u64 = 256 * 1024 * 1024;
    if res_raw == 0 || gpu_va == 0 || res_width < 4 || res_width > MAX_RAW_SRV_BYTES {
        return 0;
    }
    let Some(h) = (unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }) else {
        return 0;
    };
    let sys_base = h.desc.count.saturating_add(TYPED_NULL_SLOTS);
    if sys_base >= h.native_count {
        return 0;
    }
    let sys_cap = (h.native_count - sys_base).min(SYS_RAW_SRV_SLOTS - 8) as u16;
    if sys_cap == 0 {
        return 0;
    }
    SYS_RAW_SRV_BASE_SLOT.store(sys_base, Ordering::Release);
    {
        let alloc = sys_raw_srvs().lock();
        if let Some(&rel) = alloc.slots_by_id.get(&res_raw) {
            return rel;
        }
    }
    let Some(g) = device::gpu() else {
        return 0;
    };
    let raw_p = res_raw as *mut c_void;
    let Some(res) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&raw_p) }) else {
        return 0;
    };
    let rel = {
        let mut alloc = sys_raw_srvs().lock();
        if let Some(&rel) = alloc.slots_by_id.get(&res_raw) {
            return rel;
        }
        let r = if let Some(reused) = alloc.free_rels.pop() {
            reused
        } else if alloc.next_rel < sys_cap {
            alloc.next_rel += 1;
            alloc.next_rel
        } else {
            return 0;
        };
        alloc.slots_by_id.insert(res_raw, r);
        r
    };
    let idx = (rel - 1) as usize;
    let slot = sys_base + (idx as u32);
    let srv_bytes = res_width.min(MAX_RAW_SRV_BYTES) & !3u64;
    let num_elems = (srv_bytes / 4).max(1) as u32;
    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 0,
                NumElements: num_elems,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    let dst_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: h.native_cpu_start + (slot as usize) * (h.native_inc as usize),
    };
    let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
    unsafe {
        g.device
            .CreateShaderResourceView(res, Some(&srv_desc), dst_cpu);
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_srv_gpu_direct(slot, res_raw, Some(&srv_desc));
    }
    if let Some(t0) = audit_t0 {
        crate::diag_desc_audit::on_persistent_create(
            crate::diag_desc_audit::PERS_SYS_RAW_SRV,
            crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
        );
    }
    SYS_RAW_SRV_WIDTH[idx].store(res_width, Ordering::Relaxed);
    SYS_RAW_SRV_BASE_VA[idx].store(gpu_va, Ordering::Release);
    rel
}

/// O(1) direct index lookup of `(shader_visible_heap_slot, byte_offset)` from a
/// pre-assigned 1-based `rel` slot index stored at buffer/geometry creation time.
/// Zero GPU-VA range scans, zero locks.
#[inline]
pub(crate) fn resolve_sys_raw_srv_from_rel(rel: u16, gpu_va: u64, span_bytes: u64) -> (u32, u32) {
    if rel == 0 || gpu_va == 0 {
        return (0, 0);
    }
    let idx = (rel - 1) as usize;
    if idx >= SYS_RAW_SRV_SLOTS as usize {
        return (0, 0);
    }
    let base_va = SYS_RAW_SRV_BASE_VA[idx].load(Ordering::Acquire);
    if base_va == 0 || gpu_va < base_va {
        return (0, 0);
    }
    let off = gpu_va - base_va;
    let width = SYS_RAW_SRV_WIDTH[idx].load(Ordering::Relaxed);
    if off.saturating_add(span_bytes.max(4)) > width || off > (u32::MAX as u64) {
        return (0, 0);
    }
    let base_slot = SYS_RAW_SRV_BASE_SLOT.load(Ordering::Relaxed);
    (base_slot + (idx as u32), off as u32)
}

struct SrClearUavCache {
    _cpu_heap: ID3D12DescriptorHeap,
    cpu_base: usize,
    inc: usize,
    res_raw: [usize; 4],
}
static SR_CLEAR_UAV_CACHE: OnceLock<Mutex<Option<SrClearUavCache>>> = OnceLock::new();

/// Returns `(gpu_handle_in_bound_view_heap, cpu_only_handle)` for `ClearUnorderedAccessViewFloat`
/// on the 4 SR radiance UAV targets (`mode = 0..3`: `0x0876e210[0..3]` Opaque/Water/Alpha,
/// `mode = 3`: `0x0876e310[0]` SpatialFilter Opaque output), using the 4 reserved tail slots in
/// `VIEW_HEAP` (`SYS_RAW_SRV_SLOTS - 4 .. SYS_RAW_SRV_SLOTS`) and a 4-slot CPU-only heap.
pub(crate) fn ensure_sr_clear_uav_handles(
    g: &device::NativeGpu,
    mode: usize,
    res: &ID3D12Resource,
) -> Option<(windows::Win32::Graphics::Direct3D12::D3D12_GPU_DESCRIPTOR_HANDLE, D3D12_CPU_DESCRIPTOR_HANDLE)> {
    if mode >= 4 { return None; }
    let h = unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }?;
    let slot = h.desc.count.checked_add(TYPED_NULL_SLOTS + SYS_RAW_SRV_SLOTS - 4 + (mode as u32))?;
    if slot >= h.native_count { return None; }
    let mut guard = SR_CLEAR_UAV_CACHE.get_or_init(|| Mutex::new(None)).lock();
    if guard.is_none() {
        let hd = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 4,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        let heap: ID3D12DescriptorHeap = unsafe { g.device.CreateDescriptorHeap(&hd).ok()? };
        let cpu_base = unsafe { heap.GetCPUDescriptorHandleForHeapStart().ptr };
        let inc = unsafe { g.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
        *guard = Some(SrClearUavCache { _cpu_heap: heap, cpu_base, inc, res_raw: [0; 4] });
    }
    let c = guard.as_mut().unwrap();
    let cpu_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: c.cpu_base + mode * c.inc };
    let sv_cpu_h = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: h.native_cpu_start + (slot as usize) * (h.native_inc as usize) };
    let gpu_h = windows::Win32::Graphics::Direct3D12::D3D12_GPU_DESCRIPTOR_HANDLE { ptr: h.native_gpu_start + (slot as u64) * (h.native_inc as u64) };
    let raw = res.as_raw() as usize;
    if c.res_raw[mode] != raw {
        let audit_t0 = crate::diag_desc_audit::active().then(crate::diag_desc_audit::rdtsc);
        unsafe {
            g.device.CreateUnorderedAccessView(res, None, None, cpu_h);
            g.device.CreateUnorderedAccessView(res, None, None, sv_cpu_h);
        }
        c.res_raw[mode] = raw;
        if let Some(t0) = audit_t0 {
            crate::diag_desc_audit::on_persistent_create(
                crate::diag_desc_audit::PERS_SR_CLEAR_UAV,
                crate::diag_desc_audit::rdtsc().wrapping_sub(t0),
            );
        }
    }
    Some((gpu_h, cpu_h))
}

static SPECULAR_AA_UAV_RES_RAW: [AtomicUsize; 4] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// Returns the bound `VIEW_HEAP` descriptor index for one of 4 reserved Deferred Specular AA
/// `R8_UNORM` scratch UAVs (`SYS_RAW_SRV_SLOTS - 8 .. SYS_RAW_SRV_SLOTS - 4`).
/// Writes the persistent UAV descriptor once per unique `res` pointer (0 per-frame descriptors).
pub(crate) fn ensure_specular_aa_scratch_uav_slot(
    g: &device::NativeGpu,
    idx: usize,
    res: &ID3D12Resource,
) -> Option<u32> {
    if idx >= 4 {
        return None;
    }
    let h = unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }?;
    let slot = h
        .desc
        .count
        .checked_add(TYPED_NULL_SLOTS + SYS_RAW_SRV_SLOTS - 8 + (idx as u32))?;
    if slot >= h.native_count {
        return None;
    }
    let raw = res.as_raw() as usize;
    if SPECULAR_AA_UAV_RES_RAW[idx].load(Ordering::Acquire) != raw {
        let sv_cpu_h = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: h.native_cpu_start + (slot as usize) * (h.native_inc as usize),
        };
        let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: windows::Win32::Graphics::Direct3D12::D3D12_TEX2D_UAV {
                    MipSlice: 0,
                    PlaneSlice: 0,
                },
            },
        };
        unsafe {
            g.device
                .CreateUnorderedAccessView(res, None, Some(&uav_desc), sv_cpu_h);
        }
        SPECULAR_AA_UAV_RES_RAW[idx].store(raw, Ordering::Release);
    }
    Some(slot)
}

/// Reserved `VIEW_HEAP` descriptor slots for native Ray Regeneration / Ray Reconstruction
/// shared guide textures (`SYS_RAW_SRV_SLOTS - 24 .. SYS_RAW_SRV_SLOTS - 8`:
/// 6 persistent UAV slots `0..6` + 4 persistent SRV slots `6..10`, zero per-frame descriptors,
/// zero allocations when Ray Regeneration is OFF).
static RR_DESC_RES_RAW: [AtomicUsize; 14] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

pub(crate) fn clear_rr_slot_cache() {
    for a in &RR_DESC_RES_RAW {
        a.store(0, Ordering::Release);
    }
}

pub(crate) fn ensure_rr_uav_slot(
    g: &device::NativeGpu,
    idx: usize,
    fmt: DXGI_FORMAT,
    res: &ID3D12Resource,
) -> Option<u32> {
    if idx >= 6 {
        return None;
    }
    let h = unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }?;
    let slot = h
        .desc
        .count
        .checked_add(TYPED_NULL_SLOTS + SYS_RAW_SRV_SLOTS - 24 + (idx as u32))?;
    if slot >= h.native_count {
        return None;
    }
    let raw = res.as_raw() as usize;
    if RR_DESC_RES_RAW[idx].load(Ordering::Acquire) != raw {
        let sv_cpu_h = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: h.native_cpu_start + (slot as usize) * (h.native_inc as usize),
        };
        let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_UAV {
                    MipSlice: 0,
                    PlaneSlice: 0,
                },
            },
        };
        unsafe {
            g.device
                .CreateUnorderedAccessView(res, None, Some(&uav_desc), sv_cpu_h);
        }
        RR_DESC_RES_RAW[idx].store(raw, Ordering::Release);
    }
    Some(slot)
}

pub(crate) fn ensure_rr_srv_slot(
    g: &device::NativeGpu,
    idx: usize,
    fmt: DXGI_FORMAT,
    res: &ID3D12Resource,
) -> Option<u32> {
    if idx >= 8 {
        return None;
    }
    let cache_idx = 6 + idx;
    let h = unsafe { VIEW_HEAP.load(Ordering::Acquire).as_ref() }?;
    let slot = h
        .desc
        .count
        .checked_add(TYPED_NULL_SLOTS + SYS_RAW_SRV_SLOTS - 24 + (cache_idx as u32))?;
    if slot >= h.native_count {
        return None;
    }
    let raw = res.as_raw() as usize;
    if RR_DESC_RES_RAW[cache_idx].load(Ordering::Acquire) != raw {
        let sv_cpu_h = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: h.native_cpu_start + (slot as usize) * (h.native_inc as usize),
        };
        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe {
            g.device
                .CreateShaderResourceView(res, Some(&srv_desc), sv_cpu_h);
        }
        RR_DESC_RES_RAW[cache_idx].store(raw, Ordering::Release);
    }
    Some(slot)
}

struct NullCbvZeroBuf {
    _res: ID3D12Resource,
    gpu_va: u64,
}
unsafe impl Send for NullCbvZeroBuf {}
unsafe impl Sync for NullCbvZeroBuf {}

static NULL_CBV_ZERO_BUF: OnceLock<NullCbvZeroBuf> = OnceLock::new();

fn null_cbv_zero_gpu_va(g: &device::NativeGpu) -> u64 {
    NULL_CBV_ZERO_BUF
        .get_or_init(|| {
            let hp = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: 65_536,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let mut out: Option<ID3D12Resource> = None;
            unsafe {
                g.device
                    .CreateCommittedResource(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &rd,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut out,
                    )
                    .expect("CreateCommittedResource(NULL_CBV_ZERO_BUF, 64KiB) failed");
            }
            let res = out.expect("NULL_CBV_ZERO_BUF null");
            let gpu_va = unsafe { res.GetGPUVirtualAddress() };
            NullCbvZeroBuf { _res: res, gpu_va }
        })
        .gpu_va
}

fn write_null_cbv_handles(
    g: &device::NativeGpu,
    cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    mir: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) {
    crate::diag_hang::note_cbv_create(2);
    let cbv_desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
        BufferLocation: null_cbv_zero_gpu_va(g),
        SizeInBytes: 65_536,
    };
    unsafe {
        g.device.CreateConstantBufferView(Some(&cbv_desc), cpu);
        if let Some(m) = mir {
            g.device.CreateConstantBufferView(Some(&cbv_desc), m);
        }
    }
}

/// Initializes RAGE's startup NULL CBV slot (`[0x075e7598]`) as a real 64 KiB zero D3D12 CBV
/// in both CPU staging and `HEAP0_GPU` (`publish_pool0_slot`).
pub(crate) fn init_startup_null_cbv(g: &device::NativeGpu, dest: u64) {
    if dest == 0 {
        return;
    }
    if let Some((heap, slot)) = view_heap_slot(dest) {
        if let Some(stg) = heap.cpu_staging_handle(slot) {
            write_null_cbv_handles(g, stg, None);
            heap.publish_pool0_slot(g, slot, stg);
        } else {
            write_null_cbv_handles(g, heap.gpu_visible_cpu_handle(slot), None);
        }
    } else {
        write_null_cbv_handles(g, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize }, None);
    }
}

/// Creates a real native PC D3D12 `CreateConstantBufferView` for a persistent `sga::Buffer` CBV
/// (`(usage_flags & 0x0004) != 0`), publishing to `HEAP0_GPU` and tracking `NULL_KIND_CBV`
/// so resource teardown scrubs the slot back to a valid NULL CBV.
pub fn create_cbv(res_raw: *mut c_void, gpu_va: u64, size_bytes: u64, dest: u64) {
    if dest < 0x10000 || gpu_va == 0 {
        return;
    }
    if crate::profile::LITE_WINDOW.load(Ordering::Relaxed) {
        crate::profile::note_new_desc_created(crate::profile::DESC_NEW_CBV);
    }
    crate::diag_hang::note_cbv_create(0);
    let Some(g) = device::gpu() else { return };
    if (gpu_va & 255) != 0 {
        static PERS_CBV_UNALIGNED_LOG: AtomicU64 = AtomicU64::new(0);
        if PERS_CBV_UNALIGNED_LOG.fetch_add(1, Ordering::Relaxed) < 32 {
            safety::log_line(&format!(
                "WARN: NativeCBV persistent unaligned gpu_va={gpu_va:#x} size_bytes={size_bytes} dest={dest:#x}"
            ));
        }
    }
    if size_bytes > 65_536 {
        static PERS_CBV_OVERSIZE_LOG: AtomicU64 = AtomicU64::new(0);
        if PERS_CBV_OVERSIZE_LOG.fetch_add(1, Ordering::Relaxed) < 32 {
            safety::log_line(&format!(
                "WARN: NativeCBV persistent oversize gpu_va={gpu_va:#x} size_bytes={size_bytes} dest={dest:#x}"
            ));
        }
    }
    let cbv_desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
        BufferLocation: gpu_va & !255,
        SizeInBytes: ((size_bytes.max(1) + 255) & !255).min(65_536) as u32,
    };
    if let Some((heap, slot)) = view_heap_slot(dest) {
        if let Some(stg) = heap.cpu_staging_handle(slot) {
            unsafe { g.device.CreateConstantBufferView(Some(&cbv_desc), stg) };
            heap.publish_pool0_slot(g, slot, stg);
            track_slot_resource(
                heap,
                slot,
                res_raw as usize,
                pack_null_info(NULL_KIND_CBV, DXGI_FORMAT_UNKNOWN),
            );
        } else {
            unsafe {
                g.device
                    .CreateConstantBufferView(Some(&cbv_desc), heap.gpu_visible_cpu_handle(slot));
            }
        }
    } else {
        unsafe {
            g.device.CreateConstantBufferView(
                Some(&cbv_desc),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
            );
        }
        crate::desc_pool::clear_ctx_slot_fast(dest);
        crate::diag_desc_audit::bump_handle_write(dest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_view_slots_tls_chunks_are_disjoint_and_respect_wrap_and_reset() {
        let ring_base = crate::desc_pool::TRANSIENT_RING_BASE;
        let cap: u32 = 32_768;
        reset_transient_r0_ring();

        let handles: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut spans = Vec::with_capacity(120);
                    for i in 0..120u32 {
                        let req = (i % 13) + 1;
                        let base = reserve_view_slots(cap, req);
                        assert!(base >= ring_base);
                        let rel = base - ring_base;
                        assert!(rel + req <= cap, "out of bounds rel={rel} req={req} cap={cap}");
                        spans.push((rel, rel + req));
                    }
                    spans
                })
            })
            .collect();

        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().unwrap());
        }
        all.sort_unstable();
        for w in all.windows(2) {
            assert!(
                w[0].1 <= w[1].0,
                "overlapping TLS view slot ranges: {:?} vs {:?}",
                w[0],
                w[1]
            );
        }

        // Verify wrap-around on another thread invalidates this thread's stale TLS chunk
        // immediately so it never collides with post-wrap allocations at slot 0.
        let small_cap: u32 = 4096;
        reset_transient_r0_ring();
        let a0 = reserve_view_slots(small_cap, 8) - ring_base;
        assert_eq!(a0, 0);
        // Another thread consumes the rest of the ring and wraps back to 0..1024.
        let wrapped_start = std::thread::spawn(move || {
            let mut last = 0u32;
            for _ in 0..5 {
                last = reserve_view_slots(small_cap, TLS_VIEW_CHUNK_SLOTS) - ring_base;
            }
            last
        })
        .join()
        .unwrap();
        assert!(wrapped_start < 2048);
        // Main thread's stale [8..1024) chunk MUST be invalidated (not handed out on top of [0..1024)!).
        let a1 = reserve_view_slots(small_cap, 8) - ring_base;
        assert!(
            a1 >= wrapped_start + TLS_VIEW_CHUNK_SLOTS,
            "stale pre-wrap TLS chunk leaked: a1={a1} overlapped wrapped_start={wrapped_start}"
        );

        // Verify heap reset invalidates stale TLS slab immediately.
        reset_transient_r0_ring();
        let after_reset = reserve_view_slots(cap, 8);
        assert_eq!(after_reset, ring_base);
    }

    #[test]
    fn coalesce_src_handle_runs_merges_contiguous_and_preserves_gaps() {
        let inc = 32usize;
        let inputs: [usize; 7] = [
            0x1000, 0x1020, 0x1040, // run 0: len 3
            0x2000,                 // run 1: len 1
            0x1000, 0x1020,         // run 2: len 2
            0x1020,                 // run 3: duplicate ptr != prev+inc -> len 1
        ];
        let mut starts = [std::mem::MaybeUninit::<D3D12_CPU_DESCRIPTOR_HANDLE>::uninit(); 16];
        let mut sizes = [std::mem::MaybeUninit::<u32>::uninit(); 16];
        let mut n_runs = 0usize;
        let mut next_ptr = 0usize;
        let mut run_len = 0u32;
        for &p in &inputs {
            push_coalesced_src_handle(
                p,
                inc,
                &mut starts,
                &mut sizes,
                &mut n_runs,
                &mut next_ptr,
                &mut run_len,
            );
        }
        sizes[n_runs - 1].write(run_len);
        assert_eq!(n_runs, 4);
        unsafe {
            assert_eq!(starts[0].assume_init().ptr, 0x1000);
            assert_eq!(sizes[0].assume_init(), 3);
            assert_eq!(starts[1].assume_init().ptr, 0x2000);
            assert_eq!(sizes[1].assume_init(), 1);
            assert_eq!(starts[2].assume_init().ptr, 0x1000);
            assert_eq!(sizes[2].assume_init(), 2);
            assert_eq!(starts[3].assume_init().ptr, 0x1020);
            assert_eq!(sizes[3].assume_init(), 1);
        }
        let total: u32 = (0..n_runs).map(|i| unsafe { sizes[i].assume_init() }).sum();
        assert_eq!(total, inputs.len() as u32);
    }
}
