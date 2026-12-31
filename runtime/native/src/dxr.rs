//! Native Windows D3D12 DXR 1.1 Acceleration Structure Backend & GI Gate (`docs/native/RT_NATIVE.md`).
//!
//! Pure PC DXR 1.1 implementation:
//! - Static & dynamic BLAS/TLAS built directly via `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure`
//!   and compacted via `ID3D12GraphicsCommandList4::CopyRaytracingAccelerationStructure`.
//! - Static drawables load offline-cooked PC geometry sidecars (`assets/pc_rt_geom/*.g6rg`:
//!   `DXGI_FORMAT_R32G32B32_FLOAT` positions + `DXGI_FORMAT_R16_UINT` normal/winding-swapped indices),
//!   bypassing Xbox prebaked BVH4 blobs (`0x00291a97: je -> jmp`).
//! - Dynamic skinning/deformation BLASes use offline-cooked `R16_UINT` sidecar indices + RAGE's
//!   own `R32G32B32_FLOAT` dynamic output buffers (`[sga::Buffer + 0x38]` real PC GPU VAs).
//! - TLAS 64-byte `D3D12_RAYTRACING_INSTANCE_DESC` flags are masked to PC DXR `0x0..0xF` directly
//!   at the engine write site (`0x055aceff`).
//! - Zero runtime Xbox format decoding (`IndexFormat = 53`, `VertexFormat = 16/24`, or Xbox BVH4 nodes),
//!   zero runtime VA translation tables, zero runtime hooks, zero fake indoor brightening.

#![allow(non_snake_case)]

use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_ACCESS_COPY_DEST,
    D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
    D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
    D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0,
    D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_ALL_SHADING,
    D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_TYPE_BUFFER,
    D3D12_BARRIER_TYPE_GLOBAL, D3D12_BUFFER_BARRIER,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0, D3D12_COMMAND_LIST_TYPE_COMPUTE,
    D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_ELEMENTS_LAYOUT_ARRAY, D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS, D3D12_FENCE_FLAG_NONE,
    D3D12_GLOBAL_BARRIER, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
    D3D12_RAYTRACING_GEOMETRY_DESC,
    D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_BARRIER_TYPE_UAV, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_RESOURCE_UAV_BARRIER, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandAllocator,
    ID3D12CommandList, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12GraphicsCommandList4,
    ID3D12GraphicsCommandList7, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_core::Interface;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::{buffer, cmdlist, descriptors, device, present, retire, safety};

static RTAS_BUILD_CALLS: AtomicU64 = AtomicU64::new(0);
static RTAS_COPY_CALLS: AtomicU64 = AtomicU64::new(0);
static RTAS_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static RTAS_SLAB_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static DXGI_OVER_BUDGET: AtomicBool = AtomicBool::new(false);
static DXGI_HIGH_VRAM_PRESSURE: AtomicBool = AtomicBool::new(false);
static RTAS_XFORM_WRITES: AtomicU64 = AtomicU64::new(0);
static RTAS_EMPTY_INST_WRITES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct DynBlasProfStats {
    upd_calls: u64,
    upd_geoms: u64,
    upd_tris: u64,
    upd_postbuild: u64,
    upd_src_eq_dst: u64,
    upd_scratch_wraps: u64,
    upd_same_cl_pairs: u64,
    upd_last_cl: usize,
    upd_last_scratch: u64,
    upd_scratch_min: u64,
    upd_scratch_max: u64,
    upd_flags_hist: FxHashMap<u32, u64>,
    upd_geom_hist: FxHashMap<u32, u64>,
    upd_unique_dests: rustc_hash::FxHashSet<u64>,
    prebuild_dyn_calls: u64,
    prebuild_res_sum: u64,
    prebuild_res_max: u64,
    prebuild_build_scr_sum: u64,
    prebuild_build_scr_max: u64,
    prebuild_upd_scr_sum: u64,
    prebuild_upd_scr_max: u64,
    dyn_full_calls: u64,
    dyn_full_postbuild: u64,
    dyn_full_flags_hist: FxHashMap<u32, u64>,
}

static DYN_BLAS_PROF: OnceLock<Mutex<DynBlasProfStats>> = OnceLock::new();

pub(crate) fn append_prof_dyn_blas_report(out: &mut String, nf: f64) {
    use std::fmt::Write as _;
    let Some(mtx) = DYN_BLAS_PROF.get() else {
        return;
    };
    let st = mtx.lock();
    if st.upd_calls == 0 && st.prebuild_dyn_calls == 0 {
        return;
    }
    let nf = nf.max(1.0);
    let _ = writeln!(
        out,
        "\n  [3F] Dynamic BLAS Update & Scratch-Wrap Diagnostics (window):"
    );
    let span_kib = if st.upd_scratch_max > st.upd_scratch_min {
        (st.upd_scratch_max - st.upd_scratch_min) as f64 / 1024.0
    } else {
        0.0
    };
    let _ = writeln!(
        out,
        "    DynBLAS PERFORM_UPDATE: {:.2}/f (tot={}) | unique_dests={} | geoms={:.1}/f | tris={:.1}/f | postbuild={} | src==dst={}/{} | scratch_wraps={:.2}/f (tot={}, same_cl_pairs={}) | scratch_span={:.1} KiB ({:#x}..{:#x})",
        st.upd_calls as f64 / nf,
        st.upd_calls,
        st.upd_unique_dests.len(),
        st.upd_geoms as f64 / nf,
        st.upd_tris as f64 / nf,
        st.upd_postbuild,
        st.upd_src_eq_dst,
        st.upd_calls,
        st.upd_scratch_wraps as f64 / nf,
        st.upd_scratch_wraps,
        st.upd_same_cl_pairs,
        span_kib,
        st.upd_scratch_min,
        st.upd_scratch_max,
    );
    let mut fvec: Vec<_> = st.upd_flags_hist.iter().collect();
    fvec.sort_by(|a, b| b.1.cmp(a.1));
    let fstr: Vec<String> = fvec.iter().map(|(fl, c)| format!("{fl:#x}:{c}")).collect();
    let _ = writeln!(out, "    DynBLAS Update Flags  : {}", fstr.join(" | "));
    if st.dyn_full_calls > 0 {
        let mut ff: Vec<_> = st.dyn_full_flags_hist.iter().collect();
        ff.sort_by(|a, b| b.1.cmp(a.1));
        let ffstr: Vec<String> = ff.iter().map(|(fl, c)| format!("{fl:#x}:{c}")).collect();
        let _ = writeln!(
            out,
            "    DynBLAS Full Build    : {:.2}/f (tot={}) | postbuild={} | flags={}",
            st.dyn_full_calls as f64 / nf,
            st.dyn_full_calls,
            st.dyn_full_postbuild,
            ffstr.join(" | "),
        );
    }
    if st.prebuild_dyn_calls > 0 {
        let c = st.prebuild_dyn_calls as f64;
        let _ = writeln!(
            out,
            "    DynBLAS PrebuildInfo  : {:.2}/f (tot={}) | avg_res={:.1}KiB(max={:.1}KiB) | avg_build_scr={:.1}KiB(max={:.1}KiB) | avg_upd_scr={:.1}KiB(max={:.1}KiB)",
            c / nf,
            st.prebuild_dyn_calls,
            st.prebuild_res_sum as f64 / (1024.0 * c),
            st.prebuild_res_max as f64 / 1024.0,
            st.prebuild_build_scr_sum as f64 / (1024.0 * c),
            st.prebuild_build_scr_max as f64 / 1024.0,
            st.prebuild_upd_scr_sum as f64 / (1024.0 * c),
            st.prebuild_upd_scr_max as f64 / 1024.0,
        );
    }
}

// Native PC RTAS working-set caps (RT_BUDGET_GATE_PLAN.md §2.3 & §3.2):
// floor of 768 MiB under DXGI over-budget pressure so global VRAM pressure never starves RT.
const RTAS_SOFT_CAP_NORMAL: u64 = 1024 * 1024 * 1024; // 1024 MiB
const RTAS_SOFT_CAP_PRESSURE: u64 = 768 * 1024 * 1024; //  768 MiB
const RTAS_EVICT_CAP_NORMAL: u64 = 1024 * 1024 * 1024; // 1024 MiB
const RTAS_EVICT_CAP_PRESSURE: u64 = 896 * 1024 * 1024; //  896 MiB
const RTAS_COMPACT_HEADROOM: u64 = 256 * 1024 * 1024; // +256 MiB

#[inline]
pub fn rtas_slab_live_bytes() -> u64 {
    RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn dxgi_over_budget() -> bool {
    DXGI_OVER_BUDGET.load(Ordering::Relaxed)
}

#[inline]
pub fn static_blas_standby_bytes() -> u64 {
    RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed)
}

/// Synchronizes live DXGI/memory pressure state from `mem_pressure::poll_and_trim` (zero extra
/// DXGI queries) and verifies `RTAS_SLAB_LIVE_BYTES == pool.live` on WARP/debug builds.
pub fn sync_pressure_state(level: crate::mem_pressure::PressureLevel, real_dxgi_over: bool) {
    DXGI_OVER_BUDGET.store(real_dxgi_over, Ordering::Relaxed);
    DXGI_HIGH_VRAM_PRESSURE.store(
        level >= crate::mem_pressure::PressureLevel::High,
        Ordering::Relaxed,
    );
    if let Some(g) = device::try_gpu()
        && (g.debug_enabled || safety::adapter_is_warp())
    {
        let (_, _, _, used, _) = rtas_pool_stats();
        let atomic_used = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
        if used != atomic_used {
            safety::log_line(&format!(
                "ERROR: RTAS_SLAB_LIVE_BYTES mismatch: atomic={atomic_used} pool_live={used}"
            ));
        }
    }
}

/// Non-blocking pressure-driven trim of standby `StaticBlasLru` entries + completely empty RTAS
/// slabs (and unreferenced static sidecar VRAM). Never evicts active BLASes or lowers RT quality.
/// `StaticBlasLru` standby eviction is gated by `sys_ram_tight` so VRAM-only pressure keeps
/// warm standby BLASes (already residing inside live RTAS slabs, with on-demand
/// `evict_standby_for_headroom` reclaiming space whenever an active build needs it) instead of
/// thrashing 60k+ static sidecar evictions & rebuilds.
pub fn trim_for_pressure(level: crate::mem_pressure::PressureLevel, sys_ram_tight: bool) {
    trim_static_blas_lru_under_pressure(level, sys_ram_tight);
    trim_idle_rtas_slabs_for_pressure(level);
    trim_idle_bvh_wb_slabs_for_pressure(level);
}

#[allow(dead_code)]
pub fn refresh_dxgi_pressure() {
    crate::mem_pressure::poll_and_trim(present::current_frame());
}

#[inline]
pub fn rtas_build_calls() -> u64 {
    RTAS_BUILD_CALLS.load(Ordering::Relaxed)
}

#[inline]
#[allow(dead_code)]
pub fn rtas_copy_calls() -> u64 {
    RTAS_COPY_CALLS.load(Ordering::Relaxed)
}

#[inline]
#[allow(dead_code)]
pub fn rtas_live_bytes() -> u64 {
    RTAS_LIVE_BYTES.load(Ordering::Relaxed)
}

#[inline]
fn exe_base() -> usize {
    static CACHE: AtomicUsize = AtomicUsize::new(0);
    let b = CACHE.load(Ordering::Relaxed);
    if b != 0 {
        return b;
    }
    let v = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    if v != 0 {
        CACHE.store(v, Ordering::Relaxed);
    }
    v
}

#[inline]
const fn align_up_256(x: u64) -> u64 {
    (x + 255) & !255
}

// =============================================================================
// Permanent 0-Instance Native PC Empty TLAS (`LARP_126_NOTES R-03`)
// =============================================================================

struct EmptyRtasHolder {
    _res: ID3D12Resource,
    gpu_va: u64,
}

static EMPTY_TLAS: OnceLock<Option<EmptyRtasHolder>> = OnceLock::new();
static EMPTY_BLAS: OnceLock<Option<EmptyRtasHolder>> = OnceLock::new();

fn create_rtas_default_buffer(
    g: &device::NativeGpu,
    width: u64,
    is_rtas_state: bool,
) -> Option<(ID3D12Resource, u64)> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: align_up_256(width.max(256)),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let init_state = if is_rtas_state {
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE
    } else {
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        g.device
            .CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, init_state, None, &mut out)
            .ok()?;
    }
    let res = out?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(&g.device, &res, &hp, rd.Flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::DxrRtas);
    }
    let va = unsafe { res.GetGPUVirtualAddress() };
    if g.debug_enabled && va != 0 {
        let tag = if is_rtas_state { "RtasSlab" } else { "RtasScratch" };
        let name = format!("{tag}_{}B_va{va:#x}", rd.Width);
        let mut w: Vec<u16> = name.encode_utf16().collect();
        w.push(0);
        unsafe {
            let _ = res.SetName(windows_core::PCWSTR(w.as_ptr()));
        }
    }
    (va != 0).then_some((res, va))
}

fn build_permanent_empty_rtas(is_top: bool) -> Option<EmptyRtasHolder> {
    let g = device::gpu()?;
    if g.caps.raytracing_tier < 10 {
        return None;
    }
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: if is_top {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
        },
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 0,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: 0 },
    };
    let mut pre = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    unsafe {
        g.device5
            .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut pre);
    }
    let dest_sz = align_up_256(pre.ResultDataMaxSizeInBytes.max(256));
    let scratch_sz = align_up_256(pre.ScratchDataSizeInBytes.max(256));
    let (dest_res, dest_va) = create_rtas_default_buffer(g, dest_sz, true)?;
    let (scratch_res, scratch_va) = create_rtas_default_buffer(g, scratch_sz, false)?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::rtas_note_alloc(dest_va, dest_sz, true);
        crate::vram_ledger::rtas_note_alloc(scratch_va, scratch_sz, true);
    }

    unsafe {
        let alloc: ID3D12CommandAllocator = g
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_cmd_alloc(&alloc);
        }
        let cl: ID3D12GraphicsCommandList = g
            .device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
            .ok()?;
        let cl4: ID3D12GraphicsCommandList4 = cl.cast().ok()?;
        let build_desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: dest_va,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_va,
        };
        cl4.BuildRaytracingAccelerationStructure(&build_desc, None);
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::rtas_note_build(dest_va, scratch_va, is_top, false, false);
        }
        if let Ok(cl7) = cl.cast::<ID3D12GraphicsCommandList7>() {
            let gb = D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE
                    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                AccessAfter: D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ
                    | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            };
            let grp = D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: &gb,
                },
            };
            cl7.Barrier(std::slice::from_ref(&grp));
        } else {
            let b = [D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(None),
                    }),
                },
            }];
            cl.ResourceBarrier(&b);
        }
        cl.Close().ok()?;
        let base_cl: ID3D12CommandList = cl.cast().ok()?;
        let fence: ID3D12Fence = g.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        {
            let _ql = g.lock_queue(&g.direct_queue);
            g.direct_queue.ExecuteCommandLists(&[Some(base_cl)]);
            let _ = g.direct_queue.Signal(&fence, 1);
        }
        if !device::wait_fence_until_complete(&fence, 1, std::ptr::null_mut(), "dxr_empty_rtas_init")
        {
            return None;
        }
        drop(scratch_res);
    }

    let kind_label = if is_top { "R-03 0-instance PC TLAS" } else { "0-geometry PC BLAS" };
    safety::log_line(&format!(
        "NativeDXR: built permanent {kind_label} at gpu_va={dest_va:#x} ({dest_sz}B)"
    ));
    Some(EmptyRtasHolder {
        _res: dest_res,
        gpu_va: dest_va,
    })
}

/// Returns the real PC GPU VA of a permanent built 0-instance TLAS (`LARP_126_NOTES R-03`).
#[inline]
pub fn empty_tlas_va() -> u64 {
    EMPTY_TLAS
        .get_or_init(|| build_permanent_empty_rtas(true))
        .as_ref()
        .map_or(0, |h| h.gpu_va)
}

/// Returns the real PC GPU VA of a permanent built 0-geometry BLAS for inactive TLAS instance slots
/// (avoiding `AccelerationStructure == 0` NULL dereferences in WARP / GPU TLAS builders while
/// preserving every subsequent instance's `SV_InstanceIndex`).
#[inline]
pub fn empty_blas_va() -> u64 {
    EMPTY_BLAS
        .get_or_init(|| build_permanent_empty_rtas(false))
        .as_ref()
        .map_or(0, |h| h.gpu_va)
}

// =============================================================================
// Native PC RTAS VRAM Slab Pool (`0x00075440` alloc / `0x00bfafa0` fence-retired free)
// =============================================================================

const RTAS_SLAB_BYTES: u64 = 16 * 1024 * 1024;
const RTAS_MAX_SUBALLOC_BYTES: u64 = 4 * 1024 * 1024;
const RTAS_SLAB_SLOTS: usize = (RTAS_SLAB_BYTES / 256) as usize;
const MAX_FAST_RTAS_SLABS: usize = 256;

struct FastRtasSlabEntry {
    base_va: AtomicU64,
    meta_ptr: AtomicPtr<AtomicU32>,
}

impl FastRtasSlabEntry {
    const fn empty() -> Self {
        Self {
            base_va: AtomicU64::new(0),
            meta_ptr: AtomicPtr::new(std::ptr::null_mut()),
        }
    }
}

static FAST_RTAS_SLABS: [FastRtasSlabEntry; MAX_FAST_RTAS_SLABS] =
    [const { FastRtasSlabEntry::empty() }; MAX_FAST_RTAS_SLABS];
static FAST_RTAS_SLAB_COUNT: AtomicUsize = AtomicUsize::new(0);

#[inline]
pub fn is_known_rtas_va(va: u64) -> bool {
    if va < 0x10000 {
        return false;
    }
    let n = FAST_RTAS_SLAB_COUNT.load(Ordering::Acquire);
    for s in &FAST_RTAS_SLABS[..n] {
        let base = s.base_va.load(Ordering::Acquire);
        if base != 0 && va >= base && va < base + RTAS_SLAB_BYTES {
            return true;
        }
    }
    if EMPTY_TLAS.get().and_then(|o| o.as_ref()).is_some_and(|h| h.gpu_va == va)
        || EMPTY_BLAS.get().and_then(|o| o.as_ref()).is_some_and(|h| h.gpu_va == va)
    {
        return true;
    }
    // Check lock-free NativeDXR BVH upload arenas (Pool A ring / Pool B fast / Pool C WB slabs)
    // that store `Transform3x4` & `InstanceDescs` GPU VAs directly.
    if let Some(ring) = POOL_A_RING.get() {
        for a in ring {
            if va >= a.gpu_base && va < a.gpu_base.saturating_add(a.cap) {
                return true;
            }
        }
    }
    for s in &POOL_B_FAST {
        let gb = s.gpu.load(Ordering::Acquire);
        let cap = s.cap.load(Ordering::Relaxed);
        if gb != 0 && cap != 0 && va >= gb && va < gb.saturating_add(cap) {
            return true;
        }
    }
    let wb_n = FAST_BVH_WB_SLAB_COUNT
        .load(Ordering::Acquire)
        .min(MAX_FAST_BVH_WB_SLABS);
    for base_atom in &FAST_BVH_WB_SLABS[..wb_n] {
        let base = base_atom.load(Ordering::Acquire);
        if base != 0 && va >= base && va < base.saturating_add(BVH_WB_SLAB_SIZE) {
            return true;
        }
    }
    if FAST_BVH_WB_SLAB_COUNT.load(Ordering::Acquire) > MAX_FAST_BVH_WB_SLABS {
        if let Some(mtx) = BVH_WB_SLABS.get()
            && let Some(slabs) = mtx.try_lock()
        {
            for s in slabs.iter().skip(MAX_FAST_BVH_WB_SLABS) {
                if s.res.is_some()
                    && s.gpu_base != 0
                    && va >= s.gpu_base
                    && va < s.gpu_base.saturating_add(BVH_WB_SLAB_SIZE)
                {
                    return true;
                }
            }
        }
    }
    if let Some(mtx) = DYN_RTAS_UPLOAD_ARENA.get() {
        let arena = mtx.lock();
        for slot in &arena.slots {
            if let Some(ref p) = slot.primary
                && va >= p.gpu_va
                && va < p.gpu_va.saturating_add(p.cap as u64)
            {
                return true;
            }
            for s in &slot.overflow {
                if va >= s.gpu_va && va < s.gpu_va.saturating_add(s.cap as u64) {
                    return true;
                }
            }
        }
    }
    rtas_pool().lock().live.contains_key(&va)
}

#[inline]
fn fast_set_blas_meta_off(blas_va: u64, meta_off: u32) -> bool {
    let n = FAST_RTAS_SLAB_COUNT.load(Ordering::Acquire);
    for s in &FAST_RTAS_SLABS[..n] {
        let base = s.base_va.load(Ordering::Acquire);
        if base != 0 && blas_va >= base && blas_va < base + RTAS_SLAB_BYTES {
            let p = s.meta_ptr.load(Ordering::Acquire);
            if !p.is_null() {
                let slot = ((blas_va - base) >> 8) as usize;
                unsafe { (*p.add(slot)).store(meta_off, Ordering::Relaxed) };
                return true;
            }
        }
    }
    false
}

struct RtasSlab {
    res: Option<ID3D12Resource>,
    base_va: u64,
    free_ranges: Vec<(u64, u64)>, // sorted by `offset`: `(offset, len)`
}

enum RtasLiveAlloc {
    Slab {
        slab_idx: usize,
        offset: u64,
        size: u64,
    },
    Dedicated {
        res: ID3D12Resource,
        size: u64,
    },
}

#[derive(Default)]
struct RtasPool {
    slabs: Vec<RtasSlab>,
    live: FxHashMap<u64, RtasLiveAlloc>,
}

// =============================================================================
// Native `R-04` Hit-Triangle Vertex Lookup Metadata (`t243` `BlasGeomMeta` + `t244..t247` `InstMeta`)
// =============================================================================

const BLAS_GEOM_META_POOL_BYTES: u64 = 16 * 1024 * 1024;
const INST_META_RING_SLOTS: usize = 64;
const INST_META_MAX_INSTANCES: usize = 65_536;
const INST_META_SLOT_BYTES: u64 = (INST_META_MAX_INSTANCES as u64) * 4;

struct BlasGeomMetaArena {
    cpu_base: *mut u8,
    gpu_va: u64,
    sys_raw_srv_rel: u16,
    free_ranges: Vec<(u64, u64)>,
    pending_frees: Vec<(u64 /*frame_id*/, u64 /*off*/, u64 /*bytes*/)>,
}
unsafe impl Send for BlasGeomMetaArena {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InstMetaStagingEntry {
    slot_idx: usize,
    count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InstMetaCopyPlan {
    primary_src_off: u64,
    primary_bytes: u64,
    tail_dst_off: u64,
    tail_src_off: u64,
    tail_bytes: u64,
}

struct TlasDefaultMeta {
    res: ID3D12Resource,
    gpu_va: u64,
}
unsafe impl Send for TlasDefaultMeta {}

struct InstMetaRing {
    /// Single persistent-mapped `UPLOAD` staging buffer:
    /// slices `0..INST_META_RING_SLOTS` are sequential per-write staging slots (`256 KiB` each),
    /// slice `INST_META_RING_SLOTS` is an immutable all-`0xFF` (`u32::MAX`) fallback slice.
    upload_res: ID3D12Resource,
    upload_cpu_u32: *mut u32,
    empty_slice_off: u64,
    empty_fallback_gpu_va: u64,
    cursor: usize,
    /// Maps RAGE's TLAS instance-desc buffer GPU VA -> latest sequential staging slice written
    /// by `gta6_native_tlas_write_all_instances`.
    inst_va_to_staging: FxHashMap<u64, InstMetaStagingEntry>,
    /// 1:1 permanent local-VRAM `DEFAULT` `InstMeta` buffer per live TLAS `dest_va`.
    /// Because its GPU VA is immutable for the TLAS's lifetime and updated on the GPU timeline
    /// inside `gta6_native_cl_build_rtas` (`CopyBufferRegion`), parallel CL recording on `q=0`
    /// (`CS_RaytraceVBuffer` etc.) and `q=2` (`BuildRTAS`) can never race or bind stale metadata.
    tlas_default_meta: FxHashMap<u64, TlasDefaultMeta>,
}
unsafe impl Send for InstMetaRing {}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BlasMetaEntry {
    off: u32,
    bytes: u32,
    hash_lo: u64,
    hash_hi: u64,
}

static BLAS_GEOM_META_ARENA: OnceLock<Mutex<Option<BlasGeomMetaArena>>> = OnceLock::new();
static BLAS_META_OFF_MAP: OnceLock<RwLock<FxHashMap<u64, BlasMetaEntry>>> = OnceLock::new();
static INST_META_RING: OnceLock<Mutex<Option<InstMetaRing>>> = OnceLock::new();
static TLAS_META_VA_CACHE: OnceLock<RwLock<FxHashMap<u64, u64>>> = OnceLock::new();
static EMPTY_INST_META_VA: AtomicU64 = AtomicU64::new(0);

#[inline]
fn tlas_meta_va_cache() -> &'static RwLock<FxHashMap<u64, u64>> {
    TLAS_META_VA_CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
}

#[inline]
fn alloc_staging_slot_index(cursor: &mut usize, cap: usize) -> usize {
    let idx = *cursor % cap;
    *cursor = cursor.wrapping_add(1);
    idx
}

#[inline]
fn inst_meta_copy_plan(
    num_descs: u32,
    staging: Option<InstMetaStagingEntry>,
    empty_slice_off: u64,
) -> InstMetaCopyPlan {
    let total_elems = (num_descs as usize).min(INST_META_MAX_INSTANCES);
    if total_elems == 0 {
        return InstMetaCopyPlan {
            primary_src_off: 0,
            primary_bytes: 0,
            tail_dst_off: 0,
            tail_src_off: empty_slice_off,
            tail_bytes: 0,
        };
    }
    if let Some(st) = staging {
        let valid_elems = (st.count as usize).min(total_elems);
        let primary_src_off = (st.slot_idx as u64) * INST_META_SLOT_BYTES;
        let primary_bytes = (valid_elems as u64) * 4;
        let tail_elems = total_elems.saturating_sub(valid_elems);
        InstMetaCopyPlan {
            primary_src_off,
            primary_bytes,
            tail_dst_off: primary_bytes,
            tail_src_off: empty_slice_off,
            tail_bytes: (tail_elems as u64) * 4,
        }
    } else {
        InstMetaCopyPlan {
            primary_src_off: empty_slice_off,
            primary_bytes: (total_elems as u64) * 4,
            tail_dst_off: 0,
            tail_src_off: empty_slice_off,
            tail_bytes: 0,
        }
    }
}

#[inline]
fn blas_meta_off_map() -> &'static RwLock<FxHashMap<u64, BlasMetaEntry>> {
    BLAS_META_OFF_MAP.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn ensure_blas_geom_meta_arena() -> &'static Mutex<Option<BlasGeomMetaArena>> {
    BLAS_GEOM_META_ARENA.get_or_init(|| {
        let init = buffer::alloc_upload_slab_raw(BLAS_GEOM_META_POOL_BYTES, 256).map(
            |(_sidx, _soff, _asz, cpu_ptr, gpu_va, srel)| {
                unsafe {
                    std::ptr::write_bytes(cpu_ptr as *mut u8, 0, BLAS_GEOM_META_POOL_BYTES as usize);
                }
                safety::log_line(&format!(
                    "NativeDXR R-04 BlasGeomMeta pool allocated: 16.0 MiB gpu_va={gpu_va:#x} srel={srel}"
                ));
                BlasGeomMetaArena {
                    cpu_base: cpu_ptr as *mut u8,
                    gpu_va,
                    sys_raw_srv_rel: srel,
                    free_ranges: vec![(0, BLAS_GEOM_META_POOL_BYTES)],
                    pending_frees: Vec::with_capacity(256),
                }
            },
        );
        Mutex::new(init)
    })
}

