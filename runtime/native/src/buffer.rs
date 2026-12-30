//! Phase 1.3: Native Windows D3D12 `sga::Buffer` & `sga::QueryHeap` Lifecycle.
//!
//! Replaces RAGE's Xbox UMA buffer allocation, mapping, unmapping, destruction, memory free,
//! and query heap initialization (`0x0006dc20`, `0x04fafdb0`, `0x05121690`, `0x04e8abe0`,
//! `0x001086b0`, `0x02481aa0`):
//! - Class A (CPU-write / GPU-read, including CPU-write UAVs & CBVs): 256B-aligned sub-allocation
//!   inside 64 MiB persistent-mapped `GPU_UPLOAD` slabs (ReBAR VRAM; automatic `UPLOAD` / `CUSTOM` L0
//!   fallback), or dedicated `GPU_UPLOAD | ALLOW_UNORDERED_ACCESS`. Zero copies, zero `StagingPartners`.
//! - Class B (GPU-only `DEFAULT` & GPU-only `UAV`): native `D3D12_HEAP_TYPE_DEFAULT` (with
//!   `ALLOW_UNORDERED_ACCESS` when `(usage_flags & 0x80) != 0`), 1-shot initial DMA via
//!   `UploadDmaRing` on `g.copy_queue`, never CPU-mapped at runtime.
//! - Class C (CPU-readback & GPU-UAV-to-CPU feedback): decided at allocation time (`cpu_access == 2|3`)
//!   using persistent-mapped Write-Back `D3D12_HEAP_TYPE_READBACK` or `GetCustomHeapProperties(READBACK)`
//!   (`CUSTOM` Write-Back `L0` with `ALLOW_UNORDERED_ACCESS`), zero runtime `sync_default_to_readback`!
//! - Every `sga::Buffer` stores a real native `ID3D12Resource*` in `[buf+0x20]` and a real PC
//!   GPU VA in `[buf+0x38]` (or CBV descriptor handle pointing to a 256B-aligned real PC GPU VA).

use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_LAYOUT_UNDEFINED,
    D3D12_COMMAND_LIST_TYPE_COPY, D3D12_FENCE_FLAG_NONE,
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_MIP_REGION, D3D12_QUERY_HEAP_DESC, D3D12_QUERY_HEAP_TYPE_OCCLUSION,
    D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, D3D12_RANGE,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DESC1, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    ID3D12CommandAllocator, ID3D12CommandList, ID3D12Device, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Heap, ID3D12QueryHeap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::{Interface, PCWSTR};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::big0::exe_base;
use crate::{device, retire, safety, vmem};