fn create_tlas_inst_meta_default_buf(
    g: &device::NativeGpu,
    tlas_va: u64,
) -> Option<TlasDefaultMeta> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: INST_META_SLOT_BYTES,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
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
            .ok()?;
    }
    let res = out?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(&g.device, &res, &hp, rd.Flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::DxrRtas);
    }
    let gpu_va = unsafe { res.GetGPUVirtualAddress() };
    if gpu_va == 0 {
        return None;
    }
    if g.debug_enabled {
        let name = format!("NativeDxr_TlasInstMeta_tlas{tlas_va:#x}_va{gpu_va:#x}");
        let mut w: Vec<u16> = name.encode_utf16().collect();
        w.push(0);
        unsafe {
            let _ = res.SetName(windows_core::PCWSTR(w.as_ptr()));
        }
    }
    Some(TlasDefaultMeta { res, gpu_va })
}

fn ensure_inst_meta_ring() -> &'static Mutex<Option<InstMetaRing>> {
    INST_META_RING.get_or_init(|| {
        let Some(g) = device::gpu() else {
            return Mutex::new(None);
        };
        let total_slices = (INST_META_RING_SLOTS + 1) as u64;
        let total_bytes = total_slices * INST_META_SLOT_BYTES;
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let rd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: total_bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut out: Option<ID3D12Resource> = None;
        let ok = unsafe {
            g.device
                .CreateCommittedResource(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut out,
                )
                .is_ok()
        };
        let Some(upload_res) = out.filter(|_| ok) else {
            return Mutex::new(None);
        };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(
                &g.device,
                &upload_res,
                crate::vram_ledger::Cat::DxrRtas,
            );
        }
        let mut mapped: *mut c_void = std::ptr::null_mut();
        if unsafe { upload_res.Map(0, None, Some(&mut mapped)) }.is_err() || mapped.is_null() {
            return Mutex::new(None);
        }
        let base_va = unsafe { upload_res.GetGPUVirtualAddress() };
        if base_va == 0 {
            return Mutex::new(None);
        }
        if g.debug_enabled {
            let name = format!("NativeDxr_InstMetaStagingRing_va{base_va:#x}");
            let mut w: Vec<u16> = name.encode_utf16().collect();
            w.push(0);
            unsafe {
                let _ = upload_res.SetName(windows_core::PCWSTR(w.as_ptr()));
            }
        }
        unsafe {
            std::ptr::write_bytes(mapped as *mut u8, 0xFF, total_bytes as usize);
        }
        let empty_slice_off = (INST_META_RING_SLOTS as u64) * INST_META_SLOT_BYTES;
        let empty_fallback_gpu_va = base_va + empty_slice_off;
        EMPTY_INST_META_VA.store(empty_fallback_gpu_va, Ordering::Release);
        safety::log_line(&format!(
            "NativeDXR R-04 InstMeta staging ring + per-TLAS DEFAULT backend initialized: {} slots ({:.2} MiB UPLOAD, gpu_va={base_va:#x})",
            INST_META_RING_SLOTS,
            (total_bytes as f64) / (1024.0 * 1024.0)
        ));
        Mutex::new(Some(InstMetaRing {
            upload_res,
            upload_cpu_u32: mapped as *mut u32,
            empty_slice_off,
            empty_fallback_gpu_va,
            cursor: 0,
            inst_va_to_staging: FxHashMap::default(),
            tlas_default_meta: FxHashMap::default(),
        }))
    })
}

fn ensure_tlas_default_meta(tlas_va: u64) -> Option<(ID3D12Resource, u64)> {
    if tlas_va == 0 {
        return None;
    }
    {
        let guard = ensure_inst_meta_ring().lock();
        let ring = guard.as_ref()?;
        if let Some(ent) = ring.tlas_default_meta.get(&tlas_va) {
            return Some((ent.res.clone(), ent.gpu_va));
        }
    }
    let g = device::gpu()?;
    let created = create_tlas_inst_meta_default_buf(g, tlas_va)?;
    let mut guard = ensure_inst_meta_ring().lock();
    let ring = guard.as_mut()?;
    let entry = ring.tlas_default_meta.entry(tlas_va).or_insert(created);
    let res = entry.res.clone();
    let gpu_va = entry.gpu_va;
    drop(guard);
    tlas_meta_va_cache().write().insert(tlas_va, gpu_va);
    Some((res, gpu_va))
}

#[inline]
pub fn blas_geom_meta_gpu_va() -> u64 {
    static CACHED_VA: AtomicU64 = AtomicU64::new(0);
    let cached = CACHED_VA.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    let va = ensure_blas_geom_meta_arena()
        .lock()
        .as_ref()
        .map_or(0, |a| a.gpu_va);
    if va != 0 {
        CACHED_VA.store(va, Ordering::Release);
    }
    va
}

#[inline]
pub fn tlas_inst_meta_gpu_va(tlas_va: u64) -> u64 {
    if tlas_va != 0 {
        if let Some(&va) = tlas_meta_va_cache().read().get(&tlas_va) {
            return va;
        }
        if let Some((_, va)) = ensure_tlas_default_meta(tlas_va) {
            return va;
        }
    }
    let empty = EMPTY_INST_META_VA.load(Ordering::Acquire);
    if empty != 0 {
        return empty;
    }
    ensure_inst_meta_ring()
        .lock()
        .as_ref()
        .map_or(0, |r| r.empty_fallback_gpu_va)
}

fn alloc_blas_meta_block(arena: &mut BlasGeomMetaArena, size: u32) -> Option<u32> {
    let cur_frame = present::current_frame();
    let mut i = 0;
    while i < arena.pending_frees.len() {
        let (f_id, off, sz) = arena.pending_frees[i];
        if cur_frame >= f_id.saturating_add(16) {
            arena.pending_frees.swap_remove(i);
            coalesce_insert_free_range(&mut arena.free_ranges, off, sz);
        } else {
            i += 1;
        }
    }
    let aligned = ((size as u64 + 15) & !15).max(16);
    let ridx = arena.free_ranges.iter().position(|&(_, len)| len >= aligned)?;
    let (off, len) = arena.free_ranges[ridx];
    if len == aligned {
        arena.free_ranges.remove(ridx);
    } else {
        arena.free_ranges[ridx] = (off + aligned, len - aligned);
    }
    u32::try_from(off).ok()
}

fn retire_blas_meta_block(meta_off: u32, meta_bytes: u32) {
    if meta_off == u32::MAX || meta_bytes == 0 {
        return;
    }
    let cur_frame = present::current_frame();
    let aligned = ((meta_bytes as u64 + 15) & !15).max(16);
    if let Some(arena) = ensure_blas_geom_meta_arena().lock().as_mut() {
        arena.pending_frees.push((cur_frame, meta_off as u64, aligned));
    }
}

const BVH_RECORD_META_MAGIC: u32 = 0x6B17_0000;
const RVA_CG_STATIC_A: usize = 0x0840_dcd8;
const RVA_CG_STATIC_B: usize = 0x0841_7248;
const CG_STATIC_COUNT: usize = 128;
const CG_STRIDE: usize = 0x30;

static CG_STATIC_RELS_A: [AtomicU32; CG_STATIC_COUNT] =
    [const { AtomicU32::new(0) }; CG_STATIC_COUNT];
static CG_STATIC_RELS_B: [AtomicU32; CG_STATIC_COUNT] =
    [const { AtomicU32::new(0) }; CG_STATIC_COUNT];

thread_local! {
    static TLS_CG_RELS: std::cell::RefCell<[(usize, u32); 256]> =
        const { std::cell::RefCell::new([(0, 0); 256]) };
}

#[inline]
const fn bvh_record_srv_rel(num_geoms: usize) -> usize {
    let tail_rel = (0x40 + num_geoms * 0x38 + 15) & !15;
    tail_rel + num_geoms * 0x30
}

#[inline]
fn set_compact_geom_rels(cg: *const u8, vb_rel: u16, ib_rel: u16, mask: u32) {
    if cg.is_null() {
        return;
    }
    let addr = cg as usize;
    let base = exe_base();
    if base != 0 {
        let a0 = base + RVA_CG_STATIC_A;
        if addr >= a0 && addr < a0 + CG_STATIC_COUNT * CG_STRIDE {
            let idx = (addr - a0) / CG_STRIDE;
            let prev = CG_STATIC_RELS_A[idx].load(Ordering::Relaxed);
            let v = if (mask & 1) != 0 { vb_rel as u32 } else { prev & 0x0FFF };
            let i = if (mask & 2) != 0 { ib_rel as u32 } else { (prev >> 12) & 0x0FFF };
            CG_STATIC_RELS_A[idx].store((v & 0x0FFF) | ((i & 0x0FFF) << 12), Ordering::Relaxed);
            return;
        }
        let b0 = base + RVA_CG_STATIC_B;
        if addr >= b0 && addr < b0 + CG_STATIC_COUNT * CG_STRIDE {
            let idx = (addr - b0) / CG_STRIDE;
            let prev = CG_STATIC_RELS_B[idx].load(Ordering::Relaxed);
            let v = if (mask & 1) != 0 { vb_rel as u32 } else { prev & 0x0FFF };
            let i = if (mask & 2) != 0 { ib_rel as u32 } else { (prev >> 12) & 0x0FFF };
            CG_STATIC_RELS_B[idx].store((v & 0x0FFF) | ((i & 0x0FFF) << 12), Ordering::Relaxed);
            return;
        }
    }
    TLS_CG_RELS.with(|cell| {
        let mut tbl = cell.borrow_mut();
        let slot = (addr / CG_STRIDE) & 255;
        let prev = if tbl[slot].0 == addr { tbl[slot].1 } else { 0 };
        let v = if (mask & 1) != 0 { vb_rel as u32 } else { prev & 0x0FFF };
        let i = if (mask & 2) != 0 { ib_rel as u32 } else { (prev >> 12) & 0x0FFF };
        tbl[slot] = (addr, (v & 0x0FFF) | ((i & 0x0FFF) << 12));
    });
}

#[inline]
fn get_compact_geom_rels(cg: *const u8) -> u32 {
    if cg.is_null() {
        return 0;
    }
    let addr = cg as usize;
    let base = exe_base();
    if base != 0 {
        let a0 = base + RVA_CG_STATIC_A;
        if addr >= a0 && addr < a0 + CG_STATIC_COUNT * CG_STRIDE {
            return CG_STATIC_RELS_A[(addr - a0) / CG_STRIDE].load(Ordering::Relaxed);
        }
        let b0 = base + RVA_CG_STATIC_B;
        if addr >= b0 && addr < b0 + CG_STATIC_COUNT * CG_STRIDE {
            return CG_STATIC_RELS_B[(addr - b0) / CG_STRIDE].load(Ordering::Relaxed);
        }
    }
    TLS_CG_RELS.with(|cell| {
        let tbl = cell.borrow();
        let slot = (addr / CG_STRIDE) & 255;
        if tbl[slot].0 == addr { tbl[slot].1 } else { 0 }
    })
}

#[inline]
unsafe fn compact_geom_ib_and_stride(cg: *const u8, b0: u8) -> (u64, u64) {
    let mut ib_va = unsafe { std::ptr::read_unaligned(cg.add(0x10) as *const u64) };
    if (b0 & 4) != 0 && ib_va != 0 {
        // Matches build-time `dxr_blas_winding_swap_{0xacfd7a,0x7573b}`: winding-flipped
        // geometry switches IB to `ib_va + swap_delta` (`*(cg + 0x04)`) and keeps clean stride.
        let swap_delta = unsafe { std::ptr::read_unaligned(cg.add(0x04) as *const u32) } as u64;
        ib_va = ib_va.wrapping_add(swap_delta);
    }
    let stride = (unsafe { std::ptr::read_unaligned(cg.add(0x1a) as *const u16) } & 0x7fff) as u64;
    (ib_va, stride)
}

/// Computes a 128-bit cached-RAM fingerprint of `words` (before arena transform slot
/// patching, so embedded transform slots are `(0, 0)`) and `embedded_xfs`. Stored in
/// `BLAS_META_OFF_MAP` so `PERFORM_UPDATE` can skip unchanged refreshes without reading
/// Write-Combined `GPU_UPLOAD` memory or locking `BLAS_GEOM_META_ARENA`.
#[inline]
fn blas_meta_content_hash(words: &[u32], embedded_xfs: &[(usize, [f32; 12])]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4u64;
    for &w in words {
        let v = w as u64;
        h1 ^= v;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_add(v.wrapping_mul(0x9e37_79b9_7f4a_7c15)).rotate_left(27);
    }
    h1 ^= embedded_xfs.len() as u64;
    h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
    h2 ^= (embedded_xfs.len() as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    for &(gi, ref mat12) in embedded_xfs {
        let gv = gi as u64;
        h1 ^= gv;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_add(gv ^ 0x94d0_49bb_1331_11eb).rotate_left(19);
        for &f in mat12 {
            let bits = f.to_bits() as u64;
            h1 ^= bits;
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2.wrapping_add(bits.wrapping_mul(0x9e37_79b9_7f4a_7c15)).rotate_left(23);
        }
    }
    // Finalize both lanes so (0, 0) stays reserved for unhashed static/compact entries.
    h1 ^= h1 >> 33;
    h1 = h1.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h1 ^= h1 >> 33;
    h2 ^= h2 >> 30;
    h2 = h2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h2 ^= h2 >> 27;
    if h1 == 0 && h2 == 0 {
        h1 = 1;
    }
    (h1, h2)
}

unsafe fn fill_blas_geom_meta_words(
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    words: &mut [u32],
    embedded_xfs: &mut Vec<(usize, [f32; 12])>,
) {
    let n = inputs.NumDescs as usize;
    let is_ptrs = inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS;
    let p_geoms = if is_ptrs {
        std::ptr::null()
    } else {
        unsafe { inputs.Anonymous.pGeometryDescs }
    };
    let (rec_base, srv_ptr, xf_rel, tail_base) = if !p_geoms.is_null() {
        let rec = unsafe { (p_geoms as *const u8).sub(0x40) };
        let hdr_1c = unsafe { *(rec.add(0x1c) as *const u32) };
        if (hdr_1c & 0xFFFF_0000) == BVH_RECORD_META_MAGIC {
            let sp = unsafe { rec.add(bvh_record_srv_rel(n)) as *const u32 };
            let tail_rel = (0x40 + n * 0x38 + 15) & !15;
            (rec, sp, (hdr_1c & 0xFFFF) as u16, unsafe { rec.add(tail_rel) })
        } else {
            static BAD_MAGIC_LOG: AtomicU64 = AtomicU64::new(0);
            if BAD_MAGIC_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                safety::log_line(&format!(
                    "ERROR: OI-017 bvh_record missing meta magic: rec={rec:p} hdr_1c={hdr_1c:#x} n={n}"
                ));
            }
            (std::ptr::null(), std::ptr::null(), 0u16, std::ptr::null())
        }
    } else {
        (std::ptr::null(), std::ptr::null(), 0u16, std::ptr::null())
    };

    words[0] = n as u32;
    words[1] = 0;
    words[2] = 0;
    words[3] = 0;

    let mut tail_cur = tail_base;

    for i in 0..n {
        let gd_opt = unsafe {
            if is_ptrs {
                let pp = inputs.Anonymous.ppGeometryDescs;
                if pp.is_null() {
                    None
                } else {
                    let p = *pp.add(i);
                    (!p.is_null()).then(|| *p)
                }
            } else if p_geoms.is_null() {
                None
            } else {
                Some(*p_geoms.add(i))
            }
        };
        let dst_w = &mut words[4 + i * 12..4 + (i + 1) * 12];
        let Some(gd) = gd_opt else {
            dst_w.fill(0);
            continue;
        };
        let packed = if !srv_ptr.is_null() {
            unsafe { *srv_ptr.add(i) }
        } else {
            0
        };
        let vb_rel = (packed & 0x0FFF) as u16;
        let ib_rel = ((packed >> 12) & 0x0FFF) as u16;
        let tri = unsafe { &gd.Anonymous.Triangles };
        let vfmt = tri.VertexFormat.0;
        let ifmt = tri.IndexFormat.0;
        let vcnt = tri.VertexCount;
        let icnt = tri.IndexCount;
        let stride = tri.VertexBuffer.StrideInBytes;
        let elem_bytes = dxr_vertex_format_elem_bytes(vfmt);
        let (vb_slot, vb_off) = if vcnt > 0 && tri.VertexBuffer.StartAddress != 0 {
            let vtx_span = ((vcnt as u64).saturating_sub(1))
                .saturating_mul(stride)
                .saturating_add(elem_bytes);
            let r = descriptors::resolve_sys_raw_srv_from_rel(
                vb_rel,
                tri.VertexBuffer.StartAddress,
                vtx_span,
            );
            if r.0 == 0 {
                static MISS_VB_LOG: AtomicU64 = AtomicU64::new(0);
                if MISS_VB_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                    safety::log_line(&format!(
                        "ERROR: OI-017 VB resolve miss: vb_rel={vb_rel} packed={packed:#x} geom={i}/{n} va={:#x} span={vtx_span}",
                        tri.VertexBuffer.StartAddress
                    ));
                }
            }
            r
        } else {
            (0, 0)
        };
        let (ib_slot, ib_off, tri_cnt) = if ifmt == 0 || icnt == 0 || tri.IndexBuffer == 0 {
            (0u32, 0u32, if ifmt == 0 { vcnt / 3 } else { 0 })
        } else {
            let idx_b = if ifmt == 57 { 2u64 } else { 4u64 };
            let span = (icnt as u64).saturating_mul(idx_b);
            let (s, o) = descriptors::resolve_sys_raw_srv_from_rel(ib_rel, tri.IndexBuffer, span);
            if s == 0 {
                static MISS_IB_LOG: AtomicU64 = AtomicU64::new(0);
                if MISS_IB_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                    safety::log_line(&format!(
                        "ERROR: OI-017 IB resolve miss: ib_rel={ib_rel} packed={packed:#x} geom={i}/{n} va={:#x} span={span}",
                        tri.IndexBuffer
                    ));
                }
            }
            (s, o, icnt / 3)
        };
        let (xf_slot, xf_off) = if gd.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES
            && tri.Transform3x4 != 0
        {
            let mut embedded = false;
            if !tail_cur.is_null() {
                let expected_va = bvh_upload_info_for(tail_cur as u64, rec_base as usize).0;
                if expected_va == tri.Transform3x4 {
                    let mut mat12 = [0.0f32; 12];
                    unsafe {
                        std::ptr::copy_nonoverlapping(tail_cur as *const f32, mat12.as_mut_ptr(), 12);
                    }
                    embedded_xfs.push((i, mat12));
                    embedded = true;
                }
                tail_cur = unsafe { tail_cur.add(48) };
            }
            if embedded {
                (0u32, 0u32) // patched after arena block allocation below
            } else {
                let r = descriptors::resolve_sys_raw_srv_from_rel(xf_rel, tri.Transform3x4, 48);
                if r.0 == 0 {
                    static MISS_XF_LOG: AtomicU64 = AtomicU64::new(0);
                    if MISS_XF_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                        safety::log_line(&format!(
                            "ERROR: OI-017 XF resolve miss: xf_rel={xf_rel} geom={i}/{n} va={:#x}",
                            tri.Transform3x4
                        ));
                    }
                }
                r
            }
        } else {
            (0, 0)
        };
        dst_w[0] = vb_slot;
        dst_w[1] = vb_off;
        dst_w[2] = ((stride as u32) & 0x00FF_FFFF) | ((vfmt as u32) << 24);
        dst_w[3] = vcnt;
        dst_w[4] = ib_slot;
        dst_w[5] = ib_off;
        dst_w[6] = ifmt as u32;
        dst_w[7] = tri_cnt;
        dst_w[8] = xf_slot;
        dst_w[9] = xf_off;
        dst_w[10] = 0;
        dst_w[11] = 0;
    }
}

fn commit_blas_geom_meta_words(
    arena: &mut BlasGeomMetaArena,
    words: &mut [u32],
    embedded_xfs: &[(usize, [f32; 12])],
) -> (u32, u32) {
    let header_and_geoms_bytes = (words.len() as u32) * 4;
    let total_bytes = header_and_geoms_bytes.saturating_add((embedded_xfs.len() as u32) * 48);
    let Some(off) = alloc_blas_meta_block(arena, total_bytes) else {
        return (u32::MAX, 0);
    };
    if !embedded_xfs.is_empty() {
        for (k, &(geom_idx, ref mat12)) in embedded_xfs.iter().enumerate() {
            let xf_rel_off = header_and_geoms_bytes as u64 + (k as u64) * 48;
            let xf_gpu_va = arena.gpu_va + (off as u64) + xf_rel_off;
            let (xs, xo) =
                descriptors::resolve_sys_raw_srv_from_rel(arena.sys_raw_srv_rel, xf_gpu_va, 48);
            let dst_w = &mut words[4 + geom_idx * 12..4 + (geom_idx + 1) * 12];
            dst_w[8] = xs;
            dst_w[9] = xo;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    mat12.as_ptr() as *const u8,
                    arena.cpu_base.add((off as usize) + (xf_rel_off as usize)),
                    48,
                );
            }
        }
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            words.as_ptr() as *const u8,
            arena.cpu_base.add(off as usize),
            header_and_geoms_bytes as usize,
        );
    }
    (off, total_bytes)
}

unsafe fn write_blas_geom_meta_inputs(
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
) -> BlasMetaEntry {
    let n = inputs.NumDescs as usize;
    if n == 0 {
        return BlasMetaEntry {
            off: u32::MAX,
            bytes: 0,
            hash_lo: 0,
            hash_hi: 0,
        };
    }
    let header_and_geoms_words = 4 + n * 12;
    let mut stack_buf = [0u32; 4 + 16 * 12];
    let mut heap_buf: Vec<u32>;
    let words: &mut [u32] = if n <= 16 {
        &mut stack_buf[..header_and_geoms_words]
    } else {
        heap_buf = vec![0u32; header_and_geoms_words];
        &mut heap_buf[..header_and_geoms_words]
    };
    let mut embedded_xfs: Vec<(usize, [f32; 12])> = Vec::new();
    unsafe { fill_blas_geom_meta_words(inputs, words, &mut embedded_xfs) };
    let (hash_lo, hash_hi) = blas_meta_content_hash(words, &embedded_xfs);

    let mut guard = ensure_blas_geom_meta_arena().lock();
    let Some(arena) = guard.as_mut() else {
        return BlasMetaEntry {
            off: u32::MAX,
            bytes: 0,
            hash_lo: 0,
            hash_hi: 0,
        };
    };
    let (off, bytes) = commit_blas_geom_meta_words(arena, words, &embedded_xfs);
    BlasMetaEntry {
        off,
        bytes,
        hash_lo,
        hash_hi,
    }
}

/// Refreshes `t243` `BlasGeomMeta` on dynamic BLAS `PERFORM_UPDATE` (`Flags & 0x20 != 0`).
/// Fast path: compares a 128-bit cached-RAM fingerprint against `BLAS_META_OFF_MAP` so
/// unchanged updates return in O(n) L1-cache work with zero Write-Combined PCIe reads
/// and zero `BLAS_GEOM_META_ARENA` lock acquisitions.
unsafe fn refresh_blas_geom_meta_on_update(
    dest_va: u64,
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
) {
    let n = inputs.NumDescs as usize;
    if n == 0 {
        return;
    }
    let header_and_geoms_words = 4 + n * 12;
    let mut stack_buf = [0u32; 4 + 16 * 12];
    let mut heap_buf: Vec<u32>;
    let words: &mut [u32] = if n <= 16 {
        &mut stack_buf[..header_and_geoms_words]
    } else {
        heap_buf = vec![0u32; header_and_geoms_words];
        &mut heap_buf[..header_and_geoms_words]
    };
    let mut embedded_xfs: Vec<(usize, [f32; 12])> = Vec::new();
    unsafe { fill_blas_geom_meta_words(inputs, words, &mut embedded_xfs) };
    let expected_bytes = ((words.len() * 4) + (embedded_xfs.len() * 48)) as u32;
    let (hash_lo, hash_hi) = blas_meta_content_hash(words, &embedded_xfs);

    if let Some(existing) = blas_meta_off_map().read().get(&dest_va).copied()
        && existing.off != u32::MAX
        && existing.bytes == expected_bytes
        && existing.hash_lo == hash_lo
        && existing.hash_hi == hash_hi
    {
        RTAS_DYN_UPD_META_UNCHANGED.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let (meta_off, meta_bytes) = {
        let mut guard = ensure_blas_geom_meta_arena().lock();
        let Some(arena) = guard.as_mut() else {
            return;
        };
        commit_blas_geom_meta_words(arena, words, &embedded_xfs)
    };
    if meta_off == u32::MAX {
        return;
    }
    RTAS_DYN_UPD_META_UPDATED.fetch_add(1, Ordering::Relaxed);
    let _ = fast_set_blas_meta_off(dest_va, meta_off);
    let prev = blas_meta_off_map().write().insert(
        dest_va,
        BlasMetaEntry {
            off: meta_off,
            bytes: meta_bytes,
            hash_lo,
            hash_hi,
        },
    );
    if let Some(old) = prev
        && old.off != u32::MAX
        && old.off != meta_off
    {
        retire_blas_meta_block(old.off, old.bytes);
    }
}

unsafe fn write_blas_geom_meta_from_compact(r14: *const u8, n: usize) -> (u32, u32) {
    if r14.is_null() || n == 0 {
        return (u32::MAX, 0);
    }
    let header_and_geoms_words = 4 + n * 12;
    let header_and_geoms_bytes = (header_and_geoms_words as u32) * 4;
    let mut stack_buf = [0u32; 4 + 16 * 12];
    let mut heap_buf: Vec<u32>;
    let words: &mut [u32] = if n <= 16 {
        &mut stack_buf[..header_and_geoms_words]
    } else {
        heap_buf = vec![0u32; header_and_geoms_words];
        &mut heap_buf[..header_and_geoms_words]
    };
    words[0] = n as u32;
    words[1] = 0;
    words[2] = 0;
    words[3] = 0;

    let mut embedded_xfs: Vec<(usize, [f32; 12])> = Vec::new();
    for i in 0..n {
        let cg = unsafe { r14.add(i * CG_STRIDE) };
        let dst_w = &mut words[4 + i * 12..4 + (i + 1) * 12];
        let b0 = unsafe { *cg };
        if (b0 & 1) == 0 {
            dst_w.fill(0);
            continue;
        }
        let packed = get_compact_geom_rels(cg);
        let vb_rel = (packed & 0x0FFF) as u16;
        let ib_rel = ((packed >> 12) & 0x0FFF) as u16;
        let vb_base = unsafe { std::ptr::read_unaligned(cg.add(0x08) as *const u64) };
        let vb_byte_off = unsafe { std::ptr::read_unaligned(cg.add(0x24) as *const u32) } as u64;
        let vb_va = vb_base.wrapping_add(vb_byte_off);
        let (ib_va, stride) = unsafe { compact_geom_ib_and_stride(cg, b0) };
        let vfmt = unsafe { *cg.add(0x18) } as i32;
        let raw_ifmt = unsafe { *cg.add(0x19) };
        let ifmt = if raw_ifmt == 0x35 { 57i32 } else { raw_ifmt as i32 };
        let vcnt = unsafe { std::ptr::read_unaligned(cg.add(0x1c) as *const u32) };
        let icnt = unsafe { std::ptr::read_unaligned(cg.add(0x20) as *const u32) };
        let xf_ptr = unsafe { std::ptr::read_unaligned(cg.add(0x28) as *const *const f32) };

        let elem_bytes = dxr_vertex_format_elem_bytes(vfmt);
        let (vb_slot, vb_off) = if vcnt > 0 && vb_va != 0 {
            let vtx_span = ((vcnt as u64).saturating_sub(1))
                .saturating_mul(stride)
                .saturating_add(elem_bytes);
            let r = descriptors::resolve_sys_raw_srv_from_rel(vb_rel, vb_va, vtx_span);
            if r.0 == 0 {
                static MISS_LRU_VB_LOG: AtomicU64 = AtomicU64::new(0);
                if MISS_LRU_VB_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                    safety::log_line(&format!(
                        "ERROR: OI-017 LRU-rebind VB resolve miss: vb_rel={vb_rel} packed={packed:#x} geom={i}/{n} va={vb_va:#x} span={vtx_span}"
                    ));
                }
            }
            r
        } else {
            (0, 0)
        };
        let (ib_slot, ib_off, tri_cnt) = if ifmt == 0 || icnt == 0 || ib_va == 0 {
            (0u32, 0u32, if ifmt == 0 { vcnt / 3 } else { 0 })
        } else {
            let idx_b = if ifmt == 57 { 2u64 } else { 4u64 };
            let span = (icnt as u64).saturating_mul(idx_b);
            let (s, o) = descriptors::resolve_sys_raw_srv_from_rel(ib_rel, ib_va, span);
            if s == 0 {
                static MISS_LRU_IB_LOG: AtomicU64 = AtomicU64::new(0);
                if MISS_LRU_IB_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                    safety::log_line(&format!(
                        "ERROR: OI-017 LRU-rebind IB resolve miss: ib_rel={ib_rel} packed={packed:#x} geom={i}/{n} va={ib_va:#x} span={span}"
                    ));
                }
            }
            (s, o, icnt / 3)
        };
        if !xf_ptr.is_null() {
            let mat12 = unsafe { transpose_rage_mat34(xf_ptr) };
            embedded_xfs.push((i, mat12));
        }
        dst_w[0] = vb_slot;
        dst_w[1] = vb_off;
        dst_w[2] = ((stride as u32) & 0x00FF_FFFF) | ((vfmt as u32) << 24);
        dst_w[3] = vcnt;
        dst_w[4] = ib_slot;
        dst_w[5] = ib_off;
        dst_w[6] = ifmt as u32;
        dst_w[7] = tri_cnt;
        dst_w[8] = 0;
        dst_w[9] = 0;
        dst_w[10] = 0;
        dst_w[11] = 0;
    }

    let total_bytes = header_and_geoms_bytes.saturating_add((embedded_xfs.len() as u32) * 48);
    let mut guard = ensure_blas_geom_meta_arena().lock();
    let Some(arena) = guard.as_mut() else {
        return (u32::MAX, 0);
    };
    let Some(off) = alloc_blas_meta_block(arena, total_bytes) else {
        return (u32::MAX, 0);
    };
    if !embedded_xfs.is_empty() {
        for (k, &(geom_idx, ref mat12)) in embedded_xfs.iter().enumerate() {
            let xf_rel_off = header_and_geoms_bytes as u64 + (k as u64) * 48;
            let xf_gpu_va = arena.gpu_va + (off as u64) + xf_rel_off;
            let (xs, xo) =
                descriptors::resolve_sys_raw_srv_from_rel(arena.sys_raw_srv_rel, xf_gpu_va, 48);
            let dst_w = &mut words[4 + geom_idx * 12..4 + (geom_idx + 1) * 12];
            dst_w[8] = xs;
            dst_w[9] = xo;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    mat12.as_ptr() as *const u8,
                    arena.cpu_base.add((off as usize) + (xf_rel_off as usize)),
                    48,
                );
            }
        }
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            words.as_ptr() as *const u8,
            arena.cpu_base.add(off as usize),
            header_and_geoms_bytes as usize,
        );
    }
    (off, total_bytes)
}

fn clone_blas_geom_meta(src_off: u32, src_bytes: u32) -> (u32, u32) {
    if src_off == u32::MAX || src_bytes == 0 {
        return (u32::MAX, 0);
    }
    let mut guard = ensure_blas_geom_meta_arena().lock();
    let Some(arena) = guard.as_mut() else {
        return (u32::MAX, 0);
    };
    let Some(dst_off) = alloc_blas_meta_block(arena, src_bytes) else {
        return (u32::MAX, 0);
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            arena.cpu_base.add(src_off as usize),
            arena.cpu_base.add(dst_off as usize),
            src_bytes as usize,
        );
        if arena.sys_raw_srv_rel != 0 && src_bytes >= 16 {
            let (arena_slot, _) =
                descriptors::resolve_sys_raw_srv_from_rel(arena.sys_raw_srv_rel, arena.gpu_va, 48);
            let dst_ptr = arena.cpu_base.add(dst_off as usize);
            let n = *(dst_ptr as *const u32) as usize;
            let header_and_geoms = 16usize.saturating_add(n.saturating_mul(48));
            if arena_slot != 0 && header_and_geoms <= src_bytes as usize {
                let delta = (dst_off as i64) - (src_off as i64);
                for i in 0..n {
                    let xf_slot_ptr = dst_ptr.add(16 + i * 48 + 32) as *const u32;
                    if *xf_slot_ptr == arena_slot {
                        let xf_off_ptr = dst_ptr.add(16 + i * 48 + 36) as *mut u32;
                        let new_off = (*xf_off_ptr as i64).wrapping_add(delta) as u32;
                        *xf_off_ptr = new_off;
                    }
                }
            }
        }
    }
    (dst_off, src_bytes)
}

fn alloc_inst_meta_staging_slot() -> (usize, *mut u32) {
    let mut guard = ensure_inst_meta_ring().lock();
    let Some(ring) = guard.as_mut() else {
        return (0, std::ptr::null_mut());
    };
    let idx = alloc_staging_slot_index(&mut ring.cursor, INST_META_RING_SLOTS);
    let ptr = unsafe { ring.upload_cpu_u32.add(idx * INST_META_MAX_INSTANCES) };
    (idx, ptr)
}

fn publish_inst_meta_staging_slot(inst_gpu_va: u64, slot_idx: usize, count: u32) {
    if inst_gpu_va == 0 {
        return;
    }
    let mut guard = ensure_inst_meta_ring().lock();
    if let Some(ring) = guard.as_mut() {
        ring.inst_va_to_staging
            .insert(inst_gpu_va, InstMetaStagingEntry { slot_idx, count });
    }
}

fn copy_tlas_inst_meta_on_cl(
    cl: &ID3D12GraphicsCommandList,
    tlas_va: u64,
    inst_va: u64,
    num_descs: u32,
) {
    if tlas_va == 0 || num_descs == 0 {
        return;
    }
    let Some((dst_res, _)) = ensure_tlas_default_meta(tlas_va) else {
        return;
    };
    let (upload_res, plan) = {
        let guard = ensure_inst_meta_ring().lock();
        let Some(ring) = guard.as_ref() else {
            return;
        };
        let staging = if inst_va != 0 {
            ring.inst_va_to_staging.get(&inst_va).copied()
        } else {
            None
        };
        let plan = inst_meta_copy_plan(num_descs, staging, ring.empty_slice_off);
        (ring.upload_res.clone(), plan)
    };
    if plan.primary_bytes == 0 && plan.tail_bytes == 0 {
        return;
    }
    if let Ok(cl7) = cl.cast::<ID3D12GraphicsCommandList7>() {
        // Narrow barrier scope to shader SRV reads (`COMPUTE_SHADING` on compute CLs,
        // `ALL_SHADING` on direct CLs) instead of `SYNC_ALL` + `ACCESS_COMMON`, avoiding
        // full-GPU pipeline drains across the 5 per-frame TLAS InstMeta updates.
        let shader_sync: D3D12_BARRIER_SYNC =
            if unsafe { cl.GetType() } == D3D12_COMMAND_LIST_TYPE_COMPUTE {
                D3D12_BARRIER_SYNC_COMPUTE_SHADING
            } else {
                D3D12_BARRIER_SYNC_ALL_SHADING
            };
        let pre_bb = D3D12_BUFFER_BARRIER {
            SyncBefore: shader_sync,
            SyncAfter: D3D12_BARRIER_SYNC_COPY,
            AccessBefore: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            AccessAfter: D3D12_BARRIER_ACCESS_COPY_DEST,
            pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
            Offset: 0,
            Size: u64::MAX,
        };
        let pre_grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: &pre_bb,
            },
        };
        unsafe {
            cl7.Barrier(std::slice::from_ref(&pre_grp));
        }
        drop(std::mem::ManuallyDrop::into_inner(pre_bb.pResource));

        unsafe {
            if plan.primary_bytes > 0 {
                cl.CopyBufferRegion(
                    &dst_res,
                    0,
                    &upload_res,
                    plan.primary_src_off,
                    plan.primary_bytes,
                );
            }
            if plan.tail_bytes > 0 {
                cl.CopyBufferRegion(
                    &dst_res,
                    plan.tail_dst_off,
                    &upload_res,
                    plan.tail_src_off,
                    plan.tail_bytes,
                );
            }
        }

        let post_bb = D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COPY,
            SyncAfter: shader_sync,
            AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            pResource: std::mem::ManuallyDrop::new(Some(dst_res)),
            Offset: 0,
            Size: u64::MAX,
        };
        let post_grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: &post_bb,
            },
        };
        unsafe {
            cl7.Barrier(std::slice::from_ref(&post_grp));
        }
        drop(std::mem::ManuallyDrop::into_inner(post_bb.pResource));
    } else {
        let pre_bar = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COMMON,
                    StateAfter: D3D12_RESOURCE_STATE_COPY_DEST,
                }),
            },
        };
        unsafe {
            cl.ResourceBarrier(std::slice::from_ref(&pre_bar));
            if plan.primary_bytes > 0 {
                cl.CopyBufferRegion(
                    &dst_res,
                    0,
                    &upload_res,
                    plan.primary_src_off,
                    plan.primary_bytes,
                );
            }
            if plan.tail_bytes > 0 {
                cl.CopyBufferRegion(
                    &dst_res,
                    plan.tail_dst_off,
                    &upload_res,
                    plan.tail_src_off,
                    plan.tail_bytes,
                );
            }
        }
        let pre_tr = std::mem::ManuallyDrop::into_inner(unsafe { pre_bar.Anonymous.Transition });
        drop(std::mem::ManuallyDrop::into_inner(pre_tr.pResource));

        let post_bar = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(dst_res)),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: D3D12_RESOURCE_STATE_COPY_DEST,
                    StateAfter: D3D12_RESOURCE_STATE_COMMON,
                }),
            },
        };
        unsafe {
            cl.ResourceBarrier(std::slice::from_ref(&post_bar));
        }
        let post_tr = std::mem::ManuallyDrop::into_inner(unsafe { post_bar.Anonymous.Transition });
        drop(std::mem::ManuallyDrop::into_inner(post_tr.pResource));
    }
}

static RTAS_POOL: OnceLock<Mutex<RtasPool>> = OnceLock::new();

#[inline]
fn rtas_pool() -> &'static Mutex<RtasPool> {
    RTAS_POOL.get_or_init(|| Mutex::new(RtasPool::default()))
}

/// Diagnostic snapshot of the slab pool: `(slab_count, slab_bytes, free_bytes, used_bytes,
/// pending_bytes)`. Read-only; takes only the pool lock and calls no D3D12 function.
/// `pending_bytes` = freed slices queued for retire that are not back in the free ranges yet.
pub fn rtas_pool_stats() -> (u64, u64, u64, u64, u64) {
    let pool = rtas_pool().lock();
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut free = 0u64;
    let mut used = 0u64;
    for slab in pool.slabs.iter() {
        if slab.res.is_some() {
            count += 1;
            bytes = bytes.saturating_add(RTAS_SLAB_BYTES);
            free = free.saturating_add(slab.free_ranges.iter().map(|r| r.1).sum::<u64>());
        }
    }
    for e in pool.live.values() {
        if let RtasLiveAlloc::Slab { size, .. } = e {
            used = used.saturating_add(*size);
        }
    }
    let pending = bytes.saturating_sub(free).saturating_sub(used);
    (count, bytes, free, used, pending)
}

fn coalesce_insert_free_range(ranges: &mut Vec<(u64, u64)>, offset: u64, size: u64) {
    if size == 0 {
        return;
    }
    let idx = ranges.partition_point(|&(off, _)| off < offset);
    ranges.insert(idx, (offset, size));
    let mut cur = idx;
    if cur > 0 && ranges[cur - 1].0 + ranges[cur - 1].1 == ranges[cur].0 {
        ranges[cur - 1].1 += ranges[cur].1;
        ranges.remove(cur);
        cur -= 1;
    }
    if cur + 1 < ranges.len() && ranges[cur].0 + ranges[cur].1 == ranges[cur + 1].0 {
        ranges[cur].1 += ranges[cur + 1].1;
        ranges.remove(cur + 1);
    }
}

#[inline]
fn rtas_idle_slab_floor() -> usize {
    if crate::mem_pressure::level() >= crate::mem_pressure::PressureLevel::Moderate {
        0
    } else {
        1
    }
}

/// Pure best-fit slab + free-range selector: prefers the fullest eligible slab (so overflow
/// tail slabs drain to 100% free and release VRAM), breaking ties by tightest matching gap.
fn pick_best_rtas_slab_range(slabs: &[RtasSlab], aligned: u64) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, u64, u64)> = None;
    for (sidx, slab) in slabs.iter().enumerate() {
        if slab.res.is_none() || slab.free_ranges.is_empty() {
            continue;
        }
        let mut slab_best_ridx: Option<usize> = None;
        let mut slab_best_len = u64::MAX;
        let mut slab_total_free = 0u64;
        for (ridx, &(_, len)) in slab.free_ranges.iter().enumerate() {
            slab_total_free = slab_total_free.saturating_add(len);
            if len >= aligned && len < slab_best_len {
                slab_best_len = len;
                slab_best_ridx = Some(ridx);
            }
        }
        if let Some(ridx) = slab_best_ridx {
            let better = match best {
                None => true,
                Some((_, _, b_tot, b_len)) => {
                    slab_total_free < b_tot || (slab_total_free == b_tot && slab_best_len < b_len)
                }
            };
            if better {
                best = Some((sidx, ridx, slab_total_free, slab_best_len));
            }
        }
    }
    best.map(|(sidx, ridx, _, _)| (sidx, ridx))
}

fn trim_idle_rtas_slabs_for_pressure(level: crate::mem_pressure::PressureLevel) {
    let Some(mtx) = RTAS_POOL.get() else {
        return;
    };
    let max_idle = if level >= crate::mem_pressure::PressureLevel::Moderate {
        0usize
    } else {
        1usize
    };
    let mut dropped: Vec<ID3D12Resource> = Vec::new();
    {
        let mut pool = mtx.lock();
        let mut kept = 0usize;
        for (sidx, slab) in pool.slabs.iter_mut().enumerate() {
            if slab.res.is_some()
                && slab.free_ranges.len() == 1
                && slab.free_ranges[0] == (0, RTAS_SLAB_BYTES)
            {
                if kept < max_idle {
                    kept += 1;
                } else {
                    if sidx < MAX_FAST_RTAS_SLABS {
                        FAST_RTAS_SLABS[sidx].base_va.store(0, Ordering::Release);
                    }
                    slab.base_va = 0;
                    slab.free_ranges.clear();
                    if let Some(res) = slab.res.take() {
                        dropped.push(res);
                    }
                }
            }
        }
    }
    if !dropped.is_empty() {
        retire::drop_resources_async(dropped);
    }
}

pub(crate) fn recycle_rtas_slab_block(slab_idx: usize, offset: u64, size: u64) {
    let mut drop_empty: Option<ID3D12Resource> = None;
    {
        let mut pool = rtas_pool().lock();
        let is_now_empty = if let Some(slab) = pool.slabs.get_mut(slab_idx) {
            if slab.res.is_none() {
                return;
            }
            coalesce_insert_free_range(&mut slab.free_ranges, offset, size);
            slab.free_ranges.len() == 1 && slab.free_ranges[0] == (0, RTAS_SLAB_BYTES)
        } else {
            false
        };
        if is_now_empty {
            let keep_idle = rtas_idle_slab_floor();
            let other_empty = pool
                .slabs
                .iter()
                .enumerate()
                .filter(|&(i, s)| {
                    i != slab_idx
                        && s.res.is_some()
                        && s.free_ranges.len() == 1
                        && s.free_ranges[0] == (0, RTAS_SLAB_BYTES)
                })
                .count();
            if other_empty >= keep_idle {
                if let Some(slab) = pool.slabs.get_mut(slab_idx) {
                    if slab_idx < MAX_FAST_RTAS_SLABS {
                        FAST_RTAS_SLABS[slab_idx].base_va.store(0, Ordering::Release);
                    }
                    slab.base_va = 0;
                    slab.free_ranges.clear();
                    drop_empty = slab.res.take();
                }
            }
        }
    }
    if let Some(res) = drop_empty {
        retire::drop_resources_async(vec![res]);
    }
}

fn alloc_rtas_gpu_va(size: u64) -> u64 {
    let Some(g) = device::gpu() else {
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_alloc(0, 0);
        }
        return 0;
    };
    let aligned = align_up_256(size.max(256));
    if aligned > RTAS_MAX_SUBALLOC_BYTES {
        let Some((res, va)) = create_rtas_default_buffer(g, aligned, true) else {
            safety::log_line(&format!(
                "ERROR: NativeDXR RTAS dedicated allocation failed (size={aligned})"
            ));
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_alloc(0, 0);
        }
            return 0;
        };
        rtas_pool()
            .lock()
            .live
            .insert(va, RtasLiveAlloc::Dedicated { res, size: aligned });
        RTAS_LIVE_BYTES.fetch_add(aligned, Ordering::Relaxed);
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::rtas_note_alloc(va, aligned, true);
            crate::vram_ledger::attrib_alloc(aligned, va);
        }
        return va;
    }

    let mut reuse_va: Option<u64> = None;
    {
        let mut pool = rtas_pool().lock();
        if let Some((sidx, ridx)) = pick_best_rtas_slab_range(&pool.slabs, aligned) {
            let slab = &mut pool.slabs[sidx];
            let (off, len) = slab.free_ranges[ridx];
            if len == aligned {
                slab.free_ranges.remove(ridx);
            } else {
                slab.free_ranges[ridx] = (off + aligned, len - aligned);
            }
            let va = slab.base_va + off;
            pool.live.insert(
                va,
                RtasLiveAlloc::Slab {
                    slab_idx: sidx,
                    offset: off,
                    size: aligned,
                },
            );
            RTAS_LIVE_BYTES.fetch_add(aligned, Ordering::Relaxed);
            RTAS_SLAB_LIVE_BYTES.fetch_add(aligned, Ordering::Relaxed);
            reuse_va = Some(va);
        }
    }
    if let Some(va) = reuse_va {
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::rtas_note_alloc(va, aligned, false);
            crate::vram_ledger::attrib_alloc(aligned, va);
        }
        return va;
    }

    // Allocate a new 16 MiB RTAS DEFAULT slab outside the pool lock
    let Some((slab_res, base_va)) = create_rtas_default_buffer(g, RTAS_SLAB_BYTES, true) else {
        safety::log_line("ERROR: NativeDXR 16 MiB RTAS slab allocation failed");
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_alloc(0, 0);
        }
        return 0;
    };
    let mut pool = rtas_pool().lock();
    let reuse_idx = pool.slabs.iter().position(|s| s.res.is_none());
    let sidx = reuse_idx.unwrap_or(pool.slabs.len());
    let mut free_ranges = Vec::with_capacity(64);
    if aligned < RTAS_SLAB_BYTES {
        free_ranges.push((aligned, RTAS_SLAB_BYTES - aligned));
    }
    let new_slab = RtasSlab {
        res: Some(slab_res),
        base_va,
        free_ranges,
    };
    if let Some(ri) = reuse_idx {
        pool.slabs[ri] = new_slab;
    } else {
        pool.slabs.push(new_slab);
    }
    if sidx < MAX_FAST_RTAS_SLABS {
        let entry = &FAST_RTAS_SLABS[sidx];
        let p = entry.meta_ptr.load(Ordering::Acquire);
        if p.is_null() {
            let boxed: Box<[AtomicU32]> = (0..RTAS_SLAB_SLOTS)
                .map(|_| AtomicU32::new(u32::MAX))
                .collect::<Vec<_>>()
                .into_boxed_slice();
            let raw = Box::into_raw(boxed) as *mut AtomicU32;
            entry.meta_ptr.store(raw, Ordering::Release);
        } else if reuse_idx.is_some() {
            for k in 0..RTAS_SLAB_SLOTS {
                unsafe { (*p.add(k)).store(u32::MAX, Ordering::Relaxed) };
            }
        }
        entry.base_va.store(base_va, Ordering::Release);
        let prev_cnt = FAST_RTAS_SLAB_COUNT.load(Ordering::Acquire);
        if sidx + 1 > prev_cnt {
            FAST_RTAS_SLAB_COUNT.store(sidx + 1, Ordering::Release);
        }
    }
    pool.live.insert(
        base_va,
        RtasLiveAlloc::Slab {
            slab_idx: sidx,
            offset: 0,
            size: aligned,
        },
    );
    RTAS_LIVE_BYTES.fetch_add(aligned, Ordering::Relaxed);
    RTAS_SLAB_LIVE_BYTES.fetch_add(aligned, Ordering::Relaxed);
    drop(pool);
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::rtas_note_alloc(base_va, aligned, false);
            crate::vram_ledger::attrib_alloc(aligned, base_va);
        crate::vram_ledger::rtas_note_slab_created(base_va, RTAS_SLAB_BYTES);
    }
    base_va
}

fn rtas_alloc_size(addr: u64) -> u64 {
    match rtas_pool().lock().live.get(&addr) {
        Some(RtasLiveAlloc::Slab { size, .. }) | Some(RtasLiveAlloc::Dedicated { size, .. }) => *size,
        None => 0,
    }
}

fn real_free_rtas_va(addr: u64) -> bool {
    if addr == 0 {
        return false;
    }
    let removed = rtas_pool().lock().live.remove(&addr);
    let Some(entry) = removed else {
        return false;
    };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::rtas_note_free(addr);
    }
    let _ = fast_set_blas_meta_off(addr, u32::MAX);
    if let Some(old) = blas_meta_off_map().write().remove(&addr) {
        retire_blas_meta_block(old.off, old.bytes);
    } else {
        tlas_meta_va_cache().write().remove(&addr);
        if let Some(old_meta) = ensure_inst_meta_ring()
            .lock()
            .as_mut()
            .and_then(|ring| ring.tlas_default_meta.remove(&addr))
        {
            retire::enqueue_resource(old_meta.res);
        }
    }
    match entry {
        RtasLiveAlloc::Slab {
            slab_idx,
            offset,
            size,
        } => {
            let _ = RTAS_LIVE_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(size))
            });
            let _ = RTAS_SLAB_LIVE_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(size))
            });
            retire::enqueue_rtas_slab_block(slab_idx, offset, size);
        }
        RtasLiveAlloc::Dedicated { res, size } => {
            let _ = RTAS_LIVE_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(size))
            });
            retire::enqueue_resource(res);
        }
    }
    true
}

fn try_free_rtas_va(addr: u64) -> bool {
    if addr == 0 {
        return false;
    }
    if static_blas_lru_try_release(addr) {
        return true;
    }
    real_free_rtas_va(addr)
}

// =============================================================================
// Native Static BLAS VRAM LRU Cache (`STATIC_BLAS_PREBUILD.md` P0)
// =============================================================================
//
// Keeps compacted native PC static BLASes resident in VRAM across RAGE's aggressive
// frustum eviction (`0x05493780 -> 0x00bfaea0`) and streaming unmap/reload cycles.
// Keyed by canonical 128-bit asset identity `(aid, entry_idx, geom_sys_off, ib_kind,
// geom_flags, formats, counts, stride, transform3x4)` from offline `.g6rg` sidecars.