unsafe extern "system" {
    fn CreateEventW(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
}

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_BIG0_CHECK_FREE: usize = 0x02472e80;
const RVA_FREE_POOL01: usize = 0x02472ef0;
const RVA_FREE_POOL23: usize = 0x00bfae70;

const UPLOAD_SLAB_SIZE: u64 = 32 * 1024 * 1024;
const SLAB_TAIL_GUARD: u64 = 65_536;
const UPLOAD_SLAB_USABLE: u64 = UPLOAD_SLAB_SIZE - SLAB_TAIL_GUARD;
const UPLOAD_SLAB_MAX_ALLOC: u64 = 16 * 1024 * 1024;
const DEFAULT_SLAB_SIZE: u64 = 16 * 1024 * 1024;
const DEFAULT_SLAB_USABLE: u64 = DEFAULT_SLAB_SIZE - SLAB_TAIL_GUARD;
const DEFAULT_SLAB_MAX_ALLOC: u64 = 2 * 1024 * 1024;
const DEFAULT_SLAB_SMALL_MAX: u64 = 65_536;
const DEF_CLASS_SMALL: u8 = 0;
const DEF_CLASS_MEDIUM: u8 = 1;
const DEF_CLASS_SIDECAR: u8 = 2;
const MAX_FAST_SLABS: usize = 1024;

static UPLOAD_DMA_BUF_INIT_CALLS: AtomicU64 = AtomicU64::new(0);
static UPLOAD_DMA_BUF_INIT_BYTES: AtomicU64 = AtomicU64::new(0);
static UPLOAD_DMA_SIDECAR_CALLS: AtomicU64 = AtomicU64::new(0);
static UPLOAD_DMA_SIDECAR_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn take_upload_dma_stats() -> (u64, u64, u64, u64) {
    (
        UPLOAD_DMA_BUF_INIT_CALLS.swap(0, Ordering::Relaxed),
        UPLOAD_DMA_BUF_INIT_BYTES.swap(0, Ordering::Relaxed),
        UPLOAD_DMA_SIDECAR_CALLS.swap(0, Ordering::Relaxed),
        UPLOAD_DMA_SIDECAR_BYTES.swap(0, Ordering::Relaxed),
    )
}

const DED_KIND_RB_COPY: u8 = 1;
const DED_KIND_RB_CUSTOM: u8 = 2;
const DED_KIND_RB_CUSTOM_UAV: u8 = 3;
const DED_KIND_UP_UAV: u8 = 4;

struct UpUavProfEntry {
    size: u64,
    alloc_size: u64,
    elem_stride: u16,
    usage_flags: u16,
    mem_flags: u16,
    gpu_va: u64,
    caller_rva: u64,
    caller_chain: String,
    map_total: u64,
    map_in_win: u64,
    unmap_total: u64,
    unmap_in_win: u64,
    unmap_with_range: u64,
    max_extra_off: u64,
    max_written_end: u64,
    destroyed: bool,
}

static UP_UAV_PROF: OnceLock<Mutex<FxHashMap<usize, UpUavProfEntry>>> = OnceLock::new();
static STAGED_UAV_DMA_OPS: AtomicU64 = AtomicU64::new(0);
static STAGED_UAV_DMA_BYTES: AtomicU64 = AtomicU64::new(0);
static STAGED_UAV_DMA_WIN_OPS: AtomicU64 = AtomicU64::new(0);
static STAGED_UAV_DMA_WIN_BYTES: AtomicU64 = AtomicU64::new(0);
static STAGED_UAV_MAP_WAITS: AtomicU64 = AtomicU64::new(0);
static STAGED_CLASS_A_DMA_OPS: AtomicU64 = AtomicU64::new(0);
static STAGED_CLASS_A_DMA_BYTES: AtomicU64 = AtomicU64::new(0);
static STAGED_CLASS_A_DMA_WIN_OPS: AtomicU64 = AtomicU64::new(0);
static STAGED_CLASS_A_DMA_WIN_BYTES: AtomicU64 = AtomicU64::new(0);
static STAGED_CLASS_A_MAP_WAITS: AtomicU64 = AtomicU64::new(0);
static STAGED_READER_GPU_WAITS: AtomicU64 = AtomicU64::new(0);

/// Minimum logical allocation size (16 KiB) for migrating non-UAV Class-A (`cpu_access == 1`,
/// SRV-only, non-CBV, non-VB/IB) buffers into independent native `DEFAULT` VRAM resources
/// (`PlacedDefaultBufPool`) with lazy persistent-mapped `UPLOAD` staging on non-ReBAR
/// (`!gpu_upload_heap_supported`) GPUs.
const STAGED_CLASS_A_MIN_BYTES: u64 = 16 * 1024;
/// Dynamic CBV (`0x0004`) and dynamic Vertex/Index buffers (`0x0001` VB, `0x0002` IB — including
/// single-instance `Scaleform::Render::MeshCache` `MAP_WRITE_NO_OVERWRITE` sub-allocated VB/IBs)
/// must remain in persistent-mapped `UploadSlab` so CPU sub-range writes never trigger full-buffer
/// `Q_COPY_0` overwrites while in-flight draws fetch earlier vertices/indices.
const USAGE_VB_IB_CBV_MASK: u16 = 0x0001 | 0x0002 | 0x0004;

#[inline]
fn should_stage_class_a(
    usage_flags: u16,
    cpu_access: u8,
    alloc_size: u64,
    staged_vram: bool,
) -> bool {
    staged_vram
        && (usage_flags & USAGE_VB_IB_CBV_MASK) == 0
        && cpu_access == 1
        && alloc_size >= STAGED_CLASS_A_MIN_BYTES
}

const STAGED_UNMAP_NEVER: u64 = u64::MAX;
/// Bit 63 in `StagedUavState::last_unmap_present_seq`: set when the previous DMA batch flushed
/// off `SubmissionThread` (e.g. early 8 MiB / 1024-op overflow) or before flush ran, so
/// `completed_present_seq()` may lag Render Thread by up to 1 frame. Cleared to `false` when
/// `pending_upload_fence` flushes the batch on `SubmissionThread` immediately before the consuming
/// frame's command lists execute.
const STAGED_UNMAP_LAGGED_BIT: u64 = 1u64 << 63;

#[inline]
fn pack_staged_unmap_epoch(seq: u64, lagged: bool) -> u64 {
    (seq & !STAGED_UNMAP_LAGGED_BIT) | if lagged { STAGED_UNMAP_LAGGED_BIT } else { 0 }
}

#[inline]
fn unpack_staged_unmap_epoch(raw: u64) -> Option<(u64, bool)> {
    if raw == STAGED_UNMAP_NEVER {
        None
    } else {
        Some((
            raw & !STAGED_UNMAP_LAGGED_BIT,
            (raw & STAGED_UNMAP_LAGGED_BIT) != 0,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StagedBackwardWait {
    /// First-ever upload of a zero-initialized `StagedDefault` buffer (or pre-Present#1 startup):
    /// no prior completed frame GPU readers exist.
    None,
    /// Wait strictly on a CLOSED `Present` epoch (`target_seq <= cur_seq`) recorded in
    /// `PresentFvsRing`. Waiting ONLY on closed `Present` boundaries (never mid-frame
    /// `q.submitted` fences) guarantees mathematical DAG acyclicity: no command submitted at or
    /// before `Present(P)` can depend on a `Q_COPY_0` batch flushed after `Present(P)`, preventing
    /// `Q_DIRECT_0 -> Q_COMPUTE -> Q_COPY_0 -> Q_DIRECT_0` cross-queue GPU Wait deadlocks.
    PresentSeq(u64),
}

#[inline]
fn select_staged_backward_wait(
    prev_raw: u64,
    cur_seq: u64,
    is_update_thread: bool,
) -> StagedBackwardWait {
    if cur_seq == 0 {
        return StagedBackwardWait::None;
    }
    let Some((prev_seq, prev_lagged)) = unpack_staged_unmap_epoch(prev_raw) else {
        return StagedBackwardWait::None;
    };
    let delta = cur_seq.saturating_sub(prev_seq);
    let extra = u64::from(prev_lagged);
    if is_update_thread {
        // 3-slot Update+Render DynamicBuffer: flushed at `prev_seq` (+1 if lagged), consumed by
        // Render in the following frame and submitted by `Present #(prev_seq + 2 + extra)`.
        // Clamped `<= cur_seq` so we NEVER wait on an open, half-submitted mid-frame queue.
        let need_seq = prev_seq.saturating_add(2 + extra).min(cur_seq);
        StagedBackwardWait::PresentSeq(need_seq)
    } else if delta <= 1 {
        // Same-frame (`delta == 0`) or consecutive-frame (`delta == 1`) reuse: wait on the latest
        // closed `Present` epoch `cur_seq` (covers all prior-frame GPU readers with zero mid-frame
        // cross-queue cycle risk).
        StagedBackwardWait::PresentSeq(cur_seq)
    } else if delta == 2 {
        // 2-slot Render-only buffer:
        // - Normal (`!prev_lagged`): consumed in `Present #(prev_seq + 1)` (< `cur_seq`).
        // - Lagged early flush: conservatively cover `Present #(prev_seq + 2)` (== `cur_seq`).
        StagedBackwardWait::PresentSeq(prev_seq.saturating_add(1 + extra).min(cur_seq))
    } else {
        // 3+ slot Render buffer: cover up to `Present #(prev_seq + 2 + extra)` while staying
        // strictly `< cur_seq` (zero stall on the currently executing GPU frame).
        StagedBackwardWait::PresentSeq(
            prev_seq
                .saturating_add(2 + extra)
                .min(cur_seq.saturating_sub(1)),
        )
    }
}

/// Resolves the exact closed-`Present` GPU reader-queue fence values that `Q_COPY_0` must wait on
/// before overwriting `meta.res` (`BufClass::StagedDefault`). Never reads mid-frame `q.submitted`.
fn resolve_staged_reader_wait_fvs(
    _g: &device::NativeGpu,
    st: &StagedUavState,
) -> Option<safety::AllQueueFvs> {
    let cur_seq = safety::completed_present_seq();
    let prev_raw = st
        .last_unmap_present_seq
        .swap(pack_staged_unmap_epoch(cur_seq, true), Ordering::AcqRel);
    let is_upd = st.is_update_thread.load(Ordering::Acquire);
    match select_staged_backward_wait(prev_raw, cur_seq, is_upd) {
        StagedBackwardWait::None => None,
        StagedBackwardWait::PresentSeq(target_seq) => {
            safety::present_queue_fvs_at_or_newer(target_seq)
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct UpClassAKey {
    size: u64,
    elem_stride: u16,
    usage_flags: u16,
    mem_flags: u16,
    /// 0 = UploadDedicated, 1 = UploadSlab, 2 = StagedDefault VRAM
    alloc_kind: u8,
    has_init_data: bool,
    caller_rva: u64,
    caller_chain: String,
}

struct UpClassAProfEntry {
    key: UpClassAKey,
    alloc_size: u64,
    map_total: u64,
    map_in_win: u64,
    unmap_total: u64,
    unmap_in_win: u64,
    unmap_with_range: u64,
    max_extra_off: u64,
    max_written_end: u64,
}

#[derive(Default)]
struct UpClassAProfState {
    total_created: u64,
    live: FxHashMap<usize, UpClassAProfEntry>,
    /// Folded stats of destroyed entries:
    /// `(destroyed_cnt, map_total, map_in_win, unmap_total, unmap_in_win, unmap_with_range, max_extra_off, max_written_end)`.
    destroyed_grouped: FxHashMap<UpClassAKey, (u64, u64, u64, u64, u64, u64, u64, u64)>,
}

static UP_CLASS_A_PROF: OnceLock<Mutex<UpClassAProfState>> = OnceLock::new();

fn prof_class_a_record_create(
    buf_obj: usize,
    size: u64,
    alloc_size: u64,
    elem_stride: u16,
    usage_flags: u16,
    mem_flags: u16,
    alloc_kind: u8,
    has_init_data: bool,
) {
    if !crate::profile::enabled() {
        return;
    }
    let (_, caller_rva, caller_chain) = crate::profile::unwind_current_ia_caller();
    let entry = UpClassAProfEntry {
        key: UpClassAKey {
            size,
            elem_stride,
            usage_flags,
            mem_flags,
            alloc_kind,
            has_init_data,
            caller_rva,
            caller_chain,
        },
        alloc_size,
        map_total: 0,
        map_in_win: 0,
        unmap_total: 0,
        unmap_in_win: 0,
        unmap_with_range: 0,
        max_extra_off: 0,
        max_written_end: 0,
    };
    let mut st = UP_CLASS_A_PROF
        .get_or_init(|| Mutex::new(UpClassAProfState::default()))
        .lock();
    st.total_created += 1;
    if let Some(old) = st.live.insert(buf_obj, entry) {
        let g = st
            .destroyed_grouped
            .entry(old.key)
            .or_insert((0, 0, 0, 0, 0, 0, 0, 0));
        g.0 += 1;
        g.1 += old.map_total;
        g.2 += old.map_in_win;
        g.3 += old.unmap_total;
        g.4 += old.unmap_in_win;
        g.5 += old.unmap_with_range;
        g.6 = g.6.max(old.max_extra_off);
        g.7 = g.7.max(old.max_written_end);
    }
}

fn prof_class_a_record_destroy(buf_obj: usize) {
    if !crate::profile::enabled() {
        return;
    }
    let Some(mtx) = UP_CLASS_A_PROF.get() else {
        return;
    };
    let mut st = mtx.lock();
    if let Some(old) = st.live.remove(&buf_obj) {
        let g = st
            .destroyed_grouped
            .entry(old.key)
            .or_insert((0, 0, 0, 0, 0, 0, 0, 0));
        g.0 += 1;
        g.1 += old.map_total;
        g.2 += old.map_in_win;
        g.3 += old.unmap_total;
        g.4 += old.unmap_in_win;
        g.5 += old.unmap_with_range;
        g.6 = g.6.max(old.max_extra_off);
        g.7 = g.7.max(old.max_written_end);
    }
}

fn prof_class_a_record_map(buf_obj: usize, extra_off: u64) {
    if !crate::profile::enabled() {
        return;
    }
    let Some(mtx) = UP_CLASS_A_PROF.get() else {
        return;
    };
    let mut st = mtx.lock();
    if let Some(e) = st.live.get_mut(&buf_obj) {
        e.map_total += 1;
        if crate::profile::in_window() {
            e.map_in_win += 1;
        }
        if extra_off > e.max_extra_off {
            e.max_extra_off = extra_off;
        }
    }
}

fn prof_class_a_record_unmap(buf_obj: usize, wend: u64) {
    if !crate::profile::enabled() {
        return;
    }
    let Some(mtx) = UP_CLASS_A_PROF.get() else {
        return;
    };
    let mut st = mtx.lock();
    if let Some(e) = st.live.get_mut(&buf_obj) {
        e.unmap_total += 1;
        if crate::profile::in_window() {
            e.unmap_in_win += 1;
        }
        if wend > 0 {
            e.unmap_with_range += 1;
            if wend > e.max_written_end {
                e.max_written_end = wend;
            }
        }
    }
}

fn append_prof_up_class_a_report(out: &mut String, nf: f64) {
    use std::fmt::Write as _;
    let Some(mtx) = UP_CLASS_A_PROF.get() else {
        return;
    };
    let st = mtx.lock();
    if st.total_created == 0 {
        return;
    }
    let mut live_slab_cnt = 0usize;
    let mut live_slab_bytes = 0u64;
    let mut live_ded_cnt = 0usize;
    let mut live_ded_bytes = 0u64;
    let mut live_stg_cnt = 0usize;
    let mut live_stg_bytes = 0u64;
    let mut live_0map_cnt = 0usize;
    let mut live_0map_bytes = 0u64;
    let mut live_cbv_cpu0_cnt = 0usize;
    let mut live_cbv_cpu0_bytes = 0u64;
    let mut total_win_maps = 0u64;
    let mut total_win_unmaps = 0u64;
    // (tot_created, live_cnt, live_bytes, map_tot, map_win, unmap_tot, unmap_win, unmap_rng, max_off, max_end)
    let mut grouped: FxHashMap<UpClassAKey, (u64, u64, u64, u64, u64, u64, u64, u64, u64, u64)> =
        FxHashMap::default();
    for (k, d) in &st.destroyed_grouped {
        total_win_maps += d.2;
        total_win_unmaps += d.4;
        grouped.insert(k.clone(), (d.0, 0, 0, d.1, d.2, d.3, d.4, d.5, d.6, d.7));
    }
    for e in st.live.values() {
        match e.key.alloc_kind {
            1 => {
                live_slab_cnt += 1;
                live_slab_bytes += e.alloc_size;
            }
            2 => {
                live_stg_cnt += 1;
                live_stg_bytes += e.alloc_size;
            }
            _ => {
                live_ded_cnt += 1;
                live_ded_bytes += e.alloc_size;
            }
        }
        if e.map_total == 0 {
            live_0map_cnt += 1;
            live_0map_bytes += e.alloc_size;
        }
        let is_cbv = (e.key.usage_flags & 0x0004) != 0;
        let cpu_access = ((e.key.mem_flags >> 3) & 3) as u8;
        if is_cbv && cpu_access == 0 {
            live_cbv_cpu0_cnt += 1;
            live_cbv_cpu0_bytes += e.alloc_size;
        }
        total_win_maps += e.map_in_win;
        total_win_unmaps += e.unmap_in_win;
        let g = grouped
            .entry(e.key.clone())
            .or_insert((0, 0, 0, 0, 0, 0, 0, 0, 0, 0));
        g.0 += 1;
        g.1 += 1;
        g.2 += e.alloc_size;
        g.3 += e.map_total;
        g.4 += e.map_in_win;
        g.5 += e.unmap_total;
        g.6 += e.unmap_in_win;
        g.7 += e.unmap_with_range;
        g.8 = g.8.max(e.max_extra_off);
        g.9 = g.9.max(e.max_written_end);
    }
    let staged_mode = device::try_gpu().is_some_and(use_staged_default_uav);
    let _ = writeln!(
        out,
        "\n  [2F] Class-A Upload Buffer (`UploadSlab` + `DED_KIND_UP` + `StagedDefault`) Census (total_created={}, live={}, slab={} / {:.2}MiB, ded={} / {:.2}MiB, staged_vram={} / {:.2}MiB, live_0map={} / {:.2}MiB, cbv_cpu0={} / {:.2}MiB, win_map={:.2}/f, win_unmap={:.2}/f, ReBAR={}, staged_mode={staged_mode}, dma_win={:.2} ops/f {:.2} MiB/f, dma_tot={} ops / {:.1} MiB, map_waits={}, rdr_gpu_waits={}):",
        st.total_created,
        st.live.len(),
        live_slab_cnt,
        live_slab_bytes as f64 / 1048576.0,
        live_ded_cnt,
        live_ded_bytes as f64 / 1048576.0,
        live_stg_cnt,
        live_stg_bytes as f64 / 1048576.0,
        live_0map_cnt,
        live_0map_bytes as f64 / 1048576.0,
        live_cbv_cpu0_cnt,
        live_cbv_cpu0_bytes as f64 / 1048576.0,
        total_win_maps as f64 / nf.max(1.0),
        total_win_unmaps as f64 / nf.max(1.0),
        device::try_gpu().is_some_and(|g| g.caps.gpu_upload_heap_supported),
        STAGED_CLASS_A_DMA_WIN_OPS.load(Ordering::Relaxed) as f64 / nf.max(1.0),
        STAGED_CLASS_A_DMA_WIN_BYTES.load(Ordering::Relaxed) as f64 / (1048576.0 * nf.max(1.0)),
        STAGED_CLASS_A_DMA_OPS.load(Ordering::Relaxed),
        STAGED_CLASS_A_DMA_BYTES.load(Ordering::Relaxed) as f64 / 1048576.0,
        STAGED_CLASS_A_MAP_WAITS.load(Ordering::Relaxed),
        STAGED_READER_GPU_WAITS.load(Ordering::Relaxed),
    );
    let mut by_bytes: Vec<_> = grouped.iter().collect();
    by_bytes.sort_by(|a, b| {
        b.1.2
            .cmp(&a.1.2)
            .then_with(|| b.1.4.cmp(&a.1.4))
            .then_with(|| b.0.size.cmp(&a.0.size))
    });
    let _ = writeln!(out, "    -- Top 40 by live bytes --");
    for (k, (tot, live, lbytes, mtot, mwin, utot, uwin, urange, moff, mend)) in
        by_bytes.iter().take(40)
    {
        let kind_s = match k.alloc_kind {
            1 => "slab",
            2 => "stg ",
            _ => "ded ",
        };
        let _ = writeln!(
            out,
            "    - {kind_s} sz={:9}B stride={:4} u={:#06x} m={:#06x} init={} | tot={tot:5} live={live:5} ({:6.2}MiB) | map={mtot:6}({:6.2}/f) unmap={utot:6}({:6.2}/f,rng={urange},moff={moff},mend={mend}) | caller=exe+{:#x} [{}]",
            k.size,
            k.elem_stride,
            k.usage_flags,
            k.mem_flags,
            u8::from(k.has_init_data),
            *lbytes as f64 / 1048576.0,
            *mwin as f64 / nf.max(1.0),
            *uwin as f64 / nf.max(1.0),
            k.caller_rva,
            k.caller_chain,
        );
    }
    let mut by_maps: Vec<_> = grouped.iter().filter(|(_, v)| v.4 > 0).collect();
    if !by_maps.is_empty() {
        by_maps.sort_by(|a, b| b.1.4.cmp(&a.1.4).then_with(|| b.1.2.cmp(&a.1.2)));
        let _ = writeln!(out, "    -- Top 20 by window map frequency --");
        for (k, (tot, live, lbytes, mtot, mwin, utot, uwin, urange, moff, mend)) in
            by_maps.iter().take(20)
        {
            let kind_s = match k.alloc_kind {
                1 => "slab",
                2 => "stg ",
                _ => "ded ",
            };
            let _ = writeln!(
                out,
                "    - {kind_s} sz={:9}B stride={:4} u={:#06x} m={:#06x} init={} | tot={tot:5} live={live:5} ({:6.2}MiB) | map={mtot:6}({:6.2}/f) unmap={utot:6}({:6.2}/f,rng={urange},moff={moff},mend={mend}) | caller=exe+{:#x} [{}]",
                k.size,
                k.elem_stride,
                k.usage_flags,
                k.mem_flags,
                u8::from(k.has_init_data),
                *lbytes as f64 / 1048576.0,
                *mwin as f64 / nf.max(1.0),
                *uwin as f64 / nf.max(1.0),
                k.caller_rva,
                k.caller_chain,
            );
        }
    }
    let _ = writeln!(out);
}

/// Sentinel stored in `[map_ctx + 0x10]` for `BufClass::StagedDefaultUav` so `res_unmap`
/// enqueues a batched `CopyBufferRegion` (`staging -> DEFAULT | UAV` VRAM) on `Q_COPY_0`
/// without ever interpreting the sentinel as a COM pointer.
const STAGED_UAV_UNMAP_SENTINEL: *mut c_void = 1usize as *mut c_void;

/// Returns `true` when CPU-written UAV buffers (`is_uav && cpu_access == 1`) should be backed by
/// native `D3D12_HEAP_TYPE_DEFAULT | ALLOW_UNORDERED_ACCESS` VRAM plus a lazy persistent-mapped
/// `UPLOAD` staging companion copied via `UploadDmaRing` (`Q_COPY_0`) on `res_unmap`.
/// Strictly gated on hardware capability (`!g.caps.gpu_upload_heap_supported`, i.e. ReBAR=OFF)
/// plus default-OFF test hook `GTA6_TEST_NO_REBAR=1` for WARP Debug+GBV verification.
#[inline]
fn use_staged_default_uav(g: &device::NativeGpu) -> bool {
    if !g.caps.gpu_upload_heap_supported {
        return true;
    }
    static TEST_NO_REBAR: OnceLock<bool> = OnceLock::new();
    *TEST_NO_REBAR.get_or_init(|| {
        std::env::var("GTA6_TEST_NO_REBAR")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    })
}

/// Computes `(copy_off, copy_len)` for a `StagedDefaultUav` `res_unmap` DMA copy.
/// Uses explicit `[written_begin, written_end)` when valid; otherwise copies the logical
/// buffer `[0, size.min(alloc_size))` (never over-copying 64 KiB page padding).
#[inline]
fn compute_staged_uav_copy_range(
    size: u64,
    alloc_size: u64,
    written_begin: u64,
    written_end: u64,
) -> (u64, u64) {
    if written_end > written_begin && written_end <= alloc_size {
        (written_begin, written_end - written_begin)
    } else {
        (0, size.min(alloc_size))
    }
}

pub(crate) fn append_prof_up_uav_report(out: &mut String, nf: f64) {
    use std::fmt::Write as _;
    if let Some(mtx) = UP_UAV_PROF.get() {
        let map = mtx.lock();
        if !map.is_empty() {
            let mut live_cnt = 0usize;
            let mut live_bytes = 0u64;
            let mut grouped: FxHashMap<
                (u64, u16, u16, u16, u64, String),
                (usize, usize, u64, u64, u64, u64, u64, u64, u64, u64),
            > = FxHashMap::default();
            for e in map.values() {
                if !e.destroyed {
                    live_cnt += 1;
                    live_bytes += e.alloc_size;
                }
                let k = (
                    e.size,
                    e.elem_stride,
                    e.usage_flags,
                    e.mem_flags,
                    e.caller_rva,
                    e.caller_chain.clone(),
                );
                let g = grouped.entry(k).or_insert((0, 0, 0, 0, 0, 0, 0, 0, 0, 0));
                g.0 += 1;
                if !e.destroyed {
                    g.1 += 1;
                    g.2 += e.alloc_size;
                }
                g.3 += e.map_total;
                g.4 += e.map_in_win;
                g.5 += e.unmap_total;
                g.6 += e.unmap_in_win;
                g.7 += e.unmap_with_range;
                g.8 = g.8.max(e.max_extra_off);
                g.9 = g.9.max(e.max_written_end);
            }
            let mut rows: Vec<_> = grouped.into_iter().collect();
            rows.sort_by(|a, b| {
                b.1.2
                    .cmp(&a.1.2)
                    .then_with(|| b.1.4.cmp(&a.1.4))
                    .then_with(|| b.0.0.cmp(&a.0.0))
            });
            let staged_mode = device::try_gpu().is_some_and(use_staged_default_uav);
            let _ = writeln!(
                out,
                "\n  [2E] CPU-Write UAV Buffer (`DED_KIND_UP_UAV`) Census (total_created={}, live={live_cnt}, live_alloc={:.2} MiB, ReBAR={}, staged_vram={staged_mode}, dma_win={:.2} ops/f {:.2} MiB/f, dma_tot={} ops / {:.1} MiB, map_waits={}):",
                map.len(),
                live_bytes as f64 / 1048576.0,
                device::try_gpu().is_some_and(|g| g.caps.gpu_upload_heap_supported),
                STAGED_UAV_DMA_WIN_OPS.load(Ordering::Relaxed) as f64 / nf.max(1.0),
                STAGED_UAV_DMA_WIN_BYTES.load(Ordering::Relaxed) as f64 / (1048576.0 * nf.max(1.0)),
                STAGED_UAV_DMA_OPS.load(Ordering::Relaxed),
                STAGED_UAV_DMA_BYTES.load(Ordering::Relaxed) as f64 / 1048576.0,
                STAGED_UAV_MAP_WAITS.load(Ordering::Relaxed),
            );
            for (
                (sz, stride, u, m, crva, chain),
                (tot, live, lbytes, mtot, mwin, utot, uwin, urange, moff, mend),
            ) in rows.iter().take(40)
            {
                let _ = writeln!(
                    out,
                    "    - sz={sz:9}B stride={stride:4} u={u:#06x} m={m:#06x} | tot={tot:3} live={live:3} ({:6.2}MiB) | map={mtot:5}({:5.2}/f) unmap={utot:5}({:5.2}/f,rng={urange},max_off={moff},max_end={mend}) | caller=exe+{crva:#x} [{chain}]",
                    *lbytes as f64 / 1048576.0,
                    *mwin as f64 / nf.max(1.0),
                    *uwin as f64 / nf.max(1.0),
                );
            }
            let _ = writeln!(out);
        }
    }
    append_prof_up_class_a_report(out, nf);
}
const DED_KIND_UP: u8 = 5;

const DED_BUF_RECYCLE_MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
const DED_BUF_RECYCLE_MAX_TOTAL_BYTES: u64 = 24 * 1024 * 1024;

#[inline]
fn ded_buf_recycle_bucket_cap(size: u64) -> usize {
    if size <= 4096 {
        256
    } else if size <= 65536 {
        64
    } else {
        16
    }
}

#[inline]
fn ded_buf_wddm_bytes(size: u64) -> u64 {
    align_up(size.max(1), 65536)
}

struct RecycledDedBuf {
    res: ID3D12Resource,
    gpu_va: u64,
    mapped_cpu: u64,
}
unsafe impl Send for RecycledDedBuf {}

struct DedBufRecyclePool {
    buckets: FxHashMap<(u8, u64), Vec<RecycledDedBuf>>,
    total_bytes: u64,
}

static DED_BUF_RECYCLE_POOL: OnceLock<Mutex<DedBufRecyclePool>> = OnceLock::new();
static DED_BUF_RECYCLE_HITS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn ded_buf_recycle_pool() -> &'static Mutex<DedBufRecyclePool> {
    DED_BUF_RECYCLE_POOL.get_or_init(|| {
        Mutex::new(DedBufRecyclePool {
            buckets: FxHashMap::default(),
            total_bytes: 0,
        })
    })
}

fn acquire_recycled_ded_buf(kind: u8, size: u64) -> Option<(ID3D12Resource, u64, u64)> {
    if size > DED_BUF_RECYCLE_MAX_ENTRY_BYTES {
        return None;
    }
    let mut p = ded_buf_recycle_pool().lock();
    let v = p.buckets.get_mut(&(kind, size))?;
    let entry = v.pop()?;
    p.total_bytes = p.total_bytes.saturating_sub(ded_buf_wddm_bytes(size));
    DED_BUF_RECYCLE_HITS.fetch_add(1, Ordering::Relaxed);
    Some((entry.res, entry.gpu_va, entry.mapped_cpu))
}

/// Called by `retire::drop_ready` once all GPU queues + `RETIRE_FRAME_LAG` frames have completed.
/// Returns `Some(res)` to drop asynchronously if the pool is full or shutdown is active.
pub fn return_recycled_ded_buf(
    kind: u8,
    size: u64,
    res: ID3D12Resource,
    gpu_va: u64,
    mapped_cpu: u64,
) -> Option<ID3D12Resource> {
    if safety::is_submission_frozen()
        || size == 0
        || size > DED_BUF_RECYCLE_MAX_ENTRY_BYTES
        || mapped_cpu == 0
        || crate::mem_pressure::level() >= crate::mem_pressure::PressureLevel::Moderate
    {
        return Some(res);
    }
    let wddm_sz = ded_buf_wddm_bytes(size);
    let max_per_bucket = ded_buf_recycle_bucket_cap(size);
    let mut p = ded_buf_recycle_pool().lock();
    if p.total_bytes.saturating_add(wddm_sz) > DED_BUF_RECYCLE_MAX_TOTAL_BYTES {
        return Some(res);
    }
    let bucket = p.buckets.entry((kind, size)).or_default();
    if bucket.len() >= max_per_bucket {
        return Some(res);
    }
    bucket.push(RecycledDedBuf {
        res,
        gpu_va,
        mapped_cpu,
    });
    p.total_bytes += wddm_sz;
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BufClass {
    /// Class A / Streamed SRV-VB-IB: persistent-mapped GPU_UPLOAD (fallback UPLOAD), 256B aligned.
    UploadSlab { slab_idx: usize, slab_off: u64 },
    /// Class B (<= 16 MiB, pow2-256 stride): sub-allocated 64 MiB DEFAULT slab, 256B aligned.
    DefaultSlab { slab_idx: usize, slab_off: u64 },
    /// Class A (large or UAV/copy): dedicated persistent-mapped GPU_UPLOAD / UPLOAD.
    UploadDedicated { kind: u8 },
    /// Class C-PureReadback: dedicated persistent-mapped WB READBACK (`COPY_DEST` or custom WB).
    ReadbackDedicated { kind: u8 },
    /// Class B / C-Default: dedicated DEFAULT (with optional ALLOW_UNORDERED_ACCESS).
    DefaultDedicated { is_uav: bool },
    /// Non-ReBAR (`!gpu_upload_heap_supported`) CPU-written buffer (`is_uav` or Class-A `>= 16 KiB`):
    /// primary resource lives in native `DEFAULT` VRAM (`PlacedDefaultBufPool`); companion
    /// persistent-mapped `UPLOAD` staging is allocated lazily on first `res_map` (or eagerly when
    /// `init_data` is provided so partial future overwrites preserve initial bytes) and copied via
    /// batched `Q_COPY_0` DMA in `res_unmap`.
    StagedDefault { is_uav: bool },
    /// RenderGraph aliased placed DEFAULT buffer backed by a shared `ID3D12Heap`.
    PlacedRg,
    /// Global unified `BIG0` (`CUSTOM(WRITE_BACK, L0) | UAV`) owned by `big0::BIG0`.
    Big0Unified,
}

struct DefaultSlab {
    res: Option<ID3D12Resource>,
    res_raw: usize,
    fast_slot: Option<usize>,
    gpu_va: u64,
    usable: u64,
    cursor: u64,
    used_bytes: u64,
    class_tag: u8,
    free_list: Vec<(u64, u64)>,
    sys_raw_srv_rel: u16,
}
unsafe impl Send for DefaultSlab {}

struct FastSlabSlot {
    gpu_start: AtomicU64,
    gpu_end: AtomicU64,
    cpu_start: AtomicU64,
    cpu_end: AtomicU64,
    res_raw: AtomicUsize,
}

impl FastSlabSlot {
    const fn new() -> Self {
        Self {
            gpu_start: AtomicU64::new(0),
            gpu_end: AtomicU64::new(0),
            cpu_start: AtomicU64::new(0),
            cpu_end: AtomicU64::new(0),
            res_raw: AtomicUsize::new(0),
        }
    }
}

static FAST_SLABS: [FastSlabSlot; MAX_FAST_SLABS] = [const { FastSlabSlot::new() }; MAX_FAST_SLABS];
static FAST_SLAB_COUNT: AtomicUsize = AtomicUsize::new(0);
static FAST_SLAB_REG_LOCK: Mutex<()> = Mutex::new(());

fn register_fast_slab(
    gpu_start: u64,
    gpu_end: u64,
    cpu_start: u64,
    cpu_end: u64,
    res_raw: usize,
) -> Option<usize> {
    let _g = FAST_SLAB_REG_LOCK.lock();
    let n = FAST_SLAB_COUNT.load(Ordering::Relaxed);
    for i in 0..n {
        let s = &FAST_SLABS[i];
        if s.res_raw.load(Ordering::Acquire) == 0 {
            s.gpu_start.store(gpu_start, Ordering::Relaxed);
            s.gpu_end.store(gpu_end, Ordering::Relaxed);
            s.cpu_start.store(cpu_start, Ordering::Relaxed);
            s.cpu_end.store(cpu_end, Ordering::Relaxed);
            s.res_raw.store(res_raw, Ordering::Release);
            return Some(i);
        }
    }
    if n < MAX_FAST_SLABS {
        let s = &FAST_SLABS[n];
        s.gpu_start.store(gpu_start, Ordering::Relaxed);
        s.gpu_end.store(gpu_end, Ordering::Relaxed);
        s.cpu_start.store(cpu_start, Ordering::Relaxed);
        s.cpu_end.store(cpu_end, Ordering::Relaxed);
        s.res_raw.store(res_raw, Ordering::Release);
        FAST_SLAB_COUNT.store(n + 1, Ordering::Release);
        return Some(n);
    }
    None
}

fn unregister_fast_slab(slot_opt: Option<usize>, expected_res_raw: usize) {
    let Some(idx) = slot_opt else { return };
    if idx >= MAX_FAST_SLABS || expected_res_raw == 0 {
        return;
    }
    let _g = FAST_SLAB_REG_LOCK.lock();
    let s = &FAST_SLABS[idx];
    if s.res_raw.load(Ordering::Relaxed) == expected_res_raw {
        s.res_raw.store(0, Ordering::Release);
        s.gpu_start.store(0, Ordering::Relaxed);
        s.gpu_end.store(0, Ordering::Relaxed);
        s.cpu_start.store(0, Ordering::Relaxed);
        s.cpu_end.store(0, Ordering::Relaxed);
    }
    drop(_g);
    crate::descriptors::release_sys_raw_srvs_for_res(expected_res_raw);
}

#[inline]
pub fn is_slab_res_raw(res_raw: usize) -> bool {
    if res_raw == 0 {
        return false;
    }
    let n = FAST_SLAB_COUNT.load(Ordering::Acquire);
    for i in 0..n {
        if FAST_SLABS[i].res_raw.load(Ordering::Acquire) == res_raw {
            return true;
        }
    }
    false
}

#[inline]
pub fn slab_res_width_fast(res_raw: usize) -> Option<u64> {
    if res_raw == 0 {
        return None;
    }
    let n = FAST_SLAB_COUNT.load(Ordering::Acquire);
    for i in 0..n {
        let s = &FAST_SLABS[i];
        if s.res_raw.load(Ordering::Acquire) == res_raw {
            let gs = s.gpu_start.load(Ordering::Relaxed);
            let ge = s.gpu_end.load(Ordering::Relaxed);
            let w = ge.saturating_sub(gs);
            if w > 0 && s.res_raw.load(Ordering::Acquire) == res_raw {
                return Some(w);
            }
        }
    }
    None
}

/// Lock-free check whether `va` is a D3D12 GPU virtual address inside a `DefaultSlab` / `UploadSlab`
/// (never a valid Windows CPU virtual address!).
#[inline]
fn is_slab_gpu_va(va: u64) -> bool {
    if va < 0x10000 {
        return false;
    }
    let n = FAST_SLAB_COUNT.load(Ordering::Acquire);
    for i in 0..n {
        let s = &FAST_SLABS[i];
        if s.res_raw.load(Ordering::Acquire) == 0 {
            continue;
        }
        let gs = s.gpu_start.load(Ordering::Relaxed);
        let ge = s.gpu_end.load(Ordering::Relaxed);
        if va >= gs && va < ge {
            return true;
        }
    }
    false
}

/// Diagnostic-only check (`GTA6_DIAG_HANG=1`) whether `va` belongs to any live native buffer,
/// slab, BIG0 region, or RenderGraph placed buffer.
pub(crate) fn is_known_gpu_va(va: u64) -> bool {
    if va < 0x10000 {
        return false;
    }
    if is_slab_gpu_va(va) {
        return true;
    }
    if let Some(b) = crate::big0::state() {
        let bs = b.gpu_va;
        if va >= bs && va < bs.saturating_add(b.gpu_total_sz) {
            return true;
        }
    }
    registry().read().lookup_gpu(va).is_some()
}

const SYS_RAW_SRV_TLS_SLOTS: usize = 1024;

struct SysRawSrvTlsCache {
    epoch: u64,
    slots: [(usize, u64, u16); SYS_RAW_SRV_TLS_SLOTS],
}

impl SysRawSrvTlsCache {
    const fn new() -> Self {
        Self {
            epoch: 0,
            slots: [(0, 0, 0); SYS_RAW_SRV_TLS_SLOTS],
        }
    }

    #[inline]
    fn slot_idx(buf_key: usize) -> usize {
        ((buf_key >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize)
            >> (usize::BITS - 10))
            & (SYS_RAW_SRV_TLS_SLOTS - 1)
    }

    #[inline]
    fn get(&mut self, cur_epoch: u64, buf_key: usize, gpu_va: u64) -> Option<u16> {
        if self.epoch != cur_epoch {
            self.slots.fill((0, 0, 0));
            self.epoch = cur_epoch;
            return None;
        }
        let (k, va, rel) = self.slots[Self::slot_idx(buf_key)];
        if k == buf_key && va == gpu_va && rel != 0 {
            Some(rel)
        } else {
            None
        }
    }

    #[inline]
    fn put(&mut self, cur_epoch: u64, buf_key: usize, gpu_va: u64, rel: u16) {
        if self.epoch != cur_epoch {
            self.slots.fill((0, 0, 0));
            self.epoch = cur_epoch;
        }
        self.slots[Self::slot_idx(buf_key)] = (buf_key, gpu_va, rel);
    }
}

thread_local! {
    static TLS_SYS_RAW_SRV_CACHE: std::cell::RefCell<SysRawSrvTlsCache> =
        const { std::cell::RefCell::new(SysRawSrvTlsCache::new()) };
}

/// Returns the pre-assigned 1-based system-tail `RAW` SRV index (`1..=2048`, `0` if none)
/// directly from the native `sga::Buffer` object metadata (keyed by CPU `buf_ptr`, ZERO GPU-VA scan).
/// Uses a generation-validated thread-local cache keyed on `(buf_ptr, gpu_va, sys_raw_srv_release_gen)`
/// so hot `REC_WRK` loops (`bvh_record_set_vb_buf`, `bvh_geom_from_drawable`) never contend on
/// `REGISTRY.read()` against streaming `buf_init`/`buf_destroy` writes.
pub(crate) fn sys_raw_srv_rel_for_buf_obj(buf_ptr: *const u8) -> u16 {
    if buf_ptr.is_null() {
        return 0;
    }
    let buf_key = buf_ptr as usize;
    let uflags = unsafe { *(buf_ptr.add(0x0e) as *const u16) };
    let gpu_va = if (uflags & 4) == 0 {
        unsafe { *(buf_ptr.add(0x38) as *const u64) }
    } else {
        0
    };
    let cur_gen = crate::descriptors::sys_raw_srv_release_gen();
    if gpu_va != 0 {
        let hit = TLS_SYS_RAW_SRV_CACHE.with(|c| c.borrow_mut().get(cur_gen, buf_key, gpu_va));
        if let Some(rel) = hit {
            return rel;
        }
    }
    let meta_opt = registry().read().by_buf.get(&buf_key).cloned();
    let Some(meta) = meta_opt else {
        return 0;
    };
    let mut rel = meta.sys_raw_srv_rel.load(Ordering::Acquire);
    if rel == 0 {
        let (base_gpu_va, width) = match meta.class {
            BufClass::UploadSlab { slab_off, .. } => {
                (meta.gpu_va.saturating_sub(slab_off), UPLOAD_SLAB_SIZE)
            }
            BufClass::DefaultSlab { slab_off, .. } => {
                (meta.gpu_va.saturating_sub(slab_off), DEFAULT_SLAB_SIZE)
            }
            _ => (meta.gpu_va, meta.alloc_size),
        };
        let new_rel =
            crate::descriptors::alloc_whole_res_sys_raw_srv_rel(meta.res_raw, base_gpu_va, width);
        if new_rel != 0 {
            meta.sys_raw_srv_rel.store(new_rel, Ordering::Release);
            rel = new_rel;
        }
    }
    if rel != 0 && gpu_va != 0 && meta.gpu_va == gpu_va {
        TLS_SYS_RAW_SRV_CACHE.with(|c| c.borrow_mut().put(cur_gen, buf_key, gpu_va, rel));
    }
    rel
}

struct StagedUavState {
    staging: OnceLock<Option<(ID3D12Resource, u64)>>,
    last_copy_fv: AtomicU64,
    /// `safety::completed_present_seq()` recorded on the previous `res_unmap` (or `init_data` seed),
    /// or `STAGED_UNMAP_NEVER` before this buffer has ever been populated.
    last_unmap_present_seq: AtomicU64,
    /// Set when `sga::DynamicBuffer::Map` (`0x05121597`) mapped this buffer on the Update thread
    /// (1 frame ahead of Render Thread).
    is_update_thread: AtomicBool,
}
unsafe impl Send for StagedUavState {}
unsafe impl Sync for StagedUavState {}

impl StagedUavState {
    fn new() -> Self {
        Self {
            staging: OnceLock::new(),
            last_copy_fv: AtomicU64::new(0),
            last_unmap_present_seq: AtomicU64::new(STAGED_UNMAP_NEVER),
            is_update_thread: AtomicBool::new(false),
        }
    }
}

pub(crate) struct NativeBufferMeta {
    buf_obj: usize,
    res: ID3D12Resource,
    res_raw: usize,
    class: BufClass,
    size: u64,
    alloc_size: u64,
    gpu_va: u64,
    mapped_cpu: u64, // non-zero for persistent-mapped Upload / Readback
    external_ptr: u64,
    usage_flags: u16,
    mem_flags: u16,
    backing_heap: Option<Arc<ID3D12Heap>>,
    sys_raw_srv_rel: AtomicU16,
    staged_uav: Option<Arc<StagedUavState>>,
}
unsafe impl Send for NativeBufferMeta {}
unsafe impl Sync for NativeBufferMeta {}

struct UploadSlab {
    res: Option<ID3D12Resource>,
    res_raw: usize,
    fast_slot: Option<usize>,
    cpu_base: u64,
    gpu_va: u64,
    size: u64,
    cursor: u64,
    used_bytes: u64,
    free_list: Vec<(u64, u64)>, // (offset, size)
    sys_raw_srv_rel: u16,
}
unsafe impl Send for UploadSlab {}

#[derive(Clone)]
struct GpuRange {
    gpu_start: u64,
    gpu_end: u64,
    res_raw: usize,
}

static EXT_BUF_COUNT: AtomicUsize = AtomicUsize::new(0);
/// External buffers `<= 256 KiB` live in `ext_small_by_va` (strictly bounded `256 KiB` BTreeMap
/// scan window with inline `ext_end` -> zero `by_buf` lookups during `detach_va_unmap_batch`);
/// rare larger buffers (`> 256 KiB`) live in `ext_large` so a single multi-MiB buffer never
/// widens the BTreeMap scan window across thousands of unrelated entries.
const EXT_SMALL_MAX_BYTES: u64 = 256 * 1024;

struct Registry {
    by_buf: HashMap<usize, Arc<NativeBufferMeta>>,
    gpu_ranges: Vec<GpuRange>,          // sorted by gpu_start
    max_gpu_span: u64,                  // max (gpu_end - gpu_start) for overlapping PlacedRg scans
    cpu_ranges: Vec<(u64, u64)>,        // sorted persistent-mapped CPU ranges for FreeMemory guard
    ext_small_by_va: BTreeMap<u64, Vec<(usize, u64)>>, // ext_ptr -> [(buf_key, ext_end)] for size <= 256 KiB
    ext_large: HashMap<usize, (u64, u64)>,             // buf_key -> (ext_start, ext_end) for size > 256 KiB
}

impl Registry {
    fn new() -> Self {
        Self {
            by_buf: HashMap::with_capacity(4096),
            gpu_ranges: Vec::with_capacity(2048),
            max_gpu_span: 0,
            cpu_ranges: Vec::with_capacity(512),
            ext_small_by_va: BTreeMap::new(),
            ext_large: HashMap::with_capacity(64),
        }
    }

    fn insert_ext_buf(&mut self, ext_ptr: u64, size: u64, buf_key: usize) {
        if ext_ptr == 0 {
            return;
        }
        let sz = size.max(1);
        let ext_end = ext_ptr.saturating_add(sz);
        if sz <= EXT_SMALL_MAX_BYTES {
            self.ext_small_by_va
                .entry(ext_ptr)
                .or_default()
                .push((buf_key, ext_end));
        } else {
            self.ext_large.insert(buf_key, (ext_ptr, ext_end));
        }
        EXT_BUF_COUNT.fetch_add(1, Ordering::Release);
    }

    fn remove_ext_buf(&mut self, ext_ptr: u64, buf_key: usize) {
        if ext_ptr == 0 {
            return;
        }
        let mut removed = self.ext_large.remove(&buf_key).is_some();
        if !removed {
            if let std::collections::btree_map::Entry::Occupied(mut e) =
                self.ext_small_by_va.entry(ext_ptr)
            {
                let v = e.get_mut();
                if let Some(pos) = v.iter().position(|&(k, _)| k == buf_key) {
                    v.swap_remove(pos);
                    removed = true;
                }
                if v.is_empty() {
                    e.remove();
                }
            }
        }
        if removed {
            EXT_BUF_COUNT.fetch_sub(1, Ordering::Release);
        }
    }

    fn insert_gpu_range(&mut self, r: GpuRange) {
        let span = r.gpu_end.saturating_sub(r.gpu_start);
        if span > self.max_gpu_span {
            self.max_gpu_span = span;
        }
        let pos = self.gpu_ranges.partition_point(|x| x.gpu_start < r.gpu_start);
        self.gpu_ranges.insert(pos, r);
    }

    fn remove_gpu_range(&mut self, gpu_start: u64, res_raw: usize) {
        let pos = self.gpu_ranges.partition_point(|x| x.gpu_start < gpu_start);
        let mut i = pos;
        while i < self.gpu_ranges.len() && self.gpu_ranges[i].gpu_start == gpu_start {
            if self.gpu_ranges[i].res_raw == res_raw {
                self.gpu_ranges.remove(i);
                crate::descriptors::release_sys_raw_srvs_for_res(res_raw);
                return;
            }
            i += 1;
        }
    }

    fn insert_cpu_range(&mut self, start: u64, end: u64) {
        if start == 0 || end <= start {
            return;
        }
        let pos = self.cpu_ranges.partition_point(|&(s, _)| s < start);
        self.cpu_ranges.insert(pos, (start, end));
    }

    fn remove_cpu_range(&mut self, start: u64, end: u64) {
        let pos = self.cpu_ranges.partition_point(|&(s, _)| s < start);
        if pos < self.cpu_ranges.len() && self.cpu_ranges[pos] == (start, end) {
            self.cpu_ranges.remove(pos);
        }
    }

    fn lookup_gpu(&self, va: u64) -> Option<&GpuRange> {
        let idx = self.gpu_ranges.partition_point(|x| x.gpu_start <= va);
        let max_span = self.max_gpu_span;
        for r in self.gpu_ranges[..idx].iter().rev() {
            if va < r.gpu_end {
                return Some(r);
            }
            if va.saturating_sub(r.gpu_start) >= max_span {
                break;
            }
        }
        None
    }

    fn contains_cpu(&self, ptr: u64) -> bool {
        let idx = self.cpu_ranges.partition_point(|&(s, _)| s <= ptr);
        if idx > 0 {
            let (s, e) = self.cpu_ranges[idx - 1];
            if ptr >= s && ptr < e {
                return true;
            }
        }
        false
    }
}

const BUF_UPLOAD_SLOTS: usize = 4;
const BUF_UPLOAD_SLOT_BYTES: u64 = 8 * 1024 * 1024;
const BUF_UPLOAD_MAX_OPS: u32 = 1024;

struct UploadDmaSlot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    list4: Option<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList4>,
    diag_seg_id: u32,
    staging: ID3D12Resource,
    staging_cpu: *mut u8,
    pending_fv: u64,
    active_writers: u32,
    keep_alive: Vec<ID3D12Resource>,
    /// Elementwise max of already-signaled GPU reader-queue fences that `Q_COPY_0` must `Wait` on
    /// before executing this batch's `StagedDefault` `CopyBufferRegion`s.
    wait_fvs: safety::AllQueueFvs,
    has_wait_fvs: bool,
    /// `StagedDefault` buffers whose copies were recorded into this open batch; stamped with the
    /// exact `completed_present_seq()` when `flush_open_batch` runs on `SubmissionThread`.
    staged_flush_targets: Vec<Arc<StagedUavState>>,
}

struct UploadDmaRing {
    fence: ID3D12Fence,
    event: HANDLE,
    next_fv: u64,
    last_fv: u64,
    slots: Vec<UploadDmaSlot>,
    cursor: usize,
    open_slot: Option<usize>,
    open_off: u64,
    open_ops: u32,
}
unsafe impl Send for UploadDmaRing {}

static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();
static UPLOAD_SLABS: OnceLock<Mutex<Vec<UploadSlab>>> = OnceLock::new();
static DEFAULT_SLABS: OnceLock<Mutex<Vec<DefaultSlab>>> = OnceLock::new();
static UPLOAD_DMA: OnceLock<Mutex<Option<UploadDmaRing>>> = OnceLock::new();
static UPLOAD_DMA_CV: Condvar = Condvar::new();
static BUF_UPLOAD_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static BUF_UPLOAD_HAS_OPEN: AtomicBool = AtomicBool::new(false);
static BUF_UPLOAD_LAST_FV: AtomicU64 = AtomicU64::new(0);
static CNT_UPLOAD_OPS: AtomicU64 = AtomicU64::new(0);
static CNT_UPLOAD_BATCHES: AtomicU64 = AtomicU64::new(0);

// Diagnostic telemetry counters
static CNT_CLASS_A: AtomicU64 = AtomicU64::new(0);
static CNT_CLASS_B: AtomicU64 = AtomicU64::new(0);
static CNT_CLASS_UAV: AtomicU64 = AtomicU64::new(0);
static CNT_CLASS_RB: AtomicU64 = AtomicU64::new(0);
static CNT_QH_TS: AtomicU64 = AtomicU64::new(0);
static CNT_QH_OTHER: AtomicU64 = AtomicU64::new(0);
static CNT_EXT_PTR: AtomicU64 = AtomicU64::new(0);
static CNT_MAP_READ: AtomicU64 = AtomicU64::new(0);
static CNT_MAP_WRITE: AtomicU64 = AtomicU64::new(0);
static CNT_DESTROY: AtomicU64 = AtomicU64::new(0);
static BUF_DESTROY_GEN: AtomicU64 = AtomicU64::new(1);

#[inline]
pub fn destroy_gen() -> u64 {
    BUF_DESTROY_GEN.load(Ordering::Acquire)
}
static HIST_MAP: OnceLock<Mutex<HashMap<(u16, u16, u8, u8), u64>>> = OnceLock::new();

static LIVE_UPLOAD_SLAB_TOTAL_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_UPLOAD_SLAB_USED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_UPLOAD_DED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_READBACK_DED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_UPLOAD_DMA_RING_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_DEFAULT_SLAB_TOTAL_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_DEFAULT_SLAB_USED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_DEFAULT_DED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_BUF_COUNT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Default)]
pub struct BufferMemBreakdown {
    pub upload_slab_total_bytes: u64,
    pub upload_slab_used_bytes: u64,
    pub upload_ded_bytes: u64,
    pub readback_ded_bytes: u64,
    pub upload_dma_ring_bytes: u64,
    pub default_slab_total_bytes: u64,
    pub default_slab_used_bytes: u64,
    pub default_ded_bytes: u64,
    pub placed_buf_heap_bytes: u64,
    pub placed_buf_idle_heap_bytes: u64,
    pub spare_buf_heap_bytes: u64,
    pub live_buf_count: u64,
}

#[inline]
pub fn mem_breakdown() -> BufferMemBreakdown {
    BufferMemBreakdown {
        upload_slab_total_bytes: LIVE_UPLOAD_SLAB_TOTAL_BYTES.load(Ordering::Relaxed),
        upload_slab_used_bytes: LIVE_UPLOAD_SLAB_USED_BYTES.load(Ordering::Relaxed),
        upload_ded_bytes: LIVE_UPLOAD_DED_BYTES.load(Ordering::Relaxed),
        readback_ded_bytes: LIVE_READBACK_DED_BYTES.load(Ordering::Relaxed),
        upload_dma_ring_bytes: LIVE_UPLOAD_DMA_RING_BYTES.load(Ordering::Relaxed),
        default_slab_total_bytes: LIVE_DEFAULT_SLAB_TOTAL_BYTES.load(Ordering::Relaxed),
        default_slab_used_bytes: LIVE_DEFAULT_SLAB_USED_BYTES.load(Ordering::Relaxed),
        default_ded_bytes: LIVE_DEFAULT_DED_BYTES.load(Ordering::Relaxed),
        placed_buf_heap_bytes: PLACED_BUF_HEAPS.load(Ordering::Relaxed) * PLACED_BUF_HEAP_BYTES,
        placed_buf_idle_heap_bytes: PLACED_BUF_IDLE_HEAPS.load(Ordering::Relaxed) * PLACED_BUF_HEAP_BYTES,
        spare_buf_heap_bytes: SPARE_BUF_HEAP_BYTES.load(Ordering::Relaxed),
        live_buf_count: LIVE_BUF_COUNT.load(Ordering::Relaxed),
    }
}

#[inline]
pub fn spare_buf_heap_fail_count() -> u64 {
    SPARE_BUF_HEAP_FAIL.load(Ordering::Relaxed)
}

#[inline]
fn registry() -> &'static RwLock<Registry> {
    REGISTRY.get_or_init(|| RwLock::new(Registry::new()))
}

#[inline]
fn upload_slabs() -> &'static Mutex<Vec<UploadSlab>> {
    UPLOAD_SLABS.get_or_init(|| Mutex::new(Vec::with_capacity(16)))
}

#[inline]
fn default_slabs() -> &'static Mutex<Vec<DefaultSlab>> {
    DEFAULT_SLABS.get_or_init(|| Mutex::new(Vec::with_capacity(16)))
}

#[inline]
fn align_up(v: u64, a: u64) -> u64 {
    (v.saturating_add(a - 1)) & !(a - 1)
}

fn create_d3d_buffer_with_heap(
    dev: &ID3D12Device,
    size: u64,
    heap: &D3D12_HEAP_PROPERTIES,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
    name: Option<&str>,
    debug_enabled: bool,
) -> Result<ID3D12Resource, String> {
    create_d3d_buffer_with_heap_cat(
        dev,
        size,
        heap,
        flags,
        initial_state,
        name,
        debug_enabled,
        crate::vram_ledger::Cat::BufDed,
    )
}

fn create_d3d_buffer_with_heap_cat(
    dev: &ID3D12Device,
    size: u64,
    heap: &D3D12_HEAP_PROPERTIES,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
    name: Option<&str>,
    debug_enabled: bool,
    cat: crate::vram_ledger::Cat,
) -> Result<ID3D12Resource, String> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(
            heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            initial_state,
            None,
            &mut res,
        )
        .map_err(|e| format!("CreateCommittedResource({size}B, heap={:?}) failed: {e:?}", heap.Type))?;
    }
    let r = res.ok_or_else(|| "CreateCommittedResource returned null".to_string())?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(dev, &r, heap, flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(dev, &r, cat);
    }
    if debug_enabled {
        let auto_name;
        let label = match name {
            Some(n) => n,
            None => {
                auto_name = format!(
                    "BufDed_{}B_h{}_fl{:#x}_st{:#x}",
                    size, heap.Type.0, flags.0, initial_state.0
                );
                &auto_name
            }
        };
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = r.SetName(PCWSTR(wide.as_ptr()));
        }
    }
    Ok(r)
}

fn create_d3d_buffer(
    dev: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
    name: Option<&str>,
    debug_enabled: bool,
) -> Result<ID3D12Resource, String> {
    create_d3d_buffer_cat(
        dev,
        size,
        heap_type,
        flags,
        initial_state,
        name,
        debug_enabled,
        crate::vram_ledger::Cat::BufDed,
    )
}

fn create_d3d_buffer_cat(
    dev: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
    name: Option<&str>,
    debug_enabled: bool,
    cat: crate::vram_ledger::Cat,
) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    create_d3d_buffer_with_heap_cat(dev, size, &heap, flags, initial_state, name, debug_enabled, cat)
}

// =============================================================================
// Native 64 MiB Placed DEFAULT Buffer Heap Pool (`CreatePlacedResource2`)
// Eliminates per-buffer `CreateCommittedResource` WDDM paging waits for
// standalone `DEFAULT` / `UAV` / `COPY_SRC|SRV` buffers `<= 16 MiB`.
// =============================================================================

const PLACED_BUF_HEAP_BLOCKS: u32 = 256; // 256 * 64 KiB = 16 MiB per heap
const PLACED_BUF_HEAP_BYTES: u64 = (PLACED_BUF_HEAP_BLOCKS as u64) * 65536;
const PLACED_BUF_HEAP_WORDS: usize = (PLACED_BUF_HEAP_BLOCKS as usize) / 64; // 4 * u64
const PLACED_BUF_MAX_ALLOC: u64 = 4 * 1024 * 1024;

struct PlacedBufHeapChunk {
    heap: Option<ID3D12Heap>,
    used_bm: [u64; PLACED_BUF_HEAP_WORDS],
    free_blocks: u32,
}

struct PlacedDefaultBufPool {
    chunks: Vec<PlacedBufHeapChunk>,
}
unsafe impl Send for PlacedDefaultBufPool {}

static PLACED_DEFAULT_BUF_POOL: OnceLock<Mutex<PlacedDefaultBufPool>> = OnceLock::new();
static PLACED_BUF_ALLOC_BY_RAW: OnceLock<Mutex<FxHashMap<usize, (usize, u32, u32)>>> =
    OnceLock::new();
static PLACED_BUF_LIVE_COUNT: AtomicU64 = AtomicU64::new(0);
static PLACED_BUF_HEAPS: AtomicU64 = AtomicU64::new(0);
static PLACED_BUF_IDLE_HEAPS: AtomicU64 = AtomicU64::new(0);
static SPARE_BUF_HEAP_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARE_BUF_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);

#[inline]
fn placed_default_buf_pool() -> &'static Mutex<PlacedDefaultBufPool> {
    PLACED_DEFAULT_BUF_POOL
        .get_or_init(|| Mutex::new(PlacedDefaultBufPool { chunks: Vec::new() }))
}

#[inline]
fn placed_buf_alloc_by_raw() -> &'static Mutex<FxHashMap<usize, (usize, u32, u32)>> {
    PLACED_BUF_ALLOC_BY_RAW.get_or_init(|| Mutex::new(FxHashMap::default()))
}

impl PlacedBufHeapChunk {
    #[inline]
    fn set_range(&mut self, start: u32, count: u32, used: bool) {
        for b in start..start + count {
            let w = (b / 64) as usize;
            let bit = 1u64 << (b & 63);
            if used {
                self.used_bm[w] |= bit;
            } else {
                self.used_bm[w] &= !bit;
            }
        }
        if used {
            self.free_blocks = self.free_blocks.saturating_sub(count);
        } else {
            self.free_blocks = self.free_blocks.saturating_add(count);
        }
    }

    fn find_and_alloc(&mut self, need: u32) -> Option<u32> {
        if self.free_blocks < need || need == 0 || need > PLACED_BUF_HEAP_BLOCKS {
            return None;
        }
        if need == 1 {
            for (wi, &word) in self.used_bm.iter().enumerate() {
                if word != u64::MAX {
                    let bit = (!word).trailing_zeros();
                    let blk = (wi as u32) * 64 + bit;
                    self.set_range(blk, 1, true);
                    return Some(blk);
                }
            }
            return None;
        }
        let mut run_start = 0u32;
        let mut run_len = 0u32;
        for wi in 0..PLACED_BUF_HEAP_WORDS {
            let word = self.used_bm[wi];
            if word == u64::MAX {
                run_len = 0;
                continue;
            }
            if word == 0 {
                if run_len == 0 {
                    run_start = (wi as u32) * 64;
                }
                run_len += 64;
                if run_len >= need {
                    self.set_range(run_start, need, true);
                    return Some(run_start);
                }
                continue;
            }
            let base = (wi as u32) * 64;
            for bit in 0..64u32 {
                if (word & (1u64 << bit)) == 0 {
                    if run_len == 0 {
                        run_start = base + bit;
                    }
                    run_len += 1;
                    if run_len >= need {
                        self.set_range(run_start, need, true);
                        return Some(run_start);
                    }
                } else {
                    run_len = 0;
                }
            }
        }
        None
    }
}

impl PlacedDefaultBufPool {
    fn try_alloc_existing(&mut self, need_blocks: u32) -> Option<(usize, ID3D12Heap, u32)> {
        if need_blocks == 0 || need_blocks > PLACED_BUF_HEAP_BLOCKS {
            return None;
        }
        let mut order: Vec<(u32, usize)> = self
            .chunks
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                (c.heap.is_some() && c.free_blocks >= need_blocks).then_some((c.free_blocks, i))
            })
            .collect();
        order.sort_unstable_by_key(|&(fb, _)| fb);
        for (_, idx) in order {
            let chunk = &mut self.chunks[idx];
            let was_idle = chunk.free_blocks == PLACED_BUF_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    let _ = PLACED_BUF_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((idx, h.clone(), start));
            }
        }
        None
    }

    fn insert_new_heap(&mut self, heap: ID3D12Heap, need_blocks: u32) -> (usize, ID3D12Heap, u32) {
        let mut chunk = PlacedBufHeapChunk {
            heap: Some(heap.clone()),
            used_bm: [0u64; PLACED_BUF_HEAP_WORDS],
            free_blocks: PLACED_BUF_HEAP_BLOCKS,
        };
        chunk.set_range(0, need_blocks, true);
        if let Some(reuse_idx) = self.chunks.iter().position(|c| c.heap.is_none()) {
            self.chunks[reuse_idx] = chunk;
            (reuse_idx, heap, 0)
        } else {
            let idx = self.chunks.len();
            self.chunks.push(chunk);
            (idx, heap, 0)
        }
    }

    fn free_blocks(&mut self, heap_idx: usize, start_block: u32, count: u32) -> Option<ID3D12Heap> {
        if let Some(chunk) = self.chunks.get_mut(heap_idx) {
            if chunk.heap.is_none() {
                return None;
            }
            let was_idle = chunk.free_blocks == PLACED_BUF_HEAP_BLOCKS;
            chunk.set_range(start_block, count, false);
            if !was_idle && chunk.free_blocks == PLACED_BUF_HEAP_BLOCKS {
                let keep_idle = if crate::mem_pressure::level()
                    >= crate::mem_pressure::PressureLevel::Moderate
                {
                    0
                } else {
                    1
                };
                if PLACED_BUF_IDLE_HEAPS.load(Ordering::Relaxed) >= keep_idle {
                    let old = chunk.heap.take();
                    let _ = PLACED_BUF_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    return old;
                } else {
                    PLACED_BUF_IDLE_HEAPS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        None
    }
}

static SPARE_PLACED_BUF_HEAP: OnceLock<Mutex<Option<ID3D12Heap>>> = OnceLock::new();
static SPARE_BUF_HEAP_BUILDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn spare_placed_buf_heap_slot() -> &'static Mutex<Option<ID3D12Heap>> {
    SPARE_PLACED_BUF_HEAP.get_or_init(|| Mutex::new(None))
}

fn create_placed_buf_heap_64m(device: &ID3D12Device) -> Option<ID3D12Heap> {
    let bytes = (PLACED_BUF_HEAP_BLOCKS as u64) * 65536;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: bytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 65536,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap_opt: Option<ID3D12Heap> = None;
    let t_hp = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    let res = unsafe { device.CreateHeap(&desc, &mut heap_opt) };
    if let Some(t0) = t_hp {
        let us = t0.elapsed().as_micros() as u64;
        crate::stutter::note_heap_new(us);
        crate::profile::lowframe_note_slow("buf_placed_create_heap", us, bytes);
    }
    match res {
        Ok(()) => heap_opt,
        Err(e) => {
            crate::diag_vram_fail::on_placed_buf_heap_fail(e.code().0, bytes);
            None
        }
    }
}

fn maybe_replenish_spare_placed_buf_heap() {
    if safety::is_submission_frozen()
        || PLACED_BUF_IDLE_HEAPS.load(Ordering::Relaxed) > 0
        || crate::mem_pressure::level() != crate::mem_pressure::PressureLevel::Normal
        || crate::dxr::dxgi_over_budget()
        || device::gpu().is_none_or(|g| {
            g.caps.is_warp
                || unsafe { g.adapter.GetDesc1().ok() }
                    .is_some_and(|d| (d.DedicatedVideoMemory as u64) < 12 * 1024 * 1024 * 1024)
        })
        || spare_placed_buf_heap_slot().lock().is_some()
    {
        return;
    }
    if SPARE_BUF_HEAP_BUILDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("native-buf-spare-heap".into())
        .spawn(|| {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            if !safety::is_submission_frozen()
                && crate::mem_pressure::level() == crate::mem_pressure::PressureLevel::Normal
            {
                if let Some(g) = device::gpu() {
                    if let Some(h) = create_placed_buf_heap_64m(&g.device) {
                        if crate::vram_ledger::enabled() {
                            crate::vram_ledger::track_heap(&h, crate::vram_ledger::Cat::BufSlab);
                        }
                        let mut slot = spare_placed_buf_heap_slot().lock();
                        if slot.is_none()
                            && !safety::is_submission_frozen()
                            && crate::mem_pressure::level()
                                == crate::mem_pressure::PressureLevel::Normal
                        {
                            *slot = Some(h);
                            SPARE_BUF_HEAP_BYTES.store(PLACED_BUF_HEAP_BYTES, Ordering::Relaxed);
                        }
                    } else {
                        SPARE_BUF_HEAP_FAIL.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            SPARE_BUF_HEAP_BUILDING.store(false, Ordering::Release);
        });
}

fn alloc_placed_buf_blocks(
    device: &ID3D12Device,
    need_blocks: u32,
) -> Option<(usize, ID3D12Heap, u32)> {
    if need_blocks == 0 || need_blocks > PLACED_BUF_HEAP_BLOCKS {
        return None;
    }
    if let Some(hit) = placed_default_buf_pool().lock().try_alloc_existing(need_blocks) {
        if PLACED_BUF_IDLE_HEAPS.load(Ordering::Relaxed) == 0
            && SPARE_BUF_HEAP_BYTES.load(Ordering::Relaxed) == 0
        {
            maybe_replenish_spare_placed_buf_heap();
        }
        return Some(hit);
    }
    let spare = {
        let mut slot = spare_placed_buf_heap_slot().lock();
        let taken = slot.take();
        if taken.is_some() {
            SPARE_BUF_HEAP_BYTES.store(0, Ordering::Relaxed);
        }
        taken
    };
    maybe_replenish_spare_placed_buf_heap();
    let heap = match spare {
        Some(h) => h,
        None => {
            let h = create_placed_buf_heap_64m(device)?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_heap(&h, crate::vram_ledger::Cat::BufSlab);
            }
            h
        }
    };
    let hc = PLACED_BUF_HEAPS.fetch_add(1, Ordering::Relaxed) + 1;
    if hc <= 8 || hc % 8 == 0 {
        safety::log_line(&format!(
            "NativeBuf PlacedDefaultPool: allocated 16 MiB DEFAULT buffer heap #{hc}"
        ));
    }
    Some(placed_default_buf_pool().lock().insert_new_heap(heap, need_blocks))
}

fn create_default_buffer_pooled(
    g: &device::NativeGpu,
    ded_sz: u64,
    flags: D3D12_RESOURCE_FLAGS,
) -> Result<ID3D12Resource, String> {
    let width = ded_sz.max(256);
    if width <= PLACED_BUF_MAX_ALLOC {
        let need_blocks = ((width + 65535) / 65536).max(1) as u32;
        if let Some((hidx, heap, sblk)) = alloc_placed_buf_blocks(&g.device, need_blocks) {
            let byte_off = (sblk as u64) * 65536;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 65536,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
            };
            let mut res_opt: Option<ID3D12Resource> = None;
            if g.caps.enhanced_barriers_supported {
                if let Some(dev10) = g.device10.as_ref() {
                    let desc1 = D3D12_RESOURCE_DESC1 {
                        Dimension: desc.Dimension,
                        Alignment: desc.Alignment,
                        Width: desc.Width,
                        Height: desc.Height,
                        DepthOrArraySize: desc.DepthOrArraySize,
                        MipLevels: desc.MipLevels,
                        Format: desc.Format,
                        SampleDesc: desc.SampleDesc,
                        Layout: desc.Layout,
                        Flags: desc.Flags,
                        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
                    };
                    let _ = unsafe {
                        dev10.CreatePlacedResource2(
                            &heap,
                            byte_off,
                            &desc1,
                            D3D12_BARRIER_LAYOUT_UNDEFINED,
                            None,
                            None,
                            &mut res_opt,
                        )
                    };
                }
            }
            if res_opt.is_none() {
                let _ = unsafe {
                    g.device.CreatePlacedResource(
                        &heap,
                        byte_off,
                        &desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut res_opt,
                    )
                };
            }
            if let Some(r) = res_opt {
                if g.debug_enabled {
                    let label = format!("BufPlaced_{}B_fl{:#x}", width, flags.0);
                    let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
                    unsafe {
                        let _ = r.SetName(PCWSTR(wide.as_ptr()));
                    }
                }
                let raw = r.as_raw() as usize;
                placed_buf_alloc_by_raw()
                    .lock()
                    .insert(raw, (hidx, sblk, need_blocks));
                PLACED_BUF_LIVE_COUNT.fetch_add(1, Ordering::Release);
                return Ok(r);
            }
            let dead = placed_default_buf_pool()
                .lock()
                .free_blocks(hidx, sblk, need_blocks);
            if let Some(h) = dead {
                retire::drop_heaps_async(vec![h]);
            }
        }
    }
    create_d3d_buffer(
        &g.device,
        width,
        D3D12_HEAP_TYPE_DEFAULT,
        flags,
        D3D12_RESOURCE_STATE_COMMON,
        None,
        g.debug_enabled,
    )
}

// =============================================================================
// Native 4 MiB Placed READBACK Buffer Heap Pool (`CreatePlacedResource`)
// Eliminates per-buffer `CreateCommittedResource(READBACK)` WDDM paging waits
// (`NtGdiDdDDICreateAllocation` / `NtGdiDdDDIWaitForSynchronizationObjectFromCpu`)
// on `REC_WRK` during BLAS compaction postbuild-size readback bursts (`0x000755d4`).
// =============================================================================

const PLACED_RB_HEAP_BLOCKS: u32 = 64; // 64 * 64 KiB = 4 MiB per READBACK heap (0 VRAM)
const PLACED_RB_HEAP_BYTES: u64 = (PLACED_RB_HEAP_BLOCKS as u64) * 65536;
const PLACED_RB_MAX_ALLOC: u64 = 1024 * 1024;

struct PlacedRbHeapChunk {
    heap: Option<ID3D12Heap>,
    used_bm: u64,
    free_blocks: u32,
}

struct PlacedReadbackBufPool {
    chunks: Vec<PlacedRbHeapChunk>,
}
unsafe impl Send for PlacedReadbackBufPool {}

static PLACED_RB_BUF_POOL: OnceLock<Mutex<PlacedReadbackBufPool>> = OnceLock::new();
static PLACED_RB_ALLOC_BY_RAW: OnceLock<Mutex<FxHashMap<usize, (usize, u32, u32)>>> =
    OnceLock::new();
static PLACED_RB_LIVE_COUNT: AtomicU64 = AtomicU64::new(0);
static PLACED_RB_HEAPS: AtomicU64 = AtomicU64::new(0);
static PLACED_RB_IDLE_HEAPS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn placed_rb_buf_pool() -> &'static Mutex<PlacedReadbackBufPool> {
    PLACED_RB_BUF_POOL.get_or_init(|| Mutex::new(PlacedReadbackBufPool { chunks: Vec::new() }))
}

#[inline]
fn placed_rb_alloc_by_raw() -> &'static Mutex<FxHashMap<usize, (usize, u32, u32)>> {
    PLACED_RB_ALLOC_BY_RAW.get_or_init(|| Mutex::new(FxHashMap::default()))
}

impl PlacedRbHeapChunk {
    #[inline]
    fn mask_range(start: u32, count: u32) -> u64 {
        if count >= 64 {
            u64::MAX
        } else {
            ((1u64 << count) - 1) << start
        }
    }

    #[inline]
    fn set_range(&mut self, start: u32, count: u32, used: bool) {
        let m = Self::mask_range(start, count);
        if used {
            self.used_bm |= m;
            self.free_blocks = self.free_blocks.saturating_sub(count);
        } else {
            self.used_bm &= !m;
            self.free_blocks = self.free_blocks.saturating_add(count);
        }
    }

    fn find_and_alloc(&mut self, need: u32) -> Option<u32> {
        if self.free_blocks < need || need == 0 || need > PLACED_RB_HEAP_BLOCKS {
            return None;
        }
        if need == 1 {
            if self.used_bm != u64::MAX {
                let blk = (!self.used_bm).trailing_zeros();
                self.set_range(blk, 1, true);
                return Some(blk);
            }
            return None;
        }
        let mut run_start = 0u32;
        let mut run_len = 0u32;
        for bit in 0..PLACED_RB_HEAP_BLOCKS {
            if (self.used_bm & (1u64 << bit)) == 0 {
                if run_len == 0 {
                    run_start = bit;
                }
                run_len += 1;
                if run_len >= need {
                    self.set_range(run_start, need, true);
                    return Some(run_start);
                }
            } else {
                run_len = 0;
            }
        }
        None
    }
}

impl PlacedReadbackBufPool {
    fn try_alloc_existing(&mut self, need_blocks: u32) -> Option<(usize, ID3D12Heap, u32)> {
        if need_blocks == 0 || need_blocks > PLACED_RB_HEAP_BLOCKS {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_fb = u32::MAX;
        for (i, c) in self.chunks.iter().enumerate() {
            if c.heap.is_some() && c.free_blocks >= need_blocks && c.free_blocks < best_fb {
                best_fb = c.free_blocks;
                best_idx = Some(i);
            }
        }
        if let Some(idx) = best_idx {
            let chunk = &mut self.chunks[idx];
            let was_idle = chunk.free_blocks == PLACED_RB_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    let _ = PLACED_RB_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((idx, h.clone(), start));
            }
        }
        for (i, chunk) in self.chunks.iter_mut().enumerate() {
            if Some(i) == best_idx || chunk.heap.is_none() || chunk.free_blocks < need_blocks {
                continue;
            }
            let was_idle = chunk.free_blocks == PLACED_RB_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    let _ = PLACED_RB_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((i, h.clone(), start));
            }
        }
        None
    }

    fn insert_new_heap(&mut self, heap: ID3D12Heap, need_blocks: u32) -> (usize, ID3D12Heap, u32) {
        let mut chunk = PlacedRbHeapChunk {
            heap: Some(heap.clone()),
            used_bm: 0,
            free_blocks: PLACED_RB_HEAP_BLOCKS,
        };
        chunk.set_range(0, need_blocks, true);
        if let Some(reuse_idx) = self.chunks.iter().position(|c| c.heap.is_none()) {
            self.chunks[reuse_idx] = chunk;
            (reuse_idx, heap, 0)
        } else {
            let idx = self.chunks.len();
            self.chunks.push(chunk);
            (idx, heap, 0)
        }
    }

    fn free_blocks(&mut self, heap_idx: usize, start_block: u32, count: u32) -> Option<ID3D12Heap> {
        if let Some(chunk) = self.chunks.get_mut(heap_idx) {
            if chunk.heap.is_none() {
                return None;
            }
            let was_idle = chunk.free_blocks == PLACED_RB_HEAP_BLOCKS;
            chunk.set_range(start_block, count, false);
            if !was_idle && chunk.free_blocks == PLACED_RB_HEAP_BLOCKS {
                let keep_idle = if crate::mem_pressure::level()
                    >= crate::mem_pressure::PressureLevel::Moderate
                {
                    0
                } else {
                    1
                };
                if PLACED_RB_IDLE_HEAPS.load(Ordering::Relaxed) >= keep_idle {
                    let old = chunk.heap.take();
                    let _ = PLACED_RB_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    return old;
                } else {
                    PLACED_RB_IDLE_HEAPS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        None
    }
}

fn create_readback_buffer_pooled(
    g: &device::NativeGpu,
    alloc_size: u64,
) -> Result<ID3D12Resource, String> {
    let width = alloc_size.max(256);
    if width <= PLACED_RB_MAX_ALLOC {
        let need_blocks = ((width + 65535) / 65536).max(1) as u32;
        let alloc_opt = if let Some(hit) = placed_rb_buf_pool().lock().try_alloc_existing(need_blocks)
        {
            Some(hit)
        } else {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: PLACED_RB_HEAP_BYTES,
                Properties: D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                },
                Alignment: 65536,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
            };
            let mut heap_opt: Option<ID3D12Heap> = None;
            let t_hp = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
            let ok = unsafe { g.device.CreateHeap(&desc, &mut heap_opt) }.is_ok();
            if let Some(t0) = t_hp {
                let us = t0.elapsed().as_micros() as u64;
                crate::profile::lowframe_note_slow("buf_rb_create_heap", us, PLACED_RB_HEAP_BYTES);
            }
            if ok {
                heap_opt.map(|h| {
                    let hc = PLACED_RB_HEAPS.fetch_add(1, Ordering::Relaxed) + 1;
                    if hc <= 4 || hc % 8 == 0 {
                        safety::log_line(&format!(
                            "NativeBuf PlacedReadbackPool: allocated 4 MiB READBACK buffer heap #{hc}"
                        ));
                    }
                    placed_rb_buf_pool().lock().insert_new_heap(h, need_blocks)
                })
            } else {
                None
            }
        };
        if let Some((hidx, heap, sblk)) = alloc_opt {
            let byte_off = (sblk as u64) * 65536;
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 65536,
                Width: width,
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
            let _ = unsafe {
                g.device.CreatePlacedResource(
                    &heap,
                    byte_off,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut res_opt,
                )
            };
            if let Some(r) = res_opt {
                if g.debug_enabled {
                    let label = format!("BufPlacedRb_{}B", width);
                    let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
                    unsafe {
                        let _ = r.SetName(PCWSTR(wide.as_ptr()));
                    }
                }
                let raw = r.as_raw() as usize;
                placed_rb_alloc_by_raw()
                    .lock()
                    .insert(raw, (hidx, sblk, need_blocks));
                PLACED_RB_LIVE_COUNT.fetch_add(1, Ordering::Release);
                return Ok(r);
            }
            let dead = placed_rb_buf_pool()
                .lock()
                .free_blocks(hidx, sblk, need_blocks);
            if let Some(h) = dead {
                retire::drop_heaps_async(vec![h]);
            }
        }
    }
    create_d3d_buffer(
        &g.device,
        width,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
        None,
        g.debug_enabled,
    )
}