type StaticBlasKey = (u64, u64);

struct StaticBlasEntry {
    blas_va: u64,
    compacted_bytes: u64,
    num_geoms: u32,
    any_non_opaque: bool,
    ready_frame: u64,
    active_refs: u32,
    pending_compact: bool,
    meta_valid: bool,
    meta_gen: u64,
    meta_off: u32,
    meta_bytes: u32,
    bound_va_sig: u64,
    sidecar_vas: Vec<u64>,
    last_touch_seq: u64,
}

struct StaticBlasLru {
    entries: FxHashMap<StaticBlasKey, StaticBlasEntry>,
    va_to_key: FxHashMap<u64, StaticBlasKey>,
    retiring_vas: FxHashMap<u64, u32>,
    sidecar_va_to_keys: FxHashMap<u64, Vec<StaticBlasKey>>,
    standby_lru: BTreeMap<u64, StaticBlasKey>,
    standby_bytes: u64,
    touch_seq: u64,
    free_seq: u64,
    budget_bytes: u64,
}

static STATIC_BLAS_LRU: OnceLock<Mutex<StaticBlasLru>> = OnceLock::new();
static RTAS_LRU_STANDBY_BYTES: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_HIT_SAME_VA: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_HIT_REBIND: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_MISS: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_INSERT: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_COMPACT_UPGRADE: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_EVICT: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_SKIP_NON_SIDECAR: AtomicU64 = AtomicU64::new(0);
static RTAS_LRU_REBIND_RACE_ABORT: AtomicU64 = AtomicU64::new(0);
static RTAS_CNT_STATIC_BUILD: AtomicU64 = AtomicU64::new(0);
static RTAS_CNT_DYN_FULL: AtomicU64 = AtomicU64::new(0);
static RTAS_CNT_DYN_UPDATE: AtomicU64 = AtomicU64::new(0);
static RTAS_DYN_UPD_META_UPDATED: AtomicU64 = AtomicU64::new(0);
static RTAS_DYN_UPD_META_UNCHANGED: AtomicU64 = AtomicU64::new(0);
static RTAS_CNT_TLAS: AtomicU64 = AtomicU64::new(0);

pub fn log_static_blas_lru_summary() {
    let same = RTAS_LRU_HIT_SAME_VA.load(Ordering::Relaxed);
    let reb = RTAS_LRU_HIT_REBIND.load(Ordering::Relaxed);
    let miss = RTAS_LRU_MISS.load(Ordering::Relaxed);
    let ins = RTAS_LRU_INSERT.load(Ordering::Relaxed);
    let upg = RTAS_LRU_COMPACT_UPGRADE.load(Ordering::Relaxed);
    let ev = RTAS_LRU_EVICT.load(Ordering::Relaxed);
    let skip = RTAS_LRU_SKIP_NON_SIDECAR.load(Ordering::Relaxed);
    let race_ab = RTAS_LRU_REBIND_RACE_ABORT.load(Ordering::Relaxed);
    let sb = RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let (entries, retiring_cnt) = STATIC_BLAS_LRU.get().map_or((0, 0), |m| {
        let g = m.lock();
        (g.entries.len(), g.retiring_vas.len())
    });
    safety::log_line(&format!(
        "NativeDXR StaticBlasLru SUMMARY: hits={} (same_va={} rebind={} race_abort={}) miss={} ins={} compact_upg={} evict={} skip_non_sc={} entries={} retiring={} standby={:.1}MiB | builds=(static={} dyn_full={} dyn_upd={} tlas={} copy={}) dyn_upd_meta=(upd={} same={})",
        same + reb,
        same,
        reb,
        race_ab,
        miss,
        ins,
        upg,
        ev,
        skip,
        entries,
        retiring_cnt,
        sb,
        RTAS_CNT_STATIC_BUILD.load(Ordering::Relaxed),
        RTAS_CNT_DYN_FULL.load(Ordering::Relaxed),
        RTAS_CNT_DYN_UPDATE.load(Ordering::Relaxed),
        RTAS_CNT_TLAS.load(Ordering::Relaxed),
        RTAS_COPY_CALLS.load(Ordering::Relaxed),
        RTAS_DYN_UPD_META_UPDATED.load(Ordering::Relaxed),
        RTAS_DYN_UPD_META_UNCHANGED.load(Ordering::Relaxed),
    ));
}

/// Selects a VRAM-adaptive standby cache budget for `StaticBlasLru` based on the
/// adapter's DXGI local video memory budget:
/// - `>= 13.0 GiB` (16 GB+ GPUs): `256 MiB`
/// - `10.5 .. 13.0 GiB` (12 GB GPUs, e.g. RTX 4070 ~10.98 GiB budget): `192 MiB`
/// - `9.0 .. 10.5 GiB`: `128 MiB`
/// - `< 9.0 GiB` (8 GB GPUs): `64 MiB`
pub(crate) fn adaptive_static_blas_lru_budget_bytes(dxgi_budget_bytes: u64) -> u64 {
    const MIB: u64 = 1024 * 1024;
    const GIB_HALF: u64 = 512 * MIB;
    if dxgi_budget_bytes >= 26 * GIB_HALF {
        256 * MIB
    } else if dxgi_budget_bytes >= 21 * GIB_HALF {
        192 * MIB
    } else if dxgi_budget_bytes >= 18 * GIB_HALF {
        128 * MIB
    } else {
        64 * MIB
    }
}

fn resolve_static_blas_lru_budget_bytes() -> (u64, u64) {
    let mut dxgi_budget = 0u64;
    if let Some(g) = device::try_gpu() {
        let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
        }
        .is_ok()
        {
            dxgi_budget = loc.Budget;
        }
    }
    if let Ok(v) = std::env::var("GTA6_RTAS_LRU_MB")
        && let Ok(mb) = v.trim().parse::<u64>()
    {
        return (mb.saturating_mul(1024 * 1024), dxgi_budget);
    }
    if safety::adapter_is_warp() {
        return (64 * 1024 * 1024, dxgi_budget);
    }
    let bytes = if dxgi_budget > 0 {
        adaptive_static_blas_lru_budget_bytes(dxgi_budget)
    } else {
        128 * 1024 * 1024
    };
    (bytes, dxgi_budget)
}

fn static_blas_lru() -> &'static Mutex<StaticBlasLru> {
    STATIC_BLAS_LRU.get_or_init(|| {
        let (budget_bytes, dxgi_budget) = resolve_static_blas_lru_budget_bytes();
        safety::log_line(&format!(
            "NativeDXR StaticBlasLru initialized: standby_budget={:.0} MiB (dxgi_budget={:.2} GiB)",
            budget_bytes as f64 / (1024.0 * 1024.0),
            dxgi_budget as f64 / (1024.0 * 1024.0 * 1024.0),
        ));
        Mutex::new(StaticBlasLru {
            entries: FxHashMap::default(),
            va_to_key: FxHashMap::default(),
            retiring_vas: FxHashMap::default(),
            sidecar_va_to_keys: FxHashMap::default(),
            standby_lru: BTreeMap::new(),
            standby_bytes: 0,
            touch_seq: 0,
            free_seq: 0,
            budget_bytes,
        })
    })
}

#[inline]
fn hash128_push(h1: &mut u64, h2: &mut u64, v: u64) {
    *h1 = fnv_u64(*h1, v);
    *h2 = h2
        .wrapping_add(v.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .rotate_left(27)
        .wrapping_mul(0x94d0_49bb_1331_11eb);
}

#[inline]
fn canon_f32_bits(f: f32) -> u64 {
    if f == 0.0 { 0u64 } else { f.to_bits() as u64 }
}

fn link_sidecar_vas(lru: &mut StaticBlasLru, key: StaticBlasKey, vas: &[u64]) {
    for &va in vas {
        let list = lru.sidecar_va_to_keys.entry(va).or_default();
        if !list.contains(&key) {
            list.push(key);
        }
    }
}

fn unlink_sidecar_vas(
    lru: &mut StaticBlasLru,
    key: StaticBlasKey,
    vas: &[u64],
    mut out_unreferenced: Option<&mut Vec<u64>>,
) {
    for &va in vas {
        let mut empty = false;
        if let Some(list) = lru.sidecar_va_to_keys.get_mut(&va) {
            list.retain(|k| *k != key);
            empty = list.is_empty();
        }
        if empty {
            lru.sidecar_va_to_keys.remove(&va);
            if let Some(ref mut out) = out_unreferenced {
                out.push(va);
            }
        }
    }
}

fn evict_standby_to_budget(
    lru: &mut StaticBlasLru,
    target_bytes: u64,
    out_free_vas: &mut Vec<u64>,
    out_unreferenced_sidecars: &mut Vec<u64>,
) {
    while lru.standby_bytes > target_bytes {
        let Some((&seq, &key)) = lru.standby_lru.iter().next() else {
            lru.standby_bytes = 0;
            break;
        };
        lru.standby_lru.remove(&seq);
        if let Some(ent) = lru.entries.remove(&key) {
            lru.va_to_key.remove(&ent.blas_va);
            unlink_sidecar_vas(lru, key, &ent.sidecar_vas, Some(out_unreferenced_sidecars));
            lru.standby_bytes = lru.standby_bytes.saturating_sub(ent.compacted_bytes);
            out_free_vas.push(ent.blas_va);
            RTAS_LRU_EVICT.fetch_add(1, Ordering::Relaxed);
        }
    }
    RTAS_LRU_STANDBY_BYTES.store(lru.standby_bytes, Ordering::Relaxed);
}

pub(crate) fn effective_standby_budget_for_level(
    base_budget: u64,
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> u64 {
    const MIB: u64 = 1024 * 1024;
    if !sys_ram_tight {
        return base_budget;
    }
    match level {
        crate::mem_pressure::PressureLevel::Normal => base_budget,
        crate::mem_pressure::PressureLevel::Moderate => base_budget.min(64 * MIB),
        crate::mem_pressure::PressureLevel::High => base_budget.min(32 * MIB),
        crate::mem_pressure::PressureLevel::Critical => 0,
    }
}

fn effective_standby_budget_bytes(base_budget: u64) -> u64 {
    effective_standby_budget_for_level(
        base_budget,
        crate::mem_pressure::level(),
        crate::mem_pressure::is_sys_ram_tight(),
    )
}

fn trim_static_blas_lru_under_pressure(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) {
    let Some(mtx) = STATIC_BLAS_LRU.get() else {
        return;
    };
    let mut to_free = Vec::new();
    let mut unref_sidecars = Vec::new();
    {
        let mut lru = mtx.lock();
        let target = effective_standby_budget_for_level(lru.budget_bytes, level, sys_ram_tight);
        if lru.standby_bytes > target {
            evict_standby_to_budget(&mut lru, target, &mut to_free, &mut unref_sidecars);
        }
    }
    for va in to_free {
        real_free_rtas_va(va);
    }
    if !unref_sidecars.is_empty() {
        crate::dxr_geom_sidecar::evict_uploaded_static_by_vas(&unref_sidecars);
    }
}

/// Proactively evicts oldest standby static BLASes to reclaim at least `need_free` bytes of real
/// `RTAS_SLAB_LIVE_BYTES` headroom so active RTAS builds never get rejected while standby exists.
fn evict_standby_for_headroom(need_free: u64) {
    if need_free == 0 || RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Some(mtx) = STATIC_BLAS_LRU.get() else {
        return;
    };
    let mut to_free = Vec::new();
    let mut unref_sidecars = Vec::new();
    {
        let mut lru = mtx.lock();
        let target = lru.standby_bytes.saturating_sub(need_free);
        if lru.standby_bytes > target {
            evict_standby_to_budget(&mut lru, target, &mut to_free, &mut unref_sidecars);
        }
    }
    for va in to_free {
        real_free_rtas_va(va);
    }
    if !unref_sidecars.is_empty() {
        crate::dxr_geom_sidecar::evict_uploaded_static_by_vas(&unref_sidecars);
    }
}

fn static_blas_lru_try_release(addr: u64) -> bool {
    let Some(mtx) = STATIC_BLAS_LRU.get() else {
        return false;
    };
    let mut to_free = Vec::new();
    let mut unref_sidecars = Vec::new();
    let handled = {
        let mut lru = mtx.lock();
        if let Some(rc) = lru.retiring_vas.get_mut(&addr) {
            *rc = rc.saturating_sub(1);
            if *rc == 0 {
                lru.retiring_vas.remove(&addr);
                false
            } else {
                true
            }
        } else if let Some(&key) = lru.va_to_key.get(&addr) {
            let mut moved_to_standby: Option<u64> = None;
            let next_seq = lru.touch_seq.wrapping_add(1);
            if let Some(ent) = lru.entries.get_mut(&key) {
                ent.active_refs = ent.active_refs.saturating_sub(1);
                if ent.active_refs == 0 {
                    ent.last_touch_seq = next_seq;
                    moved_to_standby = Some(ent.compacted_bytes);
                }
            }
            if let Some(bytes) = moved_to_standby {
                lru.touch_seq = next_seq;
                lru.standby_lru.insert(next_seq, key);
                lru.standby_bytes = lru.standby_bytes.saturating_add(bytes);
                let eff_budget = effective_standby_budget_bytes(lru.budget_bytes);
                if lru.standby_bytes > eff_budget {
                    evict_standby_to_budget(&mut lru, eff_budget, &mut to_free, &mut unref_sidecars);
                } else {
                    RTAS_LRU_STANDBY_BYTES.store(lru.standby_bytes, Ordering::Relaxed);
                }
            }
            true
        } else {
            false
        }
    };
    for va in to_free {
        real_free_rtas_va(va);
    }
    if !unref_sidecars.is_empty() {
        crate::dxr_geom_sidecar::evict_uploaded_static_by_vas(&unref_sidecars);
    }
    handled
}

/// Called from `dxr_geom_sidecar` (OUTSIDE `live_state()` lock) when a sidecar GPU VA is retired.
pub(crate) fn on_sidecar_va_freed(sidecar_va: u64) {
    if sidecar_va == 0 {
        return;
    }
    let Some(mtx) = STATIC_BLAS_LRU.get() else {
        return;
    };
    let mut to_retire: Vec<(u64, u32, u32)> = Vec::new();
    {
        let mut lru = mtx.lock();
        lru.free_seq = lru.free_seq.wrapping_add(1);
        if let Some(keys) = lru.sidecar_va_to_keys.remove(&sidecar_va) {
            for key in keys {
                if let Some(ent) = lru.entries.get_mut(&key) {
                    ent.sidecar_vas.retain(|&v| v != sidecar_va);
                    ent.meta_gen = ent.meta_gen.wrapping_add(1);
                    if ent.meta_valid {
                        ent.meta_valid = false;
                        if ent.active_refs == 0 && ent.meta_off != u32::MAX {
                            to_retire.push((ent.blas_va, ent.meta_off, ent.meta_bytes));
                            ent.meta_off = u32::MAX;
                            ent.meta_bytes = 0;
                        }
                    }
                }
            }
        }
    }
    for (blas_va, meta_off, meta_bytes) in to_retire {
        // Guard against ABA: only remove if `blas_meta_off_map` still points at this exact block.
        let still_matches = {
            let mut map = blas_meta_off_map().write();
            if map
                .get(&blas_va)
                .is_some_and(|e| e.off == meta_off && e.bytes == meta_bytes)
            {
                map.remove(&blas_va);
                true
            } else {
                false
            }
        };
        if still_matches {
            let _ = fast_set_blas_meta_off(blas_va, u32::MAX);
        }
        retire_blas_meta_block(meta_off, meta_bytes);
    }
}

unsafe fn compute_static_blas_key_from_compact(
    r14: *const u8,
    n: usize,
) -> Option<(StaticBlasKey, u64, Vec<u64>)> {
    if r14.is_null() || n == 0 {
        return None;
    }
    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0x243f_6a88_85a3_08d3u64;
    let mut va_sig = 0x517c_c1b7_2722_0a95u64;
    hash128_push(&mut h1, &mut h2, n as u64);
    let mut sidecar_vas = Vec::with_capacity(n.min(8));
    let mut has_any_sidecar = false;

    for i in 0..n {
        let cg = unsafe { r14.add(i * CG_STRIDE) };
        let b0 = unsafe { *cg };
        if (b0 & 1) == 0 {
            return None;
        }
        let g_flags = ((b0 >> 1) & 1) as u32;
        let vb_base = unsafe { std::ptr::read_unaligned(cg.add(0x08) as *const u64) };
        let vb_byte_off = unsafe { std::ptr::read_unaligned(cg.add(0x24) as *const u32) } as u64;
        let vb_va = vb_base.wrapping_add(vb_byte_off);
        let (ib_va, stride) = unsafe { compact_geom_ib_and_stride(cg, b0) };
        let vfmt = unsafe { *cg.add(0x18) } as u32;
        let raw_ifmt = unsafe { *cg.add(0x19) };
        let ifmt = if raw_ifmt == 0x35 { 57u32 } else { raw_ifmt as u32 };
        let vcnt = unsafe { std::ptr::read_unaligned(cg.add(0x1c) as *const u32) };
        let icnt = unsafe { std::ptr::read_unaligned(cg.add(0x20) as *const u32) };
        let xf_ptr = unsafe { std::ptr::read_unaligned(cg.add(0x28) as *const *const f32) };

        if vcnt == 0 && vb_va == 0 {
            hash128_push(&mut h1, &mut h2, 2);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
        } else {
            let Some((id, primary_va)) =
                crate::dxr_geom_sidecar::lookup_asset_by_sidecar_va(vb_va, ib_va)
            else {
                RTAS_LRU_SKIP_NON_SIDECAR.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let ib_kind = if ib_va == 0 {
                0u64
            } else if ib_va == id.ib_norm_va {
                1u64
            } else if ib_va == id.ib_swap_va && id.ib_swap_va != id.ib_norm_va {
                2u64
            } else {
                RTAS_LRU_SKIP_NON_SIDECAR.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            hash128_push(&mut h1, &mut h2, 1);
            hash128_push(&mut h1, &mut h2, id.aid as u64);
            hash128_push(&mut h1, &mut h2, id.entry_idx as u64);
            hash128_push(&mut h1, &mut h2, id.geom_sys_off as u64);
            hash128_push(&mut h1, &mut h2, ib_kind);
            if !sidecar_vas.contains(&primary_va) {
                sidecar_vas.push(primary_va);
            }
            has_any_sidecar = true;
        }

        hash128_push(&mut h1, &mut h2, g_flags as u64);
        hash128_push(&mut h1, &mut h2, vfmt as u64);
        hash128_push(&mut h1, &mut h2, ifmt as u64);
        hash128_push(&mut h1, &mut h2, vcnt as u64);
        hash128_push(&mut h1, &mut h2, icnt as u64);
        hash128_push(&mut h1, &mut h2, stride);

        if !xf_ptr.is_null() {
            let mat12 = unsafe { transpose_rage_mat34(xf_ptr) };
            hash128_push(&mut h1, &mut h2, 1);
            for f in mat12 {
                hash128_push(&mut h1, &mut h2, canon_f32_bits(f));
            }
        } else {
            hash128_push(&mut h1, &mut h2, 0);
        }

        let packed_rels = get_compact_geom_rels(cg) as u64;
        va_sig = fnv_u64(va_sig, vb_va);
        va_sig = fnv_u64(va_sig, ib_va);
        va_sig = fnv_u64(va_sig, packed_rels);
    }

    if !has_any_sidecar {
        return None;
    }
    Some(((h1, h2), va_sig, sidecar_vas))
}

unsafe fn compute_static_blas_key_from_inputs(
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
) -> Option<(StaticBlasKey, bool, u64, Vec<u64>)> {
    let n = inputs.NumDescs as usize;
    if n == 0 || inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
        return None;
    }
    let p_geoms = unsafe { inputs.Anonymous.pGeometryDescs };
    if p_geoms.is_null() {
        return None;
    }
    let rec = unsafe { (p_geoms as *const u8).sub(0x40) };
    let hdr_1c = unsafe { *(rec.add(0x1c) as *const u32) };
    if (hdr_1c & 0xFFFF_0000) != BVH_RECORD_META_MAGIC {
        return None;
    }
    let srv_ptr = unsafe { rec.add(bvh_record_srv_rel(n)) as *const u32 };
    let tail_rel = (0x40 + n * 0x38 + 15) & !15;
    let mut tail_cur = unsafe { rec.add(tail_rel) };

    let mut h1 = 0xcbf2_9ce4_8422_2325u64;
    let mut h2 = 0x243f_6a88_85a3_08d3u64;
    let mut va_sig = 0x517c_c1b7_2722_0a95u64;
    hash128_push(&mut h1, &mut h2, n as u64);
    let mut sidecar_vas = Vec::with_capacity(n.min(8));
    let mut has_any_sidecar = false;
    let mut any_non_opaque = false;

    for i in 0..n {
        let gd = unsafe { *p_geoms.add(i) };
        if gd.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            return None;
        }
        let g_flags = gd.Flags.0 as u32;
        if (g_flags & 1) == 0 {
            any_non_opaque = true;
        }
        let tri = unsafe { &gd.Anonymous.Triangles };
        let vb_va = tri.VertexBuffer.StartAddress;
        let ib_va = tri.IndexBuffer;
        let vfmt = tri.VertexFormat.0 as u32;
        let ifmt = tri.IndexFormat.0 as u32;
        let vcnt = tri.VertexCount;
        let icnt = tri.IndexCount;
        let stride = tri.VertexBuffer.StrideInBytes;

        if vcnt == 0 && vb_va == 0 {
            hash128_push(&mut h1, &mut h2, 2);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
            hash128_push(&mut h1, &mut h2, 0);
        } else {
            let Some((id, primary_va)) =
                crate::dxr_geom_sidecar::lookup_asset_by_sidecar_va(vb_va, ib_va)
            else {
                return None;
            };
            let ib_kind = if ib_va == 0 {
                0u64
            } else if ib_va == id.ib_norm_va {
                1u64
            } else if ib_va == id.ib_swap_va && id.ib_swap_va != id.ib_norm_va {
                2u64
            } else {
                return None;
            };
            hash128_push(&mut h1, &mut h2, 1);
            hash128_push(&mut h1, &mut h2, id.aid as u64);
            hash128_push(&mut h1, &mut h2, id.entry_idx as u64);
            hash128_push(&mut h1, &mut h2, id.geom_sys_off as u64);
            hash128_push(&mut h1, &mut h2, ib_kind);
            if !sidecar_vas.contains(&primary_va) {
                sidecar_vas.push(primary_va);
            }
            has_any_sidecar = true;
        }

        hash128_push(&mut h1, &mut h2, g_flags as u64);
        hash128_push(&mut h1, &mut h2, vfmt as u64);
        hash128_push(&mut h1, &mut h2, ifmt as u64);
        hash128_push(&mut h1, &mut h2, vcnt as u64);
        hash128_push(&mut h1, &mut h2, icnt as u64);
        hash128_push(&mut h1, &mut h2, stride);

        if tri.Transform3x4 != 0 {
            let expected_va = bvh_upload_info_for(tail_cur as u64, rec as usize).0;
            if expected_va != tri.Transform3x4 {
                return None;
            }
            let mut mat12 = [0.0f32; 12];
            unsafe {
                std::ptr::copy_nonoverlapping(tail_cur as *const f32, mat12.as_mut_ptr(), 12);
            }
            tail_cur = unsafe { tail_cur.add(48) };
            hash128_push(&mut h1, &mut h2, 1);
            for f in mat12 {
                hash128_push(&mut h1, &mut h2, canon_f32_bits(f));
            }
        } else {
            hash128_push(&mut h1, &mut h2, 0);
        }

        let packed_rels = (unsafe { *srv_ptr.add(i) }) as u64;
        va_sig = fnv_u64(va_sig, vb_va);
        va_sig = fnv_u64(va_sig, ib_va);
        va_sig = fnv_u64(va_sig, packed_rels);
    }

    if !has_any_sidecar {
        return None;
    }
    Some(((h1, h2), any_non_opaque, va_sig, sidecar_vas))
}

fn static_blas_lru_note_build(
    dest_va: u64,
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    meta_off: u32,
    meta_bytes: u32,
) {
    if dest_va == 0 || (inputs.Flags.0 & 0x21) != 0 {
        return;
    }
    let mtx = static_blas_lru();
    if mtx.lock().budget_bytes == 0 {
        return;
    }
    let alloc_bytes = rtas_alloc_size(dest_va);
    if alloc_bytes < 0x41 {
        return;
    }
    let Some((key, any_non_opaque, va_sig, sidecar_vas)) =
        (unsafe { compute_static_blas_key_from_inputs(inputs) })
    else {
        return;
    };
    let cur_frame = present::current_frame();
    let mut lru = mtx.lock();
    if lru.budget_bytes == 0 || lru.entries.contains_key(&key) {
        return;
    }
    link_sidecar_vas(&mut lru, key, &sidecar_vas);
    lru.va_to_key.insert(dest_va, key);
    lru.entries.insert(
        key,
        StaticBlasEntry {
            blas_va: dest_va,
            compacted_bytes: alloc_bytes,
            num_geoms: inputs.NumDescs,
            any_non_opaque,
            ready_frame: cur_frame,
            active_refs: 1,
            pending_compact: (inputs.Flags.0 & 0x02) != 0,
            meta_valid: meta_off != u32::MAX,
            meta_gen: 0,
            meta_off,
            meta_bytes,
            bound_va_sig: va_sig,
            sidecar_vas,
            last_touch_seq: 0,
        },
    );
    RTAS_LRU_INSERT.fetch_add(1, Ordering::Relaxed);
}

fn static_blas_lru_note_compact(dst: u64, src: u64, meta_off: u32, meta_bytes: u32) {
    let Some(mtx) = STATIC_BLAS_LRU.get() else {
        return;
    };
    let compacted_bytes = rtas_alloc_size(dst);
    if compacted_bytes < 0x41 {
        return;
    }
    let cur_frame = present::current_frame();
    let mut lru = mtx.lock();
    let Some(&key) = lru.va_to_key.get(&src) else {
        return;
    };
    let can_upgrade = lru
        .entries
        .get(&key)
        .is_some_and(|e| e.blas_va == src && e.active_refs > 0);
    if !can_upgrade {
        return;
    }
    lru.va_to_key.remove(&src);
    lru.va_to_key.insert(dst, key);
    let old_refs = if let Some(ent) = lru.entries.get_mut(&key) {
        let r = ent.active_refs;
        ent.blas_va = dst;
        ent.compacted_bytes = compacted_bytes;
        ent.ready_frame = cur_frame;
        ent.active_refs = 1;
        ent.pending_compact = false;
        ent.meta_valid = meta_off != u32::MAX;
        ent.meta_gen = ent.meta_gen.wrapping_add(1);
        ent.meta_off = meta_off;
        ent.meta_bytes = meta_bytes;
        r
    } else {
        1
    };
    if old_refs > 1 {
        // Keep `src` alive until the original `0x002938bc` free AND all early cache-hit refs release it.
        lru.retiring_vas.insert(src, old_refs);
    }
    RTAS_LRU_COMPACT_UPGRADE.fetch_add(1, Ordering::Relaxed);
}

/// Build-time target at `0x04ee14ab` for static BLASes (`r13b == 0`):
/// looks up the canonical asset key in `StaticBlasLru` BEFORE `GetPrebuildInfo` and RTAS build.
/// On HIT, binds live `t243` metadata (rebuilding metadata if sidecar VAs changed across unmap/reload),
/// populates SwissTable entry `rsi` as a ready compacted static BLAS, and returns `1` so the caller
/// jumps straight to `0x04ee1482` (zero GPU BLAS build / compaction!).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_static_lru_lookup(
    rsi: *mut u8,
    r14: *const u8,
    num_geoms: u32,
    stack_args: *const u32,
) -> u8 {
    if rsi.is_null() || r14.is_null() || num_geoms == 0 {
        return 0;
    }
    unsafe {
        if *(rsi.add(0x18) as *const u64) != 0
            || *(rsi.add(0x20) as *const u64) != 0
            || (*rsi.add(0x01) & 2) != 0
        {
            return 0;
        }
    }
    let mtx = static_blas_lru();
    if mtx.lock().budget_bytes == 0 {
        return 0;
    }
    let sc_epoch_before = crate::dxr_geom_sidecar::sidecar_free_epoch();
    let Some((key, va_sig, sidecar_vas)) =
        (unsafe { compute_static_blas_key_from_compact(r14, num_geoms as usize) })
    else {
        return 0;
    };
    let cur_frame = present::current_frame();

    let hit_info = {
        let mut lru = mtx.lock();
        let lru_free_seq_before = lru.free_seq;
        let Some(ent) = lru.entries.get_mut(&key) else {
            RTAS_LRU_MISS.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        // Avoid handing out an uncompacted `ALLOW_COMPACTION` BLAS before RAGE compacts it
        // (typically 2-3 frames), so `src` isn't pinned in `retiring_vas` across compaction.
        let extra_ready_lag = u64::from(crate::frame_ring::exp_inflight_2());
        if cur_frame <= ent.ready_frame.saturating_add(extra_ready_lag)
            || (ent.pending_compact && cur_frame <= ent.ready_frame.saturating_add(8))
        {
            RTAS_LRU_MISS.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        if ent.active_refs > 0 && ent.meta_valid && ent.bound_va_sig != va_sig {
            RTAS_LRU_MISS.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        let need_rebind = !ent.meta_valid || ent.bound_va_sig != va_sig;
        let info = (
            ent.blas_va,
            ent.compacted_bytes,
            ent.num_geoms,
            ent.any_non_opaque,
            need_rebind,
            ent.meta_gen,
            lru_free_seq_before,
        );
        let was_standby = ent.active_refs == 0;
        let old_seq = ent.last_touch_seq;
        ent.active_refs = ent.active_refs.saturating_add(1);
        if was_standby {
            lru.standby_lru.remove(&old_seq);
            lru.standby_bytes = lru.standby_bytes.saturating_sub(info.1);
            RTAS_LRU_STANDBY_BYTES.store(lru.standby_bytes, Ordering::Relaxed);
        }
        info
    };

    let (
        blas_va,
        compacted_bytes,
        entry_num_geoms,
        any_non_opaque,
        need_rebind,
        meta_gen_before,
        lru_free_seq_before,
    ) = hit_info;
    if need_rebind {
        let (new_off, new_bytes) =
            unsafe { write_blas_geom_meta_from_compact(r14, num_geoms as usize) };
        if new_off == u32::MAX {
            let _ = try_free_rtas_va(blas_va);
            return 0;
        }
        let mut retire_old: Option<(u32, u32)> = None;
        let committed = {
            let mut lru = mtx.lock();
            let same_entry = lru.entries.get(&key).is_some_and(|ent| {
                ent.blas_va == blas_va && ent.meta_gen == meta_gen_before
            });
            let sidecars_still_live = if same_entry {
                if lru.free_seq == lru_free_seq_before
                    && crate::dxr_geom_sidecar::sidecar_free_epoch() == sc_epoch_before
                {
                    true
                } else {
                    crate::dxr_geom_sidecar::are_sidecar_vas_live(&sidecar_vas)
                }
            } else {
                false
            };
            if same_entry && sidecars_still_live {
                // Commit `blas_meta_off_map`, `fast_set_blas_meta_off`, `meta_valid`, and
                // `sidecar_va_to_keys` atomically under `STATIC_BLAS_LRU` so `on_sidecar_va_freed`
                // cannot interleave and leave a stale `meta_valid = true`.
                let _ = fast_set_blas_meta_off(blas_va, new_off);
                let prev = blas_meta_off_map().write().insert(
                    blas_va,
                    BlasMetaEntry {
                        off: new_off,
                        bytes: new_bytes,
                        hash_lo: 0,
                        hash_hi: 0,
                    },
                );
                if let Some(old) = prev
                    && old.off != new_off
                {
                    retire_old = Some((old.off, old.bytes));
                }
                let prev_vas = if let Some(ent) = lru.entries.get_mut(&key) {
                    let pv = std::mem::replace(&mut ent.sidecar_vas, sidecar_vas.clone());
                    ent.meta_valid = true;
                    ent.meta_off = new_off;
                    ent.meta_bytes = new_bytes;
                    ent.bound_va_sig = va_sig;
                    Some(pv)
                } else {
                    None
                };
                if let Some(pv) = prev_vas {
                    unlink_sidecar_vas(&mut lru, key, &pv, None);
                    link_sidecar_vas(&mut lru, key, &sidecar_vas);
                }
                true
            } else {
                false
            }
        };
        if let Some((old_off, old_bytes)) = retire_old {
            retire_blas_meta_block(old_off, old_bytes);
        }
        if !committed {
            RTAS_LRU_REBIND_RACE_ABORT.fetch_add(1, Ordering::Relaxed);
            retire_blas_meta_block(new_off, new_bytes);
            let _ = try_free_rtas_va(blas_va);
            return 0;
        }
        let n = RTAS_LRU_HIT_REBIND.fetch_add(1, Ordering::Relaxed) + 1;
        let same = RTAS_LRU_HIT_SAME_VA.load(Ordering::Relaxed);
        let tot = n + same;
        if tot == 1 || tot == 100 || tot == 1000 || tot % 5000 == 0 {
            safety::log_line(&format!(
                "NativeDXR StaticBlasLru: hits={} (same_va={} rebind={}) miss={} ins={} evict={} skip_non_sc={} standby={:.1}MiB",
                tot,
                same,
                n,
                RTAS_LRU_MISS.load(Ordering::Relaxed),
                RTAS_LRU_INSERT.load(Ordering::Relaxed),
                RTAS_LRU_EVICT.load(Ordering::Relaxed),
                RTAS_LRU_SKIP_NON_SIDECAR.load(Ordering::Relaxed),
                RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
            ));
        }
    } else {
        let n = RTAS_LRU_HIT_SAME_VA.fetch_add(1, Ordering::Relaxed) + 1;
        let reb = RTAS_LRU_HIT_REBIND.load(Ordering::Relaxed);
        let tot = n + reb;
        if tot == 1 || tot == 100 || tot == 1000 || tot % 5000 == 0 {
            safety::log_line(&format!(
                "NativeDXR StaticBlasLru: hits={} (same_va={} rebind={}) miss={} ins={} evict={} skip_non_sc={} standby={:.1}MiB",
                tot,
                n,
                reb,
                RTAS_LRU_MISS.load(Ordering::Relaxed),
                RTAS_LRU_INSERT.load(Ordering::Relaxed),
                RTAS_LRU_EVICT.load(Ordering::Relaxed),
                RTAS_LRU_SKIP_NON_SIDECAR.load(Ordering::Relaxed),
                RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
            ));
        }
    }

    unsafe {
        let base = exe_base();
        let g_frame = if base != 0 {
            *((base + 0x0840_d904) as *const u32)
        } else {
            0
        };
        let old_flags = *(rsi as *const u32);
        *(rsi as *mut u32) = old_flags & 0xFFFF_FFCF;
        *(rsi.add(0x18) as *mut u64) = 0;
        *(rsi.add(0x20) as *mut u64) = blas_va;
        *(rsi.add(0x30) as *mut u32) = 0;
        *(rsi.add(0x34) as *mut u32) = 1;
        let old_38 = *(rsi.add(0x38) as *const u64);
        *(rsi.add(0x38) as *mut u64) =
            (old_38 & 0xFFFF_0000_0000_0000) | (compacted_bytes & 0x0000_FFFF_FFFF_FFFF);
        let old_40 = *(rsi.add(0x40) as *const u32);
        *(rsi.add(0x40) as *mut u32) = (old_40 & 0xFFFE_E000)
            | (entry_num_geoms & 0x1FFF)
            | (if any_non_opaque { 0x10000 } else { 0 });
        if !stack_args.is_null() {
            *(rsi.add(0x44) as *mut u32) = *stack_args;
            *(rsi.add(0x48) as *mut u32) = *stack_args.add(2);
        }
        *(rsi.add(0x4c) as *mut u32) = g_frame;
        *(rsi.add(0x50) as *mut u32) = g_frame;
        if base != 0 {
            let used_ptr = (base + 0x0840_db10) as *mut u64;
            *used_ptr = (*used_ptr).wrapping_add(compacted_bytes);
        }
    }
    1
}


/// 64-bit FNV-1a over numeric fields only. Never dereferences a GPU address.
fn fnv_u64(mut h: u64, v: u64) -> u64 {
    let mut b = v.to_le_bytes();
    let mut i = 0;
    while i < 8 {
        h ^= b[i] as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
        i += 1;
    }
    b = [0u8; 8];
    h
}

/// Object key for a build / prebuild request (0 when it cannot be formed).
unsafe fn rt_object_key(inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let is_top = inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
    h = fnv_u64(h, inputs.NumDescs as u64);
    if is_top {
        // InstanceDescs is a GPU address: hashed as a number, never dereferenced.
        h = fnv_u64(h, unsafe { inputs.Anonymous.InstanceDescs });
        return h;
    }
    if inputs.NumDescs == 0 {
        return h;
    }
    let g0: *const D3D12_RAYTRACING_GEOMETRY_DESC =
        if inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
            let pp = unsafe { inputs.Anonymous.ppGeometryDescs };
            if pp.is_null() { core::ptr::null() } else { unsafe { *pp } }
        } else {
            unsafe { inputs.Anonymous.pGeometryDescs }
        };
    if g0.is_null() {
        return h;
    }
    let g = unsafe { &*g0 };
    if g.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
        return h;
    }
    h = fnv_u64(h, unsafe { g.Anonymous.Triangles.VertexBuffer.StartAddress });
    h = fnv_u64(h, g.Anonymous.Triangles.VertexCount as u64);
    h = fnv_u64(h, unsafe { g.Anonymous.Triangles.IndexBuffer });
    h = fnv_u64(h, g.Anonymous.Triangles.IndexCount as u64);
    h
}

/// Replaces `0x00075440` (`RtasPoolAlloc(size, use_pool)`): returns a real PC `D3D12_HEAP_TYPE_DEFAULT`
/// (`D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`) GPU VA aligned to 256 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_pool_alloc(size: u64, use_pool: u8) -> u64 {
    if !crate::vram_ledger::enabled() {
        return alloc_rtas_gpu_va(size);
    }
    let pend_in = crate::vram_ledger::game_pending();
    let used_in = crate::vram_ledger::game_used();
    let va = alloc_rtas_gpu_va(size);
    let pend_out = crate::vram_ledger::game_pending();
    crate::vram_ledger::need_trace_alloc(size, use_pool, pend_in, pend_out, used_in);
    va
}

/// Wraps `0x00bfafa0` (`jmp 0x00bfafb0`): if `addr` belongs to our native RTAS VRAM pool,
/// retires it across all GPU queue fences; otherwise delegates to original `0x00bfafb0` for
/// non-DXR callers (`0x2483991`, `0x5b1a79d`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_pool_free(addr: u64) {
    if addr == 0 || try_free_rtas_va(addr) {
        return;
    }
    let base = exe_base();
    if base != 0 {
        let orig: unsafe extern "C" fn(u64) = unsafe { std::mem::transmute(base + 0x00bf_afb0) };
        unsafe { orig(addr) };
    }
}