/// Called strictly AFTER the final COM `Release()` of a D3D12 object returns `0`,
/// guaranteeing zero live placed resources before returning its 64 KiB heap blocks.
pub fn on_com_resource_destroyed(raw: usize) {
    if raw == 0 {
        return;
    }
    if PLACED_BUF_LIVE_COUNT.load(Ordering::Acquire) > 0 {
        let alloc_opt = placed_buf_alloc_by_raw().lock().remove(&raw);
        if let Some((hidx, sblk, cnt)) = alloc_opt {
            let _ = PLACED_BUF_LIVE_COUNT.fetch_update(Ordering::Release, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
            let dead = placed_default_buf_pool()
                .lock()
                .free_blocks(hidx, sblk, cnt);
            if let Some(h) = dead {
                retire::drop_heaps_async(vec![h]);
            }
            return;
        }
    }
    if PLACED_RB_LIVE_COUNT.load(Ordering::Acquire) > 0 {
        let alloc_opt = placed_rb_alloc_by_raw().lock().remove(&raw);
        if let Some((hidx, sblk, cnt)) = alloc_opt {
            let _ = PLACED_RB_LIVE_COUNT.fetch_update(Ordering::Release, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
            let dead = placed_rb_buf_pool().lock().free_blocks(hidx, sblk, cnt);
            if let Some(h) = dead {
                retire::drop_heaps_async(vec![h]);
            }
        }
    }
}

fn create_upload_buffer_cat(
    g: &device::NativeGpu,
    size: u64,
    name: Option<&str>,
    cat: crate::vram_ledger::Cat,
) -> Result<(ID3D12Resource, u64), String> {
    let res = if g.caps.gpu_upload_heap_supported {
        create_d3d_buffer_cat(
            &g.device,
            size,
            D3D12_HEAP_TYPE_GPU_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            name,
            g.debug_enabled,
            cat,
        )
        .or_else(|_| {
            create_d3d_buffer_cat(
                &g.device,
                size,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                name,
                g.debug_enabled,
                cat,
            )
        })?
    } else {
        create_d3d_buffer_cat(
            &g.device,
            size,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            name,
            g.debug_enabled,
            cat,
        )?
    };
    let mut mapped: *mut c_void = std::ptr::null_mut();
    unsafe {
        res.Map(0, None, Some(&mut mapped))
            .map_err(|e| format!("Map upload buffer failed: {e:?}"))?;
    }
    Ok((res, mapped as u64))
}

fn create_upload_buffer(
    g: &device::NativeGpu,
    size: u64,
    name: Option<&str>,
) -> Result<(ID3D12Resource, u64), String> {
    create_upload_buffer_cat(g, size, name, crate::vram_ledger::Cat::BufDed)
}

/// Selects the best-fit free-list entry (minimum `flen >= (align_up(o, eff_align) - o) + alloc_sz`)
/// inside a slab's sorted free list.
#[inline]
fn find_best_free_list_fit(free_list: &[(u64, u64)], alloc_sz: u64, eff_align: u64) -> Option<usize> {
    let mut best_i: Option<usize> = None;
    let mut best_len = u64::MAX;
    for (i, &(o, l)) in free_list.iter().enumerate() {
        if l >= alloc_sz && l < best_len {
            let ao = align_up(o, eff_align);
            if ao.saturating_add(alloc_sz) <= o.saturating_add(l) {
                best_len = l;
                best_i = Some(i);
                if l == alloc_sz {
                    break;
                }
            }
        }
    }
    best_i
}

/// Pure best-fit slab choice: prefers the fullest eligible slab (`max used_bytes`) so overflow
/// tail slabs drain to 0% and release back to WDDM on zone unload.
#[inline]
fn pick_best_slab_candidate(
    candidates: impl Iterator<Item = (usize, u64, Option<usize>, bool)>,
) -> Option<(usize, Option<usize>)> {
    let mut best: Option<(usize, u64, Option<usize>)> = None;
    for (idx, used_bytes, free_idx, cursor_fits) in candidates {
        if free_idx.is_none() && !cursor_fits {
            continue;
        }
        // Strongly prefer non-empty fullest slabs over completely empty warm slabs (used_bytes == 0).
        if best.is_none_or(|(_, bu, _)| used_bytes > bu) {
            best = Some((idx, used_bytes, free_idx));
        }
    }
    best.map(|(idx, _, fi)| (idx, fi))
}

fn alloc_from_upload_slab(
    g: &device::NativeGpu,
    size: u64,
    align: u64,
) -> Result<(usize, u64, ID3D12Resource, u64, u64, u16), String> {
    let eff_align = align.max(256);
    let alloc_sz = align_up(size.max(256), 256);
    let mut slabs = upload_slabs().lock();
    let picked = pick_best_slab_candidate(slabs.iter().enumerate().filter_map(|(idx, slab)| {
        slab.res.as_ref()?;
        let fi = find_best_free_list_fit(&slab.free_list, alloc_sz, eff_align);
        let cursor_fits = align_up(slab.cursor, eff_align).saturating_add(alloc_sz) <= slab.size;
        Some((idx, slab.used_bytes, fi, cursor_fits))
    }));
    if let Some((idx, fi_opt)) = picked {
        let slab = &mut slabs[idx];
        let slab_res_cloned = slab.res.as_ref().unwrap().clone();
        let placed_off = if let Some(fi) = fi_opt {
            let (off, flen) = slab.free_list.remove(fi);
            let aligned_off = align_up(off, eff_align);
            let end = off + flen;
            if aligned_off > off {
                coalesce_free_block(&mut slab.free_list, off, aligned_off - off);
            }
            if aligned_off + alloc_sz < end {
                coalesce_free_block(
                    &mut slab.free_list,
                    aligned_off + alloc_sz,
                    end - (aligned_off + alloc_sz),
                );
            }
            aligned_off
        } else {
            let aligned_cur = align_up(slab.cursor, eff_align);
            if aligned_cur > slab.cursor {
                coalesce_free_block(&mut slab.free_list, slab.cursor, aligned_cur - slab.cursor);
            }
            slab.cursor = aligned_cur + alloc_sz;
            aligned_cur
        };
        slab.used_bytes = slab.used_bytes.saturating_add(alloc_sz);
        if slab.sys_raw_srv_rel == 0 {
            slab.sys_raw_srv_rel = crate::descriptors::alloc_whole_res_sys_raw_srv_rel(
                slab.res_raw,
                slab.gpu_va,
                UPLOAD_SLAB_SIZE,
            );
        }
        return Ok((
            idx,
            placed_off,
            slab_res_cloned,
            slab.cpu_base + placed_off,
            slab.gpu_va + placed_off,
            slab.sys_raw_srv_rel,
        ));
    }
    // Allocate a new 32 MiB GPU_UPLOAD (fallback UPLOAD) slab with 64 KiB zero-padded tail
    let reuse_idx = slabs.iter().position(|s| s.res.is_none());
    let idx = reuse_idx.unwrap_or(slabs.len());
    let slab_name = format!("NAT_BUF_SLAB_{idx}");
    let (res, cpu_base) =
        create_upload_buffer_cat(g, UPLOAD_SLAB_SIZE, Some(&slab_name), crate::vram_ledger::Cat::BufSlab)?;
    unsafe {
        std::ptr::write_bytes(
            (cpu_base + UPLOAD_SLAB_USABLE) as *mut u8,
            0,
            SLAB_TAIL_GUARD as usize,
        );
    }
    let gpu_va = unsafe { res.GetGPUVirtualAddress() };
    let res_raw = res.as_raw() as usize;
    let sys_raw_srv_rel =
        crate::descriptors::alloc_whole_res_sys_raw_srv_rel(res_raw, gpu_va, UPLOAD_SLAB_SIZE);
    let fast_slot = register_fast_slab(
        gpu_va,
        gpu_va + UPLOAD_SLAB_SIZE,
        cpu_base,
        cpu_base + UPLOAD_SLAB_SIZE,
        res_raw,
    );
    safety::log_line(&format!(
        "NativeBuf UploadSlab #{idx} allocated: {} 32.0 MiB cpu={cpu_base:#x} gpu={gpu_va:#x}",
        if g.caps.gpu_upload_heap_supported {
            "GPU_UPLOAD"
        } else {
            "UPLOAD"
        }
    ));
    let new_slab = UploadSlab {
        res: Some(res.clone()),
        res_raw,
        fast_slot,
        cpu_base,
        gpu_va,
        size: UPLOAD_SLAB_USABLE,
        cursor: alloc_sz,
        used_bytes: alloc_sz,
        free_list: Vec::with_capacity(64),
        sys_raw_srv_rel,
    };
    if let Some(ri) = reuse_idx {
        slabs[ri] = new_slab;
    } else {
        slabs.push(new_slab);
    }
    drop(slabs);
    {
        let mut reg = registry().write();
        reg.insert_cpu_range(cpu_base, cpu_base + UPLOAD_SLAB_SIZE);
    }
    LIVE_UPLOAD_SLAB_TOTAL_BYTES.fetch_add(UPLOAD_SLAB_SIZE, Ordering::Relaxed);
    Ok((idx, 0, res, cpu_base, gpu_va, sys_raw_srv_rel))
}

const SPARE_DEFAULT_SLAB_CAP: usize = 2;
static SPARE_DEFAULT_SLABS: OnceLock<Mutex<Vec<ID3D12Resource>>> = OnceLock::new();
static SPARE_DEFAULT_SLAB_BUILDING: AtomicBool = AtomicBool::new(false);

fn spare_default_slab_pool() -> &'static Mutex<Vec<ID3D12Resource>> {
    SPARE_DEFAULT_SLABS.get_or_init(|| Mutex::new(Vec::with_capacity(SPARE_DEFAULT_SLAB_CAP)))
}

fn maybe_replenish_spare_default_slab() {
    if safety::is_submission_frozen()
        || crate::mem_pressure::level() != crate::mem_pressure::PressureLevel::Normal
        || crate::dxr::dxgi_over_budget()
        || device::gpu().is_none_or(|g| {
            g.caps.is_warp
                || unsafe { g.adapter.GetDesc1().ok() }
                    .is_some_and(|d| (d.DedicatedVideoMemory as u64) < 12 * 1024 * 1024 * 1024)
        })
        || spare_default_slab_pool().lock().len() >= SPARE_DEFAULT_SLAB_CAP
    {
        return;
    }
    if SPARE_DEFAULT_SLAB_BUILDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("native-def-slab-spare".into())
        .spawn(|| {
            crate::vmem::configure_bg_worker_thread();
            while !safety::is_submission_frozen()
                && crate::mem_pressure::level() == crate::mem_pressure::PressureLevel::Normal
                && !crate::dxr::dxgi_over_budget()
                && spare_default_slab_pool().lock().len() < SPARE_DEFAULT_SLAB_CAP
            {
                let Some(g) = device::gpu() else {
                    break;
                };
                let Ok(r) = create_d3d_buffer_cat(
                    &g.device,
                    DEFAULT_SLAB_SIZE,
                    D3D12_HEAP_TYPE_DEFAULT,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COMMON,
                    Some("NAT_DEF_SPARE"),
                    g.debug_enabled,
                    crate::vram_ledger::Cat::BufSlab,
                ) else {
                    break;
                };
                let mut pool = spare_default_slab_pool().lock();
                if pool.len() < SPARE_DEFAULT_SLAB_CAP
                    && !safety::is_submission_frozen()
                    && crate::mem_pressure::level() == crate::mem_pressure::PressureLevel::Normal
                {
                    pool.push(r);
                } else {
                    break;
                }
            }
            SPARE_DEFAULT_SLAB_BUILDING.store(false, Ordering::Release);
        });
}

fn alloc_from_default_slab(
    g: &device::NativeGpu,
    size: u64,
    align: u64,
    class_tag: u8,
) -> Result<(usize, u64, ID3D12Resource, u64, u16), String> {
    let eff_align = align.max(256);
    let alloc_sz = align_up(size.max(256), 256);
    let mut replenish_spare = false;
    {
        let mut slabs = default_slabs().lock();
        let picked = pick_best_slab_candidate(slabs.iter().enumerate().filter_map(|(idx, slab)| {
            if slab.res.is_none() || slab.class_tag != class_tag {
                return None;
            }
            let fi = find_best_free_list_fit(&slab.free_list, alloc_sz, eff_align);
            let cursor_fits =
                align_up(slab.cursor, eff_align).saturating_add(alloc_sz) <= slab.usable;
            Some((idx, slab.used_bytes, fi, cursor_fits))
        }));
        if let Some((idx, fi_opt)) = picked {
            let slab = &mut slabs[idx];
            let was_empty = slab.used_bytes == 0;
            let slab_res_cloned = slab.res.as_ref().unwrap().clone();
            let placed_off = if let Some(fi) = fi_opt {
                let (off, flen) = slab.free_list.remove(fi);
                let aligned_off = align_up(off, eff_align);
                let end = off + flen;
                if aligned_off > off {
                    coalesce_free_block(&mut slab.free_list, off, aligned_off - off);
                }
                if aligned_off + alloc_sz < end {
                    coalesce_free_block(
                        &mut slab.free_list,
                        aligned_off + alloc_sz,
                        end - (aligned_off + alloc_sz),
                    );
                }
                aligned_off
            } else {
                let aligned_cur = align_up(slab.cursor, eff_align);
                if aligned_cur > slab.cursor {
                    coalesce_free_block(
                        &mut slab.free_list,
                        slab.cursor,
                        aligned_cur - slab.cursor,
                    );
                }
                slab.cursor = aligned_cur + alloc_sz;
                aligned_cur
            };
            slab.used_bytes = slab.used_bytes.saturating_add(alloc_sz);
            if slab.sys_raw_srv_rel == 0 {
                slab.sys_raw_srv_rel = crate::descriptors::alloc_whole_res_sys_raw_srv_rel(
                    slab.res_raw,
                    slab.gpu_va,
                    DEFAULT_SLAB_SIZE,
                );
            }
            let out = (
                idx,
                placed_off,
                slab_res_cloned,
                slab.gpu_va + placed_off,
                slab.sys_raw_srv_rel,
            );
            drop(slabs);
            if was_empty {
                maybe_replenish_spare_default_slab();
            }
            return Ok(out);
        }
    }
    // Create or take a background-prepared 16 MiB DEFAULT slab OUTSIDE `default_slabs().lock()`
    // so concurrent `REC_WRK` / streaming callers never stall behind `CreateCommittedResource`.
    let spare = spare_default_slab_pool().lock().pop();
    maybe_replenish_spare_default_slab();
    let class_name = match class_tag {
        DEF_CLASS_SMALL => "SM",
        DEF_CLASS_SIDECAR => "SC",
        _ => "MD",
    };
    let res = match spare {
        Some(r) => r,
        None => {
            let t_sl = crate::profile::diag_lowframe_enabled().then(std::time::Instant::now);
            let r = create_d3d_buffer_cat(
                &g.device,
                DEFAULT_SLAB_SIZE,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON,
                Some(match class_tag {
                    DEF_CLASS_SMALL => "NAT_DEF_SM",
                    DEF_CLASS_SIDECAR => "NAT_DEF_SC",
                    _ => "NAT_DEF_MD",
                }),
                g.debug_enabled,
                crate::vram_ledger::Cat::BufSlab,
            )?;
            if let Some(t0) = t_sl {
                crate::profile::lowframe_note_slow(
                    "buf_def_slab_create",
                    t0.elapsed().as_micros() as u64,
                    DEFAULT_SLAB_SIZE,
                );
            }
            replenish_spare = true;
            r
        }
    };
    let gpu_va = unsafe { res.GetGPUVirtualAddress() };
    let res_raw = res.as_raw() as usize;
    let sys_raw_srv_rel =
        crate::descriptors::alloc_whole_res_sys_raw_srv_rel(res_raw, gpu_va, DEFAULT_SLAB_SIZE);
    let fast_slot = register_fast_slab(gpu_va, gpu_va + DEFAULT_SLAB_SIZE, 0, 0, res_raw);
    let idx = {
        let mut slabs = default_slabs().lock();
        let reuse_idx = slabs.iter().position(|s| s.res.is_none());
        let idx = reuse_idx.unwrap_or(slabs.len());
        let new_slab = DefaultSlab {
            res: Some(res.clone()),
            res_raw,
            fast_slot,
            gpu_va,
            usable: DEFAULT_SLAB_USABLE,
            cursor: alloc_sz,
            used_bytes: alloc_sz,
            class_tag,
            free_list: Vec::with_capacity(64),
            sys_raw_srv_rel,
        };
        if let Some(ri) = reuse_idx {
            slabs[ri] = new_slab;
        } else {
            slabs.push(new_slab);
        }
        idx
    };
    if idx < 16 || idx % 16 == 0 {
        safety::log_line(&format!(
            "NativeBuf DefaultSlab #{idx}({class_name}) allocated: DEFAULT 16.0 MiB gpu={gpu_va:#x}"
        ));
    }
    LIVE_DEFAULT_SLAB_TOTAL_BYTES.fetch_add(DEFAULT_SLAB_SIZE, Ordering::Relaxed);
    if replenish_spare {
        maybe_replenish_spare_default_slab();
    }
    Ok((idx, 0, res, gpu_va, sys_raw_srv_rel))
}

#[inline]
fn trim_slab_tail_cursor(free_list: &mut Vec<(u64, u64)>, cursor: &mut u64) {
    while let Some(&(last_off, last_len)) = free_list.last() {
        if last_off.saturating_add(last_len) >= *cursor {
            *cursor = last_off;
            free_list.pop();
        } else {
            break;
        }
    }
}

fn coalesce_free_block(free_list: &mut Vec<(u64, u64)>, offset: u64, size: u64) {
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

/// Called by `retire.rs` once the GPU has passed the retirement fence.
pub fn recycle_upload_slab_block(slab_idx: usize, offset: u64, size: u64) {
    let _ = LIVE_UPLOAD_SLAB_USED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(size))
    });
    let mut drop_empty: Option<(ID3D12Resource, u64)> = None;
    {
        let mut slabs = upload_slabs().lock();
        let is_now_empty = if let Some(slab) = slabs.get_mut(slab_idx) {
            if slab.res.is_none() {
                return;
            }
            slab.used_bytes = slab.used_bytes.saturating_sub(size);
            coalesce_free_block(&mut slab.free_list, offset, size);
            trim_slab_tail_cursor(&mut slab.free_list, &mut slab.cursor);
            if slab.cursor == 0 && slab.free_list.is_empty() {
                slab.used_bytes = 0;
                true
            } else {
                false
            }
        } else {
            false
        };
        if is_now_empty {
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
                if let Some(slab) = slabs.get_mut(slab_idx) {
                    if let Some(old_res) = slab.res.take() {
                        unregister_fast_slab(slab.fast_slot.take(), slab.res_raw);
                        let old_cpu = slab.cpu_base;
                        slab.res_raw = 0;
                        slab.cpu_base = 0;
                        slab.gpu_va = 0;
                        slab.sys_raw_srv_rel = 0;
                        let _ = LIVE_UPLOAD_SLAB_TOTAL_BYTES.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(UPLOAD_SLAB_SIZE)),
                        );
                        drop_empty = Some((old_res, old_cpu));
                    }
                }
            }
        }
    }
    if let Some((old_res, old_cpu)) = drop_empty {
        if old_cpu != 0 {
            registry()
                .write()
                .remove_cpu_range(old_cpu, old_cpu + UPLOAD_SLAB_SIZE);
        }
        retire::drop_resources_async(vec![old_res]);
    }
}

pub fn recycle_default_slab_block(slab_idx: usize, offset: u64, size: u64) {
    let _ = LIVE_DEFAULT_SLAB_USED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(size))
    });
    let mut drop_empty_res: Option<ID3D12Resource> = None;
    {
        let mut slabs = default_slabs().lock();
        let (is_now_empty, class_tag) = if let Some(slab) = slabs.get_mut(slab_idx) {
            if slab.res.is_none() {
                return;
            }
            slab.used_bytes = slab.used_bytes.saturating_sub(size);
            coalesce_free_block(&mut slab.free_list, offset, size);
            trim_slab_tail_cursor(&mut slab.free_list, &mut slab.cursor);
            let empty = slab.cursor == 0 && slab.free_list.is_empty();
            if empty {
                slab.used_bytes = 0;
            }
            (empty, slab.class_tag)
        } else {
            (false, 0)
        };
        if is_now_empty {
            // Keep at most 1 completely empty 16 MiB DefaultSlab per class on Normal (0 under pressure).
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
                    i != slab_idx
                        && s.res.is_some()
                        && s.class_tag == class_tag
                        && s.cursor == 0
                        && s.free_list.is_empty()
                })
                .count();
            if other_empty >= keep_empty {
                if let Some(slab) = slabs.get_mut(slab_idx) {
                    if let Some(old_res) = slab.res.take() {
                        unregister_fast_slab(slab.fast_slot.take(), slab.res_raw);
                        slab.res_raw = 0;
                        slab.gpu_va = 0;
                        slab.used_bytes = 0;
                        slab.sys_raw_srv_rel = 0;
                        let _ = LIVE_DEFAULT_SLAB_TOTAL_BYTES.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(DEFAULT_SLAB_SIZE)),
                        );
                        drop_empty_res = Some(old_res);
                    }
                }
            }
        }
    }
    if let Some(old_res) = drop_empty_res {
        retire::drop_resources_async(vec![old_res]);
    }
}

/// Actively releases idle empty `DefaultSlab`s, `UploadSlab`s, `PlacedDefaultBufPool` heaps,
/// and `DedBufRecyclePool` entries when live VRAM/RAM pressure rises (`>= Moderate`).
pub fn trim_idle_pools_for_pressure(level: crate::mem_pressure::PressureLevel) {
    if safety::is_submission_frozen() {
        return;
    }
    let keep_empty = if level >= crate::mem_pressure::PressureLevel::Moderate {
        0usize
    } else {
        1usize
    };
    // 1. DefaultSlabs (per-class empty slabs)
    let mut drop_res: Vec<ID3D12Resource> = Vec::new();
    if let Some(mtx) = DEFAULT_SLABS.get() {
        if let Some(mut slabs) = mtx.try_lock() {
            let mut kept_per_class = [0usize; 3];
            for slab in slabs.iter_mut() {
                if slab.res.is_some() && slab.cursor == 0 && slab.free_list.is_empty() {
                    let ci = (slab.class_tag as usize).min(2);
                    if kept_per_class[ci] >= keep_empty {
                        if let Some(old_res) = slab.res.take() {
                            unregister_fast_slab(slab.fast_slot.take(), slab.res_raw);
                            slab.res_raw = 0;
                            slab.gpu_va = 0;
                            slab.used_bytes = 0;
                            slab.sys_raw_srv_rel = 0;
                            let _ = LIVE_DEFAULT_SLAB_TOTAL_BYTES.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(DEFAULT_SLAB_SIZE)),
                            );
                            drop_res.push(old_res);
                        }
                    } else {
                        kept_per_class[ci] += 1;
                    }
                }
            }
        }
    }
    // 2. UploadSlabs
    let mut dropped_up_cpus: Vec<u64> = Vec::new();
    if let Some(mtx) = UPLOAD_SLABS.get() {
        if let Some(mut slabs) = mtx.try_lock() {
            let mut kept = 0usize;
            for slab in slabs.iter_mut() {
                if slab.res.is_some() && slab.cursor == 0 && slab.free_list.is_empty() {
                    if kept >= keep_empty {
                        if let Some(old_res) = slab.res.take() {
                            unregister_fast_slab(slab.fast_slot.take(), slab.res_raw);
                            let old_cpu = slab.cpu_base;
                            slab.res_raw = 0;
                            slab.cpu_base = 0;
                            slab.gpu_va = 0;
                            slab.used_bytes = 0;
                            slab.sys_raw_srv_rel = 0;
                            let _ = LIVE_UPLOAD_SLAB_TOTAL_BYTES.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(UPLOAD_SLAB_SIZE)),
                            );
                            if old_cpu != 0 {
                                dropped_up_cpus.push(old_cpu);
                            }
                            drop_res.push(old_res);
                        }
                    } else {
                        kept += 1;
                    }
                }
            }
        }
    }
    if !dropped_up_cpus.is_empty() {
        let mut reg = registry().write();
        for old_cpu in dropped_up_cpus {
            reg.remove_cpu_range(old_cpu, old_cpu + UPLOAD_SLAB_SIZE);
        }
    }
    // 3. DedBufRecyclePool & Spare DefaultSlab (drop completely on Moderate+)
    if level >= crate::mem_pressure::PressureLevel::Moderate {
        if let Some(mtx) = DED_BUF_RECYCLE_POOL.get() {
            if let Some(mut p) = mtx.try_lock() {
                for (_, mut v) in p.buckets.drain() {
                    for e in v.drain(..) {
                        drop_res.push(e.res);
                    }
                }
                p.total_bytes = 0;
            }
        }
        if let Some(mtx) = SPARE_DEFAULT_SLABS.get() {
            if let Some(mut pool) = mtx.try_lock() {
                drop_res.extend(pool.drain(..));
            }
        }
    }
    if !drop_res.is_empty() {
        BUF_DESTROY_GEN.fetch_add(1, Ordering::Release);
        retire::drop_resources_async(drop_res);
    }
    // 4. PlacedDefaultBufPool & Spare PlacedBufHeap & PlacedReadbackBufPool empty heaps
    let mut drop_heaps: Vec<ID3D12Heap> = Vec::new();
    if level >= crate::mem_pressure::PressureLevel::Moderate {
        if let Some(mtx) = SPARE_PLACED_BUF_HEAP.get() {
            if let Some(mut slot) = mtx.try_lock() {
                if let Some(h) = slot.take() {
                    SPARE_BUF_HEAP_BYTES.store(0, Ordering::Relaxed);
                    drop_heaps.push(h);
                }
            }
        }
    }
    if let Some(mtx) = PLACED_DEFAULT_BUF_POOL.get() {
        if let Some(mut pool) = mtx.try_lock() {
            let mut kept = 0usize;
            for chunk in pool.chunks.iter_mut() {
                if chunk.heap.is_some() && chunk.free_blocks == PLACED_BUF_HEAP_BLOCKS {
                    if kept >= keep_empty {
                        if let Some(h) = chunk.heap.take() {
                            drop_heaps.push(h);
                            let _ = PLACED_BUF_HEAPS.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(1)),
                            );
                            let _ = PLACED_BUF_IDLE_HEAPS.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(1)),
                            );
                        }
                    } else {
                        kept += 1;
                    }
                }
            }
        }
    }
    if let Some(mtx) = PLACED_RB_BUF_POOL.get() {
        if let Some(mut pool) = mtx.try_lock() {
            let mut kept = 0usize;
            for chunk in pool.chunks.iter_mut() {
                if chunk.heap.is_some() && chunk.free_blocks == PLACED_RB_HEAP_BLOCKS {
                    if kept >= keep_empty {
                        if let Some(h) = chunk.heap.take() {
                            drop_heaps.push(h);
                            let _ = PLACED_RB_HEAPS.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(1)),
                            );
                            let _ = PLACED_RB_IDLE_HEAPS.fetch_update(
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                                |c| Some(c.saturating_sub(1)),
                            );
                        }
                    } else {
                        kept += 1;
                    }
                }
            }
        }
    }
    if !drop_heaps.is_empty() {
        retire::drop_heaps_async(drop_heaps);
    }
}

fn ensure_upload_dma(g: &device::NativeGpu) -> Option<&'static Mutex<Option<UploadDmaRing>>> {
    let cell = UPLOAD_DMA.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock();
    if guard.is_none() {
        unsafe {
            let fence: ID3D12Fence = g.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let _ = BUF_UPLOAD_FENCE.set(fence.clone());
            crate::sync_ring::register_fence_name(fence.as_raw(), crate::sync_ring::FNAME_BUF_DMA);
            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let mut slots = Vec::with_capacity(BUF_UPLOAD_SLOTS);
            for slot_i in 0..BUF_UPLOAD_SLOTS {
                let alloc: ID3D12CommandAllocator = g
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                    .ok()?;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_cmd_alloc(&alloc);
                }
                let list: ID3D12GraphicsCommandList = g
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None)
                    .ok()?;
                if safety::debug_layer_enabled() || safety::dred_enabled() || crate::diag_hang::enabled() {
                    let nw: Vec<u16> = format!("CL_COPY_BUF_{slot_i}\0").encode_utf16().collect();
                    let _ = list.SetName(windows_core::PCWSTR(nw.as_ptr()));
                }
                let list4 = list
                    .cast::<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList4>()
                    .ok();
                let _ = list.Close();
                let staging = create_d3d_buffer(
                    &g.device,
                    BUF_UPLOAD_SLOT_BYTES,
                    D3D12_HEAP_TYPE_UPLOAD,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    false,
                )
                .ok()?;
                let mut mapped: *mut c_void = std::ptr::null_mut();
                if staging.Map(0, None, Some(&mut mapped)).is_err() || mapped.is_null() {
                    return None;
                }
                slots.push(UploadDmaSlot {
                    alloc,
                    list,
                    list4,
                    diag_seg_id: 0,
                    staging,
                    staging_cpu: mapped.cast::<u8>(),
                    pending_fv: 0,
                    active_writers: 0,
                    keep_alive: Vec::with_capacity(64),
                    wait_fvs: [0u64; safety::MAX_WATCHED_QUEUES],
                    has_wait_fvs: false,
                    staged_flush_targets: Vec::new(),
                });
            }
            *guard = Some(UploadDmaRing {
                fence,
                event: HANDLE(ev),
                next_fv: 0,
                last_fv: 0,
                slots,
                cursor: 0,
                open_slot: None,
                open_off: 0,
                open_ops: 0,
            });
            LIVE_UPLOAD_DMA_RING_BYTES.store(
                (BUF_UPLOAD_SLOTS as u64) * BUF_UPLOAD_SLOT_BYTES,
                Ordering::Relaxed,
            );
        }
    }
    drop(guard);
    Some(cell)
}

impl UploadDmaRing {
    fn wait_slot_fence(&self, pending_fv: u64) -> bool {
        if pending_fv == 0 {
            return true;
        }
        let _thr_st = crate::sync_ring::ScopedThreadState::enter(
            crate::sync_ring::THR_CPU_BUF_DMA_WAIT,
            self.fence.as_raw(),
            pending_fv,
            0,
        );
        unsafe {
            for attempt in 1..=3 {
                let done = self.fence.GetCompletedValue();
                if done == u64::MAX {
                    safety::trip_device_removed(0x887A_0005_u32 as i32, "buf_upload_dma_fence");
                    return false;
                }
                if done >= pending_fv {
                    return true;
                }
                if safety::is_submission_frozen() {
                    return false;
                }
                device::reset_win_event(self.event.0);
                let cur = self.fence.GetCompletedValue();
                if cur == u64::MAX {
                    safety::trip_device_removed(0x887A_0005_u32 as i32, "buf_upload_dma_fence");
                    return false;
                }
                if cur >= pending_fv {
                    return true;
                }
                if self.fence.SetEventOnCompletion(pending_fv, self.event).is_err() {
                    safety::trip_device_removed(0x887A_0005_u32 as i32, "buf_upload_dma_set_ev");
                    return false;
                }
                let _ = WaitForSingleObject(self.event.0, 2000);
                let after = self.fence.GetCompletedValue();
                if after == u64::MAX {
                    safety::trip_device_removed(0x887A_0005_u32 as i32, "buf_upload_dma_fence");
                    return false;
                }
                if after >= pending_fv {
                    return true;
                }
                if attempt == 3 {
                    safety::log_line(&format!(
                        "WARN: NativeBuf UploadDMA fence wait timeout (want={pending_fv}, cur={after})"
                    ));
                    device::check_device_removed_fast();
                    return false;
                }
            }
        }
        false
    }

    fn flush_open_batch(&mut self, g: &device::NativeGpu, from_submission_thread: bool) {
        let Some(idx) = self.open_slot.take() else {
            return;
        };
        let ops = self.open_ops;
        let bytes_written = self.open_off;
        self.open_off = 0;
        self.open_ops = 0;
        let slot = &mut self.slots[idx];
        let staged_targets = std::mem::take(&mut slot.staged_flush_targets);
        unsafe {
            let seg_id = std::mem::take(&mut slot.diag_seg_id);
            if seg_id != 0 && crate::diag_hang::enabled() {
                let last_dst = slot.keep_alive.last().map_or(0, |r| r.as_raw() as usize as u64);
                crate::diag_hang::record_op(
                    slot.list4.as_ref(),
                    3,
                    seg_id,
                    crate::diag_hang::OP_UPLOAD_BUF_DMA,
                    None,
                    None,
                    last_dst,
                    bytes_written,
                    ops,
                );
                crate::diag_hang::end_seg(slot.list4.as_ref(), 3, seg_id);
            }
            let _ = slot.list.Close();
            if ops == 0 || safety::is_submission_frozen() {
                BUF_UPLOAD_HAS_OPEN.store(false, Ordering::Release);
                let ka = std::mem::take(&mut slot.keep_alive);
                if !ka.is_empty() {
                    crate::retire::drop_resources_async(ka);
                }
                return;
            }
            if !staged_targets.is_empty() {
                let packed = pack_staged_unmap_epoch(
                    safety::completed_present_seq(),
                    !from_submission_thread,
                );
                for st in staged_targets {
                    st.last_unmap_present_seq.store(packed, Ordering::Release);
                }
            }
            if let Ok(cl) = slot.list.cast::<ID3D12CommandList>() {
                let pending_waits = if slot.has_wait_fvs {
                    slot.has_wait_fvs = false;
                    let wf = slot.wait_fvs;
                    slot.wait_fvs = [0u64; safety::MAX_WATCHED_QUEUES];
                    // Only wait on shader reader queues (`Q_DIRECT_0` & `Q_COMPUTE_0..3`); skip
                    // copy/upload queues (`Q_COPY_0`, `Q_UPLOAD`, `Q_TEX_COPY`).
                    let skip_mask = (1u32 << g.copy_queue_slot)
                        | (1u32 << g.upload_queue_slot)
                        | (1u32 << g.tex_copy_queue_slot);
                    safety::collect_pending_queue_waits(
                        &wf,
                        skip_mask,
                        safety::debug_layer_enabled(),
                    )
                } else {
                    Vec::new()
                };
                let _cq = g.copy_queue_lock.lock();
                if !pending_waits.is_empty() {
                    STAGED_READER_GPU_WAITS
                        .fetch_add(pending_waits.len() as u64, Ordering::Relaxed);
                    for (wf, wv, src_slot) in &pending_waits {
                        let _ = g.copy_queue.Wait(wf, *wv);
                        crate::sync_ring::record(
                            g.copy_queue_slot as usize,
                            crate::sync_ring::OP_WAIT,
                            crate::sync_ring::TAG_BUF_DMA_READER_WAIT,
                            wf.as_raw(),
                            *wv,
                            *src_slot,
                        );
                    }
                }
                if seg_id != 0 {
                    crate::diag_hang::note_seg_submitted(seg_id, 0, 0);
                }
                g.copy_queue.ExecuteCommandLists(&[Some(cl)]);
                crate::sync_ring::record(
                    g.copy_queue_slot as usize,
                    crate::sync_ring::OP_EXEC,
                    crate::sync_ring::TAG_BUF_DMA_EXEC,
                    std::ptr::null_mut(),
                    ops as u64,
                    0,
                );
                self.next_fv += 1;
                let fv = self.next_fv;
                let _ = g.copy_queue.Signal(&self.fence, fv);
                crate::sync_ring::record(
                    g.copy_queue_slot as usize,
                    crate::sync_ring::OP_SIGNAL,
                    crate::sync_ring::TAG_BUF_DMA_SIGNAL,
                    self.fence.as_raw(),
                    fv,
                    0,
                );
                safety::on_queue_execute(g.copy_queue_slot);
                drop(_cq);
                slot.pending_fv = fv;
                self.last_fv = fv;
                // Publish `BUF_UPLOAD_LAST_FV` strictly BEFORE clearing `BUF_UPLOAD_HAS_OPEN` so
                // concurrent `capture_upload_dma_fv()` callers never observe a stale lower fence!
                BUF_UPLOAD_LAST_FV.store(fv, Ordering::Release);
                BUF_UPLOAD_HAS_OPEN.store(false, Ordering::Release);
                let batches = CNT_UPLOAD_BATCHES.fetch_add(1, Ordering::Relaxed) + 1;
                if batches == 1 || batches == 50 || batches % 500 == 0 {
                    safety::log_line(&format!(
                        "NativeBuf UploadDMA batches={batches} ops={} (last_batch_ops={ops})",
                        CNT_UPLOAD_OPS.load(Ordering::Relaxed),
                    ));
                }
            } else {
                BUF_UPLOAD_HAS_OPEN.store(false, Ordering::Release);
            }
        }
    }

    fn ensure_open_slot(&mut self) -> Option<usize> {
        if let Some(idx) = self.open_slot {
            return Some(idx);
        }
        let idx = self.cursor % self.slots.len();
        self.cursor = self.cursor.wrapping_add(1);
        let pending_fv = self.slots[idx].pending_fv;
        if !self.wait_slot_fence(pending_fv) {
            return None;
        }
        let slot = &mut self.slots[idx];
        let ka = std::mem::take(&mut slot.keep_alive);
        if !ka.is_empty() {
            crate::retire::drop_resources_async(ka);
        }
        slot.wait_fvs = [0u64; safety::MAX_WATCHED_QUEUES];
        slot.has_wait_fvs = false;
        slot.staged_flush_targets.clear();
        unsafe {
            if slot.alloc.Reset().is_err() || slot.list.Reset(&slot.alloc, None).is_err() {
                return None;
            }
        }
        slot.diag_seg_id = if crate::diag_hang::enabled() {
            crate::diag_hang::begin_seg(slot.list4.as_ref(), 3, slot.list.as_raw() as usize, 0)
        } else {
            0
        };
        self.open_slot = Some(idx);
        self.open_off = 0;
        self.open_ops = 0;
        BUF_UPLOAD_HAS_OPEN.store(true, Ordering::Release);
        Some(idx)
    }
}

/// Waits for any lock-free concurrent staging memcpys into the current open slot to finish
/// recording their `CopyBufferRegion`, then flushes the open `UploadDmaRing` batch cleanly.
fn flush_open_batch_wait(
    guard: &mut parking_lot::MutexGuard<'_, Option<UploadDmaRing>>,
    g: &device::NativeGpu,
    from_submission_thread: bool,
) {
    loop {
        let busy = match guard.as_ref() {
            Some(ring) => ring
                .open_slot
                .is_some_and(|idx| ring.slots[idx].active_writers > 0),
            None => return,
        };
        if busy {
            UPLOAD_DMA_CV.wait(guard);
        } else {
            break;
        }
    }
    if let Some(ring) = guard.as_mut() {
        ring.flush_open_batch(g, from_submission_thread);
    }
}

/// Records an external-staging `CopyBufferRegion` (`src_upload -> dst_default`) into the open
/// `UploadDmaRing` batch and flushes it immediately so caller-owned upload staging stays race-free.
fn submit_buffer_upload_dma_range(
    g: &device::NativeGpu,
    dst: &ID3D12Resource,
    dst_off: u64,
    src: &ID3D12Resource,
    src_off: u64,
    len: u64,
) {
    if len == 0 || safety::is_submission_frozen() {
        return;
    }
    crate::stutter::note_dma_bytes(len);
    let Some(cell) = ensure_upload_dma(g) else {
        return;
    };
    let mut guard = cell.lock();
    if guard
        .as_ref()
        .is_some_and(|r| r.open_ops >= BUF_UPLOAD_MAX_OPS)
    {
        flush_open_batch_wait(&mut guard, g, false);
    }
    let Some(ring) = guard.as_mut() else {
        return;
    };
    let Some(idx) = ring.ensure_open_slot() else {
        return;
    };
    {
        let slot = &mut ring.slots[idx];
        unsafe {
            slot.list.CopyBufferRegion(dst, dst_off, src, src_off, len);
        }
        slot.keep_alive.push(src.clone());
        slot.keep_alive.push(dst.clone());
    }
    ring.open_ops += 1;
    CNT_UPLOAD_OPS.fetch_add(1, Ordering::Relaxed);
    flush_open_batch_wait(&mut guard, g, false);
}

/// Records a `CopyBufferRegion` (`src_upload -> dst_default`) into the open batched `UploadDmaRing`
/// WITHOUT forcing an immediate 1-op flush; returns the `UploadDmaRing` fence value covering this
/// copy (`queue_exec_rage -> pending_upload_fence` flushes all pending copies in one `Q_COPY_0`
/// submission + one GPU `Wait` before any compute/graphics command list executes).
fn enqueue_buffer_upload_dma_batched(
    g: &device::NativeGpu,
    dst: &ID3D12Resource,
    dst_off: u64,
    src: &ID3D12Resource,
    src_off: u64,
    len: u64,
    is_uav: bool,
    wait_fvs: Option<&safety::AllQueueFvs>,
    staged_target: Option<Arc<StagedUavState>>,
) -> u64 {
    if len == 0 || safety::is_submission_frozen() {
        return 0;
    }
    crate::stutter::note_dma_bytes(len);
    if is_uav {
        STAGED_UAV_DMA_OPS.fetch_add(1, Ordering::Relaxed);
        STAGED_UAV_DMA_BYTES.fetch_add(len, Ordering::Relaxed);
        if crate::profile::in_window() {
            STAGED_UAV_DMA_WIN_OPS.fetch_add(1, Ordering::Relaxed);
            STAGED_UAV_DMA_WIN_BYTES.fetch_add(len, Ordering::Relaxed);
        }
    } else {
        STAGED_CLASS_A_DMA_OPS.fetch_add(1, Ordering::Relaxed);
        STAGED_CLASS_A_DMA_BYTES.fetch_add(len, Ordering::Relaxed);
        if crate::profile::in_window() {
            STAGED_CLASS_A_DMA_WIN_OPS.fetch_add(1, Ordering::Relaxed);
            STAGED_CLASS_A_DMA_WIN_BYTES.fetch_add(len, Ordering::Relaxed);
        }
    }
    let Some(cell) = ensure_upload_dma(g) else {
        return 0;
    };
    let mut guard = cell.lock();
    if guard
        .as_ref()
        .is_some_and(|r| r.open_ops >= BUF_UPLOAD_MAX_OPS)
    {
        flush_open_batch_wait(&mut guard, g, false);
    }
    let Some(ring) = guard.as_mut() else {
        return 0;
    };
    let Some(idx) = ring.ensure_open_slot() else {
        return 0;
    };
    {
        let slot = &mut ring.slots[idx];
        if let Some(wf) = wait_fvs {
            for i in 0..safety::MAX_WATCHED_QUEUES {
                if wf[i] > slot.wait_fvs[i] {
                    slot.wait_fvs[i] = wf[i];
                    slot.has_wait_fvs = true;
                }
            }
        }
        if let Some(st) = staged_target {
            slot.staged_flush_targets.push(st);
        }
        unsafe {
            slot.list.CopyBufferRegion(dst, dst_off, src, src_off, len);
        }
        slot.keep_alive.push(src.clone());
        slot.keep_alive.push(dst.clone());
    }
    ring.open_ops += 1;
    CNT_UPLOAD_OPS.fetch_add(1, Ordering::Relaxed);
    if ring.open_ops >= BUF_UPLOAD_MAX_OPS {
        flush_open_batch_wait(&mut guard, g, false);
        guard.as_ref().map_or(0, |r| r.last_fv)
    } else {
        ring.next_fv.saturating_add(1)
    }
}

/// Ensures `UploadDmaRing` fence has completed `fv` (flushing an open batch first if `fv` has not
/// yet been submitted). Lock-free fast path when `upload_dma_completed_fv() >= fv`.
fn wait_upload_dma_fv(g: &device::NativeGpu, fv: u64, is_uav: bool) {
    if fv == 0 || safety::is_submission_frozen() {
        return;
    }
    let done = upload_dma_completed_fv();
    if done == u64::MAX || done >= fv {
        return;
    }
    if is_uav {
        STAGED_UAV_MAP_WAITS.fetch_add(1, Ordering::Relaxed);
    } else {
        STAGED_CLASS_A_MAP_WAITS.fetch_add(1, Ordering::Relaxed);
    }
    if BUF_UPLOAD_HAS_OPEN.load(Ordering::Acquire)
        && BUF_UPLOAD_LAST_FV.load(Ordering::Acquire) < fv
    {
        let Some(cell) = UPLOAD_DMA.get() else {
            return;
        };
        let mut guard = cell.lock();
        if guard
            .as_ref()
            .is_some_and(|r| r.open_slot.is_some() && r.last_fv < fv)
        {
            flush_open_batch_wait(&mut guard, g, false);
        }
    }
    let Some(cell) = UPLOAD_DMA.get() else {
        return;
    };
    let guard = cell.lock();
    if let Some(ring) = guard.as_ref() {
        let _ = ring.wait_slot_fence(fv);
    }
}

/// Lazily creates and persistently maps the companion `D3D12_HEAP_TYPE_UPLOAD` buffer for a
/// `StagedDefaultUav` resource on its first `res_map`. Never-mapped buffers allocate zero bytes.
fn ensure_staged_uav_upload_buf<'a>(
    g: &device::NativeGpu,
    meta: &'a NativeBufferMeta,
) -> Option<&'a (ID3D12Resource, u64)> {
    let st = meta.staged_uav.as_deref()?;
    if let Some(opt) = st.staging.get() {
        return opt.as_ref();
    }
    let created = st.staging.get_or_init(|| {
        let r = create_d3d_buffer(
            &g.device,
            meta.alloc_size,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            false,
        )
        .ok()?;
        let mut mp: *mut c_void = std::ptr::null_mut();
        if unsafe { r.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
            return None;
        }
        let cpu = mp as u64;
        if meta.alloc_size <= 65536 {
            unsafe { std::ptr::write_bytes(cpu as *mut u8, 0, meta.alloc_size as usize) };
        }
        registry().write().insert_cpu_range(cpu, cpu + meta.alloc_size);
        Some((r, cpu))
    });
    created.as_ref()
}

/// Copies initial CPU bytes for `sga::Buffer::Init` / static geometry uploads:
/// - Streamed `Pool1` external sources walk `vmem::fast_mapped_end` under `vmem::read_guard()`
///   (zero-filling any unmapped tail).
/// - All other caller-owned CPU sources (`init_data`, RAGE heap, `.data`, `VirtualAlloc`) use a
///   direct `copy_nonoverlapping` with ZERO pointer-category probing or `VirtualQuery`.
#[inline]
unsafe fn copy_buf_init_src(src_addr: u64, dst: *mut u8, len: usize, is_external: bool) {
    if len == 0 {
        return;
    }
    if src_addr < 0x10000 {
        unsafe { std::ptr::write_bytes(dst, 0, len) };
        return;
    }
    if is_external && vmem::is_in_streaming_pool_bitmap(src_addr) {
        let _r = vmem::read_guard();
        let mut copied = 0usize;
        let mut cur = src_addr;
        while copied < len {
            let Some(re) = vmem::fast_mapped_end(cur, len - copied) else {
                break;
            };
            let avail = re.saturating_sub(cur) as usize;
            if avail == 0 {
                break;
            }
            let step = avail.min(len - copied);
            unsafe {
                std::ptr::copy_nonoverlapping(cur as *const u8, dst.add(copied), step);
            }
            copied += step;
            cur = cur.saturating_add(step as u64);
        }
        if copied < len {
            unsafe { std::ptr::write_bytes(dst.add(copied), 0, len - copied) };
        }
        return;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(src_addr as *const u8, dst, len);
    }
}

/// Uploads CPU bytes (`src_addr`, `len`) into a `DEFAULT` buffer via the batched persistent-mapped
/// `UploadDmaRing` (lock-free CPU staging memcpy outside `UPLOAD_DMA.lock()`, zero per-buffer
/// `CreateCommittedResource`, and ~100x fewer `ExecuteCommandLists`).
fn upload_cpu_bytes_to_default(
    g: &device::NativeGpu,
    dst: &ID3D12Resource,
    dst_off: u64,
    src_addr: u64,
    len: u64,
    is_external: bool,
) {
    if src_addr == 0 || len == 0 || safety::is_submission_frozen() {
        return;
    }
    crate::stutter::note_dma_bytes(len);
    if len <= BUF_UPLOAD_SLOT_BYTES {
        let Some(cell) = ensure_upload_dma(g) else {
            return;
        };
        let mut guard = cell.lock();
        let (idx, staging_ptr, off) = loop {
            let need_flush = match guard.as_ref() {
                Some(ring) => {
                    let aligned = align_up(ring.open_off, 256);
                    ring.open_slot.is_some()
                        && (aligned.saturating_add(len) > BUF_UPLOAD_SLOT_BYTES
                            || ring.open_ops >= BUF_UPLOAD_MAX_OPS)
                }
                None => return,
            };
            if need_flush {
                flush_open_batch_wait(&mut guard, g, false);
                continue;
            }
            let Some(ring) = guard.as_mut() else {
                return;
            };
            let Some(idx) = ring.ensure_open_slot() else {
                return;
            };
            let off = align_up(ring.open_off, 256);
            ring.open_off = off + len;
            ring.open_ops += 1;
            let slot = &mut ring.slots[idx];
            slot.active_writers += 1;
            let ptr = unsafe { slot.staging_cpu.add(off as usize) };
            break (idx, ptr, off);
        };
        drop(guard);

        unsafe {
            copy_buf_init_src(src_addr, staging_ptr, len as usize, is_external);
        }

        let mut guard = cell.lock();
        let should_flush = if let Some(ring) = guard.as_mut() {
            {
                let slot = &mut ring.slots[idx];
                unsafe {
                    slot.list.CopyBufferRegion(dst, dst_off, &slot.staging, off, len);
                }
                slot.keep_alive.push(dst.clone());
                slot.active_writers = slot.active_writers.saturating_sub(1);
                if slot.active_writers == 0 {
                    UPLOAD_DMA_CV.notify_all();
                }
            }
            CNT_UPLOAD_OPS.fetch_add(1, Ordering::Relaxed);
            ring.open_slot == Some(idx)
                && (ring.open_ops >= BUF_UPLOAD_MAX_OPS
                    || ring.open_off.saturating_add(256) >= BUF_UPLOAD_SLOT_BYTES)
        } else {
            false
        };
        if should_flush {
            flush_open_batch_wait(&mut guard, g, false);
        }
        return;
    }
    let Ok(stg) = create_d3d_buffer(
        &g.device,
        len,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        None,
        false,
    ) else {
        return;
    };
    let mut mapped: *mut c_void = std::ptr::null_mut();
    if unsafe { stg.Map(0, None, Some(&mut mapped)) }.is_ok() && !mapped.is_null() {
        unsafe { copy_buf_init_src(src_addr, mapped.cast::<u8>(), len as usize, is_external) };
        unsafe { stg.Unmap(0, None) };
        submit_buffer_upload_dma_range(g, dst, dst_off, &stg, 0, len);
    }
}

/// Returns the `UploadDmaRing` fence value covering all currently recorded (including un-flushed)
/// `CopyBufferRegion` ops WITHOUT forcing an immediate 1-op `ExecuteCommandLists` flush.
pub fn capture_upload_dma_fv() -> u64 {
    if !BUF_UPLOAD_HAS_OPEN.load(Ordering::Acquire) {
        return BUF_UPLOAD_LAST_FV.load(Ordering::Acquire);
    }
    if let Some(cell) = UPLOAD_DMA.get() {
        let guard = cell.lock();
        if let Some(ring) = guard.as_ref() {
            return if ring.open_slot.is_some() {
                ring.next_fv.saturating_add(1)
            } else {
                ring.last_fv
            };
        }
    }
    BUF_UPLOAD_LAST_FV.load(Ordering::Acquire)
}

static BUF_UPLOAD_COMPLETED_FV: AtomicU64 = AtomicU64::new(0);

/// Returns the completed value of `UploadDmaRing`'s fence (`u64::MAX - 1` if uninitialized)
/// and drains completed closed slots' `keep_alive` references off-thread via `retire::drop_resources_async`
/// (ensuring `PlacedDefaultBufPool` blocks are cleanly released even when no new uploads arrive, e.g. Pause Menu).
/// Uses `try_lock()` so the Present thread never blocks on a background buffer-upload worker.
pub fn upload_dma_completed_fv_and_drain_ka() -> u64 {
    let Some(cell) = UPLOAD_DMA.get() else {
        return u64::MAX - 1;
    };
    let mut drained: Vec<ID3D12Resource> = Vec::new();
    let done = if let Some(mut guard) = cell.try_lock() {
        let Some(ring) = guard.as_mut() else {
            return u64::MAX - 1;
        };
        let d = unsafe { ring.fence.GetCompletedValue() };
        if d != u64::MAX {
            BUF_UPLOAD_COMPLETED_FV.store(d, Ordering::Release);
            let open = ring.open_slot;
            for (i, slot) in ring.slots.iter_mut().enumerate() {
                if Some(i) != open
                    && slot.pending_fv != 0
                    && slot.pending_fv <= d
                    && !slot.keep_alive.is_empty()
                {
                    drained.extend(slot.keep_alive.drain(..));
                }
            }
        }
        d
    } else {
        BUF_UPLOAD_COMPLETED_FV.load(Ordering::Acquire)
    };
    if !drained.is_empty() {
        crate::retire::drop_resources_async(drained);
    }
    done
}

/// Returns the completed value of `UploadDmaRing`'s fence (`u64::MAX - 1` if uninitialized).
pub fn upload_dma_completed_fv() -> u64 {
    if let Some(fence) = BUF_UPLOAD_FENCE.get() {
        return unsafe { fence.GetCompletedValue() };
    }
    let Some(cell) = UPLOAD_DMA.get() else {
        return u64::MAX - 1;
    };
    let guard = cell.lock();
    let Some(ring) = guard.as_ref() else {
        return u64::MAX - 1;
    };
    unsafe { ring.fence.GetCompletedValue() }
}

/// Flushes any open batched `UploadDmaRing` command list so `RetireStamp::capture()` captures
/// queue fences AFTER all pending `CopyBufferRegion` ops have been submitted to `Q_COPY_0`.
#[allow(dead_code)]
pub fn flush_open_upload_dma() {
    if !BUF_UPLOAD_HAS_OPEN.load(Ordering::Acquire) {
        return;
    }
    let Some(cell) = UPLOAD_DMA.get() else {
        return;
    };
    let mut guard = cell.lock();
    if guard.as_ref().is_some_and(|r| r.open_slot.is_some()) {
        if let Some(g) = device::gpu() {
            flush_open_batch_wait(&mut guard, g, false);
        }
    }
}

/// Flushes any open batched `UploadDmaRing` command list and returns `(borrowed ID3D12Fence*, fv)`
/// if DMA work is still pending on `g.upload_queue`, so `Q_DIRECT_0` / `Q_COMPUTE_0` / `Q_COPY_0`
/// emits one GPU-side `nq.Wait(fence, fv)`.
pub fn pending_upload_fence(out_fence: *mut *mut c_void, out_fv: *mut u64) -> u32 {
    if !out_fence.is_null() {
        unsafe { *out_fence = std::ptr::null_mut() };
    }
    if !out_fv.is_null() {
        unsafe { *out_fv = 0 };
    }
    let has_open = BUF_UPLOAD_HAS_OPEN.load(Ordering::Acquire);
    let last_fv = BUF_UPLOAD_LAST_FV.load(Ordering::Acquire);
    if !has_open {
        if last_fv == 0 {
            return 0;
        }
        if let Some(fence) = BUF_UPLOAD_FENCE.get() {
            let done = unsafe { fence.GetCompletedValue() };
            if done == u64::MAX || done >= last_fv {
                return 0;
            }
            if !out_fence.is_null() {
                unsafe { *out_fence = fence.as_raw() };
            }
            if !out_fv.is_null() {
                unsafe { *out_fv = last_fv };
            }
            return 1;
        }
    }
    let Some(cell) = UPLOAD_DMA.get() else {
        return 0;
    };
    let mut guard = cell.lock();
    if guard.as_ref().is_some_and(|r| r.open_slot.is_some()) {
        if let Some(g) = device::gpu() {
            flush_open_batch_wait(&mut guard, g, true);
        }
    }
    let Some(ring) = guard.as_mut() else {
        return 0;
    };
    if ring.last_fv > 0 {
        let done = unsafe { ring.fence.GetCompletedValue() };
        if done != u64::MAX && done < ring.last_fv {
            if !out_fence.is_null() {
                unsafe { *out_fence = ring.fence.as_raw() };
            }
            if !out_fv.is_null() {
                unsafe { *out_fv = ring.last_fv };
            }
            return 1;
        }
    }
    0
}

fn record_buf_hist(usage_flags: u16, mem_flags: u16, has_ext: bool, has_init: bool) {
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let n = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let map = HIST_MAP.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
    {
        let mut h = map.lock();
        *h.entry((usage_flags, mem_flags, u8::from(has_ext), u8::from(has_init)))
            .or_insert(0) += 1;
    }
    if n == 250 || n == 1500 {
        let h = map.lock();
        let mut pairs: Vec<_> = h.iter().map(|(&k, &v)| (v, k)).collect();
        pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let top: Vec<String> = pairs
            .into_iter()
            .take(12)
            .map(|(c, (u, m, e, i))| format!("(u={u:#x},m={m:#x},ext={e},init={i})={c}"))
            .collect();
        safety::log_line(&format!(
            "NativeBuf stats@{n}: A={} B={} UAV={} RB={} ext={} mapR={} mapW={} dtor={} | top=[{}]",
            CNT_CLASS_A.load(Ordering::Relaxed),
            CNT_CLASS_B.load(Ordering::Relaxed),
            CNT_CLASS_UAV.load(Ordering::Relaxed),
            CNT_CLASS_RB.load(Ordering::Relaxed),
            CNT_EXT_PTR.load(Ordering::Relaxed),
            CNT_MAP_READ.load(Ordering::Relaxed),
            CNT_MAP_WRITE.load(Ordering::Relaxed),
            CNT_DESTROY.load(Ordering::Relaxed),
            top.join(", ")
        ));
    }
}