/// Replaces `0x04EE28E0` (Gate 1 + R3) and inline Gates 4 (`0x04EE1536`) / 5 (`0x0503C7CB`):
/// checks our real native RTAS slab occupancy (including standby BLASes, V4) against PC working-set
/// limits without reading Xbox's 500 MiB pool pointer or size cache. When total live exceeds cap
/// while standby BLASes are cached, proactively evicts standby to preserve active RT builds.
/// Returns `1` = allow, `0` = reject.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_budget_ok(existing_va: u64, need_bytes: u32) -> u8 {
    let pressure = DXGI_OVER_BUDGET.load(Ordering::Relaxed);
    let mut live = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
    let ok = if existing_va != 0 {
        let cap = if pressure {
            RTAS_EVICT_CAP_PRESSURE
        } else {
            RTAS_EVICT_CAP_NORMAL
        };
        if live > cap && RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) > 0 {
            evict_standby_for_headroom(live.saturating_sub(cap));
            live = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
        }
        live <= cap
    } else {
        let cap = if pressure {
            RTAS_SOFT_CAP_PRESSURE
        } else {
            RTAS_SOFT_CAP_NORMAL
        };
        let need = need_bytes as u64;
        if live.saturating_add(need) > cap && RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) > 0 {
            evict_standby_for_headroom(live.saturating_add(need).saturating_sub(cap));
            live = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
        }
        live.saturating_add(need) <= cap
    };
    if !ok {
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::record_native_rtas_gate_reject(existing_va != 0);
        }
        crate::diag_vram_fail::on_rtas_budget_reject(existing_va != 0, pressure, live, need_bytes);
    }
    if ok { 1 } else { 0 }
}

// Native PC per-frame cold full-BLAS build pacing (`0x04EE1536` Gate 4 + `0x0503C7CB` Gate 5):
// - Existing dynamic `PERFORM_UPDATE` (`existing_va != 0`) is NEVER paced (zero animation lag).
// - Warm static buildings hit `StaticBlasLru` at `0x04ee14ab` with 0 GPU builds.
// - Cold static full builds are paced to <= 8/f and <= 2.5 MiB scratch (<= 24/f, 8 MiB during load).
// - Cold dynamic full builds (e.g. 50-80 peds/vehicles on a 180-deg flip) are paced to <= 12/f
//   and <= 4.0 MiB scratch (<= 24/f, 8 MiB during load), eliminating 11+ ms `Q_COMP` spikes.
// Always permits >= 1 build/frame per class so large meshes never starve.
const STATIC_BLAS_MAX_BUILDS_3D: u32 = 12;
const STATIC_BLAS_MAX_SCRATCH_3D: u64 = 3584 * 1024;
const DYN_NEW_BLAS_MAX_BUILDS_3D: u32 = 12;
const DYN_NEW_BLAS_MAX_SCRATCH_3D: u64 = 4 * 1024 * 1024;
const BOOT_BLAS_MAX_BUILDS: u32 = 24;
const BOOT_BLAS_MAX_SCRATCH: u64 = 8 * 1024 * 1024;

struct BlasFrameBudget {
    frame: u64,
    static_cnt: u32,
    static_scratch: u64,
    dyn_cnt: u32,
    dyn_scratch: u64,
}
static BLAS_FRAME_BUDGET: Mutex<BlasFrameBudget> = Mutex::new(BlasFrameBudget {
    frame: u64::MAX,
    static_cnt: 0,
    static_scratch: 0,
    dyn_cnt: 0,
    dyn_scratch: 0,
});

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_build_budget_ok(
    existing_va: u64,
    result_bytes: u32,
    is_dyn: u32,
    scratch_bytes: u32,
) -> u8 {
    if unsafe { gta6_native_rtas_budget_ok(existing_va, result_bytes) } == 0 {
        return 0;
    }
    if existing_va != 0 {
        return 1;
    }
    let cur_frame = present::current_frame();
    let in_boot = present::WORLD_FRAME_COUNT.load(Ordering::Relaxed) <= 16;
    let scratch = (scratch_bytes as u64).max(256);
    let mut g = BLAS_FRAME_BUDGET.lock();
    if g.frame != cur_frame {
        *g = BlasFrameBudget {
            frame: cur_frame,
            static_cnt: 0,
            static_scratch: 0,
            dyn_cnt: 0,
            dyn_scratch: 0,
        };
    }
    if is_dyn == 0 {
        let (max_cnt, max_scr) = if in_boot {
            (BOOT_BLAS_MAX_BUILDS, BOOT_BLAS_MAX_SCRATCH)
        } else {
            (STATIC_BLAS_MAX_BUILDS_3D, STATIC_BLAS_MAX_SCRATCH_3D)
        };
        if g.static_cnt == 0
            || (g.static_cnt < max_cnt && g.static_scratch.saturating_add(scratch) <= max_scr)
        {
            g.static_cnt += 1;
            g.static_scratch = g.static_scratch.saturating_add(scratch);
            1
        } else {
            0
        }
    } else {
        let (max_cnt, max_scr) = if in_boot {
            (BOOT_BLAS_MAX_BUILDS, BOOT_BLAS_MAX_SCRATCH)
        } else {
            (DYN_NEW_BLAS_MAX_BUILDS_3D, DYN_NEW_BLAS_MAX_SCRATCH_3D)
        };
        if g.dyn_cnt == 0
            || (g.dyn_cnt < max_cnt && g.dyn_scratch.saturating_add(scratch) <= max_scr)
        {
            g.dyn_cnt += 1;
            g.dyn_scratch = g.dyn_scratch.saturating_add(scratch);
            1
        } else {
            0
        }
    }
}

/// Replaces `0x00291FE0..0x00292046` (Gate 2 + R1 in `0x00291A00`):
/// returns `-1` = reject (jump to `0x00292047` fail counter), `0` = keep existing BLAS (`dl = 0`),
/// `1` = allow new BLAS build (`dl = 1`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_budget_gate2(
    existing_va: u64,
    need_bytes: u64,
    flags: u32,
) -> i32 {
    let exempt = (flags & 0x600) == 0x200;
    if existing_va != 0 {
        if exempt || unsafe { gta6_native_rtas_budget_ok(existing_va, 0) } != 0 {
            return 0;
        }
        return -1;
    }
    if unsafe { gta6_native_rtas_budget_ok(0, need_bytes.min(u32::MAX as u64) as u32) } != 0 {
        1
    } else {
        -1
    }
}

/// Replaces `0x00293850..0x0029386D` (Gate 3 in `0x00291A00` compaction / old-BLAS release):
/// `compact_bytes == 0` is the deferred release path for old uncompacted BLASes and always passes;
/// compaction allocations get `+RTAS_COMPACT_HEADROOM` because they release a larger old BLAS
/// 2 frames later. Returns `1` = allow, `0` = defer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_compact_ok(compact_bytes: u64) -> u8 {
    if compact_bytes == 0 {
        return 1;
    }
    let soft = if DXGI_OVER_BUDGET.load(Ordering::Relaxed) {
        RTAS_SOFT_CAP_PRESSURE
    } else {
        RTAS_SOFT_CAP_NORMAL
    };
    let limit = soft.saturating_add(RTAS_COMPACT_HEADROOM);
    let mut live = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
    if live.saturating_add(compact_bytes) > limit
        && RTAS_LRU_STANDBY_BYTES.load(Ordering::Relaxed) > 0
    {
        evict_standby_for_headroom(live.saturating_add(compact_bytes).saturating_sub(limit));
        live = RTAS_SLAB_LIVE_BYTES.load(Ordering::Relaxed);
    }
    let ok = live.saturating_add(compact_bytes) <= limit;
    if !ok && crate::vram_ledger::enabled() {
        crate::vram_ledger::record_native_rtas_gate_reject(false);
    }
    if ok { 1 } else { 0 }
}

// =============================================================================
// Native Drawable -> DXR Compact Geometry Descriptor (`0x04ee0430`)
// =============================================================================

#[inline]
unsafe fn write_skip_compact_geom(out_compact: *mut u8) {
    set_compact_geom_rels(out_compact, 0, 0, 3);
    unsafe {
        *out_compact = (*out_compact & 0xF8) | 1;
        std::ptr::write_unaligned(out_compact.add(0x04) as *mut u32, 0u32);
        std::ptr::write_bytes(out_compact.add(0x08), 0, 0x28);
        // Valid 0-vertex inactive D3D12 DXR triangle geometry (`R32G32B32_FLOAT`, stride 12).
        *out_compact.add(0x18) = 6u8;
        std::ptr::write_unaligned(out_compact.add(0x1a) as *mut u16, 12u16);
    }
}

/// Records pre-assigned 12-bit system raw SRV indices for `compact_geom` directly from native
/// `sga::Buffer*` objects (`mask & 1`: update VB, `mask & 2`: update IB) in the lock-free
/// staging sidecar without touching live engine bytes `compact_geom[1..4]`. Zero GPU-VA lookup.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_compact_geom_tag_bufs(
    compact_geom: *mut u8,
    vb_buf: *const u8,
    ib_buf: *const u8,
    mask: u32,
) {
    if compact_geom.is_null() {
        return;
    }
    if mask == 4 {
        // Copy pre-assigned `(vb_rel, ib_rel)` from source `compact_geom` (`vb_buf`) to `compact_geom`.
        let packed = get_compact_geom_rels(vb_buf);
        let vb_rel = (packed & 0x0FFF) as u16;
        let ib_rel = ((packed >> 12) & 0x0FFF) as u16;
        set_compact_geom_rels(compact_geom, vb_rel, ib_rel, 3);
        return;
    }
    let vb_rel = if (mask & 1) != 0 {
        buffer::sys_raw_srv_rel_for_buf_obj(vb_buf)
    } else {
        0
    };
    let ib_rel = if (mask & 2) != 0 {
        buffer::sys_raw_srv_rel_for_buf_obj(ib_buf)
    } else {
        0
    };
    set_compact_geom_rels(compact_geom, vb_rel, ib_rel, mask);
}

/// Replaces `0x04ee0430` (`bvh_geom_from_drawable(out_compact, geom, opaque, own_format)`):
/// populates RAGE's 48-byte compact geometry struct exclusively with real PC GPU VAs (`+0x38` /
/// `.g6rg` sidecar `DEFAULT` buffers) and standard PC DXR formats (`R32G32B32_FLOAT = 6`,
/// `R16_UINT = 57`, `R32_UINT = 42`). Drawables without a sidecar skip BLAS building cleanly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_geom_from_drawable(
    out_compact: *mut u8,
    geom: *const u8,
    opaque: u8,
    own_format: u8,
) {
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::attrib_geom_enter();
    }
    if out_compact.is_null() {
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_geom(0);
        }
        return;
    }
    if geom.is_null() {
        unsafe { write_skip_compact_geom(out_compact) };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_geom(1);
        }
        return;
    }

    let vb = unsafe { *(geom.add(0x08) as *const *const u8) };
    let ib = unsafe { *(geom.add(0x10) as *const *const u8) };
    let meshlet = unsafe { *(geom.add(0x40) as *const *const u8) };
    let has_meshlet = !meshlet.is_null();

    if let Some(sc) = crate::dxr_geom_sidecar::lookup_geom_sidecar(geom as usize) {
        let (vb_va, vtx_fmt, vtx_stride, vtx_count, vb_byte_off, vb_rel) =
            if own_format != 0 && sc.vb_float3_va != 0 {
                (
                    sc.vb_float3_va,
                    6u8,
                    12u16,
                    sc.vertex_count,
                    0u32,
                    sc.sys_raw_srv_rel,
                )
            } else {
                if vb.is_null() {
                    unsafe { write_skip_compact_geom(out_compact) };
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::attrib_geom(2);
                    }
                    return;
                }
                let decl = unsafe { *(vb.add(0x40) as *const *const u8) };
                if decl.is_null() {
                    unsafe { write_skip_compact_geom(out_compact) };
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::attrib_geom(3);
                    }
                    return;
                }
                let gva = unsafe { *(vb.add(0x38) as *const u64) };
                let boff = unsafe { *(decl as *const u32) };
                let vcnt = unsafe { (*(decl.add(0x138) as *const u32)) >> 10 };
                let (vfmt, vstr) = if own_format == 0 {
                    (6u8, 12u16)
                } else {
                    unsafe { (*decl.add(0x104), *decl.add(0xd0) as u16) }
                };
                let vrel = buffer::sys_raw_srv_rel_for_buf_obj(vb);
                (gva, vfmt, vstr, vcnt, boff, vrel)
            };

        let (ib_va, idx_fmt, idx_count, swap_delta, ib_rel) = if sc.ib_norm_va != 0 {
            let delta = if sc.ib_swap_va >= sc.ib_norm_va {
                u32::try_from(sc.ib_swap_va - sc.ib_norm_va).unwrap_or(0)
            } else {
                0
            };
            (sc.ib_norm_va, 57u8, sc.index_count, delta, sc.sys_raw_srv_rel)
        } else if !ib.is_null() {
            let igva = unsafe { *(ib.add(0x38) as *const u64) };
            let icnt = unsafe { *(ib.add(0x08) as *const u32) };
            let istr = unsafe { (*(ib.add(0x0c) as *const u16)) & 0x0fff };
            let irel = buffer::sys_raw_srv_rel_for_buf_obj(ib);
            (igva, if istr == 2 { 57u8 } else { 42u8 }, icnt, 0u32, irel)
        } else {
            (0u64, 0u8, sc.index_count, 0u32, 0u16)
        };

        if crate::diag_hang::enabled() && ((idx_fmt != 0 && ib_va == 0) || (vtx_count > 0 && vb_va == 0)) {
            static NULL_GEOM_SC_LOG: AtomicU64 = AtomicU64::new(0);
            let n = NULL_GEOM_SC_LOG.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 16 {
                let (_, _, chain) = crate::profile::unwind_current_ia_caller();
                safety::log_line(&format!(
                    "DIAG_HANG_GEOM_NULL_BUF[SC] #{n}: geom={geom:p} own={own_format} vb={vb:p}(va={vb_va:#x},vc={vtx_count}) ib={ib:p}(va={ib_va:#x},ifmt={idx_fmt},ic={idx_count}) sc_ib={:#x} callers=[{chain}]",
                    sc.ib_norm_va
                ));
            }
        }
        set_compact_geom_rels(out_compact, vb_rel, ib_rel, 3);
        unsafe {
            *out_compact = (*out_compact & 0xF8) | ((opaque & 1) << 1) | 1;
            std::ptr::write_unaligned(out_compact.add(0x04) as *mut u32, swap_delta);
            std::ptr::write_unaligned(out_compact.add(0x08) as *mut u64, vb_va);
            std::ptr::write_unaligned(out_compact.add(0x10) as *mut u64, ib_va);
            *out_compact.add(0x18) = vtx_fmt;
            *out_compact.add(0x19) = idx_fmt;
            std::ptr::write_unaligned(out_compact.add(0x1a) as *mut u16, vtx_stride);
            std::ptr::write_unaligned(out_compact.add(0x1c) as *mut u32, vtx_count);
            std::ptr::write_unaligned(out_compact.add(0x20) as *mut u32, idx_count);
            std::ptr::write_unaligned(out_compact.add(0x24) as *mut u32, vb_byte_off);
            std::ptr::write_unaligned(out_compact.add(0x28) as *mut u64, 0u64);
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_geom(4);
        }
        return;
    }

    // No `.g6rg` sidecar entry: allow ONLY if `geom` already has pure PC formats (`!has_meshlet`
    // and either dynamic `own_format == 0` or static `pos_fmt == 6` `R32G32B32_FLOAT`).
    let decl = if !vb.is_null() {
        unsafe { *(vb.add(0x40) as *const *const u8) }
    } else {
        std::ptr::null()
    };
    let orig_pos_fmt = if !decl.is_null() {
        unsafe { *decl.add(0x104) }
    } else {
        0
    };

    if !has_meshlet && !vb.is_null() && !decl.is_null() && (own_format == 0 || orig_pos_fmt == 6) {
        let vb_va = unsafe { *(vb.add(0x38) as *const u64) };
        let vb_byte_off = unsafe { *(decl as *const u32) };
        let vtx_count = unsafe { (*(decl.add(0x138) as *const u32)) >> 10 };
        let vb_rel = buffer::sys_raw_srv_rel_for_buf_obj(vb);
        let (vtx_fmt, vtx_stride) = if own_format == 0 {
            (6u8, 12u16)
        } else {
            (6u8, unsafe { *decl.add(0xd0) as u16 })
        };
        let (ib_va, idx_fmt, idx_count, ib_rel) = if !ib.is_null() {
            let igva = unsafe { *(ib.add(0x38) as *const u64) };
            let icnt = unsafe { *(ib.add(0x08) as *const u32) };
            let istr = unsafe { (*(ib.add(0x0c) as *const u16)) & 0x0fff };
            let irel = buffer::sys_raw_srv_rel_for_buf_obj(ib);
            (igva, if istr == 2 { 57u8 } else { 42u8 }, icnt, irel)
        } else {
            (0u64, 0u8, vtx_count, 0u16)
        };
        if crate::diag_hang::enabled() && ((idx_fmt != 0 && ib_va == 0) || (vtx_count > 0 && vb_va == 0)) {
            static NULL_GEOM_RAW_LOG: AtomicU64 = AtomicU64::new(0);
            let n = NULL_GEOM_RAW_LOG.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 16 {
                let (_, _, chain) = crate::profile::unwind_current_ia_caller();
                safety::log_line(&format!(
                    "DIAG_HANG_GEOM_NULL_BUF[RAW] #{n}: geom={geom:p} own={own_format} vb={vb:p}(va={vb_va:#x},vc={vtx_count}) ib={ib:p}(va={ib_va:#x},ifmt={idx_fmt},ic={idx_count}) callers=[{chain}]"
                ));
            }
        }
        set_compact_geom_rels(out_compact, vb_rel, ib_rel, 3);
        unsafe {
            *out_compact = (*out_compact & 0xF8) | ((opaque & 1) << 1) | 1;
            std::ptr::write_unaligned(out_compact.add(0x04) as *mut u32, 0u32);
            std::ptr::write_unaligned(out_compact.add(0x08) as *mut u64, vb_va);
            std::ptr::write_unaligned(out_compact.add(0x10) as *mut u64, ib_va);
            *out_compact.add(0x18) = vtx_fmt;
            *out_compact.add(0x19) = idx_fmt;
            std::ptr::write_unaligned(out_compact.add(0x1a) as *mut u16, vtx_stride);
            std::ptr::write_unaligned(out_compact.add(0x1c) as *mut u32, vtx_count);
            std::ptr::write_unaligned(out_compact.add(0x20) as *mut u32, idx_count);
            std::ptr::write_unaligned(out_compact.add(0x24) as *mut u32, vb_byte_off);
            std::ptr::write_unaligned(out_compact.add(0x28) as *mut u64, 0u64);
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::attrib_geom(5);
        }
        return;
    }

    crate::dxr_geom_sidecar::note_missing_sidecar(geom as usize, orig_pos_fmt, has_meshlet);
    unsafe { write_skip_compact_geom(out_compact) };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::attrib_geom(6);
    }
}

// =============================================================================
// Native PC CPU-Cached Write-Back L0 (`CUSTOM(WRITE_BACK, L0)`) Pools for
// `bvh_record` & `Transform3x4`
// =============================================================================
//
// `bvh_record` structs are read heavily on the CPU every frame by RAGE (`0x00fe52bc`,
// `0x0326150a`), `dxr.rs` (`bvh_record_set_vb_buf`, `bvh_record_copy`, `write_blas_geom_meta_inputs`),
// and the D3D12 driver (`GetRaytracingAccelerationStructurePrebuildInfo`,
// `BuildRaytracingAccelerationStructure`), while the GPU only reads the optional 48B
// `Transform3x4` tail via its real PC GPU VA.
// All three pools allocate directly on `GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK)`
// (`CUSTOM(WRITE_BACK, L0)`, `D3D12_RESOURCE_STATE_COMMON` — implicitly promotes to GPU read
// and decays back to `COMMON`, 0 bytes Local VRAM, 0 runtime copies, 1 ns L1 cached CPU reads
// instead of ~1000 ns PCIe ReBAR / Write-Combined read stalls):
//   - Pool A (`0x075a4800[0..1]`): 8-slot rotating ring of `0x1a8000`B WB L0 arenas.
//   - Pool B (`0x0840a4a0[0..1]`): 2 committed WB L0 arenas matching `[0x0840a4b8]` bytes each.
//   - Pool C (`0x00075529`/`0x00acfbf3`, free `0x00bfaf8a`): sub-allocated from 8 MiB
//     `BvhWbSlab` WB L0 slabs with a 32B inline pre-header `(magic, payload_gpu_va, slab_idx, packed_off_sz)`.

const RVA_BVH_SCRATCH_ARENA_BASES: usize = 0x075a_4800;
const RVA_BVH_SCRATCH_ARENA_CURSORS: usize = 0x075a_4810;
const RVA_BVH_SCRATCH_ARENA_IDX: usize = 0x075a_4824;
const BVH_SCRATCH_ARENA_CAP: u64 = 0x001a_8000;
const RVA_RAGE_BVH_RECORD_HEAP_FREE: usize = 0x0248_9340;
const RVA_RAGE_HEAP_ALLOC: usize = 0x04d9_c140;

const BVH_POOL_A_RING_SLOTS: usize = 8;
const BVH_POOL_C_MAGIC: u64 = 0x4736_4256_4850_4331; // "G6BVHPC1"
const BVH_WB_SLAB_SIZE: u64 = 8 * 1024 * 1024;
const BVH_WB_SLAB_GUARD: u64 = 65_536;
const BVH_WB_SLAB_USABLE: u64 = BVH_WB_SLAB_SIZE - BVH_WB_SLAB_GUARD;

#[repr(C)]
struct BvhPoolCHdr {
    magic: u64,
    payload_gpu_va: u64,
    slab_idx: u64,
    packed_off_sz: u64,
}
const _: () = assert!(std::mem::size_of::<BvhPoolCHdr>() == 32);

struct BvhUploadArena {
    res: ID3D12Resource,
    res_raw: usize,
    cpu_base: u64,
    gpu_base: u64,
    cap: u64,
    sys_raw_srv_rel: AtomicU16,
}
unsafe impl Send for BvhUploadArena {}
unsafe impl Sync for BvhUploadArena {}

fn create_committed_upload_arena(bytes: u64) -> Option<BvhUploadArena> {
    let g = device::gpu()?;
    let cap = (bytes.max(256) + 255) & !255;
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: cap,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    let wb_hp = unsafe { g.device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK) };
    let created_wb = unsafe {
        g.device.CreateCommittedResource(
            &wb_hp,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut res_opt,
        )
    };
    if created_wb.is_err() || res_opt.is_none() {
        res_opt = None;
        let up_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        unsafe {
            g.device
                .CreateCommittedResource(
                    &up_hp,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res_opt,
                )
                .ok()?;
        }
    }
    let res = res_opt?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::DxrRtas);
    }
    let mut mapped: *mut c_void = std::ptr::null_mut();
    unsafe { res.Map(0, None, Some(&mut mapped)).ok()? };
    if mapped.is_null() {
        return None;
    }
    let gpu_base = unsafe { res.GetGPUVirtualAddress() };
    let res_raw = res.as_raw() as usize;
    let rel = descriptors::alloc_whole_res_sys_raw_srv_rel(res_raw, gpu_base, cap);
    Some(BvhUploadArena {
        res,
        res_raw,
        cpu_base: mapped as u64,
        gpu_base,
        cap,
        sys_raw_srv_rel: AtomicU16::new(rel),
    })
}

struct BvhWbSlab {
    res: Option<ID3D12Resource>,
    res_raw: usize,
    cpu_base: u64,
    gpu_base: u64,
    usable: u64,
    cursor: u64,
    used_bytes: u64,
    free_list: Vec<(u64, u64)>,
    sys_raw_srv_rel: u16,
}
unsafe impl Send for BvhWbSlab {}

const MAX_FAST_BVH_WB_SLABS: usize = 64;
static FAST_BVH_WB_SLABS: [AtomicU64; MAX_FAST_BVH_WB_SLABS] =
    [const { AtomicU64::new(0) }; MAX_FAST_BVH_WB_SLABS];
static FAST_BVH_WB_SLAB_COUNT: AtomicUsize = AtomicUsize::new(0);

static BVH_WB_SLABS: OnceLock<Mutex<Vec<BvhWbSlab>>> = OnceLock::new();

#[inline]
fn bvh_wb_slabs() -> &'static Mutex<Vec<BvhWbSlab>> {
    BVH_WB_SLABS.get_or_init(|| Mutex::new(Vec::with_capacity(8)))
}

fn bvh_wb_coalesce_free(free_list: &mut Vec<(u64, u64)>, offset: u64, size: u64) {
    if size == 0 {
        return;
    }
    let pos = free_list.partition_point(|&(o, _)| o < offset);
    free_list.insert(pos, (offset, size));
    let mut i = pos.saturating_sub(1);
    while i + 1 < free_list.len() {
        let (o0, l0) = free_list[i];
        let (o1, l1) = free_list[i + 1];
        if o0.saturating_add(l0) >= o1 {
            let new_end = o0.saturating_add(l0).max(o1.saturating_add(l1));
            free_list[i] = (o0, new_end - o0);
            free_list.remove(i + 1);
        } else {
            if i > pos {
                break;
            }
            i += 1;
        }
    }
}

fn bvh_wb_trim_tail(free_list: &mut Vec<(u64, u64)>, cursor: &mut u64) {
    while let Some(&(last_off, last_len)) = free_list.last() {
        if last_off.saturating_add(last_len) >= *cursor {
            *cursor = last_off;
            free_list.pop();
        } else {
            break;
        }
    }
}

fn alloc_from_bvh_wb_slab(size: u64) -> Option<(usize, u64, u64, u64, u64, u16)> {
    let alloc_sz = align_up_256(size.max(256));
    if alloc_sz > BVH_WB_SLAB_USABLE {
        return None;
    }
    {
        let mut slabs = bvh_wb_slabs().lock();
        let mut best: Option<(usize, u64, Option<usize>)> = None;
        for (idx, slab) in slabs.iter().enumerate() {
            if slab.res.is_none() {
                continue;
            }
            let mut best_fi: Option<usize> = None;
            let mut best_len = u64::MAX;
            for (fi, &(_, flen)) in slab.free_list.iter().enumerate() {
                if flen >= alloc_sz && flen < best_len {
                    best_len = flen;
                    best_fi = Some(fi);
                    if flen == alloc_sz {
                        break;
                    }
                }
            }
            let cursor_fits = slab.cursor.saturating_add(alloc_sz) <= slab.usable;
            if best_fi.is_none() && !cursor_fits {
                continue;
            }
            if best.is_none_or(|(_, bu, _)| slab.used_bytes > bu) {
                best = Some((idx, slab.used_bytes, best_fi));
            }
        }
        if let Some((idx, _, fi_opt)) = best {
            let slab = &mut slabs[idx];
            let placed_off = if let Some(fi) = fi_opt {
                let (off, flen) = slab.free_list.remove(fi);
                if flen > alloc_sz {
                    bvh_wb_coalesce_free(&mut slab.free_list, off + alloc_sz, flen - alloc_sz);
                }
                off
            } else {
                let off = slab.cursor;
                slab.cursor += alloc_sz;
                off
            };
            slab.used_bytes = slab.used_bytes.saturating_add(alloc_sz);
            if slab.sys_raw_srv_rel == 0 {
                slab.sys_raw_srv_rel = descriptors::alloc_whole_res_sys_raw_srv_rel(
                    slab.res_raw,
                    slab.gpu_base,
                    BVH_WB_SLAB_SIZE,
                );
            }
            return Some((
                idx,
                placed_off,
                alloc_sz,
                slab.cpu_base + placed_off,
                slab.gpu_base + placed_off,
                slab.sys_raw_srv_rel,
            ));
        }
    }
    let arena = create_committed_upload_arena(BVH_WB_SLAB_SIZE)?;
    unsafe {
        std::ptr::write_bytes(
            (arena.cpu_base + BVH_WB_SLAB_USABLE) as *mut u8,
            0,
            BVH_WB_SLAB_GUARD as usize,
        );
    }
    let rel = arena.sys_raw_srv_rel.load(Ordering::Relaxed);
    let cpu_base = arena.cpu_base;
    let gpu_base = arena.gpu_base;
    let res_raw = arena.res_raw;
    let mut slabs = bvh_wb_slabs().lock();
    let reuse_idx = slabs.iter().position(|s| s.res.is_none());
    let idx = reuse_idx.unwrap_or(slabs.len());
    let new_slab = BvhWbSlab {
        res: Some(arena.res),
        res_raw,
        cpu_base,
        gpu_base,
        usable: BVH_WB_SLAB_USABLE,
        cursor: alloc_sz,
        used_bytes: alloc_sz,
        free_list: Vec::with_capacity(64),
        sys_raw_srv_rel: rel,
    };
    if let Some(ri) = reuse_idx {
        slabs[ri] = new_slab;
    } else {
        slabs.push(new_slab);
    }
    if idx < MAX_FAST_BVH_WB_SLABS {
        FAST_BVH_WB_SLABS[idx].store(gpu_base, Ordering::Release);
    }
    FAST_BVH_WB_SLAB_COUNT.fetch_max(idx + 1, Ordering::AcqRel);
    if idx < 4 || idx % 4 == 0 {
        safety::log_line(&format!(
            "NativeDXR BvhWbSlab #{idx} allocated: WB_L0 8.0 MiB cpu={cpu_base:#x} gpu={gpu_base:#x}"
        ));
    }
    Some((idx, 0, alloc_sz, cpu_base, gpu_base, rel))
}

pub fn recycle_bvh_wb_slab_block(slab_idx: usize, offset: u64, size: u64) {
    let mut drop_empty: Option<(ID3D12Resource, usize)> = None;
    {
        let mut slabs = bvh_wb_slabs().lock();
        let is_empty = if let Some(slab) = slabs.get_mut(slab_idx) {
            if slab.res.is_none() {
                return;
            }
            slab.used_bytes = slab.used_bytes.saturating_sub(size);
            bvh_wb_coalesce_free(&mut slab.free_list, offset, size);
            bvh_wb_trim_tail(&mut slab.free_list, &mut slab.cursor);
            if slab.cursor == 0 && slab.free_list.is_empty() {
                slab.used_bytes = 0;
                true
            } else {
                false
            }
        } else {
            false
        };
        if is_empty {
            let keep_empty = if crate::mem_pressure::level()
                >= crate::mem_pressure::PressureLevel::Moderate
            {
                0
            } else {
                1
            };
            let other_empty = slabs
                .iter()
                .enumerate()
                .filter(|&(i, s)| {
                    i != slab_idx && s.res.is_some() && s.cursor == 0 && s.free_list.is_empty()
                })
                .count();
            if other_empty >= keep_empty {
                if let Some(slab) = slabs.get_mut(slab_idx)
                    && let Some(old_res) = slab.res.take()
                {
                    let old_raw = slab.res_raw;
                    slab.res_raw = 0;
                    slab.cpu_base = 0;
                    slab.gpu_base = 0;
                    slab.sys_raw_srv_rel = 0;
                    if slab_idx < MAX_FAST_BVH_WB_SLABS {
                        FAST_BVH_WB_SLABS[slab_idx].store(0, Ordering::Release);
                    }
                    drop_empty = Some((old_res, old_raw));
                }
            }
        }
    }
    if let Some((old_res, old_raw)) = drop_empty {
        descriptors::release_sys_raw_srvs_for_res(old_raw);
        retire::drop_resources_async(vec![old_res]);
    }
}

fn trim_idle_bvh_wb_slabs_for_pressure(level: crate::mem_pressure::PressureLevel) {
    if safety::is_submission_frozen() {
        return;
    }
    let keep_empty = if level >= crate::mem_pressure::PressureLevel::Moderate {
        0usize
    } else {
        1usize
    };
    let mut dropped: Vec<(ID3D12Resource, usize)> = Vec::new();
    if let Some(mtx) = BVH_WB_SLABS.get() {
        if let Some(mut slabs) = mtx.try_lock() {
            let mut kept = 0usize;
            for (idx, slab) in slabs.iter_mut().enumerate() {
                if slab.res.is_some() && slab.cursor == 0 && slab.free_list.is_empty() {
                    if kept >= keep_empty {
                        if let Some(old_res) = slab.res.take() {
                            let old_raw = slab.res_raw;
                            slab.res_raw = 0;
                            slab.cpu_base = 0;
                            slab.gpu_base = 0;
                            slab.used_bytes = 0;
                            slab.sys_raw_srv_rel = 0;
                            if idx < MAX_FAST_BVH_WB_SLABS {
                                FAST_BVH_WB_SLABS[idx].store(0, Ordering::Release);
                            }
                            dropped.push((old_res, old_raw));
                        }
                    } else {
                        kept += 1;
                    }
                }
            }
        }
    }
    if !dropped.is_empty() {
        let mut res_batch = Vec::with_capacity(dropped.len());
        for (r, raw) in dropped {
            descriptors::release_sys_raw_srvs_for_res(raw);
            res_batch.push(r);
        }
        retire::drop_resources_async(res_batch);
    }
}

static POOL_A_RING: OnceLock<Vec<BvhUploadArena>> = OnceLock::new();
static POOL_A_NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

struct PoolBFastSlot {
    cpu: AtomicU64,
    gpu: AtomicU64,
    cap: AtomicU64,
    res_raw: AtomicUsize,
    sys_raw_srv_rel: AtomicU16,
}

impl PoolBFastSlot {
    const fn empty() -> Self {
        Self {
            cpu: AtomicU64::new(0),
            gpu: AtomicU64::new(0),
            cap: AtomicU64::new(0),
            res_raw: AtomicUsize::new(0),
            sys_raw_srv_rel: AtomicU16::new(0),
        }
    }
}

static POOL_B_OWNER: OnceLock<Mutex<[Option<BvhUploadArena>; 2]>> = OnceLock::new();
static POOL_B_FAST: [PoolBFastSlot; 2] = [PoolBFastSlot::empty(), PoolBFastSlot::empty()];

fn ensure_pool_a_ring(min_cap: u64) -> &'static [BvhUploadArena] {
    POOL_A_RING
        .get_or_init(|| {
            let cap = min_cap.max(BVH_SCRATCH_ARENA_CAP);
            let mut v = Vec::with_capacity(BVH_POOL_A_RING_SLOTS);
            for _ in 0..BVH_POOL_A_RING_SLOTS {
                if let Some(a) = create_committed_upload_arena(cap) {
                    v.push(a);
                }
            }
            v
        })
        .as_slice()
}

/// Replaces Pool A heap allocations at `0x05bbd983` & `0x05bbd9b0` (`alloc(align, size)`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_alloc_pool_a(_align: usize, size: usize) -> *mut u8 {
    let ring = ensure_pool_a_ring(size as u64);
    if ring.is_empty() {
        return std::ptr::null_mut();
    }
    let idx = POOL_A_NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % ring.len();
    ring[idx].cpu_base as *mut u8
}

/// Replaces Pool A free sites at `0x05bbd9da` & `0x05bbd9e1` (ring slots are process-lifetime UPLOAD arenas).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_free_pool_a(_ptr: *mut u8) {}

/// Replaces Pool A frame-flip blocks at `0x00fe4ef1` & `0x024901b1`: flips `[0x075a4824]`,
/// zeroes `[0x075a4810 + slot*8]`, and rotates `[0x075a4800 + slot*8]` to the next UPLOAD ring slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_pool_a_flip() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let idx_ptr = (base + RVA_BVH_SCRATCH_ARENA_IDX) as *mut u32;
        let next_slot = ((!*idx_ptr) & 1) as usize;
        *idx_ptr = next_slot as u32;
        *((base + RVA_BVH_SCRATCH_ARENA_CURSORS + next_slot * 8) as *mut u64) = 0;
        let ring = ensure_pool_a_ring(BVH_SCRATCH_ARENA_CAP);
        if !ring.is_empty() {
            let ridx = POOL_A_NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % ring.len();
            *((base + RVA_BVH_SCRATCH_ARENA_BASES + next_slot * 8) as *mut u64) =
                ring[ridx].cpu_base;
        }
    }
}

/// Replaces Pool B allocations at `0x00bfba67` & `0x00bfba7f` (`0x024746d0(size, align)`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_alloc_pool_b(size: usize, _align: usize) -> *mut u8 {
    let Some(arena) = create_committed_upload_arena(size as u64) else {
        return std::ptr::null_mut();
    };
    let cpu = arena.cpu_base;
    let gpu = arena.gpu_base;
    let cap = arena.cap;
    let res_raw = arena.res_raw;
    let rel = arena.sys_raw_srv_rel.load(Ordering::Relaxed);
    let cell = POOL_B_OWNER.get_or_init(|| Mutex::new([None, None]));
    let mut old_res: Option<(ID3D12Resource, usize)> = None;
    {
        let mut g = cell.lock();
        let slot = if g[0].is_none() { 0 } else if g[1].is_none() { 1 } else { 0 };
        if let Some(prev) = g[slot].take() {
            old_res = Some((prev.res, prev.res_raw));
        }
        POOL_B_FAST[slot].gpu.store(gpu, Ordering::Relaxed);
        POOL_B_FAST[slot].cap.store(cap, Ordering::Relaxed);
        POOL_B_FAST[slot].res_raw.store(res_raw, Ordering::Relaxed);
        POOL_B_FAST[slot].sys_raw_srv_rel.store(rel, Ordering::Relaxed);
        POOL_B_FAST[slot].cpu.store(cpu, Ordering::Release);
        g[slot] = Some(arena);
    }
    if let Some((r, old_raw)) = old_res {
        descriptors::release_sys_raw_srvs_for_res(old_raw);
        retire::enqueue_resource(r);
    }
    cpu as *mut u8
}

/// Replaces Pool B free sites at `0x056f6db1` & `0x056f6dc6` (`0x00bfae70(ptr)`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_free_pool_b(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as u64;
    let Some(cell) = POOL_B_OWNER.get() else {
        return;
    };
    let mut to_retire: Option<(ID3D12Resource, usize)> = None;
    {
        let mut g = cell.lock();
        for slot in 0..2 {
            if let Some(ref a) = g[slot]
                && a.cpu_base == addr
            {
                POOL_B_FAST[slot].cpu.store(0, Ordering::Release);
                POOL_B_FAST[slot].gpu.store(0, Ordering::Relaxed);
                POOL_B_FAST[slot].cap.store(0, Ordering::Relaxed);
                POOL_B_FAST[slot].res_raw.store(0, Ordering::Relaxed);
                POOL_B_FAST[slot].sys_raw_srv_rel.store(0, Ordering::Relaxed);
                to_retire = g[slot].take().map(|x| (x.res, x.res_raw));
                break;
            }
        }
    }
    if let Some((r, old_raw)) = to_retire {
        descriptors::release_sys_raw_srvs_for_res(old_raw);
        retire::enqueue_resource(r);
    }
}

/// Replaces Pool C overflow `bvh_record` allocations at `0x00075529` & `0x00acfbf3` (`0x04d9c140(align, size)`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_alloc_pool_c(align: usize, size: usize) -> *mut u8 {
    let hdr_sz = std::mem::size_of::<BvhPoolCHdr>() as u64;
    if let Some((slab_idx, slab_off, alloc_sz, cpu_base, gpu_base, sys_raw_srv_rel)) =
        alloc_from_bvh_wb_slab((size as u64).saturating_add(hdr_sz))
    {
        let hdr = cpu_base as *mut BvhPoolCHdr;
        unsafe {
            hdr.write(BvhPoolCHdr {
                magic: BVH_POOL_C_MAGIC,
                payload_gpu_va: gpu_base + hdr_sz,
                slab_idx: ((sys_raw_srv_rel as u64) << 32) | ((slab_idx as u64) & 0xFFFF_FFFF),
                packed_off_sz: ((slab_off >> 8) << 32) | ((alloc_sz >> 8) & 0xFFFF_FFFF),
            });
        }
        return (cpu_base + hdr_sz) as *mut u8;
    }
    let base = exe_base();
    if base != 0 {
        let orig: unsafe extern "C" fn(usize, usize) -> *mut u8 =
            unsafe { std::mem::transmute(base + RVA_RAGE_HEAP_ALLOC) };
        return unsafe { orig(align, size) };
    }
    std::ptr::null_mut()
}