/// Replaces `0x0006dc20` (`sga::Buffer::Init(buf, init_desc) -> bool`).
pub extern "C" fn buf_init(buf: *mut u8, init_desc: *const u8) -> u8 {
    if buf.is_null() {
        return 0;
    }
    let Some(g) = device::gpu() else {
        safety::log_line("FATAL: buf_init called before NativeGpu init");
        return 0;
    };

    let (elem_count, elem_stride, usage_flags, mem_flags) = unsafe {
        let cnt = *(buf.add(0x08) as *const u32);
        let stride = (*(buf.add(0x0c) as *const u16)) & 0x0fff;
        let uflags = *(buf.add(0x0e) as *const u16);
        let mflags = *(buf.add(0x10) as *const u16);
        (cnt, stride, uflags, mflags)
    };
    let raw_size = (elem_count as u64).saturating_mul(elem_stride as u64);
    let (init_data, init_size, external_ptr) = if !init_desc.is_null() {
        unsafe {
            (
                *(init_desc as *const u64),
                *(init_desc.add(0x08) as *const u64),
                *(init_desc.add(0x10) as *const u64),
            )
        }
    } else {
        (0u64, 0u64, 0u64)
    };

    if raw_size == 0 && external_ptr == 0 {
        return 0;
    }

    let is_cbv = (usage_flags & 0x0004) != 0;
    let is_uav = (usage_flags & 0x0080) != 0;
    let is_copy_only = usage_flags == 0x0100;
    let has_copy_flag = (usage_flags & 0x0300) != 0;
    // Verified empirically against live RAGE buffers & 0x02474690 / 0x055ac2b0:
    //   0 = GPU-only, 1 = CPU WRITE / DYNAMIC (e.g. u=0x1 m=0x160b UI VBs, u=0x8 m=0x1689 SRVs),
    //   2 = CPU READ / READBACK (e.g. u=0x88 m=0x1692 UAV readbacks), 3 = CPU R/W.
    let cpu_access = ((mem_flags >> 3) & 3) as u8;

    record_buf_hist(
        usage_flags,
        mem_flags,
        external_ptr != 0,
        init_data != 0 && init_size > 0,
    );
    if external_ptr != 0 {
        let en = CNT_EXT_PTR.fetch_add(1, Ordering::Relaxed);
        if en < 24 {
            safety::log_line(&format!(
                "NativeBuf ext_ptr #{en}: ptr={external_ptr:#x} sz={raw_size} u={usage_flags:#x} m={mem_flags:#x} cpu_acc={cpu_access}"
            ));
        }
    }

    let alloc_size = if is_cbv {
        align_up(raw_size.max(1), 256)
    } else {
        align_up(raw_size.max(1), 16).max(256)
    };

    // 768B (`3 * 256`) alignment guarantees divisibility by both 256 and 12 (`R32G32B32_*` typed SRVs)
    let slab_align = if elem_stride > 0 && (elem_stride % 3) == 0 {
        768u64
    } else {
        256u64
    };
    let page_ded_sz = align_up(alloc_size, 65536);
    // Determine native PC D3D12 heap class strictly at allocation time (zero StagingPartners!):
    //   - cpu_access == 2 | 3 (CPU readback / R-W, including GPU UAV feedback u=0x88/0x188):
    //     persistent-mapped Write-Back READBACK or GetCustomHeapProperties(READBACK) (L0 WB | UAV).
    //   - cpu_access == 1 (CPU write, including CPU-written UAV):
    //     persistent-mapped ReBAR GPU_UPLOAD (fallback GetCustomHeapProperties(UPLOAD) L0 | UAV).
    //   - cpu_access == 0 (or external_ptr != 0):
    //     GPU-only DEFAULT (or GPU_UPLOAD CBV when external_ptr == 0 && is_cbv && !has_copy_flag).
    let mut was_recycled_ded = false;
    let (res, class, gpu_va, mapped_cpu, eff_alloc_size, init_srv_rel) =
        if external_ptr == 0 && (cpu_access == 2 || cpu_access == 3) {
            if !is_uav && cpu_access == 2 && (is_copy_only || (usage_flags & 0x000f) == 0) {
                let (r, gva, cpu) = if let Some(hit) = acquire_recycled_ded_buf(DED_KIND_RB_COPY, alloc_size) {
                    was_recycled_ded = true;
                    hit
                } else {
                    let r = match create_readback_buffer_pooled(g, alloc_size) {
                        Ok(r) => r,
                        Err(e) => {
                            safety::log_line(&format!(
                                "WARN: buf_init READBACK alloc failed (sz={alloc_size}B raw={raw_size}B u={usage_flags:#x} m={mem_flags:#x}): {e}"
                            ));
                            return 0;
                        }
                    };
                    let mut mp: *mut c_void = std::ptr::null_mut();
                    let map_res = unsafe { r.Map(0, None, Some(&mut mp)) };
                    if map_res.is_err() || mp.is_null() {
                        safety::log_line(&format!(
                            "WARN: buf_init READBACK Map failed (sz={alloc_size}B hr={:?} mp={mp:p})",
                            map_res.err().map(|e| e.code())
                        ));
                        return 0;
                    }
                    let gva = unsafe { r.GetGPUVirtualAddress() };
                    (r, gva, mp as u64)
                };
                CNT_CLASS_RB.fetch_add(1, Ordering::Relaxed);
                (r, BufClass::ReadbackDedicated { kind: DED_KIND_RB_COPY }, gva, cpu, alloc_size, 0u16)
            } else {
                let kind = if is_uav { DED_KIND_RB_CUSTOM_UAV } else { DED_KIND_RB_CUSTOM };
                let ded_sz = if is_uav { page_ded_sz } else { alloc_size };
                let (r, gva, cpu) = if let Some(hit) = acquire_recycled_ded_buf(kind, ded_sz) {
                    was_recycled_ded = true;
                    hit
                } else {
                    let wb_heap =
                        unsafe { g.device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK) };
                    let flags = if is_uav {
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_FLAG_NONE
                    };
                    let Ok(r) = create_d3d_buffer_with_heap(
                        &g.device,
                        ded_sz,
                        &wb_heap,
                        flags,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        false,
                    ) else {
                        return 0;
                    };
                    let mut mp: *mut c_void = std::ptr::null_mut();
                    if unsafe { r.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
                        return 0;
                    }
                    let gva = unsafe { r.GetGPUVirtualAddress() };
                    (r, gva, mp as u64)
                };
                CNT_CLASS_RB.fetch_add(1, Ordering::Relaxed);
                (r, BufClass::ReadbackDedicated { kind }, gva, cpu, ded_sz, 0u16)
            }
        } else if is_uav && cpu_access == 1 && external_ptr == 0 {
            let ded_sz = page_ded_sz;
            if use_staged_default_uav(g) {
                let Ok(r) = create_default_buffer_pooled(
                    g,
                    ded_sz,
                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ) else {
                    return 0;
                };
                let gva = unsafe { r.GetGPUVirtualAddress() };
                CNT_CLASS_UAV.fetch_add(1, Ordering::Relaxed);
                if crate::profile::enabled() {
                    let (_, crva, chain) = crate::profile::unwind_current_ia_caller();
                    UP_UAV_PROF
                        .get_or_init(|| Mutex::new(FxHashMap::default()))
                        .lock()
                        .insert(
                            buf as usize,
                            UpUavProfEntry {
                                size: raw_size,
                                alloc_size: ded_sz,
                                elem_stride,
                                usage_flags,
                                mem_flags,
                                gpu_va: gva,
                                caller_rva: crva,
                                caller_chain: chain,
                                map_total: 0,
                                map_in_win: 0,
                                unmap_total: 0,
                                unmap_in_win: 0,
                                unmap_with_range: 0,
                                max_extra_off: 0,
                                max_written_end: 0,
                                destroyed: false,
                            },
                        );
                }
                (r, BufClass::StagedDefault { is_uav: true }, gva, 0u64, ded_sz, 0u16)
            } else {
                let (r, gva, cpu) = if let Some(hit) = acquire_recycled_ded_buf(DED_KIND_UP_UAV, ded_sz) {
                    was_recycled_ded = true;
                    hit
                } else {
                    let created = create_d3d_buffer(
                        &g.device,
                        ded_sz,
                        D3D12_HEAP_TYPE_GPU_UPLOAD,
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        false,
                    )
                    .or_else(|_| {
                        let up_heap =
                            unsafe { g.device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_UPLOAD) };
                        create_d3d_buffer_with_heap(
                            &g.device,
                            ded_sz,
                            &up_heap,
                            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COMMON,
                            None,
                            false,
                        )
                    });
                    let Ok(r) = created else {
                        return 0;
                    };
                    let mut mp: *mut c_void = std::ptr::null_mut();
                    if unsafe { r.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
                        return 0;
                    }
                    let gva = unsafe { r.GetGPUVirtualAddress() };
                    (r, gva, mp as u64)
                };
                CNT_CLASS_A.fetch_add(1, Ordering::Relaxed);
                if crate::profile::enabled() {
                    let (_, crva, chain) = crate::profile::unwind_current_ia_caller();
                    UP_UAV_PROF
                        .get_or_init(|| Mutex::new(FxHashMap::default()))
                        .lock()
                        .insert(
                            buf as usize,
                            UpUavProfEntry {
                                size: raw_size,
                                alloc_size: ded_sz,
                                elem_stride,
                                usage_flags,
                                mem_flags,
                                gpu_va: gva,
                                caller_rva: crva,
                                caller_chain: chain,
                                map_total: 0,
                                map_in_win: 0,
                                unmap_total: 0,
                                unmap_in_win: 0,
                                unmap_with_range: 0,
                                max_extra_off: 0,
                                max_written_end: 0,
                                destroyed: false,
                            },
                        );
                }
                (r, BufClass::UploadDedicated { kind: DED_KIND_UP_UAV }, gva, cpu, ded_sz, 0u16)
            }
        } else if is_uav {
            // GPU-only UAV buffers live in DEFAULT | ALLOW_UNORDERED_ACCESS (padded within 64 KiB page),
            // allocated from 64 MiB PlacedDefaultBufPool heaps when <= 16 MiB (zero WDDM paging sync!).
            let ded_sz = page_ded_sz;
            let Ok(r) = create_default_buffer_pooled(
                g,
                ded_sz,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ) else {
                return 0;
            };
            let gva = unsafe { r.GetGPUVirtualAddress() };
            CNT_CLASS_UAV.fetch_add(1, Ordering::Relaxed);
            (
                r,
                BufClass::DefaultDedicated { is_uav: true },
                gva,
                0u64,
                ded_sz,
                0u16,
            )
        } else if external_ptr == 0
            && (cpu_access == 1 || (is_cbv && !has_copy_flag && cpu_access == 0))
        {
            // Class A (CPU-written dynamic SRV/VB/IB/CBV): persistent-mapped GPU_UPLOAD (ReBAR VRAM)
            // when ReBAR is supported; on non-ReBAR (`!gpu_upload_heap_supported`) GPUs, migrate
            // `>= 16 KiB` non-CBV `cpu_access == 1` buffers into independent native `DEFAULT` VRAM
            // (`PlacedDefaultBufPool`) with lazy `UPLOAD` staging + batched `Q_COPY_0` DMA on `Unmap`.
            CNT_CLASS_A.fetch_add(1, Ordering::Relaxed);
            let has_init = init_data != 0 && init_size > 0;
            if should_stage_class_a(usage_flags, cpu_access, alloc_size, use_staged_default_uav(g)) {
                let ded_sz = page_ded_sz;
                let Ok(r) = create_default_buffer_pooled(g, ded_sz, D3D12_RESOURCE_FLAG_NONE)
                else {
                    return 0;
                };
                let gva = unsafe { r.GetGPUVirtualAddress() };
                prof_class_a_record_create(
                    buf as usize,
                    raw_size,
                    ded_sz,
                    elem_stride,
                    usage_flags,
                    mem_flags,
                    2,
                    has_init,
                );
                (r, BufClass::StagedDefault { is_uav: false }, gva, 0u64, ded_sz, 0u16)
            } else if !has_copy_flag && alloc_size <= UPLOAD_SLAB_MAX_ALLOC {
                let slab_sz = align_up(alloc_size, 256);
                match alloc_from_upload_slab(g, slab_sz, slab_align) {
                    Ok((slab_idx, slab_off, r, cpu, gva, srel)) => {
                        prof_class_a_record_create(
                            buf as usize,
                            raw_size,
                            slab_sz,
                            elem_stride,
                            usage_flags,
                            mem_flags,
                            1,
                            has_init,
                        );
                        (
                            r,
                            BufClass::UploadSlab { slab_idx, slab_off },
                            gva,
                            cpu,
                            slab_sz,
                            srel,
                        )
                    }
                    Err(_) => return 0,
                }
            } else {
                let ded_sz = page_ded_sz;
                let res_tuple =
                    if let Some((r, gva, cpu)) = acquire_recycled_ded_buf(DED_KIND_UP, ded_sz) {
                        was_recycled_ded = true;
                        (
                            r,
                            BufClass::UploadDedicated { kind: DED_KIND_UP },
                            gva,
                            cpu,
                            ded_sz,
                            0u16,
                        )
                    } else {
                        match create_upload_buffer(g, ded_sz, None) {
                            Ok((r, cpu)) => {
                                let gva = unsafe { r.GetGPUVirtualAddress() };
                                (
                                    r,
                                    BufClass::UploadDedicated { kind: DED_KIND_UP },
                                    gva,
                                    cpu,
                                    ded_sz,
                                    0u16,
                                )
                            }
                            Err(_) => return 0,
                        }
                    };
                prof_class_a_record_create(
                    buf as usize,
                    raw_size,
                    ded_sz,
                    elem_stride,
                    usage_flags,
                    mem_flags,
                    0,
                    has_init,
                );
                res_tuple
            }
        } else if !has_copy_flag && alloc_size <= DEFAULT_SLAB_MAX_ALLOC && cpu_access == 0 {
            CNT_CLASS_B.fetch_add(1, Ordering::Relaxed);
            let slab_sz = align_up(alloc_size, 256);
            let class_tag = if slab_sz <= DEFAULT_SLAB_SMALL_MAX {
                DEF_CLASS_SMALL
            } else {
                DEF_CLASS_MEDIUM
            };
            match alloc_from_default_slab(g, slab_sz, slab_align, class_tag) {
                Ok((slab_idx, slab_off, r, gva, srel)) => (
                    r,
                    BufClass::DefaultSlab { slab_idx, slab_off },
                    gva,
                    0u64,
                    slab_sz,
                    srel,
                ),
                Err(_) => return 0,
            }
        } else {
            // Class B: GPU-only DEFAULT (pooled via PlacedDefaultBufPool when <= 16 MiB!)
            let ded_sz = page_ded_sz;
            let Ok(r) = create_default_buffer_pooled(g, ded_sz, D3D12_RESOURCE_FLAG_NONE) else {
                return 0;
            };
            let gva = unsafe { r.GetGPUVirtualAddress() };
            CNT_CLASS_B.fetch_add(1, Ordering::Relaxed);
            (
                r,
                BufClass::DefaultDedicated { is_uav: false },
                gva,
                0u64,
                ded_sz,
                0u16,
            )
        };

    // Populate initial data cleanly
    let (src_ptr, src_len) = if external_ptr != 0 {
        (external_ptr, raw_size)
    } else if init_data != 0 && init_size > 0 {
        (init_data, init_size.min(eff_alloc_size))
    } else {
        (0u64, 0u64)
    };

    let is_ext_src = external_ptr != 0;
    let src_ready = !is_ext_src
        || !vmem::is_in_streaming_pool_bitmap(src_ptr)
        || vmem::fast_mapped_end(src_ptr, 4096).is_some();

    let mut init_staged_cpu: Option<(u64, u64)> = None;
    let staged_uav = if let BufClass::StagedDefault { is_uav } = class {
        let st = Arc::new(StagedUavState::new());
        if src_ptr != 0 && src_len > 0 && src_ready {
            // Pre-populate the persistent-mapped `UPLOAD` staging buffer with `init_data` so any
            // subsequent partial `res_map` overwrite preserves untouched initial bytes on `Unmap`.
            let seeded = create_d3d_buffer(
                &g.device,
                eff_alloc_size,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                false,
            )
            .ok()
            .and_then(|stg_r| {
                let mut mp: *mut c_void = std::ptr::null_mut();
                if unsafe { stg_r.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
                    return None;
                }
                let stg_cpu = mp as u64;
                unsafe {
                    copy_buf_init_src(src_ptr, stg_cpu as *mut u8, src_len as usize, is_ext_src);
                    if src_len < eff_alloc_size {
                        std::ptr::write_bytes(
                            (stg_cpu + src_len) as *mut u8,
                            0,
                            (eff_alloc_size - src_len) as usize,
                        );
                    }
                }
                let copy_len = raw_size.max(src_len).min(eff_alloc_size);
                UPLOAD_DMA_BUF_INIT_CALLS.fetch_add(1, Ordering::Relaxed);
                UPLOAD_DMA_BUF_INIT_BYTES.fetch_add(copy_len, Ordering::Relaxed);
                st.last_unmap_present_seq.store(
                    pack_staged_unmap_epoch(safety::completed_present_seq(), true),
                    Ordering::Release,
                );
                let fv = enqueue_buffer_upload_dma_batched(
                    g,
                    &res,
                    0,
                    &stg_r,
                    0,
                    copy_len,
                    is_uav,
                    None,
                    Some(Arc::clone(&st)),
                );
                st.last_copy_fv.store(fv, Ordering::Release);
                let _ = st.staging.set(Some((stg_r, stg_cpu)));
                init_staged_cpu = Some((stg_cpu, stg_cpu + eff_alloc_size));
                Some(())
            });
            if seeded.is_none() {
                UPLOAD_DMA_BUF_INIT_CALLS.fetch_add(1, Ordering::Relaxed);
                UPLOAD_DMA_BUF_INIT_BYTES.fetch_add(src_len, Ordering::Relaxed);
                upload_cpu_bytes_to_default(g, &res, 0, src_ptr, src_len, is_ext_src);
                st.last_copy_fv
                    .store(capture_upload_dma_fv(), Ordering::Release);
                st.last_unmap_present_seq.store(
                    pack_staged_unmap_epoch(safety::completed_present_seq(), true),
                    Ordering::Release,
                );
            }
        }
        Some(st)
    } else {
        None
    };

    match class {
        BufClass::UploadSlab { .. }
        | BufClass::UploadDedicated { .. }
        | BufClass::ReadbackDedicated { .. } => {
            if src_ptr != 0 && src_len > 0 {
                unsafe {
                    copy_buf_init_src(src_ptr, mapped_cpu as *mut u8, src_len as usize, is_ext_src);
                }
                if src_len < eff_alloc_size {
                    unsafe {
                        std::ptr::write_bytes(
                            (mapped_cpu + src_len) as *mut u8,
                            0,
                            (eff_alloc_size - src_len) as usize,
                        );
                    }
                }
            } else if was_recycled_ded || eff_alloc_size <= 65536 {
                unsafe { std::ptr::write_bytes(mapped_cpu as *mut u8, 0, eff_alloc_size as usize) };
            }
        }
        BufClass::DefaultSlab { slab_off, .. } => {
            if src_ptr != 0 && src_len > 0 && src_ready {
                UPLOAD_DMA_BUF_INIT_CALLS.fetch_add(1, Ordering::Relaxed);
                UPLOAD_DMA_BUF_INIT_BYTES.fetch_add(src_len, Ordering::Relaxed);
                if crate::profile::diag_lowframe_enabled() {
                    crate::profile::lowframe_note_buf_dma(src_len, is_ext_src, true);
                }
                upload_cpu_bytes_to_default(g, &res, slab_off, src_ptr, src_len, is_ext_src);
            }
        }
        BufClass::DefaultDedicated { .. }
        | BufClass::PlacedRg
        | BufClass::Big0Unified => {
            if src_ptr != 0 && src_len > 0 && src_ready {
                UPLOAD_DMA_BUF_INIT_CALLS.fetch_add(1, Ordering::Relaxed);
                UPLOAD_DMA_BUF_INIT_BYTES.fetch_add(src_len, Ordering::Relaxed);
                if crate::profile::diag_lowframe_enabled() {
                    crate::profile::lowframe_note_buf_dma(src_len, is_ext_src, false);
                }
                upload_cpu_bytes_to_default(g, &res, 0, src_ptr, src_len, is_ext_src);
            }
        }
        BufClass::StagedDefault { .. } => {}
    }

    let res_raw = res.as_raw() as usize;
    let is_slab = matches!(
        class,
        BufClass::UploadSlab { .. } | BufClass::DefaultSlab { .. }
    );
    // Keep `[buf+0x20] = NULL` on sub-allocated slab buffers so RAGE's SRV creation (`0x15e6d5c`,
    // `0x5bdba5a`) passes `[buf+0x38]` (`gpu_va`) to `CreatePlacedSRV_X` with exact `slab_off`!
    let res_owned_for_rage = if is_slab {
        std::ptr::null_mut()
    } else {
        res.clone().into_raw()
    };
    let owned_mem = external_ptr == 0;
    let cpu_field = if external_ptr != 0 {
        external_ptr
    } else {
        mapped_cpu
    };

    let meta = Arc::new(NativeBufferMeta {
        buf_obj: buf as usize,
        res,
        res_raw,
        class,
        size: raw_size,
        alloc_size: eff_alloc_size,
        gpu_va,
        mapped_cpu,
        external_ptr,
        usage_flags,
        mem_flags: if owned_mem { mem_flags | 4 } else { mem_flags },
        backing_heap: None,
        sys_raw_srv_rel: AtomicU16::new(init_srv_rel),
        staged_uav,
    });

    {
        let mut reg = registry().write();
        reg.by_buf.insert(buf as usize, meta);
        LIVE_BUF_COUNT.fetch_add(1, Ordering::Relaxed);
        match class {
            BufClass::UploadSlab { .. } => {
                LIVE_UPLOAD_SLAB_USED_BYTES.fetch_add(eff_alloc_size, Ordering::Relaxed);
            }
            BufClass::DefaultSlab { .. } => {
                LIVE_DEFAULT_SLAB_USED_BYTES.fetch_add(eff_alloc_size, Ordering::Relaxed);
            }
            BufClass::UploadDedicated { .. } => {
                LIVE_UPLOAD_DED_BYTES.fetch_add(eff_alloc_size, Ordering::Relaxed);
                reg.insert_gpu_range(GpuRange {
                    gpu_start: gpu_va,
                    gpu_end: gpu_va + eff_alloc_size,
                    res_raw,
                });
                reg.insert_cpu_range(mapped_cpu, mapped_cpu + eff_alloc_size);
            }
            BufClass::ReadbackDedicated { .. } => {
                LIVE_READBACK_DED_BYTES.fetch_add(eff_alloc_size, Ordering::Relaxed);
                reg.insert_gpu_range(GpuRange {
                    gpu_start: gpu_va,
                    gpu_end: gpu_va + eff_alloc_size,
                    res_raw,
                });
                reg.insert_cpu_range(mapped_cpu, mapped_cpu + eff_alloc_size);
            }
            BufClass::DefaultDedicated { .. } | BufClass::StagedDefault { .. } => {
                LIVE_DEFAULT_DED_BYTES.fetch_add(eff_alloc_size, Ordering::Relaxed);
                reg.insert_gpu_range(GpuRange {
                    gpu_start: gpu_va,
                    gpu_end: gpu_va + eff_alloc_size,
                    res_raw,
                });
                if let Some((cs, ce)) = init_staged_cpu {
                    reg.insert_cpu_range(cs, ce);
                }
            }
            BufClass::PlacedRg => {
                reg.insert_gpu_range(GpuRange {
                    gpu_start: gpu_va,
                    gpu_end: gpu_va + eff_alloc_size,
                    res_raw,
                });
            }
            BufClass::Big0Unified => {}
        }
        if external_ptr != 0 {
            reg.insert_ext_buf(external_ptr, raw_size, buf as usize);
        }
    }

    // Write native fields into RAGE's sga::Buffer struct
    unsafe {
        if owned_mem {
            *(buf.add(0x10) as *mut u8) |= 4;
        }
        *(buf.add(0x18) as *mut u64) = cpu_field;
        *(buf.add(0x20) as *mut *mut c_void) = res_owned_for_rage;
        *(buf.add(0x38) as *mut u64) = gpu_va;

        if is_cbv {
            // Allocate persistent CBV descriptor handle directly from native sidecar Pool 0
            // and populate it with a real native PC `CreateConstantBufferView` matching
            // DXIL `cbufferLoadLegacy` (`(13, 0x1_0000)`).
            //
            // Both `gpu_va` (256B-aligned slab/dedicated base) and `eff_alloc_size` (256B-aligned)
            // satisfy D3D12 CBV alignment requirements natively at creation time.
            //
            //
            //
            //
            //
            //
            //
            //
            //
            //
            //
            //
            //
            let mut cbv_handle: u64 = 0;
            crate::descriptors::pool0_alloc(&mut cbv_handle);
            *(buf.add(0x38) as *mut u64) = cbv_handle;
            if cbv_handle != 0 {
                crate::descriptors::create_cbv(
                    res_raw as *mut c_void,
                    gpu_va,
                    eff_alloc_size,
                    cbv_handle,
                );
            }
        }
    }

    1
}

/// Replaces `0x04fafdb0` (`sga::Buffer::Destroy(buf)`).
pub extern "C" fn buf_destroy(buf: *mut u8) {
    if buf.is_null() {
        return;
    }
    CNT_DESTROY.fetch_add(1, Ordering::Relaxed);
    BUF_DESTROY_GEN.fetch_add(1, Ordering::Release);
    let usage_flags = unsafe { *(buf.add(0x0e) as *const u16) };
    let mem_flags = unsafe { *(buf.add(0x10) as *const u16) };
    let res_ptr = unsafe { *(buf.add(0x20) as *const *mut c_void) };
    let cpu_ptr = unsafe { *(buf.add(0x18) as *const u64) };
    let field_38 = unsafe { *(buf.add(0x38) as *const u64) };

    let removed = {
        let mut reg = registry().write();
        if let Some(meta) = reg.by_buf.remove(&(buf as usize)) {
            let _ = LIVE_BUF_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
            if meta.external_ptr != 0 {
                reg.remove_ext_buf(meta.external_ptr, buf as usize);
            }
            match meta.class {
                BufClass::UploadSlab { .. } => {
                    prof_class_a_record_destroy(meta.buf_obj);
                }
                BufClass::DefaultSlab { .. } | BufClass::Big0Unified => {}
                BufClass::UploadDedicated { kind } => {
                    if kind == DED_KIND_UP_UAV && crate::profile::enabled() {
                        if let Some(mtx) = UP_UAV_PROF.get() {
                            if let Some(e) = mtx.lock().get_mut(&meta.buf_obj) {
                                e.destroyed = true;
                            }
                        }
                    } else if kind == DED_KIND_UP {
                        prof_class_a_record_destroy(meta.buf_obj);
                    }
                    let _ = LIVE_UPLOAD_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    reg.remove_cpu_range(meta.mapped_cpu, meta.mapped_cpu + meta.alloc_size);
                }
                BufClass::ReadbackDedicated { .. } => {
                    let _ = LIVE_READBACK_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    reg.remove_cpu_range(meta.mapped_cpu, meta.mapped_cpu + meta.alloc_size);
                }
                BufClass::DefaultDedicated { .. } => {
                    let _ = LIVE_DEFAULT_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                }
                BufClass::StagedDefault { is_uav } => {
                    if is_uav {
                        if crate::profile::enabled() {
                            if let Some(mtx) = UP_UAV_PROF.get() {
                                if let Some(e) = mtx.lock().get_mut(&meta.buf_obj) {
                                    e.destroyed = true;
                                }
                            }
                        }
                    } else {
                        prof_class_a_record_destroy(meta.buf_obj);
                    }
                    let _ = LIVE_DEFAULT_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    if let Some(Some((_, stg_cpu))) =
                        meta.staged_uav.as_ref().and_then(|s| s.staging.get())
                    {
                        reg.remove_cpu_range(*stg_cpu, *stg_cpu + meta.alloc_size);
                    }
                }
                BufClass::PlacedRg => {
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                }
            }
            Some(meta)
        } else {
            None
        }
    };

    unsafe {
        *(buf.add(0x20) as *mut u64) = 0;
    }

    if let Some(meta) = removed {
        let recycle_kind = match meta.class {
            BufClass::UploadDedicated { kind } | BufClass::ReadbackDedicated { kind }
                if meta.alloc_size <= DED_BUF_RECYCLE_MAX_ENTRY_BYTES && meta.mapped_cpu != 0 =>
            {
                Some(kind)
            }
            _ => None,
        };
        if let Some(kind) = recycle_kind {
            if !res_ptr.is_null() {
                if res_ptr as usize == meta.res_raw {
                    let _rage_ref = unsafe { ID3D12Resource::from_raw(res_ptr) };
                    drop(_rage_ref);
                } else {
                    retire::retire_com(res_ptr);
                }
            }
            crate::descriptors::scrub_retired_resource(meta.res_raw);
            retire::enqueue_ded_buf_recycle(
                kind,
                meta.alloc_size,
                meta.res.clone(),
                meta.gpu_va,
                meta.mapped_cpu,
            );
        } else {
            // Retire the COM reference held in [buf+0x20]
            if !res_ptr.is_null() {
                retire::retire_com(res_ptr);
            }
            match meta.class {
                BufClass::UploadSlab { slab_idx, slab_off } => {
                    retire::enqueue_slab_block(slab_idx, slab_off, meta.alloc_size);
                }
                BufClass::DefaultSlab { slab_idx, slab_off } => {
                    retire::enqueue_default_slab_block(slab_idx, slab_off, meta.alloc_size);
                }
                BufClass::UploadDedicated { .. }
                | BufClass::ReadbackDedicated { .. }
                | BufClass::DefaultDedicated { .. }
                | BufClass::StagedDefault { .. }
                | BufClass::PlacedRg => {
                    crate::descriptors::scrub_retired_resource(meta.res_raw);
                    retire::enqueue_resource(meta.res.clone());
                    if let Some(Some((stg_res, _))) =
                        meta.staged_uav.as_ref().and_then(|s| s.staging.get())
                    {
                        retire::enqueue_resource(stg_res.clone());
                    }
                    if let Some(ref h) = meta.backing_heap {
                        retire::enqueue_heap(h.clone());
                    }
                }
                BufClass::Big0Unified => {}
            }
        }
        if !matches!(meta.class, BufClass::Big0Unified) && (usage_flags & 4) != 0 && field_38 != 0 {
            crate::descriptors::pool0_free(field_38);
        }
        unsafe {
            *(buf.add(0x18) as *mut u64) = 0;
        }
        return;
    }

    // Fallback for non-native resources (e.g. legacy sga::Image destroyed through base path)
    if !res_ptr.is_null() {
        retire::retire_com(res_ptr);
    }
    if (mem_flags & 4) != 0 && cpu_ptr != 0 {
        free_mem((mem_flags & 3) as u32, cpu_ptr);
    }
    if (usage_flags & 4) != 0 && field_38 != 0 {
        crate::descriptors::pool0_free(field_38);
    }
}

/// Phase 1 (pure in-memory detach, safe under `VMEM_OS_LOCK`): removes all placed `sga::Buffer`s
/// (`external_ptr` overlapping any `[va, va + bytes)` run) from the VA-indexed registry in ONE
/// read/write pass. Automatically normalizes (sorts & coalesces) `runs` if a caller ever passes
/// unsorted or overlapping intervals so `partition_point` never misses an unmap.
pub(crate) fn detach_va_unmap_batch(runs: &[(u64, u64)]) -> Vec<Arc<NativeBufferMeta>> {
    if runs.is_empty() || EXT_BUF_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let is_sorted_disjoint = runs.windows(2).all(|w| {
        w[0].0 != 0 && w[0].1 != 0 && w[1].0 != 0 && w[1].1 != 0
            && w[0].0.saturating_add(w[0].1) <= w[1].0
    });
    let normalized_owned: Vec<(u64, u64)>;
    let sorted_runs: &[(u64, u64)] = if is_sorted_disjoint && runs[0].0 != 0 && runs[0].1 != 0 {
        runs
    } else {
        let mut tmp: Vec<(u64, u64)> = runs
            .iter()
            .copied()
            .filter(|&(va, bytes)| va != 0 && bytes != 0)
            .collect();
        if tmp.is_empty() {
            return Vec::new();
        }
        tmp.sort_unstable_by_key(|&(va, _)| va);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(tmp.len());
        for (va, bytes) in tmp {
            let end = va.saturating_add(bytes);
            if let Some(last) = merged.last_mut() {
                let last_end = last.0.saturating_add(last.1);
                if va <= last_end {
                    if end > last_end {
                        last.1 = end - last.0;
                    }
                    continue;
                }
            }
            merged.push((va, bytes));
        }
        normalized_owned = merged;
        &normalized_owned
    };
    // Build merged candidate scan windows `[lo, hi)` strictly bounded by `EXT_SMALL_MAX_BYTES`
    // (256 KiB) for `ext_small_by_va`, while large buffers (`> 256 KiB`) are checked via the tiny
    // `ext_large` map — zero `by_buf` lookups and zero unbounded BTreeMap scans!
    let mut windows: Vec<(u64, u64)> = Vec::with_capacity(sorted_runs.len().min(32));
    for &(va, bytes) in sorted_runs {
        let lo = va.saturating_sub(EXT_SMALL_MAX_BYTES);
        let hi = va.saturating_add(bytes);
        if let Some(last) = windows.last_mut()
            && lo <= last.1
        {
            if hi > last.1 {
                last.1 = hi;
            }
            continue;
        }
        windows.push((lo, hi));
    }
    if windows.is_empty() {
        return Vec::new();
    }
    let overlaps_any = |ext_start: u64, ext_end: u64| -> bool {
        // Binary search `sorted_runs` (guaranteed sorted & disjoint): first run with `va >= ext_end`
        let idx = sorted_runs.partition_point(|&(va, _)| va < ext_end);
        let mut j = idx;
        while j > 0 {
            j -= 1;
            let (rva, rlen) = sorted_runs[j];
            if rva.saturating_add(rlen) > ext_start {
                return true;
            }
            break;
        }
        false
    };
    {
        let reg = registry().read();
        let mut has_hit = false;
        for (_, &(ext_va, ext_end)) in &reg.ext_large {
            if overlaps_any(ext_va, ext_end) {
                has_hit = true;
                break;
            }
        }
        if !has_hit {
            'scan: for &(wlo, whi) in &windows {
                for (&ext_va, entries) in reg.ext_small_by_va.range(wlo..whi) {
                    for &(_, ext_end) in entries {
                        if overlaps_any(ext_va, ext_end) {
                            has_hit = true;
                            break 'scan;
                        }
                    }
                }
            }
        }
        if !has_hit {
            return Vec::new();
        }
    }
    let mut reg = registry().write();
    let mut keys = Vec::new();
    for (&k, &(ext_va, ext_end)) in &reg.ext_large {
        if overlaps_any(ext_va, ext_end) {
            keys.push(k);
        }
    }
    for &(wlo, whi) in &windows {
        for (&ext_va, entries) in reg.ext_small_by_va.range(wlo..whi) {
            for &(k, ext_end) in entries {
                if overlaps_any(ext_va, ext_end) {
                    keys.push(k);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        if let Some(meta) = reg.by_buf.remove(&k) {
            let _ = LIVE_BUF_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
            reg.remove_ext_buf(meta.external_ptr, k);
            match meta.class {
                BufClass::UploadSlab { .. } => {
                    prof_class_a_record_destroy(meta.buf_obj);
                }
                BufClass::DefaultSlab { .. } | BufClass::Big0Unified => {}
                BufClass::UploadDedicated { kind } => {
                    if kind == DED_KIND_UP_UAV && crate::profile::enabled() {
                        if let Some(mtx) = UP_UAV_PROF.get() {
                            if let Some(e) = mtx.lock().get_mut(&meta.buf_obj) {
                                e.destroyed = true;
                            }
                        }
                    } else if kind == DED_KIND_UP {
                        prof_class_a_record_destroy(meta.buf_obj);
                    }
                    let _ = LIVE_UPLOAD_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    reg.remove_cpu_range(meta.mapped_cpu, meta.mapped_cpu + meta.alloc_size);
                }
                BufClass::ReadbackDedicated { .. } => {
                    let _ = LIVE_READBACK_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    reg.remove_cpu_range(meta.mapped_cpu, meta.mapped_cpu + meta.alloc_size);
                }
                BufClass::DefaultDedicated { .. } => {
                    let _ = LIVE_DEFAULT_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                }
                BufClass::StagedDefault { is_uav } => {
                    if is_uav {
                        if crate::profile::enabled() {
                            if let Some(mtx) = UP_UAV_PROF.get() {
                                if let Some(e) = mtx.lock().get_mut(&meta.buf_obj) {
                                    e.destroyed = true;
                                }
                            }
                        }
                    } else {
                        prof_class_a_record_destroy(meta.buf_obj);
                    }
                    let _ = LIVE_DEFAULT_DED_BYTES
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                            Some(c.saturating_sub(meta.alloc_size))
                        });
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                    if let Some(Some((_, stg_cpu))) =
                        meta.staged_uav.as_ref().and_then(|s| s.staging.get())
                    {
                        reg.remove_cpu_range(*stg_cpu, *stg_cpu + meta.alloc_size);
                    }
                }
                BufClass::PlacedRg => {
                    reg.remove_gpu_range(meta.gpu_va, meta.res_raw);
                }
            }
            out.push(meta);
        }
    }
    if !out.is_empty() {
        BUF_DESTROY_GEN.fetch_add(1, Ordering::Release);
    }
    out
}

/// Phase 2 (runs OUTSIDE `VMEM_OS_LOCK`): scrubs descriptor slots and enqueues GPU retirement.
pub(crate) fn finish_va_unmap_batch(evicted: Vec<Arc<NativeBufferMeta>>) {
    for meta in evicted {
        match meta.class {
            BufClass::UploadSlab { slab_idx, slab_off } => {
                retire::enqueue_slab_block(slab_idx, slab_off, meta.alloc_size);
            }
            BufClass::DefaultSlab { slab_idx, slab_off } => {
                retire::enqueue_default_slab_block(slab_idx, slab_off, meta.alloc_size);
            }
            BufClass::UploadDedicated { .. }
            | BufClass::ReadbackDedicated { .. }
            | BufClass::DefaultDedicated { .. }
            | BufClass::StagedDefault { .. }
            | BufClass::PlacedRg => {
                crate::descriptors::scrub_retired_resource(meta.res_raw);
                retire::enqueue_resource(meta.res.clone());
                if let Some(Some((stg_res, _))) =
                    meta.staged_uav.as_ref().and_then(|s| s.staging.get())
                {
                    retire::enqueue_resource(stg_res.clone());
                }
                if let Some(ref h) = meta.backing_heap {
                    retire::enqueue_heap(h.clone());
                }
            }
            BufClass::Big0Unified => {}
        }
    }
}

/// Replaces `0x001086b0` (`sga::FreeMemory(pool_kind, ptr)`).
/// Protects native persistent-mapped D3D12 pointers from ever entering RAGE's CPU heap free.
pub extern "C" fn free_mem(pool_kind: u32, ptr: u64) {
    if ptr == 0 {
        return;
    }
    if registry().read().contains_cpu(ptr) {
        return;
    }
    unsafe {
        let is_big0: extern "C" fn(u64) -> u8 =
            std::mem::transmute(exe_base() + RVA_BIG0_CHECK_FREE);
        if is_big0(ptr) != 0 {
            return;
        }
        if (pool_kind & 0xff) <= 1 {
            let f01: extern "C" fn(u64) = std::mem::transmute(exe_base() + RVA_FREE_POOL01);
            f01(ptr);
        } else {
            let f23: extern "C" fn(u64) = std::mem::transmute(exe_base() + RVA_FREE_POOL23);
            f23(ptr);
        }
    }
}

#[inline]
unsafe fn clear_map_ctx(map_ctx: *mut u8) {
    unsafe {
        *(map_ctx as *mut u64) = 0;
        *(map_ctx.add(0x08) as *mut u64) = 0;
        *(map_ctx.add(0x10) as *mut u64) = 0;
        *(map_ctx.add(0x18) as *mut u32) = 0;
    }
}

/// Replaces `0x05121690` (`sga::Map(map_ctx) -> bool`).
pub extern "C" fn res_map(map_ctx: *mut u8) -> u8 {
    // Always consume the one-shot Update-thread DynamicBuffer::Map hint right at entry so it can
    // never leak across unrelated maps on the same thread.
    let is_upd_dynbuf_map = crate::frame_ring::take_update_thread_dynbuf_map_hint();
    if map_ctx.is_null() {
        return 0;
    }
    let obj = unsafe { *(map_ctx.add(0x30) as *const *mut u8) };
    if obj.is_null() {
        unsafe { clear_map_ctx(map_ctx) };
        return 0;
    }
    let mflags = unsafe { *(obj.add(0x10) as *const u16) };
    let obj_kind = mflags & 0x1f80;
    if obj_kind == 0x0980 {
        return unsafe { crate::image::img_map(map_ctx, obj, mflags) };
    }

    let sub_off = if (mflags & 0x2040) != 0 {
        unsafe { *(obj.add(0x14) as *const u32) as u64 }
    } else {
        0
    };

    let meta_opt = { registry().read().by_buf.get(&(obj as usize)).cloned() };
    if let Some(meta) = meta_opt {
        let extra_off = if obj_kind == 0x1600 {
            unsafe { *(map_ctx.add(0x38) as *const u32) as u64 }
        } else {
            sub_off
        };
        // Note: RAGE callers such as `sga::DynamicBuffer::Map` (`0x051215c6`, mode=2) and
        // `Scaleform::Render::MeshBuffer::Lock` (`0x007063d1`, mode=5 `MAP_WRITE_NO_OVERWRITE`)
        // write a map mode at `[map_ctx+0x3c]`, whereas some raw stack callers leave `+0x3c`
        // uninitialized; read/write direction always comes deterministically from `mem_flags`
        // (`cpu_access`: 1=WRITE, 2=READ, 3=RW, 0=WRITE).
        let cpu_access = ((meta.mem_flags >> 3) & 3) as u8;
        let want_read = cpu_access == 2 || cpu_access == 3;
        let want_write = cpu_access != 2;
        let mr = if want_read {
            CNT_MAP_READ.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            CNT_MAP_READ.load(Ordering::Relaxed)
        };
        let mw = if want_write {
            CNT_MAP_WRITE.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            CNT_MAP_WRITE.load(Ordering::Relaxed)
        };
        let total_maps = mr + mw;
        if total_maps == 50 || total_maps == 500 || total_maps == 5000 {
            safety::log_line(&format!(
                "NativeBuf map@{total_maps}: mapR={mr} mapW={mw} A={} B={} UAV={} RB={} dtor={}",
                CNT_CLASS_A.load(Ordering::Relaxed),
                CNT_CLASS_B.load(Ordering::Relaxed),
                CNT_CLASS_UAV.load(Ordering::Relaxed),
                CNT_CLASS_RB.load(Ordering::Relaxed),
                CNT_DESTROY.load(Ordering::Relaxed),
            ));
        }

        match meta.class {
            BufClass::UploadSlab { .. } | BufClass::UploadDedicated { .. } => {
                if matches!(meta.class, BufClass::UploadDedicated { kind: DED_KIND_UP_UAV })
                    && crate::profile::enabled()
                {
                    if let Some(mtx) = UP_UAV_PROF.get() {
                        if let Some(e) = mtx.lock().get_mut(&(obj as usize)) {
                            e.map_total += 1;
                            if crate::profile::in_window() {
                                e.map_in_win += 1;
                            }
                            if extra_off > e.max_extra_off {
                                e.max_extra_off = extra_off;
                            }
                        }
                    }
                } else if matches!(
                    meta.class,
                    BufClass::UploadSlab { .. } | BufClass::UploadDedicated { kind: DED_KIND_UP }
                ) {
                    prof_class_a_record_map(obj as usize, extra_off);
                }
                if want_read {
                    static WC_READ_WARN: AtomicU64 = AtomicU64::new(0);
                    if WC_READ_WARN.fetch_add(1, Ordering::Relaxed) < 16 {
                        safety::log_line(&format!(
                            "WARN: CPU READ on Class A GPU_UPLOAD buf={:#x} u={:#x} m={:#x} sz={}",
                            meta.buf_obj, meta.usage_flags, meta.mem_flags, meta.size
                        ));
                    }
                }
                unsafe {
                    *(map_ctx as *mut u64) = meta.mapped_cpu + extra_off;
                    *(map_ctx.add(0x08) as *mut u64) = 0;
                    *(map_ctx.add(0x10) as *mut u64) = 0; // persistent-mapped: Unmap is no-op
                    *(map_ctx.add(0x18) as *mut u32) = meta.size as u32;
                }
                return 1;
            }
            BufClass::StagedDefault { is_uav } => {
                if is_uav {
                    if crate::profile::enabled() {
                        if let Some(mtx) = UP_UAV_PROF.get() {
                            if let Some(e) = mtx.lock().get_mut(&(obj as usize)) {
                                e.map_total += 1;
                                if crate::profile::in_window() {
                                    e.map_in_win += 1;
                                }
                                if extra_off > e.max_extra_off {
                                    e.max_extra_off = extra_off;
                                }
                            }
                        }
                    }
                } else {
                    prof_class_a_record_map(obj as usize, extra_off);
                }
                let Some(g) = device::gpu() else {
                    unsafe { clear_map_ctx(map_ctx) };
                    return 0;
                };
                if let Some(st) = meta.staged_uav.as_deref() {
                    if is_upd_dynbuf_map {
                        st.is_update_thread.store(true, Ordering::Release);
                    }
                    let prev_fv = st.last_copy_fv.load(Ordering::Acquire);
                    if prev_fv != 0 {
                        wait_upload_dma_fv(g, prev_fv, is_uav);
                    }
                }
                let Some((_, stg_cpu)) = ensure_staged_uav_upload_buf(g, &meta) else {
                    unsafe { clear_map_ctx(map_ctx) };
                    return 0;
                };
                unsafe {
                    *(map_ctx as *mut u64) = *stg_cpu + extra_off;
                    *(map_ctx.add(0x08) as *mut u64) = 0;
                    *(map_ctx.add(0x10) as *mut *mut c_void) = STAGED_UAV_UNMAP_SENTINEL;
                    *(map_ctx.add(0x18) as *mut u32) = meta.size as u32;
                }
                return 1;
            }
            BufClass::ReadbackDedicated { .. } | BufClass::Big0Unified => {
                unsafe {
                    *(map_ctx as *mut u64) = meta.mapped_cpu + extra_off;
                    *(map_ctx.add(0x08) as *mut u64) = 0;
                    *(map_ctx.add(0x10) as *mut u64) = 0; // persistent-mapped WB: Unmap is no-op
                    *(map_ctx.add(0x18) as *mut u32) = meta.size as u32;
                }
                return 1;
            }
            BufClass::DefaultSlab { .. }
            | BufClass::DefaultDedicated { .. }
            | BufClass::PlacedRg => {
                static DEF_MAP_WARN: AtomicU64 = AtomicU64::new(0);
                if DEF_MAP_WARN.fetch_add(1, Ordering::Relaxed) < 16 {
                    safety::log_line(&format!(
                        "WARN: NativeBuf unexpected CPU Map on GPU-only DEFAULT buf={:#x} u={:#x} m={:#x} cpu_acc={cpu_access} sz={} ext={:#x}",
                        meta.buf_obj, meta.usage_flags, meta.mem_flags, meta.size, meta.external_ptr
                    ));
                }
                unsafe { clear_map_ctx(map_ctx) };
                return 0;
            }
        }
    }

    // Unregistered non-image object: fail closed (zero stale map_ctx outputs + no fallback mapping).
    unsafe { clear_map_ctx(map_ctx) };
    let n = d1_audit::note_res_map_unknown(obj as usize, obj_kind, mflags);
    debug_assert!(false, "unregistered sga::Map object #{n} obj={obj:p} kind={obj_kind:#x} mflags={mflags:#x}");
    0
}

/// Replaces `0x04e8abe0` (`sga::Unmap(map_ctx)`).
pub extern "C" fn res_unmap(map_ctx: *mut u8) {
    assert!(!map_ctx.is_null(), "null map context at 0x04e8abe0");
    if crate::profile::enabled() {
        let obj = unsafe { *(map_ctx.add(0x30) as *const *mut u8) };
        if !obj.is_null() {
            let wend = unsafe { *(map_ctx.add(0x28) as *const usize) } as u64;
            if let Some(mtx) = UP_UAV_PROF.get() {
                if let Some(e) = mtx.lock().get_mut(&(obj as usize)) {
                    e.unmap_total += 1;
                    if crate::profile::in_window() {
                        e.unmap_in_win += 1;
                    }
                    if wend > 0 {
                        e.unmap_with_range += 1;
                        if wend > e.max_written_end {
                            e.max_written_end = wend;
                        }
                    }
                }
            }
            prof_class_a_record_unmap(obj as usize, wend);
        }
    }
    let resource = unsafe { map_ctx.add(0x10).cast::<*mut c_void>() };
    let d3d_res = unsafe { *resource };
    // 0x04e8abe3..ec: persistent mappings have no resource to unmap.
    if d3d_res.is_null() {
        return;
    }
    let obj = unsafe { *(map_ctx.add(0x30) as *const *mut u8) };
    assert!(!obj.is_null(), "unmap: ctx={map_ctx:p} resource={d3d_res:p}");
    if d3d_res == STAGED_UAV_UNMAP_SENTINEL {
        unsafe {
            *resource = std::ptr::null_mut();
        }
        let meta_opt = { registry().read().by_buf.get(&(obj as usize)).cloned() };
        if let Some(meta) = meta_opt {
            if let (Some(g), Some(st)) = (device::gpu(), meta.staged_uav.as_ref()) {
                if let Some(Some((stg_res, _))) = st.staging.get() {
                    let is_uav = matches!(meta.class, BufClass::StagedDefault { is_uav: true });
                    let wb = unsafe { *(map_ctx.add(0x20) as *const usize) } as u64;
                    let we = unsafe { *(map_ctx.add(0x28) as *const usize) } as u64;
                    let sub_off = if we > wb && (meta.mem_flags & 0x1f80) == 0x1600 {
                        unsafe { *(map_ctx.add(0x38) as *const u32) as u64 }
                    } else {
                        0
                    };
                    let (copy_off, copy_len) = compute_staged_uav_copy_range(
                        meta.size,
                        meta.alloc_size,
                        wb.saturating_add(sub_off),
                        we.saturating_add(sub_off),
                    );
                    if copy_len > 0 {
                        let wait_fvs = resolve_staged_reader_wait_fvs(g, st);
                        let fv = enqueue_buffer_upload_dma_batched(
                            g,
                            &meta.res,
                            copy_off,
                            stg_res,
                            copy_off,
                            copy_len,
                            is_uav,
                            wait_fvs.as_ref(),
                            Some(Arc::clone(st)),
                        );
                        if fv != 0 {
                            st.last_copy_fv.store(fv, Ordering::Release);
                        }
                    }
                }
            }
        }
        return;
    }
    unsafe {
        let subres = *(map_ctx.add(0x38) as *const u32);
        if d3d_res == crate::image::MAPPED_TEX_UNMAP_SENTINEL
            || (*obj.add(0x10).cast::<u16>() & 0x1f80) == 0x0980
        {
            // Write-mapped DEFAULT textures use a persistent `NativeMappedTexBacking` sentinel
            // (never a per-map COM ref). Pass optional written range for dirty row-band copy.
            *resource = std::ptr::null_mut();
            let written_begin = *(map_ctx.add(0x20) as *const usize);
            let written_end = *(map_ctx.add(0x28) as *const usize);
            crate::image::unmap_upload(obj, subres, written_begin, written_end);
            return;
        }
        let written_end = *(map_ctx.add(0x28) as *const usize);
        let range = D3D12_RANGE {
            Begin: *(map_ctx.add(0x20) as *const usize),
            End: written_end,
        };
        let res = ID3D12Resource::from_raw_borrowed(&d3d_res).expect("mapped buffer resource");
        res.Unmap(subres, (written_end != 0).then_some(&range));
    }
}

const TS_RB_SLAB_BYTES: u64 = 4 * 1024 * 1024;

struct TsReadbackSlab {
    res: ID3D12Resource,
    cpu_base: *mut u8,
    cursor: u64,
    cap: u64,
}
unsafe impl Send for TsReadbackSlab {}

static TS_RB_SLABS: OnceLock<Mutex<Vec<TsReadbackSlab>>> = OnceLock::new();

fn alloc_ts_readback_slice(
    g: &device::NativeGpu,
    bytes: u64,
) -> Option<(ID3D12Resource, u64, *mut c_void)> {
    let alloc_sz = align_up(bytes.max(256), 256);
    if alloc_sz > TS_RB_SLAB_BYTES / 2 {
        let rb = create_d3d_buffer(
            &g.device,
            alloc_sz,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
            Some("NAT_QUERY_TIMESTAMP_READBACK_DED"),
            g.debug_enabled,
        )
        .ok()?;
        let mut mapped: *mut c_void = std::ptr::null_mut();
        if unsafe { rb.Map(0, None, Some(&mut mapped)) }.is_err() || mapped.is_null() {
            return None;
        }
        return Some((rb, 0, mapped));
    }
    let mut slabs = TS_RB_SLABS.get_or_init(|| Mutex::new(Vec::new())).lock();
    for s in slabs.iter_mut() {
        if s.cursor.saturating_add(alloc_sz) <= s.cap {
            let off = s.cursor;
            s.cursor += alloc_sz;
            let ptr = unsafe { s.cpu_base.add(off as usize) }.cast::<c_void>();
            return Some((s.res.clone(), off, ptr));
        }
    }
    let res = create_d3d_buffer(
        &g.device,
        TS_RB_SLAB_BYTES,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
        Some("NAT_QUERY_TIMESTAMP_RB_SLAB"),
        g.debug_enabled,
    )
    .ok()?;
    let mut mapped: *mut c_void = std::ptr::null_mut();
    if unsafe { res.Map(0, None, Some(&mut mapped)) }.is_err() || mapped.is_null() {
        return None;
    }
    unsafe { std::ptr::write_bytes(mapped.cast::<u8>(), 0, TS_RB_SLAB_BYTES as usize) };
    let res_clone = res.clone();
    slabs.push(TsReadbackSlab {
        res,
        cpu_base: mapped.cast::<u8>(),
        cursor: alloc_sz,
        cap: TS_RB_SLAB_BYTES,
    });
    Some((res_clone, 0, mapped))
}

struct NativeTsQueryHeap {
    heap: ID3D12QueryHeap,
    rb: ID3D12Resource,
    rb_off: u64,
    count: u32,
}
unsafe impl Send for NativeTsQueryHeap {}

static TS_QUERY_HEAPS: OnceLock<Mutex<FxHashMap<usize, NativeTsQueryHeap>>> = OnceLock::new();

#[inline]
pub fn lookup_ts_query_heap(qh: usize) -> Option<(ID3D12QueryHeap, ID3D12Resource, u64, u32)> {
    let map = TS_QUERY_HEAPS.get()?.lock();
    let e = map.get(&qh)?;
    Some((e.heap.clone(), e.rb.clone(), e.rb_off, e.count))
}

/// Replaces `0x02481aa0` (`sga::QueryHeap::Init(qh) -> bool`).
pub extern "C" fn query_heap_init(qh: *mut u8) -> u8 {
    if qh.is_null() {
        return 0;
    }
    let kind = unsafe { *(qh.add(0x3a) as *const u8) };
    let count = unsafe { *(qh.add(0x08) as *const u32) };
    let Some(g) = device::gpu() else {
        return 0;
    };
    if kind == 2 {
        let qcount = count.max(1);
        let desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: qcount,
            NodeMask: 1,
        };
        let mut heap: Option<ID3D12QueryHeap> = None;
        if unsafe { g.device.CreateQueryHeap(&desc, &mut heap) }.is_err() {
            return 0;
        }
        let Some(heap) = heap else {
            return 0;
        };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_query_heap(&heap);
        }
        let buf_bytes = (qcount as u64).saturating_mul(8).max(256);
        let Some((rb, rb_off, mapped)) = alloc_ts_readback_slice(g, buf_bytes) else {
            return 0;
        };
        let qn = CNT_QH_TS.fetch_add(1, Ordering::Relaxed) + 1;
        if qn == 1 || qn == 64 || qn % 500 == 0 {
            safety::log_line(&format!(
                "NativeBuf QueryHeap(TS) #{qn} (other={}) count={qcount} bytes={buf_bytes} rb_off={rb_off}",
                CNT_QH_OTHER.load(Ordering::Relaxed)
            ));
        }
        unsafe {
            std::ptr::write_bytes(mapped.cast::<u8>(), 0, buf_bytes as usize);
            LIVE_READBACK_DED_BYTES.fetch_add(buf_bytes, Ordering::Relaxed);
            *(qh.add(0x68) as *mut u32) = 2;
            *(qh.add(0x58) as *mut *mut c_void) = mapped;
            *(qh.add(0x50) as *mut *mut c_void) = mapped;
            *(qh.add(0x60) as *mut u64) = 0;
        }
        TS_QUERY_HEAPS
            .get_or_init(|| Mutex::new(FxHashMap::default()))
            .lock()
            .insert(
                qh as usize,
                NativeTsQueryHeap {
                    heap,
                    rb,
                    rb_off,
                    count: qcount,
                },
            );
        return 1;
    }
    let (heap_type, query_type) = match kind {
        1 => (D3D12_QUERY_HEAP_TYPE_OCCLUSION, 0u32),
        4 => (D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS, 3u32),
        _ => return 0,
    };
    let desc = D3D12_QUERY_HEAP_DESC {
        Type: heap_type,
        Count: count.max(1),
        NodeMask: 1,
    };
    let mut heap: Option<ID3D12QueryHeap> = None;
    if unsafe { g.device.CreateQueryHeap(&desc, &mut heap) }.is_err() {
        return 0;
    }
    let Some(heap) = heap else {
        return 0;
    };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_query_heap(&heap);
    }
    let on = CNT_QH_OTHER.fetch_add(1, Ordering::Relaxed) + 1;
    if on == 1 || on == 64 || on % 500 == 0 {
        safety::log_line(&format!(
            "NativeBuf QueryHeap(kind={kind}) #{on} (ts={}) count={count}",
            CNT_QH_TS.load(Ordering::Relaxed)
        ));
    }
    let elem_stride = unsafe { (*(qh.add(0x0c) as *const u16)) & 0x0fff } as u64;
    let buf_bytes = (count as u64).saturating_mul(elem_stride).max(256);
    let Ok(rb) = create_d3d_buffer(
        &g.device,
        buf_bytes,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
        Some("NAT_QUERY_READBACK"),
        g.debug_enabled,
    ) else {
        return 0;
    };
    unsafe {
        LIVE_READBACK_DED_BYTES.fetch_add(buf_bytes, Ordering::Relaxed);
        *(qh.add(0x68) as *mut u32) = query_type;
        *(qh.add(0x58) as *mut *mut c_void) = heap.into_raw();
        *(qh.add(0x60) as *mut *mut c_void) = rb.into_raw();
    }
    1
}

/// Default-OFF diagnostic (`GTA6_IA_DIAG=1`): classifies whether `va` is already in native `sga::Buffer`
/// GPU VA space (`a`) or in CPU mapped/external range (`b`), without changing IB/VB behavior.
pub fn diag_ia_branch(va: u64, want_meta: bool) -> Option<(bool, &'static str, u64, u64, String)> {
    if va == 0 {
        return None;
    }
    let n = FAST_SLAB_COUNT.load(Ordering::Acquire);
    for i in 0..n {
        let s = &FAST_SLABS[i];
        if s.res_raw.load(Ordering::Acquire) == 0 {
            continue;
        }
        let gs = s.gpu_start.load(Ordering::Relaxed);
        let ge = s.gpu_end.load(Ordering::Relaxed);
        if va >= gs && va < ge {
            return Some((true, "slab_gpu", va, va - gs, String::new()));
        }
        let cs = s.cpu_start.load(Ordering::Relaxed);
        if cs != 0 {
            let ce = s.cpu_end.load(Ordering::Relaxed);
            if va >= cs && va < ce {
                let off = va - cs;
                let gva = gs + off;
                let mut detail = String::new();
                if want_meta {
                    let reg = registry().read();
                    for m in reg.by_buf.values() {
                        if m.mapped_cpu != 0
                            && va >= m.mapped_cpu
                            && va < m.mapped_cpu.saturating_add(m.alloc_size)
                        {
                            detail = format!(
                                "buf_obj={:#x}(u={:#x},m={:#x},sz={},cpu={:#x},gpu={:#x})",
                                m.buf_obj, m.usage_flags, m.mem_flags, m.size, m.mapped_cpu, m.gpu_va
                            );
                            break;
                        }
                    }
                }
                return Some((false, "slab_cpu", gva, off, detail));
            }
        }
    }
    let _ = want_meta;
    let reg = registry().read();
    if let Some(r) = reg.lookup_gpu(va) {
        return Some((true, "reg_gpu", va, va - r.gpu_start, String::new()));
    }
    None
}

/// Direct O(1) lookup from `sga::Buffer*` object pointer (including sub-allocated `UploadSlab` /
/// `DefaultSlab` buffers where `[buf+0x20]` is NULL) to `(ID3D12Resource, byte_off)`.
/// Zero GPU VA range scan.
pub fn get_buf_obj_res_and_off(
    buf_obj: *const c_void,
    target_gpu_va: u64,
) -> Option<(ID3D12Resource, u64)> {
    if buf_obj.is_null() {
        return None;
    }
    let res_raw = unsafe { *(buf_obj.cast::<u8>().add(0x20).cast::<*mut c_void>()) };
    if !res_raw.is_null() {
        let res = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }?;
        let base_va = unsafe { res.GetGPUVirtualAddress() };
        let off = target_gpu_va.checked_sub(base_va)?;
        return (off < unsafe { res.GetDesc().Width }).then(|| (res.clone(), off));
    }
    let reg = registry().read();
    let meta = reg.by_buf.get(&(buf_obj as usize))?;
    let base_va = unsafe { meta.res.GetGPUVirtualAddress() };
    let off = target_gpu_va.checked_sub(base_va)?;
    (off < unsafe { meta.res.GetDesc().Width }).then(|| (meta.res.clone(), off))
}

pub(crate) enum StaticDefaultBacking {
    Slab {
        slab_idx: usize,
        offset: u64,
        size: u64,
    },
    Dedicated(ID3D12Resource),
}

/// Allocates a 256B-aligned static GPU-only `DEFAULT` buffer block (`DefaultSlab` <= 16 MiB,
/// dedicated `DEFAULT` > 16 MiB) and queues initial upload via `UploadDmaRing` (`pending_upload_fence`).
pub(crate) fn alloc_and_upload_static_default(
    bytes: &[u8],
) -> Option<(StaticDefaultBacking, u64, u16)> {
    if bytes.is_empty() {
        return None;
    }
    let g = device::gpu()?;
    let raw_len = bytes.len() as u64;
    let slab_sz = align_up(raw_len.max(256), 256);
    if slab_sz <= DEFAULT_SLAB_MAX_ALLOC {
        let (slab_idx, slab_off, res, gpu_va, sys_raw_srv_rel) =
            alloc_from_default_slab(g, slab_sz, 256, DEF_CLASS_SIDECAR).ok()?;
        LIVE_DEFAULT_SLAB_USED_BYTES.fetch_add(slab_sz, Ordering::Relaxed);
        UPLOAD_DMA_SIDECAR_CALLS.fetch_add(1, Ordering::Relaxed);
        UPLOAD_DMA_SIDECAR_BYTES.fetch_add(raw_len, Ordering::Relaxed);
        upload_cpu_bytes_to_default(g, &res, slab_off, bytes.as_ptr() as u64, raw_len, false);
        Some((
            StaticDefaultBacking::Slab {
                slab_idx,
                offset: slab_off,
                size: slab_sz,
            },
            gpu_va,
            sys_raw_srv_rel,
        ))
    } else {
        let ded_sz = align_up(raw_len, 65536);
        let res = create_d3d_buffer(
            &g.device,
            ded_sz,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COMMON,
            Some("NAT_RT_GEOM_DED"),
            g.debug_enabled,
        )
        .ok()?;
        let gpu_va = unsafe { res.GetGPUVirtualAddress() };
        let res_raw = res.as_raw() as usize;
        let sys_raw_srv_rel =
            crate::descriptors::alloc_whole_res_sys_raw_srv_rel(res_raw, gpu_va, ded_sz);
        LIVE_DEFAULT_DED_BYTES.fetch_add(ded_sz, Ordering::Relaxed);
        {
            let mut reg = registry().write();
            reg.insert_gpu_range(GpuRange {
                gpu_start: gpu_va,
                gpu_end: gpu_va + ded_sz,
                res_raw,
            });
        }
        UPLOAD_DMA_SIDECAR_CALLS.fetch_add(1, Ordering::Relaxed);
        UPLOAD_DMA_SIDECAR_BYTES.fetch_add(raw_len, Ordering::Relaxed);
        upload_cpu_bytes_to_default(g, &res, 0, bytes.as_ptr() as u64, raw_len, false);
        Some((StaticDefaultBacking::Dedicated(res), gpu_va, sys_raw_srv_rel))
    }
}