/// O(1), lock-free GPU VA + pre-assigned `sys_raw_srv_rel` resolution for a `bvh_record` /
/// `Transform3x4` written directly inside an allocation-time Pool A / Pool B / Pool C arena.
#[inline]
fn bvh_upload_info_for(cpu_addr: u64, record_base: usize) -> (u64, u16) {
    if let Some(ring) = POOL_A_RING.get() {
        for a in ring {
            if cpu_addr >= a.cpu_base && cpu_addr < a.cpu_base.saturating_add(a.cap) {
                let mut rel = a.sys_raw_srv_rel.load(Ordering::Acquire);
                if rel == 0 {
                    rel = descriptors::alloc_whole_res_sys_raw_srv_rel(a.res_raw, a.gpu_base, a.cap);
                    if rel != 0 {
                        a.sys_raw_srv_rel.store(rel, Ordering::Release);
                    }
                }
                return (a.gpu_base + (cpu_addr - a.cpu_base), rel);
            }
        }
    }
    for s in &POOL_B_FAST {
        let cb = s.cpu.load(Ordering::Acquire);
        let cap = s.cap.load(Ordering::Relaxed);
        if cb != 0 && cpu_addr >= cb && cpu_addr < cb.saturating_add(cap) {
            let gb = s.gpu.load(Ordering::Relaxed);
            let mut rel = s.sys_raw_srv_rel.load(Ordering::Acquire);
            if rel == 0 {
                let rr = s.res_raw.load(Ordering::Relaxed);
                rel = descriptors::alloc_whole_res_sys_raw_srv_rel(rr, gb, cap);
                if rel != 0 {
                    s.sys_raw_srv_rel.store(rel, Ordering::Release);
                }
            }
            return (gb + (cpu_addr - cb), rel);
        }
    }
    if record_base != 0
        && (record_base & 0xFFF) >= std::mem::size_of::<BvhPoolCHdr>()
        && cpu_addr >= record_base as u64
    {
        let hdr = (record_base - std::mem::size_of::<BvhPoolCHdr>()) as *const BvhPoolCHdr;
        if unsafe { (*hdr).magic } == BVH_POOL_C_MAGIC {
            let rel = (unsafe { (*hdr).slab_idx } >> 32) as u16;
            return (
                unsafe { (*hdr).payload_gpu_va } + (cpu_addr - record_base as u64),
                rel,
            );
        }
    }
    (0, 0)
}

#[inline]
fn bvh_upload_gpu_va_for(cpu_tail_addr: u64, record_base: usize) -> u64 {
    bvh_upload_info_for(cpu_tail_addr, record_base).0
}

/// Build-time target at `bvh_build1` (`0x000759f1`) and `bvh_build2` (`0x00acfdbf`) exits:
/// copies each geometry's pre-tagged `(vb_rel, ib_rel)` from `compact_geom[1..4]` into the
/// `bvh_record` trailing `srv_rel` array and records the arena's `xf_rel` in `[bvh_record+0x1c]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_record_finish(
    bvh_record: *mut u8,
    input_desc: *const u8,
) {
    if bvh_record.is_null() || input_desc.is_null() {
        return;
    }
    let flags_cnt = unsafe { *(input_desc.add(0x10) as *const u32) };
    if (flags_cnt & (1 << 28)) != 0 {
        return;
    }
    let num_geoms = (flags_cnt & 0x03FF_FFFF) as usize;
    let (_, xf_rel) = bvh_upload_info_for(bvh_record as u64, bvh_record as usize);
    unsafe {
        *(bvh_record.add(0x1c) as *mut u32) = BVH_RECORD_META_MAGIC | (xf_rel as u32);
    }
    if num_geoms == 0 {
        return;
    }
    let cg_arr = unsafe { *(input_desc as *const *const u8) };
    if cg_arr.is_null() {
        return;
    }
    let dst_srv = unsafe { bvh_record.add(bvh_record_srv_rel(num_geoms)) as *mut u32 };
    for i in 0..num_geoms {
        let cg = unsafe { cg_arr.add(i * 0x30) };
        let packed = get_compact_geom_rels(cg);
        unsafe { *dst_srv.add(i) = packed };
    }
}

#[inline]
unsafe fn write_bvh_record_vb_fields(
    bvh_record: *mut u8,
    geom_idx: u32,
    vb_va: u64,
    stride: u32,
    vtx_cnt: u32,
) {
    let off = (geom_idx as usize) * 0x38;
    unsafe {
        *(bvh_record.add(off + 0x68) as *mut u64) = vb_va;
        let old_flag = (*(bvh_record.add(off + 0x70) as *const u32)) & 0x8000;
        *(bvh_record.add(off + 0x70) as *mut u64) = ((stride & 0x7fff) | old_flag) as u64;
        *(bvh_record.add(off + 0x5c) as *mut u32) = vtx_cnt;
        *(bvh_record.add(off + 0x54) as *mut u32) = 6u32;
    }
}

/// Replaces `call 0x0503ca90` at `0x016f16a3`: writes skinned `bvh_record->geoms[geom_idx].VB`
/// and updates `bvh_record`'s trailing `vb_rel` directly from `vb_buf` (`g_SkinningVB`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_record_set_vb_buf(
    bvh_record: *mut u8,
    geom_idx: u32,
    vb_va: u64,
    stride: u32,
    vtx_cnt: u32,
    vb_buf: *const u8,
) {
    if bvh_record.is_null() {
        return;
    }
    unsafe { write_bvh_record_vb_fields(bvh_record, geom_idx, vb_va, stride, vtx_cnt) };
    let hdr_1c = unsafe { *(bvh_record.add(0x1c) as *const u32) };
    if (hdr_1c & 0xFFFF_0000) == BVH_RECORD_META_MAGIC {
        let num_geoms = unsafe { *(bvh_record.add(0x30) as *const u32) } as usize;
        if (geom_idx as usize) < num_geoms {
            let vb_rel = buffer::sys_raw_srv_rel_for_buf_obj(vb_buf) as u32;
            let p = unsafe {
                (bvh_record.add(bvh_record_srv_rel(num_geoms)) as *mut u32).add(geom_idx as usize)
            };
            unsafe { *p = (*p & 0xFFFF_F000) | (vb_rel & 0x0FFF) };
        }
    }
}

/// Replaces `call 0x0503ca90` at `0x0503c4f3`: writes dynamic `bvh_record->geoms[geom_idx].VB`
/// and copies `(vb_rel, ib_rel)` from the staging `compact_geom` (`cg = rdi - 0x24`) into
/// `bvh_record`'s trailing `srv_rel` array (also covering the paired IB update at `0x0503c51c`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_record_set_vb_from_cg(
    bvh_record: *mut u8,
    geom_idx: u32,
    vb_va: u64,
    stride: u32,
    vtx_cnt: u32,
    cg: *const u8,
) {
    if bvh_record.is_null() {
        return;
    }
    unsafe { write_bvh_record_vb_fields(bvh_record, geom_idx, vb_va, stride, vtx_cnt) };
    let hdr_1c = unsafe { *(bvh_record.add(0x1c) as *const u32) };
    if (hdr_1c & 0xFFFF_0000) == BVH_RECORD_META_MAGIC {
        let num_geoms = unsafe { *(bvh_record.add(0x30) as *const u32) } as usize;
        if (geom_idx as usize) < num_geoms {
            let packed = get_compact_geom_rels(cg);
            let p = unsafe {
                (bvh_record.add(bvh_record_srv_rel(num_geoms)) as *mut u32).add(geom_idx as usize)
            };
            unsafe { *p = packed };
        }
    }
}

#[inline]
unsafe fn transpose_rage_mat34(rage_mat34: *const f32) -> [f32; 12] {
    unsafe {
        [
            *rage_mat34.add(0),
            *rage_mat34.add(4),
            *rage_mat34.add(8),
            *rage_mat34.add(12),
            *rage_mat34.add(1),
            *rage_mat34.add(5),
            *rage_mat34.add(9),
            *rage_mat34.add(13),
            *rage_mat34.add(2),
            *rage_mat34.add(6),
            *rage_mat34.add(10),
            *rage_mat34.add(14),
        ]
    }
}

/// Build-time target for `0x00075683` and `0x00acfcbb` (replacing BLAS `WriteMat3x4` `0x055ace30` calls):
/// writes the 48-byte `float[3][4]` matrix ONCE directly into the `D3D12_HEAP_TYPE_UPLOAD`
/// `bvh_record` tail and stores its real PC GPU VA in `*out_transform_gpu_va` (0 UMA copy).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_write_transform3x4(
    cpu_tail: *mut f32,
    rage_mat34: *const f32,
    bvh_record_base: *const u8,
    out_transform_gpu_va: *mut u64,
) {
    if rage_mat34.is_null() {
        if !out_transform_gpu_va.is_null() {
            unsafe { *out_transform_gpu_va = 0 };
        }
        return;
    }
    let mat12 = unsafe { transpose_rage_mat34(rage_mat34) };
    if !cpu_tail.is_null() {
        unsafe {
            std::ptr::copy_nonoverlapping(mat12.as_ptr(), cpu_tail, 12);
        }
    }
    if out_transform_gpu_va.is_null() {
        return;
    }
    let gpu_va = bvh_upload_gpu_va_for(cpu_tail as u64, bvh_record_base as usize);
    unsafe { *out_transform_gpu_va = gpu_va };
    if gpu_va != 0 {
        RTAS_XFORM_WRITES.fetch_add(1, Ordering::Relaxed);
    }
}

/// Build-time replacement for `0x04ee1870` (`rt_bvh_record_copy(src, dst)`):
/// copies `bvh_record` directly into Pool B's `D3D12_HEAP_TYPE_UPLOAD` arena and updates each
/// non-null `Triangles.Transform3x4` to `dst_tail`'s real PC GPU VA (0 UMA copy).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_record_copy(src: *const u8, dst: *mut u8) {
    if src.is_null() || dst.is_null() {
        return;
    }
    unsafe {
        let flags = *(src.add(0x2c) as *const u32);
        let rb_buf = *(src.add(0x20) as *const u64);
        if (flags & 2) != 0 && rb_buf == 0 {
            static WARN_N: AtomicU32 = AtomicU32::new(0);
            if WARN_N.fetch_add(1, Ordering::Relaxed) < 8 {
                let ng = (*(src.add(0x18) as *const u32)) & 0x7FFF_FFFF;
                safety::log_line(&format!(
                    "WARN: bvh_record_copy ALLOW_COMPACTION with null rb_buf! src={src:p} dst={dst:p} flags={flags:#x} geoms={ng} frame={}",
                    present::current_frame()
                ));
            }
        }
        std::ptr::copy_nonoverlapping(src, dst, 0x38);
        *(dst.add(0x38) as *mut usize) = (dst as usize) + 0x40;
        let num_geoms = ((*(src.add(0x18) as *const u32)) & 0x7FFF_FFFF) as usize;
        if num_geoms == 0 {
            return;
        }
        let geoms_bytes = num_geoms * 0x38;
        std::ptr::copy_nonoverlapping(src.add(0x40), dst.add(0x40), geoms_bytes);
        let tail_rel = (0x40 + geoms_bytes + 15) & !15;
        let mut src_tail = src.add(tail_rel);
        let mut dst_tail = dst.add(tail_rel);
        // Hoist Pool A/B/C GPU base + sys_raw_srv_rel lookup once per bvh_record.
        let (dst_tail_gpu_base, dst_xf_rel) = bvh_upload_info_for(dst_tail as u64, dst as usize);
        *(dst.add(0x1c) as *mut u32) = BVH_RECORD_META_MAGIC | (dst_xf_rel as u32);
        let srv_rel = bvh_record_srv_rel(num_geoms);
        std::ptr::copy_nonoverlapping(src.add(srv_rel), dst.add(srv_rel), num_geoms * 4);
        let mut tail_byte_off = 0u64;
        let mut xform_cnt = 0u64;
        for i in 0..num_geoms {
            let geom_off = 0x40 + i * 0x38;
            let gtype = *(src.add(geom_off) as *const u32);
            if gtype != 0 {
                continue;
            }
            let src_xform = *(src.add(geom_off + 0x08) as *const u64);
            let dst_xform_slot = dst.add(geom_off + 0x08) as *mut u64;
            if src_xform == 0 {
                *dst_xform_slot = 0;
            } else {
                std::ptr::copy_nonoverlapping(src_tail, dst_tail, 48);
                let gpu_va = if dst_tail_gpu_base != 0 {
                    dst_tail_gpu_base + tail_byte_off
                } else {
                    bvh_upload_gpu_va_for(dst_tail as u64, dst as usize)
                };
                *dst_xform_slot = gpu_va;
                if gpu_va != 0 {
                    xform_cnt += 1;
                }
                src_tail = src_tail.add(48);
                dst_tail = dst_tail.add(48);
                tail_byte_off += 48;
            }
        }
        if xform_cnt > 0 {
            RTAS_XFORM_WRITES.fetch_add(xform_cnt, Ordering::Relaxed);
        }
    }
}

/// Build-time target for `0x00bfaf8a` (`DrainRtasFreeQueue` Pool C free site):
/// fence-retires `UploadSlab` Pool C records via their inline 32B pre-header (zero HashMap),
/// or delegates non-upload pointers to RAGE's original heap free `0x02489340`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_bvh_record_free(record_ptr: *mut c_void) {
    if record_ptr.is_null() {
        return;
    }
    let addr = record_ptr as usize;
    if (addr & 0xFFF) >= std::mem::size_of::<BvhPoolCHdr>() {
        let hdr = (addr - std::mem::size_of::<BvhPoolCHdr>()) as *mut BvhPoolCHdr;
        if unsafe { (*hdr).magic } == BVH_POOL_C_MAGIC {
            let (slab_idx, slab_off, alloc_sz) = unsafe {
                (*hdr).magic = 0;
                let si = ((*hdr).slab_idx & 0xFFFF_FFFF) as usize;
                let packed = (*hdr).packed_off_sz;
                let so = (packed >> 32) << 8;
                let sz = (packed & 0xFFFF_FFFF) << 8;
                (si, so, sz)
            };
            retire::enqueue_bvh_wb_slab_block(slab_idx, slab_off, alloc_sz);
            return;
        }
    }
    let base = exe_base();
    if base != 0 {
        let orig: unsafe extern "C" fn(*mut c_void) =
            unsafe { std::mem::transmute(base + RVA_RAGE_BVH_RECORD_HEAP_FREE) };
        unsafe { orig(record_ptr) };
    }
}

#[inline]
fn convert_rage_inst_flags_pc(c: u8) -> u8 {
    let bit3 = (c << 2) & 8;
    let low = if (c & 4) != 0 { 1 } else { (c >> 2) & 2 };
    if (c & 0x11) == 0 {
        bit3 | low
    } else {
        let hi = if (c & 1) != 0 { 4 } else { bit3 };
        hi | low
    }
}

/// Build-time target replacing the entire TLAS instance loop (`0x000757fd..0x000758b3`):
/// writes all active 64B `D3D12_RAYTRACING_INSTANCE_DESC` entries and their parallel `InstMeta`
/// offsets in ONE call per TLAS (5 calls/frame instead of ~30,000 calls/frame). Returns written count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_tlas_write_all_instances(
    input_desc: *const u8,
    map_ctx: *const u8,
) -> u32 {
    if input_desc.is_null() || map_ctx.is_null() {
        return 0;
    }
    let count = (unsafe { *(input_desc.add(0x10) as *const u32) } & 0x03FF_FFFF) as usize;
    if count == 0 {
        return 0;
    }
    let inst_arr = unsafe { *(input_desc as *const *const u8) };
    let dst_base = unsafe { *(map_ctx as *const *mut u8) };
    if inst_arr.is_null() || dst_base.is_null() {
        return 0;
    }
    let filter_mask = unsafe { *(input_desc.add(0x18) as *const u64) };
    let buf_obj = unsafe { *(map_ctx.add(0x30) as *const *const u8) };
    let inst_gpu_va = if !buf_obj.is_null() {
        unsafe { *(buf_obj.add(0x38) as *const u64) }
    } else {
        0
    };
    let (staging_slot_idx, meta_cpu) = alloc_inst_meta_staging_slot();
    let empty_blas = empty_blas_va();

    let slab_cnt = FAST_RTAS_SLAB_COUNT.load(Ordering::Acquire).min(MAX_FAST_RTAS_SLABS);
    let mut slabs = [(0u64, std::ptr::null::<AtomicU32>()); MAX_FAST_RTAS_SLABS];
    let mut active_slabs = 0usize;
    for i in 0..slab_cnt {
        let b = FAST_RTAS_SLABS[i].base_va.load(Ordering::Acquire);
        if b != 0 {
            let p = FAST_RTAS_SLABS[i].meta_ptr.load(Ordering::Acquire);
            if !p.is_null() {
                slabs[active_slabs] = (b, p);
                active_slabs += 1;
            }
        }
    }

    let mut out_idx = 0u32;
    let mut empty_writes = 0u64;
    let mut last_slab = 0usize;
    for i in 0..count {
        let entry = unsafe { inst_arr.add(i * 0x60) };
        let word48 = unsafe { *(entry.add(0x48) as *const u64) };
        if (((word48 >> 24) & filter_mask) << 29) == 0 {
            continue;
        }
        let mat = unsafe { transpose_rage_mat34(entry as *const f32) };
        let id_mask = unsafe { *(entry.add(0x40) as *const u32) };
        let contrib = (word48 as u32) & 0x00FF_FFFF;
        let flags_pc = convert_rage_inst_flags_pc((word48 >> 59) as u8) as u32;
        let blas_va = unsafe { *(entry.add(0x50) as *const u64) };
        let (eff_id_mask, eff_blas_va, meta_off) = if blas_va == 0 {
            empty_writes += 1;
            (id_mask & 0x00FF_FFFF, empty_blas, u32::MAX)
        } else {
            let mut moff = None;
            if active_slabs > 0 {
                let (lb, lp) = slabs[last_slab];
                if blas_va >= lb && blas_va < lb + RTAS_SLAB_BYTES {
                    let slot = ((blas_va - lb) >> 8) as usize;
                    moff = Some(unsafe { (*lp.add(slot)).load(Ordering::Relaxed) });
                } else {
                    for s in 0..active_slabs {
                        let (sb, sp) = slabs[s];
                        if blas_va >= sb && blas_va < sb + RTAS_SLAB_BYTES {
                            last_slab = s;
                            let slot = ((blas_va - sb) >> 8) as usize;
                            moff = Some(unsafe { (*sp.add(slot)).load(Ordering::Relaxed) });
                            break;
                        }
                    }
                }
            }
            let off = moff.unwrap_or_else(|| {
                blas_meta_off_map()
                    .read()
                    .get(&blas_va)
                    .map_or(u32::MAX, |e| e.off)
            });
            (id_mask, blas_va, off)
        };
        let dst = unsafe { dst_base.add((out_idx as usize) * 64) };
        unsafe {
            std::ptr::copy_nonoverlapping(mat.as_ptr() as *const u8, dst, 48);
            *(dst.add(0x30) as *mut u32) = eff_id_mask;
            *(dst.add(0x34) as *mut u32) = contrib | (flags_pc << 24);
            *(dst.add(0x38) as *mut u64) = eff_blas_va;
            if !meta_cpu.is_null() && (out_idx as usize) < INST_META_MAX_INSTANCES {
                *meta_cpu.add(out_idx as usize) = meta_off;
            }
        }
        out_idx += 1;
    }
    if !meta_cpu.is_null() {
        publish_inst_meta_staging_slot(inst_gpu_va, staging_slot_idx, out_idx);
    }
    if empty_writes > 0 {
        RTAS_EMPTY_INST_WRITES.fetch_add(empty_writes, Ordering::Relaxed);
    }
    out_idx
}

// =============================================================================
// Native PC DXR 1.1 Acceleration Structure Builder Exports
// =============================================================================

#[inline]
fn dxr_vertex_format_elem_bytes(vfmt: i32) -> u64 {
    match vfmt {
        6 => 12,
        10 | 11 | 13 => 8,
        34 | 35 | 37 | 28 | 31 => 4,
        49 | 51 => 2,
        _ => 12,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_get_prebuild_info(
    _device: *mut c_void,
    inputs: *const D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    _stream_desc: *const c_void,
    out_info: *mut D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
) {
    let trace_pend_in = if crate::vram_ledger::enabled() {
        crate::vram_ledger::game_pending()
    } else {
        0
    };
    let trace_used_in = if crate::vram_ledger::enabled() {
        crate::vram_ledger::game_used()
    } else {
        0
    };
    if inputs.is_null() || out_info.is_null() {
        return;
    }
    let Some(g) = device::gpu() else {
        unsafe { *out_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default() };
        return;
    };
    if g.caps.raytracing_tier < 10 {
        unsafe { *out_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default() };
        return;
    }

    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    unsafe {
        g.device5
            .GetRaytracingAccelerationStructurePrebuildInfo(inputs, &mut info);
    }
    if info.ResultDataMaxSizeInBytes == 0 {
        unsafe { *out_info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default() };
        return;
    }
    unsafe {
        (*out_info).ResultDataMaxSizeInBytes = align_up_256(info.ResultDataMaxSizeInBytes.max(256));
        (*out_info).ScratchDataSizeInBytes = align_up_256(info.ScratchDataSizeInBytes.max(256));
        (*out_info).UpdateScratchDataSizeInBytes =
            align_up_256(info.UpdateScratchDataSizeInBytes.max(256));
    }
    if crate::profile::in_window() {
        let ins = unsafe { &*inputs };
        if ins.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
            && (ins.Flags.0 & 0x21) != 0
        {
            let mut st = DYN_BLAS_PROF
                .get_or_init(|| Mutex::new(DynBlasProfStats::default()))
                .lock();
            let res_sz = unsafe { (*out_info).ResultDataMaxSizeInBytes };
            let bscr = unsafe { (*out_info).ScratchDataSizeInBytes };
            let uscr = unsafe { (*out_info).UpdateScratchDataSizeInBytes };
            st.prebuild_dyn_calls += 1;
            st.prebuild_res_sum += res_sz;
            st.prebuild_res_max = st.prebuild_res_max.max(res_sz);
            st.prebuild_build_scr_sum += bscr;
            st.prebuild_build_scr_max = st.prebuild_build_scr_max.max(bscr);
            st.prebuild_upd_scr_sum += uscr;
            st.prebuild_upd_scr_max = st.prebuild_upd_scr_max.max(uscr);
        }
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::rtas_note_prebuild(
            unsafe { (*out_info).ResultDataMaxSizeInBytes },
            unsafe { (*out_info).ScratchDataSizeInBytes },
        );
        // Attribution counters: only arguments already in registers, no behaviour change.
        // TOP_LEVEL carries a GPU address in the union (`InstanceDescs`) — never dereferenced here.
        let ins = unsafe { &*inputs };
        let is_top = ins.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
        let flags = ins.Flags.0 as u32;
        let num = ins.NumDescs;
        let (mut vc, mut vfmt, mut ic, mut ifmt) = (0u32, 0u32, 0u32, 0u32);
        let mut inst_count = 0u32;
        if is_top {
            inst_count = num;
        } else if num > 0 {
            let g0: *const D3D12_RAYTRACING_GEOMETRY_DESC =
                if ins.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
                    let pp = unsafe { ins.Anonymous.ppGeometryDescs };
                    if pp.is_null() {
                        core::ptr::null()
                    } else {
                        unsafe { *pp }
                    }
                } else {
                    unsafe { ins.Anonymous.pGeometryDescs }
                };
            if !g0.is_null() {
                let g0 = unsafe { &*g0 };
                if g0.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                    vc = g0.Anonymous.Triangles.VertexCount;
                    vfmt = g0.Anonymous.Triangles.VertexFormat.0 as u32;
                    ic = g0.Anonymous.Triangles.IndexCount;
                    ifmt = g0.Anonymous.Triangles.IndexFormat.0 as u32;
                }
            }
        }
        crate::vram_ledger::need_trace_prebuild(
            is_top,
            unsafe { (*out_info).ResultDataMaxSizeInBytes },
            unsafe { (*out_info).ScratchDataSizeInBytes },
            trace_pend_in,
            crate::vram_ledger::game_pending(),
            trace_used_in,
            unsafe { rt_object_key(&*inputs) },
        );
        crate::vram_ledger::attrib_prebuild(
            is_top,
            num,
            inst_count,
            flags,
            vc,
            vfmt,
            ic,
            ifmt,
            unsafe { (*out_info).ResultDataMaxSizeInBytes },
            unsafe { (*out_info).ScratchDataSizeInBytes },
            unsafe { (*out_info).UpdateScratchDataSizeInBytes },
        );
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_cl_build_rtas(
    cmd_list: *mut c_void,
    build_desc: *const D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    num_postbuild_info_descs: u32,
    p_postbuild_info_descs: *const D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC,
) {
    if cmd_list.is_null() || build_desc.is_null() {
        return;
    }
    let Some(g) = device::gpu() else { return };
    if g.caps.raytracing_tier < 10 {
        return;
    }
    let bd = unsafe { &*build_desc };
    let dest_va = bd.DestAccelerationStructureData;
    let post_slice = if num_postbuild_info_descs > 0 && !p_postbuild_info_descs.is_null() {
        Some(unsafe {
            std::slice::from_raw_parts(p_postbuild_info_descs, num_postbuild_info_descs as usize)
        })
    } else {
        None
    };

    let diag_hang_on = crate::diag_hang::enabled();
    let (diag_cl_kind, diag_seg_id) = if diag_hang_on {
        cmdlist::diag_cl_seg_info(cmd_list)
    } else {
        (0, 0)
    };
    let mut built = 0u64;
    cmdlist::with_cl4(cmd_list, |cl, cl4| {
        let trace_pend_in = if crate::vram_ledger::enabled() {
            crate::vram_ledger::game_pending()
        } else {
            0
        };
        let diag_op_id = if diag_hang_on {
            crate::diag_hang::begin_rtas_build(cl4, diag_cl_kind, diag_seg_id, bd, post_slice)
        } else {
            0
        };
        let is_tlas_op = bd.Inputs.Type
            == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
        let _bb_rtas = crate::blackbox::ScopedThreadOp::enter(
            crate::blackbox::OP_BUILD_RTAS,
            if is_tlas_op { "TLAS" } else { "BLAS" },
            1,
        );
        unsafe {
            cl4.BuildRaytracingAccelerationStructure(bd, post_slice);
        }
        if diag_op_id != 0 {
            let kind = if bd.Inputs.Type
                == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
            {
                2
            } else {
                1
            };
            crate::diag_hang::end_rtas_op(cl4, diag_cl_kind, diag_seg_id, diag_op_id, kind);
        }
        if crate::vram_ledger::enabled() {
            let is_tlas = bd.Inputs.Type
                == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
            crate::vram_ledger::need_trace_build(
                unsafe { rt_object_key(&bd.Inputs) },
                is_tlas,
                bd.Inputs.Flags.0 as u32,
                dest_va,
                trace_pend_in,
                crate::vram_ledger::game_pending(),
                crate::vram_ledger::game_used(),
            );
            let compaction = (bd.Inputs.Flags.0 & 0x2) != 0;
            let update = bd.SourceAccelerationStructureData != 0
                && bd.SourceAccelerationStructureData == dest_va;
            crate::vram_ledger::rtas_note_build(
                dest_va,
                bd.ScratchAccelerationStructureData,
                is_tlas,
                compaction,
                update,
            );
        }
        if bd.Inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL {
            RTAS_CNT_TLAS.fetch_add(1, Ordering::Relaxed);
            let inst_va = if bd.Inputs.NumDescs > 0 {
                unsafe { bd.Inputs.Anonymous.InstanceDescs }
            } else {
                0
            };
            copy_tlas_inst_meta_on_cl(cl, dest_va, inst_va, bd.Inputs.NumDescs);
        } else if (bd.Inputs.Flags.0 & 0x20) == 0 {
            if (bd.Inputs.Flags.0 & 0x01) == 0 {
                RTAS_CNT_STATIC_BUILD.fetch_add(1, Ordering::Relaxed);
            } else {
                RTAS_CNT_DYN_FULL.fetch_add(1, Ordering::Relaxed);
                if crate::profile::in_window() {
                    let mut st = DYN_BLAS_PROF
                        .get_or_init(|| Mutex::new(DynBlasProfStats::default()))
                        .lock();
                    st.dyn_full_calls += 1;
                    if num_postbuild_info_descs > 0 {
                        st.dyn_full_postbuild += num_postbuild_info_descs as u64;
                    }
                    *st.dyn_full_flags_hist.entry(bd.Inputs.Flags.0 as u32).or_insert(0) += 1;
                }
            }
            let meta = unsafe { write_blas_geom_meta_inputs(&bd.Inputs) };
            let _ = fast_set_blas_meta_off(dest_va, meta.off);
            let prev = blas_meta_off_map().write().insert(dest_va, meta);
            if let Some(old) = prev
                && old.off != meta.off
            {
                retire_blas_meta_block(old.off, old.bytes);
            }
            static_blas_lru_note_build(dest_va, &bd.Inputs, meta.off, meta.bytes);
        } else {
            RTAS_CNT_DYN_UPDATE.fetch_add(1, Ordering::Relaxed);
            unsafe { refresh_blas_geom_meta_on_update(dest_va, &bd.Inputs) };
            if crate::profile::in_window() {
                let mut st = DYN_BLAS_PROF
                    .get_or_init(|| Mutex::new(DynBlasProfStats::default()))
                    .lock();
                let scr = bd.ScratchAccelerationStructureData;
                let cl_id = cmd_list as usize;
                st.upd_calls += 1;
                st.upd_geoms += bd.Inputs.NumDescs as u64;
                let mut tris = 0u64;
                if bd.Inputs.NumDescs > 0 {
                    for gi in 0..bd.Inputs.NumDescs as usize {
                        let gp: *const D3D12_RAYTRACING_GEOMETRY_DESC =
                            if bd.Inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS {
                                let pp = unsafe { bd.Inputs.Anonymous.ppGeometryDescs };
                                if pp.is_null() { std::ptr::null() } else { unsafe { *pp.add(gi) } }
                            } else {
                                let p = unsafe { bd.Inputs.Anonymous.pGeometryDescs };
                                if p.is_null() { std::ptr::null() } else { unsafe { p.add(gi) } }
                            };
                        if !gp.is_null() {
                            let gd = unsafe { &*gp };
                            if gd.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                                let t = unsafe { &gd.Anonymous.Triangles };
                                tris += if t.IndexCount > 0 {
                                    (t.IndexCount / 3) as u64
                                } else {
                                    (t.VertexCount / 3) as u64
                                };
                            }
                        }
                    }
                }
                st.upd_tris += tris;
                if num_postbuild_info_descs > 0 {
                    st.upd_postbuild += num_postbuild_info_descs as u64;
                }
                if bd.SourceAccelerationStructureData == dest_va {
                    st.upd_src_eq_dst += 1;
                }
                if st.upd_last_cl == cl_id && st.upd_last_scratch != 0 {
                    st.upd_same_cl_pairs += 1;
                    if scr <= st.upd_last_scratch {
                        st.upd_scratch_wraps += 1;
                    }
                }
                st.upd_last_cl = cl_id;
                st.upd_last_scratch = scr;
                if scr != 0 {
                    if st.upd_scratch_min == 0 || scr < st.upd_scratch_min {
                        st.upd_scratch_min = scr;
                    }
                    if scr > st.upd_scratch_max {
                        st.upd_scratch_max = scr;
                    }
                }
                *st.upd_flags_hist.entry(bd.Inputs.Flags.0 as u32).or_insert(0) += 1;
                *st.upd_geom_hist.entry(bd.Inputs.NumDescs).or_insert(0) += 1;
                st.upd_unique_dests.insert(dest_va);
            }
        }
        built = 1;
    });

    if built > 0 {
        let prev = RTAS_BUILD_CALLS.fetch_add(built, Ordering::Relaxed);
        if prev == 0 || (prev < 1000 && prev + built >= 1000) {
            safety::log_line(&format!(
                "NativeDXR cl_build_rtas progress: total_built={} xform_writes={} empty_inst_writes={}",
                prev + built,
                RTAS_XFORM_WRITES.load(Ordering::Relaxed),
                RTAS_EMPTY_INST_WRITES.load(Ordering::Relaxed)
            ));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_copy(
    _device: *mut c_void,
    cmd_list: *mut c_void,
    dst: u64,
    src: u64,
    mode: i32,
) {
    if cmd_list.is_null() || dst == 0 || src == 0 {
        return;
    }
    let Some(g) = device::gpu() else { return };
    if g.caps.raytracing_tier < 10 {
        return;
    }
    let src_meta = blas_meta_off_map().read().get(&src).copied();
    let mut dst_meta = (u32::MAX, 0u32);
    if let Some(src_ent) = src_meta {
        let (meta_off, meta_bytes) = clone_blas_geom_meta(src_ent.off, src_ent.bytes);
        dst_meta = (meta_off, meta_bytes);
        let _ = fast_set_blas_meta_off(dst, meta_off);
        let prev = blas_meta_off_map().write().insert(
            dst,
            BlasMetaEntry {
                off: meta_off,
                bytes: meta_bytes,
                hash_lo: src_ent.hash_lo,
                hash_hi: src_ent.hash_hi,
            },
        );
        if let Some(old) = prev
            && old.off != meta_off
        {
            retire_blas_meta_block(old.off, old.bytes);
        }
    }
    if mode == 1 {
        static_blas_lru_note_compact(dst, src, dst_meta.0, dst_meta.1);
    }
    let diag_hang_on = crate::diag_hang::enabled();
    let (diag_cl_kind, diag_seg_id) = if diag_hang_on {
        cmdlist::diag_cl_seg_info(cmd_list)
    } else {
        (0, 0)
    };
    cmdlist::with_cl4(cmd_list, |_cl, cl4| unsafe {
        let diag_op_id = if diag_hang_on {
            crate::diag_hang::begin_rtas_copy(cl4, diag_cl_kind, diag_seg_id, dst, src, mode)
        } else {
            0
        };
        cl4.CopyRaytracingAccelerationStructure(
            dst,
            src,
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE(mode),
        );
        if diag_op_id != 0 {
            crate::diag_hang::end_rtas_op(cl4, diag_cl_kind, diag_seg_id, diag_op_id, 3);
        }
    });
    RTAS_COPY_CALLS.fetch_add(1, Ordering::Relaxed);
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::rtas_note_copy(dst, mode);
    }
}

// =============================================================================
// Native Per-Frame UPLOAD Ring for Dynamic RTAS Vertex/Index Meshes (`0x01eb774f`)
// =============================================================================
// Replaces Xbox UMA BIG0 scratch allocation in `0x01eb72d0` (`0x01eb774f..0x01eb7857`)
// so vertex/index slices are allocated directly from native PC `D3D12_HEAP_TYPE_UPLOAD`
// memory (0 bytes VRAM) and real PC GPU VAs are stored directly at `[dst + 0x70/+0xd0]`
// at allocation time (zero runtime CPU->GPU VA translation at `0x0326c13e`/`0x0326c180`).

const DYN_RTAS_UPLOAD_RING_SLOTS: usize = 8;
const DYN_RTAS_UPLOAD_SLAB_BYTES: usize = 2 * 1024 * 1024;

struct DynRtasUploadSlab {
    res: ID3D12Resource,
    cpu: *mut u8,
    gpu_va: u64,
    cap: usize,
    used: usize,
    sys_raw_srv_rel: u16,
}
unsafe impl Send for DynRtasUploadSlab {}

impl Drop for DynRtasUploadSlab {
    fn drop(&mut self) {
        descriptors::release_sys_raw_srvs_for_res(self.res.as_raw() as usize);
    }
}

struct DynRtasUploadSlot {
    frame: u64,
    primary: Option<DynRtasUploadSlab>,
    overflow: Vec<DynRtasUploadSlab>,
}
unsafe impl Send for DynRtasUploadSlot {}

struct DynRtasUploadArena {
    slots: [DynRtasUploadSlot; DYN_RTAS_UPLOAD_RING_SLOTS],
}
unsafe impl Send for DynRtasUploadArena {}

static DYN_RTAS_UPLOAD_ARENA: OnceLock<Mutex<DynRtasUploadArena>> = OnceLock::new();
static DYN_RTAS_DST_SLOTS: OnceLock<Mutex<FxHashMap<usize, [u16; 16]>>> = OnceLock::new();

fn alloc_dyn_rtas_upload_slab(bytes: usize) -> Option<DynRtasUploadSlab> {
    let g = device::gpu()?;
    let cap = bytes.max(DYN_RTAS_UPLOAD_SLAB_BYTES);
    let use_gpu_upload = g.caps.gpu_upload_heap_supported && !g.caps.is_warp;
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: cap as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut res: Option<ID3D12Resource> = None;
    if use_gpu_upload {
        let hp_gpu = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
            ..Default::default()
        };
        let _ = unsafe {
            g.device.CreateCommittedResource(
                &hp_gpu,
                D3D12_HEAP_FLAG_NONE,
                &rd,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut res,
            )
        };
    }
    if res.is_none() {
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        unsafe {
            g.device
                .CreateCommittedResource(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut res,
                )
                .ok()?;
        }
    }
    let res = res?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::DxrRtas);
    }
    let mut mapped: *mut c_void = std::ptr::null_mut();
    unsafe { res.Map(0, None, Some(&mut mapped)).ok()? };
    let gpu_va = unsafe { res.GetGPUVirtualAddress() };
    let sys_raw_srv_rel =
        descriptors::alloc_whole_res_sys_raw_srv_rel(res.as_raw() as usize, gpu_va, cap as u64);
    Some(DynRtasUploadSlab {
        res,
        cpu: mapped.cast::<u8>(),
        gpu_va,
        cap,
        used: 0,
        sys_raw_srv_rel,
    })
}

fn alloc_dyn_rtas_upload_pair(
    vb_bytes: usize,
    ib_bytes: usize,
) -> Option<(*mut u8, u64, *mut u8, u64, u16)> {
    let vb_al = (vb_bytes.max(16) + 15) & !15;
    let ib_al = (ib_bytes.max(16) + 15) & !15;
    let total = vb_al + ib_al;
    let cur_frame = present::current_frame();
    let slot_idx = (cur_frame as usize) % DYN_RTAS_UPLOAD_RING_SLOTS;

    let ring_mtx = DYN_RTAS_UPLOAD_ARENA.get_or_init(|| {
        Mutex::new(DynRtasUploadArena {
            slots: std::array::from_fn(|_| DynRtasUploadSlot {
                frame: u64::MAX,
                primary: None,
                overflow: Vec::new(),
            }),
        })
    });
    let mut ring = ring_mtx.lock();
    let slot = &mut ring.slots[slot_idx];
    if slot.frame != cur_frame {
        slot.frame = cur_frame;
        if let Some(ref mut p) = slot.primary {
            p.used = 0;
        }
        slot.overflow.clear();
    }
    if slot.primary.is_none() {
        slot.primary = alloc_dyn_rtas_upload_slab(total);
    }
    if let Some(ref mut p) = slot.primary {
        if p.used + total <= p.cap {
            if p.sys_raw_srv_rel == 0 {
                p.sys_raw_srv_rel = descriptors::alloc_whole_res_sys_raw_srv_rel(
                    p.res.as_raw() as usize,
                    p.gpu_va,
                    p.cap as u64,
                );
            }
            let off = p.used;
            p.used += total;
            let vb_cpu = unsafe { p.cpu.add(off) };
            let vb_gpu = p.gpu_va + off as u64;
            let ib_cpu = unsafe { p.cpu.add(off + vb_al) };
            let ib_gpu = p.gpu_va + (off + vb_al) as u64;
            return Some((vb_cpu, vb_gpu, ib_cpu, ib_gpu, p.sys_raw_srv_rel));
        }
    }
    if let Some(last) = slot.overflow.last_mut() {
        if last.used + total <= last.cap {
            let off = last.used;
            last.used += total;
            let vb_cpu = unsafe { last.cpu.add(off) };
            let vb_gpu = last.gpu_va + off as u64;
            let ib_cpu = unsafe { last.cpu.add(off + vb_al) };
            let ib_gpu = last.gpu_va + (off + vb_al) as u64;
            return Some((vb_cpu, vb_gpu, ib_cpu, ib_gpu, last.sys_raw_srv_rel));
        }
    }
    let mut extra = alloc_dyn_rtas_upload_slab(total)?;
    extra.used = total;
    let vb_cpu = extra.cpu;
    let vb_gpu = extra.gpu_va;
    let ib_cpu = unsafe { extra.cpu.add(vb_al) };
    let ib_gpu = extra.gpu_va + vb_al as u64;
    let rel = extra.sys_raw_srv_rel;
    slot.overflow.push(extra);
    Some((vb_cpu, vb_gpu, ib_cpu, ib_gpu, rel))
}

/// Replaces `0x01eb774f..0x01eb7857` inside `0x01eb72d0`.
/// Allocates packed 12B-stride vertices and `u16` triangle indices directly from native
/// `D3D12_HEAP_TYPE_UPLOAD` memory and stores their real PC GPU VAs into `[dst + idx*8 + 0x70]`
/// and `[dst + idx*8 + 0xd0]`. Returns the incremented `[dst + 0x6c]` count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rtas_upload_dyn_mesh(
    dst: *mut u8,
    src: *const u8,
) -> u32 {
    if dst.is_null() || src.is_null() {
        return 0;
    }
    let vtx_cnt = unsafe { *(src.add(0x48) as *const u16) } as usize;
    let tri_cnt = unsafe { *(src.add(0x58) as *const u16) } as usize;
    let vb_bytes = vtx_cnt * 12;
    let ib_bytes = tri_cnt * 6;
    let (vb_gpu, ib_gpu, srv_rel) = if let Some((vb_cpu, vb_va, ib_cpu, ib_va, rel)) =
        alloc_dyn_rtas_upload_pair(vb_bytes, ib_bytes)
    {
        if vtx_cnt > 0 {
            let src_vtx = unsafe { *(src.add(0x40) as *const *const u8) };
            if !src_vtx.is_null() {
                for i in 0..vtx_cnt {
                    unsafe {
                        std::ptr::copy_nonoverlapping(src_vtx.add(i * 16), vb_cpu.add(i * 12), 12);
                    }
                }
            }
        }
        if ib_bytes > 0 {
            let src_idx = unsafe { *(src.add(0x50) as *const *const u8) };
            if !src_idx.is_null() {
                unsafe { std::ptr::copy_nonoverlapping(src_idx, ib_cpu, ib_bytes) };
            }
        }
        (vb_va, ib_va, rel)
    } else {
        (0u64, 0u64, 0u16)
    };
    unsafe {
        let i0 = *(dst.add(0x6c) as *const u32);
        let new_cnt = i0.wrapping_add(1);
        *(dst.add(0x6c) as *mut u32) = new_cnt;
        *(dst.add(0x70 + (i0 as usize) * 8) as *mut u64) = vb_gpu;
        if (i0 as usize) < 16 {
            let mut m = DYN_RTAS_DST_SLOTS
                .get_or_init(|| Mutex::new(FxHashMap::default()))
                .lock();
            m.entry(dst as usize).or_insert([0u16; 16])[i0 as usize] = srv_rel;
        }

        let i1 = *(dst.add(0xb4) as *const u32);
        *(dst.add(0xb4) as *mut u32) = i1.wrapping_add(1);
        *(dst.add(0xb8 + (i1 as usize) * 2) as *mut u16) = vtx_cnt as u16;

        let i2 = *(dst.add(0xcc) as *const u32);
        *(dst.add(0xcc) as *mut u32) = i2.wrapping_add(1);
        *(dst.add(0xd0 + (i2 as usize) * 8) as *mut u64) = ib_gpu;

        let i3 = *(dst.add(0x114) as *const u32);
        *(dst.add(0x114) as *mut u32) = i3.wrapping_add(1);
        *(dst.add(0x118 + (i3 as usize) * 2) as *mut u16) = tri_cnt as u16;

        new_cnt
    }
}

/// Replaces `0x0326c13e` (`call 0x6151a0`): tags `compact_geom[1..4]` with the pre-assigned
/// `DynRtasUploadSlab` raw SRV index for `(dst, idx)` and returns `[dst + idx*8 + 0x70]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_dyn_rtas_tag_compact_geom(
    compact_geom: *mut u8,
    dst: *const u8,
    idx: u32,
) -> u64 {
    if dst.is_null() {
        return 0;
    }
    let rel = if (idx as usize) < 16 {
        DYN_RTAS_DST_SLOTS
            .get()
            .and_then(|m| m.lock().get(&(dst as usize)).map(|arr| arr[idx as usize]))
            .unwrap_or(0)
    } else {
        0
    };
    if !compact_geom.is_null() {
        set_compact_geom_rels(compact_geom, rel, rel, 3);
    }
    unsafe { *(dst.add(0x70 + (idx as usize) * 8) as *const u64) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_geom_winding_swap_applies_delta_and_cleans_stride() {
        let mut cg = [0u8; CG_STRIDE];
        cg[0] = 0x05; // bit 0 active + bit 2 winding-flipped
        cg[0x04..0x08].copy_from_slice(&0x1200u32.to_le_bytes()); // swap_delta
        cg[0x10..0x18].copy_from_slice(&0x3000_0000u64.to_le_bytes()); // ib_norm_va
        cg[0x1a..0x1c].copy_from_slice(&(24u16 | 0x8000).to_le_bytes()); // stride + stale bit 15
        let (ib_swap, stride_swap) = unsafe { compact_geom_ib_and_stride(cg.as_ptr(), cg[0]) };
        assert_eq!(ib_swap, 0x3000_1200);
        assert_eq!(stride_swap, 24);

        cg[0] = 0x01; // bit 2 clear (normal winding)
        let (ib_norm, stride_norm) = unsafe { compact_geom_ib_and_stride(cg.as_ptr(), cg[0]) };
        assert_eq!(ib_norm, 0x3000_0000);
        assert_eq!(stride_norm, 24);
    }

    #[test]
    fn blas_meta_content_hash_detects_vb_and_xf_changes() {
        let mut words = vec![0u32; 4 + 12];
        words[0] = 1;
        words[4] = 101; // vb_slot
        words[5] = 0x400; // vb_off
        words[6] = 16 | (2 << 24); // stride + vfmt
        words[7] = 128; // vcnt
        words[8] = 102; // ib_slot
        words[9] = 0x80; // ib_off
        words[10] = 57; // ifmt
        words[11] = 64; // tri_cnt

        let mat_a = [1.0f32, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 2.0, 0.0, 0.0, 1.0, 3.0];
        let h_a = blas_meta_content_hash(&words, &[(0, mat_a)]);
        assert_ne!(h_a, (0, 0));
        assert_eq!(h_a, blas_meta_content_hash(&words, &[(0, mat_a)]));

        // Changed VB offset (e.g. dynamic ring VB swap on PERFORM_UPDATE) must change hash.
        let mut words_vb_chg = words.clone();
        words_vb_chg[5] = 0x800;
        assert_ne!(h_a, blas_meta_content_hash(&words_vb_chg, &[(0, mat_a)]));

        // Changed embedded transform must change hash.
        let mut mat_b = mat_a;
        mat_b[3] = 9.0;
        assert_ne!(h_a, blas_meta_content_hash(&words, &[(0, mat_b)]));
    }

    #[test]
    fn adaptive_static_blas_lru_budget_tiers_match_vram_caps() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;
        assert_eq!(adaptive_static_blas_lru_budget_bytes(15 * GIB), 256 * MIB);
        assert_eq!(adaptive_static_blas_lru_budget_bytes(13 * GIB), 256 * MIB);
        assert_eq!(
            adaptive_static_blas_lru_budget_bytes((10.7 * GIB as f64) as u64),
            192 * MIB
        );
        assert_eq!(
            adaptive_static_blas_lru_budget_bytes((9.5 * GIB as f64) as u64),
            128 * MIB
        );
        assert_eq!(adaptive_static_blas_lru_budget_bytes(7 * GIB), 64 * MIB);
    }

    #[test]
    fn pressure_scaled_standby_budget_and_rtas_slab_constants() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(RTAS_SLAB_BYTES, 16 * MIB);
        assert_eq!(RTAS_MAX_SUBALLOC_BYTES, 4 * MIB);
        // VRAM-only pressure (`sys_ram_tight == false`) preserves full standby budget:
        for lv in [
            crate::mem_pressure::PressureLevel::Normal,
            crate::mem_pressure::PressureLevel::Moderate,
            crate::mem_pressure::PressureLevel::High,
            crate::mem_pressure::PressureLevel::Critical,
        ] {
            assert_eq!(effective_standby_budget_for_level(256 * MIB, lv, false), 256 * MIB);
        }
        // Genuine tight host RAM (`sys_ram_tight == true`) progressively trims standby:
        assert_eq!(
            effective_standby_budget_for_level(256 * MIB, crate::mem_pressure::PressureLevel::Normal, true),
            256 * MIB
        );
        assert_eq!(
            effective_standby_budget_for_level(256 * MIB, crate::mem_pressure::PressureLevel::Moderate, true),
            64 * MIB
        );
        assert_eq!(
            effective_standby_budget_for_level(256 * MIB, crate::mem_pressure::PressureLevel::High, true),
            32 * MIB
        );
        assert_eq!(
            effective_standby_budget_for_level(256 * MIB, crate::mem_pressure::PressureLevel::Critical, true),
            0
        );
    }

    #[test]
    fn bvh_wb_slab_coalesce_and_tail_trim() {
        let mut fl = Vec::new();
        let mut cur = 2048u64;
        bvh_wb_coalesce_free(&mut fl, 512, 512);
        bvh_wb_coalesce_free(&mut fl, 1024, 1024);
        assert_eq!(fl, vec![(512, 1536)]);
        bvh_wb_trim_tail(&mut fl, &mut cur);
        assert_eq!(cur, 512);
        assert!(fl.is_empty());
        bvh_wb_coalesce_free(&mut fl, 0, 512);
        bvh_wb_trim_tail(&mut fl, &mut cur);
        assert_eq!(cur, 0);
        assert!(fl.is_empty());
    }

    #[test]
    fn inst_meta_staging_ring_is_strictly_sequential_and_copy_plan_exact() {
        // Sequential staging allocation guarantees >12 frames before slot reuse (never overwrites
        // an in-flight double-buffered TLAS instance slot on CPU).
        let mut cursor = 0usize;
        let seen: Vec<usize> = (0..INST_META_RING_SLOTS)
            .map(|_| alloc_staging_slot_index(&mut cursor, INST_META_RING_SLOTS))
            .collect();
        assert_eq!(seen, (0..INST_META_RING_SLOTS).collect::<Vec<_>>());
        assert_eq!(alloc_staging_slot_index(&mut cursor, INST_META_RING_SLOTS), 0);

        let empty_off = (INST_META_RING_SLOTS as u64) * INST_META_SLOT_BYTES;

        // 0-instance TLAS: skip GPU copy completely.
        let p0 = inst_meta_copy_plan(
            0,
            Some(InstMetaStagingEntry { slot_idx: 3, count: 0 }),
            empty_off,
        );
        assert_eq!(p0.primary_bytes, 0);
        assert_eq!(p0.tail_bytes, 0);

        // Normal TLAS build: exact primary copy from staging slice, 0 tail.
        let p_norm = inst_meta_copy_plan(
            5278,
            Some(InstMetaStagingEntry { slot_idx: 7, count: 5278 }),
            empty_off,
        );
        assert_eq!(p_norm.primary_src_off, 7 * INST_META_SLOT_BYTES);
        assert_eq!(p_norm.primary_bytes, 5278 * 4);
        assert_eq!(p_norm.tail_bytes, 0);

        // Unmatched inst_va fallback: fill num_descs from immutable all-0xFF slice.
        let p_miss = inst_meta_copy_plan(128, None, empty_off);
        assert_eq!(p_miss.primary_src_off, empty_off);
        assert_eq!(p_miss.primary_bytes, 128 * 4);
        assert_eq!(p_miss.tail_bytes, 0);

        // Defensive short-staging tail fill + clamp to INST_META_MAX_INSTANCES.
        let p_short = inst_meta_copy_plan(
            (INST_META_MAX_INSTANCES + 500) as u32,
            Some(InstMetaStagingEntry { slot_idx: 2, count: 100 }),
            empty_off,
        );
        assert_eq!(p_short.primary_src_off, 2 * INST_META_SLOT_BYTES);
        assert_eq!(p_short.primary_bytes, 100 * 4);
        assert_eq!(p_short.tail_dst_off, 100 * 4);
        assert_eq!(p_short.tail_src_off, empty_off);
        assert_eq!(p_short.tail_bytes, ((INST_META_MAX_INSTANCES - 100) as u64) * 4);
    }
}