/// Sub-allocates a 256B-aligned persistent-mapped `GPU_UPLOAD` (fallback `UPLOAD`) block from `UploadSlab`.
/// Returns `(slab_idx, slab_off, alloc_sz, cpu_ptr, gpu_va, sys_raw_srv_rel)`; retire via `retire::enqueue_slab_block(slab_idx, slab_off, alloc_sz)`.
pub(crate) fn alloc_upload_slab_raw(
    size: u64,
    align: u64,
) -> Option<(usize, u64, u64, u64, u64, u16)> {
    let g = device::gpu()?;
    let eff_align = align.max(256);
    let alloc_sz = align_up(size.max(256), 256);
    if alloc_sz > UPLOAD_SLAB_MAX_ALLOC {
        return None;
    }
    let (slab_idx, slab_off, _res, cpu_ptr, gpu_va, sys_raw_srv_rel) =
        alloc_from_upload_slab(g, alloc_sz, eff_align).ok()?;
    LIVE_UPLOAD_SLAB_USED_BYTES.fetch_add(alloc_sz, Ordering::Relaxed);
    Some((slab_idx, slab_off, alloc_sz, cpu_ptr, gpu_va, sys_raw_srv_rel))
}

pub(crate) fn free_static_default(backing: StaticDefaultBacking) {
    match backing {
        StaticDefaultBacking::Slab {
            slab_idx,
            offset,
            size,
        } => {
            retire::enqueue_default_slab_block(slab_idx, offset, size);
        }
        StaticDefaultBacking::Dedicated(res) => {
            let sz = unsafe { res.GetDesc().Width };
            let gpu_va = unsafe { res.GetGPUVirtualAddress() };
            let res_raw = res.as_raw() as usize;
            {
                let mut reg = registry().write();
                reg.remove_gpu_range(gpu_va, res_raw);
            }
            let _ = LIVE_DEFAULT_DED_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(sz)),
            );
            retire::enqueue_resource(res);
        }
    }
}

// =============================================================================
// Native RenderGraph Placed Aliasing (`0x02473E20`) — Probe & Placed Realization
// =============================================================================

pub(crate) struct RgBufPlan {
    pub raw_size: u64,
    pub alloc_size: u64,
    pub alignment: u64,
    pub usage_flags: u16,
    pub mem_flags: u16,
    pub is_uav: bool,
    pub is_transient: bool,
}

/// Probes an `sga::Buffer*` inside RAGE's RenderGraph pool (`0x02473E20`) for native
/// `ID3D12Heap` placed realization. Returns `None` if the buffer requires CPU access or CBV heap.
pub(crate) fn rg_probe_buffer(buf: *mut u8) -> Option<RgBufPlan> {
    if buf.is_null() {
        return None;
    }
    let (elem_count, elem_stride, usage_flags, mem_flags) = unsafe {
        let cnt = *(buf.add(0x08) as *const u32);
        let stride = (*(buf.add(0x0c) as *const u16)) & 0x0fff;
        let uflags = *(buf.add(0x0e) as *const u16);
        let mflags = *(buf.add(0x10) as *const u16);
        (cnt, stride, uflags, mflags)
    };
    let raw_size = (elem_count as u64).saturating_mul(elem_stride as u64);
    let cpu_access = ((mem_flags >> 3) & 3) as u8;
    let is_cbv = (usage_flags & 0x0004) != 0;
    if raw_size == 0 || cpu_access != 0 || is_cbv {
        return None;
    }
    let mut is_transient = false;
    if (mem_flags & 4) == 0 {
        let mut node = unsafe { *(buf.add(0x30) as *const *const u64) };
        while !node.is_null() {
            let val = unsafe { *node };
            if (val & 7) == 2 {
                let b11 = unsafe { *((node as *const u8).add(0x11)) };
                is_transient = b11 != 0xff;
                break;
            }
            node = (val & !7u64) as *const u64;
        }
    }
    let base_sz = align_up(raw_size.max(1), 16).max(256);
    let alloc_size = align_up(base_sz, 65_536);
    Some(RgBufPlan {
        raw_size,
        alloc_size,
        alignment: 65_536,
        usage_flags,
        mem_flags,
        is_uav: (usage_flags & 0x0080) != 0,
        is_transient,
    })
}

/// Realizes a GPU-only `sga::Buffer*` as a native placed resource at `(heap, heap_offset)`
/// with a real PC GPU virtual address. Physical VRAM is tracked once on `heap`, not per alias.
pub(crate) fn rg_realize_placed_buffer(
    g: &device::NativeGpu,
    buf: *mut u8,
    plan: &RgBufPlan,
    heap: &Arc<ID3D12Heap>,
    heap_offset: u64,
) -> Option<u64> {
    let flags = if plan.is_uav {
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
    } else {
        D3D12_RESOURCE_FLAG_NONE
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: plan.alloc_size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    if g.caps.enhanced_barriers_supported {
        if let Some(dev10) = g.device10.as_ref() {
            let desc1 = D3D12_RESOURCE_DESC1 {
                Dimension: desc.Dimension,
                Alignment: desc.Alignment,
                Width: desc.Width,
                Height: desc.Height,
                DepthOrArraySize: desc.DepthOrArraySize,
                MipLevels: desc.MipLevels,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
                Layout: desc.Layout,
                Flags: desc.Flags,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            let _ = unsafe {
                dev10.CreatePlacedResource2(
                    heap.as_ref(),
                    heap_offset,
                    &desc1,
                    D3D12_BARRIER_LAYOUT_UNDEFINED,
                    None,
                    None,
                    &mut res_opt,
                )
            };
        }
    }
    if res_opt.is_none() {
        let _ = unsafe {
            g.device.CreatePlacedResource(
                heap.as_ref(),
                heap_offset,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut res_opt,
            )
        };
    }
    let res = res_opt?;
    if g.debug_enabled {
        let label = format!(
            "RGBuf_{}B_u{:#x}_off{:#x}",
            plan.raw_size, plan.usage_flags, heap_offset
        );
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = res.SetName(PCWSTR(wide.as_ptr()));
        }
    }
    let gpu_va = unsafe { res.GetGPUVirtualAddress() };
    if gpu_va == 0 {
        return None;
    }
    let res_raw = res.as_raw() as usize;
    let res_for_rage = res.clone().into_raw();

    if plan.is_uav {
        CNT_CLASS_UAV.fetch_add(1, Ordering::Relaxed);
    } else {
        CNT_CLASS_B.fetch_add(1, Ordering::Relaxed);
    }

    let meta = Arc::new(NativeBufferMeta {
        buf_obj: buf as usize,
        res,
        res_raw,
        class: BufClass::PlacedRg,
        size: plan.raw_size,
        alloc_size: plan.alloc_size,
        gpu_va,
        mapped_cpu: 0,
        external_ptr: 0,
        usage_flags: plan.usage_flags,
        mem_flags: plan.mem_flags,
        backing_heap: Some(heap.clone()),
        sys_raw_srv_rel: AtomicU16::new(0),
        staged_uav: None,
    });
    {
        let mut reg = registry().write();
        reg.by_buf.insert(buf as usize, meta);
        LIVE_BUF_COUNT.fetch_add(1, Ordering::Relaxed);
        reg.insert_gpu_range(GpuRange {
            gpu_start: gpu_va,
            gpu_end: gpu_va + plan.alloc_size,
            res_raw,
        });
    }
    unsafe {
        // Keep `[buf + 0x10]` bit 2 (`0x04`) CLEAR on RenderGraph aliased buffers!
        // Both `0x04dbf5ef` (Gfx RG barrier) and `0x04dc0325` (Comp RG barrier) check
        // `test byte ptr [rsi+0x10], 4; jne skip_alias_loop`; setting bit 2 disables
        // alias deactivation for all overlapping RenderGraph images/buffers.
        *(buf.add(0x18) as *mut u64) = 0;
        *(buf.add(0x20) as *mut *mut c_void) = res_for_rage;
        *(buf.add(0x38) as *mut u64) = gpu_va;
    }
    Some(gpu_va)
}

/// Registers the global unified `BIG0` `sga::Buffer` (`exe_base + 0x075df0e8`) in `by_buf`
/// with its real `ID3D12Resource`, GPU VA and persistent WB CPU pointer (owned by `big0::BIG0`).
pub(crate) fn register_big0_buf(
    buf_obj: usize,
    res: ID3D12Resource,
    gpu_va: u64,
    mapped_cpu: u64,
    size: u64,
    usage_flags: u16,
    mem_flags: u16,
) {
    let res_raw = res.as_raw() as usize;
    let meta = Arc::new(NativeBufferMeta {
        buf_obj, res, res_raw, class: BufClass::Big0Unified,
        size, alloc_size: size, gpu_va, mapped_cpu, external_ptr: 0,
        usage_flags, mem_flags, backing_heap: None, sys_raw_srv_rel: AtomicU16::new(0),
        staged_uav: None,
    });
    let prev = registry().write().by_buf.insert(buf_obj, meta);
    if prev.is_none() {
        LIVE_BUF_COUNT.fetch_add(1, Ordering::Relaxed);
    } else {
        safety::log_line(&format!("WARN: register_big0_buf overwrote existing entry for {buf_obj:#x}"));
    }
}

/// Removes the global unified `BIG0` entry from `by_buf` during `big0_shutdown` / `big0_reset`.
pub(crate) fn unregister_big0_buf(buf_obj: usize) {
    let mut reg = registry().write();
    if matches!(reg.by_buf.get(&buf_obj).map(|m| m.class), Some(BufClass::Big0Unified)) {
        reg.by_buf.remove(&buf_obj);
        let _ = LIVE_BUF_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            Some(c.saturating_sub(1))
        });
    }
}

/// Default-OFF OI-010 audit summary (`GTA6_DIAG_FROZEN_AUDIT=1`) + unregistered `res_map` counter.
pub(crate) mod d1_audit {
    use super::*;
    use std::sync::OnceLock;
    static RES_MAP_UNKNOWN: AtomicU64 = AtomicU64::new(0);

    #[cold]
    pub fn note_res_map_unknown(obj: usize, obj_kind: u16, mflags: u16) -> u64 {
        let n = RES_MAP_UNKNOWN.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 {
            #[link(name = "ntdll")]
            unsafe extern "system" { fn RtlCaptureStackBackTrace(s: u32, c: u32, f: *mut usize, h: *mut u32) -> u16; }
            let mut fr = [0usize; 16];
            let k = unsafe { RtlCaptureStackBackTrace(1, 16, fr.as_mut_ptr(), std::ptr::null_mut()) };
            let exe = crate::big0::exe_base();
            let caller = fr[..k as usize].iter().find_map(|p| p.checked_sub(exe).filter(|&r| r > 0 && r < 0x0b00_0000)).unwrap_or(0);
            safety::log_line(&format!("ERROR: res_map unregistered #{n} caller={caller:#x} obj={obj:#x} kind={obj_kind:#x} mflags={mflags:#x}"));
        }
        n
    }

    #[cold]
    pub fn flush_summary() {
        static ON: OnceLock<bool> = OnceLock::new();
        if *ON.get_or_init(|| std::env::var("GTA6_DIAG_FROZEN_AUDIT").is_ok_and(|v| v.trim() == "1")) {
            safety::log_line(&format!(
                "[D1_OI010_AUDIT] res_map_unknown={} res_map_fb_0x1600=0 res_map_fb_d3d_null=0 res_map_fb_raw_d3d=0 res_get_gpuva_non_water=0",
                RES_MAP_UNKNOWN.load(Ordering::Relaxed),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_fit_prefers_fullest_slab_and_tightest_hole() {
        let holes = vec![(0, 4096), (8192, 512), (16384, 1024)];
        // Needs 512 -> picks tightest hole at index 1 (exact 512), not index 0 (4096)
        assert_eq!(find_best_free_list_fit(&holes, 512, 256), Some(1));
        // Needs 768 -> picks index 2 (1024), not index 0 (4096)
        assert_eq!(find_best_free_list_fit(&holes, 768, 256), Some(2));
        // Fullest slab preference: slab 2 (used=12M) beats slab 0 (used=2M) and empty slab 1 (used=0)
        let cands = vec![
            (0usize, 2 * 1024 * 1024, None, true),
            (1usize, 0, None, true),
            (2usize, 12 * 1024 * 1024, Some(0), false),
        ];
        assert_eq!(pick_best_slab_candidate(cands.into_iter()), Some((2, Some(0))));
    }

    #[test]
    fn staged_uav_copy_range_uses_written_subrange_or_full_logical_size() {
        // Explicit valid written range
        assert_eq!(compute_staged_uav_copy_range(27440, 65536, 256, 1024), (256, 768));
        // Unspecified (0, 0) -> logical size (27440), NOT 65536 page-padded alloc_size
        assert_eq!(compute_staged_uav_copy_range(27440, 65536, 0, 0), (0, 27440));
        // Out-of-bounds or inverted written range falls back safely to logical size
        assert_eq!(compute_staged_uav_copy_range(4096, 65536, 512, 256), (0, 4096));
        assert_eq!(compute_staged_uav_copy_range(4096, 65536, 0, 131072), (0, 4096));
        // Non-ReBAR Class-A staging policy: >= 16 KiB non-CBV/non-VB/non-IB cpu_access==1 only when staged_vram=true
        assert!(should_stage_class_a(0x0008, 1, 16384, true));      // SRV >= 16 KiB -> StagedDefault
        assert!(should_stage_class_a(0x0108, 1, 2_621_440, true));  // SRV+CopySrc >= 16 KiB -> StagedDefault
        assert!(!should_stage_class_a(0x0008, 1, 16384, false));    // ReBAR=ON stays on GPU_UPLOAD
        assert!(!should_stage_class_a(0x0004, 1, 65536, true));     // CBV stays on UploadSlab
        assert!(!should_stage_class_a(0x0001, 1, 1_179_648, true)); // Scaleform VB stays on UploadSlab
        assert!(!should_stage_class_a(0x0002, 1, 393_216, true));   // Scaleform IB stays on UploadSlab
        assert!(!should_stage_class_a(0x0009, 1, 1_048_576, true)); // Dynamic VB+SRV stays on UploadSlab
        assert!(!should_stage_class_a(0x000a, 1, 131_072, true));   // Dynamic IB+SRV stays on UploadSlab
        assert!(!should_stage_class_a(0x0008, 0, 65536, true));     // cpu_access==0 stays Class B
        assert!(!should_stage_class_a(0x0008, 1, 8192, true));      // < 16 KiB stays tightly packed in UploadSlab

        // StagedDefault GPU reader-queue backward wait epoch selection (normal SubmissionThread flush
        // + rare early off-SubmissionThread flush skew guard):
        let exact = |s: u64| pack_staged_unmap_epoch(s, false);
        let lagged = |s: u64| pack_staged_unmap_epoch(s, true);
        // First upload of zero-init buffer or pre-Present#1 startup -> no prior GPU readers
        assert_eq!(select_staged_backward_wait(STAGED_UNMAP_NEVER, 100, false), StagedBackwardWait::None);
        assert_eq!(select_staged_backward_wait(STAGED_UNMAP_NEVER, 100, true), StagedBackwardWait::None);
        assert_eq!(select_staged_backward_wait(exact(0), 0, false), StagedBackwardWait::None);
        // Same-frame (delta=0) & consecutive-frame reuse (delta=1) -> strictly closed Present #cur_seq
        // (never mid-frame q.submitted, preventing Q_DIRECT_0 -> Q_COMPUTE -> Q_COPY_0 cycles)
        assert_eq!(select_staged_backward_wait(exact(100), 100, false), StagedBackwardWait::PresentSeq(100));
        assert_eq!(select_staged_backward_wait(lagged(100), 100, false), StagedBackwardWait::PresentSeq(100));
        assert_eq!(select_staged_backward_wait(exact(100), 101, false), StagedBackwardWait::PresentSeq(101));
        assert_eq!(select_staged_backward_wait(exact(100), 101, true), StagedBackwardWait::PresentSeq(101));
        // 2-slot Render-only buffer (exact SubmissionThread flush at 100 -> read in Present #101 ->
        // reused at cur_seq=102): waits strictly on Present #101 (< cur_seq, 0 overlap stall with #102)
        assert_eq!(select_staged_backward_wait(exact(100), 102, false), StagedBackwardWait::PresentSeq(101));
        // 2-slot Render-only buffer with rare early off-SubmissionThread flush (prev=99, lagged=true,
        // reused at cur_seq=101): covers Present #101 (never misses Frame #101!)
        assert_eq!(select_staged_backward_wait(lagged(99), 101, false), StagedBackwardWait::PresentSeq(101));
        // 3-slot Render buffer (delta=3): stays strictly < cur_seq
        assert_eq!(select_staged_backward_wait(exact(100), 103, false), StagedBackwardWait::PresentSeq(102));
        assert_eq!(select_staged_backward_wait(lagged(99), 102, false), StagedBackwardWait::PresentSeq(101));
        // 3-slot Update+Render buffer:
        // - exact flush at 100 -> read in Present #102 -> reused at cur_seq=102 or 103 -> Present #102
        assert_eq!(select_staged_backward_wait(exact(100), 102, true), StagedBackwardWait::PresentSeq(102));
        assert_eq!(select_staged_backward_wait(exact(100), 103, true), StagedBackwardWait::PresentSeq(102));
        // - early lagged flush at 99 -> clamped to closed Present #cur_seq (101) before #102 completes,
        //   then Present #102 once #102 completes
        assert_eq!(select_staged_backward_wait(lagged(99), 101, true), StagedBackwardWait::PresentSeq(101));
        assert_eq!(select_staged_backward_wait(lagged(99), 102, true), StagedBackwardWait::PresentSeq(102));
        assert_eq!(select_staged_backward_wait(lagged(99), 103, true), StagedBackwardWait::PresentSeq(102));
    }

    #[test]
    fn ext_buf_registry_separates_small_and_large_va_buckets() {
        let mut reg = Registry::new();
        reg.insert_ext_buf(0x1000_0000, 4096, 101);
        reg.insert_ext_buf(0x1000_0000, EXT_SMALL_MAX_BYTES, 102);
        reg.insert_ext_buf(0x2000_0000, 16 * 1024 * 1024, 201);
        assert_eq!(reg.ext_small_by_va.get(&0x1000_0000).map(|v| v.len()), Some(2));
        assert_eq!(reg.ext_large.get(&201), Some(&(0x2000_0000, 0x2100_0000)));
        reg.remove_ext_buf(0x1000_0000, 101);
        assert_eq!(reg.ext_small_by_va.get(&0x1000_0000).map(|v| v.len()), Some(1));
        reg.remove_ext_buf(0x1000_0000, 102);
        assert!(reg.ext_small_by_va.is_empty());
        reg.remove_ext_buf(0x2000_0000, 201);
        assert!(reg.ext_large.is_empty());
    }

    #[test]
    fn readback_pool_chunk_alloc_free_and_sys_raw_srv_tls_invalidation() {
        // PlacedRbHeapChunk 64-block bitmap alloc + coalesce + free roundtrip
        let mut c = PlacedRbHeapChunk {
            heap: None,
            used_bm: 0,
            free_blocks: PLACED_RB_HEAP_BLOCKS,
        };
        assert_eq!(c.find_and_alloc(1), Some(0));
        assert_eq!(c.find_and_alloc(1), Some(1));
        assert_eq!(c.find_and_alloc(4), Some(2));
        assert_eq!(c.free_blocks, PLACED_RB_HEAP_BLOCKS - 6);
        c.set_range(1, 1, false);
        assert_eq!(c.find_and_alloc(1), Some(1));
        c.set_range(0, 6, false);
        assert_eq!(c.free_blocks, PLACED_RB_HEAP_BLOCKS);
        assert_eq!(ded_buf_recycle_bucket_cap(256), 256);
        assert_eq!(ded_buf_recycle_bucket_cap(65536), 64);
        assert_eq!(ded_buf_recycle_bucket_cap(131072), 16);

        // SysRawSrvTlsCache invalidates cleanly on generation bump or gpu_va change
        let mut tls = SysRawSrvTlsCache::new();
        assert_eq!(tls.get(1, 0x1000, 0x5000_0000), None);
        tls.put(1, 0x1000, 0x5000_0000, 42);
        assert_eq!(tls.get(1, 0x1000, 0x5000_0000), Some(42));
        assert_eq!(tls.get(1, 0x1000, 0x6000_0000), None);
        assert_eq!(tls.get(2, 0x1000, 0x5000_0000), None);
    }

    #[test]
    fn warp_debug_staged_default_cross_queue_backward_wait_preserves_reader_data() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12CreateDevice, D3D12GetDebugInterface, D3D12_COMMAND_LIST_TYPE_COMPUTE,
            D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
            D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_MESSAGE, D3D12_MESSAGE_SEVERITY_CORRUPTION,
            D3D12_MESSAGE_SEVERITY_ERROR, D3D12_MESSAGE_SEVERITY_WARNING, ID3D12CommandQueue,
            ID3D12Debug, ID3D12InfoQueue,
        };
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::CreateEventW;

        unsafe {
            let mut dbg: Option<ID3D12Debug> = None;
            let _ = D3D12GetDebugInterface(&mut dbg);
            if let Some(d) = dbg {
                d.EnableDebugLayer();
            }
            let factory: IDXGIFactory4 = CreateDXGIFactory1().expect("DXGI factory");
            let adapter: IDXGIAdapter1 = factory.EnumWarpAdapter().expect("WARP adapter");
            let mut dev_opt: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt).expect("WARP device");
            let dev = dev_opt.expect("ID3D12Device");
            let iq: Option<ID3D12InfoQueue> = dev.cast().ok();
            if let Some(ref q) = iq {
                q.ClearStoredMessages();
            }

            let mk_q = |ty| -> ID3D12CommandQueue {
                let qd = D3D12_COMMAND_QUEUE_DESC {
                    Type: ty,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                    NodeMask: 0,
                };
                dev.CreateCommandQueue(&qd).expect("CreateCommandQueue")
            };
            let q_direct = mk_q(D3D12_COMMAND_LIST_TYPE_DIRECT);
            let q_compute = mk_q(D3D12_COMMAND_LIST_TYPE_COMPUTE);
            let q_copy = mk_q(D3D12_COMMAND_LIST_TYPE_COPY);

            let f_direct: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("f_direct");
            let f_compute: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("f_compute");
            let f_copy: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("f_copy");

            const SZ: u64 = 4096;
            let dst_default = create_d3d_buffer(
                &dev,
                SZ,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                false,
            )
            .expect("dst_default");
            let src_a = create_d3d_buffer(
                &dev,
                SZ,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                false,
            )
            .expect("src_a");
            let src_b = create_d3d_buffer(
                &dev,
                SZ,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                false,
            )
            .expect("src_b");
            let rb1 = create_d3d_buffer(
                &dev,
                SZ,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                false,
            )
            .expect("rb1");
            let rb2 = create_d3d_buffer(
                &dev,
                SZ,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                false,
            )
            .expect("rb2");

            let fill_upload = |res: &ID3D12Resource, byte: u8| {
                let mut mp: *mut c_void = std::ptr::null_mut();
                res.Map(0, None, Some(&mut mp)).expect("map upload");
                std::ptr::write_bytes(mp.cast::<u8>(), byte, SZ as usize);
                res.Unmap(0, None);
            };
            fill_upload(&src_a, 0xAA);
            fill_upload(&src_b, 0xBB);

            let mk_cl = |ty| -> (ID3D12CommandAllocator, ID3D12GraphicsCommandList) {
                let a: ID3D12CommandAllocator = dev.CreateCommandAllocator(ty).expect("alloc");
                let l: ID3D12GraphicsCommandList =
                    dev.CreateCommandList(0, ty, &a, None).expect("cl");
                (a, l)
            };

            // 1. Q_COPY_0 uploads Frame N payload (0xAA) -> DEFAULT | UAV
            let (_a_c1, l_c1) = mk_cl(D3D12_COMMAND_LIST_TYPE_COPY);
            l_c1.CopyBufferRegion(&dst_default, 0, &src_a, 0, SZ);
            l_c1.Close().expect("close c1");
            q_copy.ExecuteCommandLists(&[Some(l_c1.cast::<ID3D12CommandList>().unwrap())]);
            q_copy.Signal(&f_copy, 1).expect("sig copy 1");

            // 2. Q_DIRECT_0 & Q_COMPUTE_0 wait on Q_COPY_0 and read Frame N payload
            let (_a_d1, l_d1) = mk_cl(D3D12_COMMAND_LIST_TYPE_DIRECT);
            l_d1.CopyBufferRegion(&rb1, 0, &dst_default, 0, SZ);
            l_d1.Close().expect("close d1");
            q_direct.Wait(&f_copy, 1).expect("direct wait copy 1");
            q_direct.ExecuteCommandLists(&[Some(l_d1.cast::<ID3D12CommandList>().unwrap())]);
            q_direct.Signal(&f_direct, 1).expect("sig direct 1");

            let (_a_comp1, l_comp1) = mk_cl(D3D12_COMMAND_LIST_TYPE_COMPUTE);
            l_comp1.Close().expect("close comp1");
            q_compute.Wait(&f_copy, 1).expect("compute wait copy 1");
            q_compute.ExecuteCommandLists(&[Some(l_comp1.cast::<ID3D12CommandList>().unwrap())]);
            q_compute.Signal(&f_compute, 1).expect("sig compute 1");

            // 3. Q_COPY_0 backward reader-queue waits on Q_DIRECT_0 & Q_COMPUTE_0 before overwriting
            //    `dst_default` with Frame N+2 payload (0xBB) — exact cross-queue DAG emitted by
            //    `UploadDmaRing::flush_open_batch`.
            let (_a_c2, l_c2) = mk_cl(D3D12_COMMAND_LIST_TYPE_COPY);
            l_c2.CopyBufferRegion(&dst_default, 0, &src_b, 0, SZ);
            l_c2.Close().expect("close c2");
            q_copy.Wait(&f_direct, 1).expect("copy wait direct 1");
            q_copy.Wait(&f_compute, 1).expect("copy wait compute 1");
            q_copy.ExecuteCommandLists(&[Some(l_c2.cast::<ID3D12CommandList>().unwrap())]);
            q_copy.Signal(&f_copy, 2).expect("sig copy 2");

            // 4. Q_DIRECT_0 waits on Q_COPY_0 and reads Frame N+2 payload (0xBB)
            let (_a_d2, l_d2) = mk_cl(D3D12_COMMAND_LIST_TYPE_DIRECT);
            l_d2.CopyBufferRegion(&rb2, 0, &dst_default, 0, SZ);
            l_d2.Close().expect("close d2");
            q_direct.Wait(&f_copy, 2).expect("direct wait copy 2");
            q_direct.ExecuteCommandLists(&[Some(l_d2.cast::<ID3D12CommandList>().unwrap())]);
            q_direct.Signal(&f_direct, 2).expect("sig direct 2");

            let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            assert!(!ev.is_null());
            if f_direct.GetCompletedValue() < 2 {
                f_direct.SetEventOnCompletion(2, HANDLE(ev)).expect("SetEventOnCompletion");
                WaitForSingleObject(ev, 10_000);
            }
            CloseHandle(ev);
            assert_eq!(f_direct.GetCompletedValue(), 2);

            let check_rb = |res: &ID3D12Resource, expected: u8| {
                let mut mp: *mut c_void = std::ptr::null_mut();
                let r = D3D12_RANGE { Begin: 0, End: SZ as usize };
                res.Map(0, Some(&r), Some(&mut mp)).expect("map rb");
                let bytes = std::slice::from_raw_parts(mp.cast::<u8>(), SZ as usize);
                assert!(
                    bytes.iter().all(|&b| b == expected),
                    "expected all bytes {expected:#x}, first mismatch: {:?}",
                    bytes.iter().find(|&&b| b != expected)
                );
                let empty = D3D12_RANGE { Begin: 0, End: 0 };
                res.Unmap(0, Some(&empty));
            };
            check_rb(&rb1, 0xAA);
            check_rb(&rb2, 0xBB);

            if let Some(ref q) = iq {
                let n = q.GetNumStoredMessages();
                let mut errs = Vec::new();
                let mut buf = Vec::new();
                for i in 0..n {
                    let mut len = 0usize;
                    if q.GetMessage(i, None, &mut len).is_ok() && len > 0 {
                        buf.resize(len, 0);
                        let mp = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                        if q.GetMessage(i, Some(mp), &mut len).is_ok() {
                            let m = &*mp;
                            if matches!(
                                m.Severity,
                                D3D12_MESSAGE_SEVERITY_CORRUPTION
                                    | D3D12_MESSAGE_SEVERITY_ERROR
                                    | D3D12_MESSAGE_SEVERITY_WARNING
                            ) {
                                let txt = String::from_utf8_lossy(std::slice::from_raw_parts(
                                    m.pDescription,
                                    m.DescriptionByteLength.saturating_sub(1),
                                ))
                                .into_owned();
                                // Parallel `pipeline::tests` run `ReportLiveDeviceObjects` against
                                // the process-wide WARP singleton device; ignore those RLDO lines.
                                let is_rldo_summary = m.Severity == D3D12_MESSAGE_SEVERITY_WARNING
                                    && (txt.trim_start().starts_with("Live ")
                                        || txt.contains("ReportLiveDeviceObjects"));
                                if !is_rldo_summary {
                                    errs.push(txt);
                                }
                            }
                        }
                    }
                }
                assert!(errs.is_empty(), "D3D12 WARP Debug Layer reported errors/warnings: {errs:?}");
            }
        }
    }
}
