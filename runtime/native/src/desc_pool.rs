//! Pure-native PC D3D12 descriptor pool & lazy `BIG0` RAW materializer (Stage 4).
//!
//! Architecture (0 runtime bridge, 0 shader changes, 0 extra VRAM, ~1.1 MiB active RAM):
//! 1. Unified contiguous CPU-only `MASTER_CTX_HEAP` (`32 * 4096 = 131,072` slots) + lock-free
//!    `CTX_SLOTS` metadata table addressed via one read-only 64B cache line `MASTER_CTX_FAST`:
//!    - All `ctx_heap` `BIG0` RAW view writes (`cbv_inline1..4`, `big0_lazy_srv_gfx/comp`, and
//!      `big0_srv` RAW fast path) lazily record `(aligned_off, num_dw)` and classify dynamic
//!      `R0/R1/R2` (`aligned_off < p380_off`) vs static `P380` (`aligned_off >= p380_off`)
//!      in ~4 ns (eliminating dead stores and consecutive duplicate writes with 0 `CreateSRV`).
//!    - Non-RAW writes (`big0_srv` typed/unaligned, `big0_uav`, and persistent creators targeting
//!      a ctx slot) call `clear_ctx_slot_fast(dest)` in O(1) so mixed writes stay 100% exact.
//! 2. Region-specialized pure-native materialization (verified by 4-region `BIG0` telemetry):
//!    - **Dynamic `R0/R1/R2` (`aligned_off < p380_off`)**:
//!      On first draw use, materializes ONE `CreateShaderResourceView` **in-place** into the
//!      worker's L2-hot `MASTER_CTX_HEAP[cslot]` (~98 KiB/worker) and sets `SLOT_MAT_CTX`.
//!      Draws #2..#N reading the same unchanged `ctx` slot hit `SLOT_MAT_CTX` in ~1 ns with
//!      ZERO `CreateShaderResourceView` and 100% L1/L2 cache locality. Because `CopyDescriptors`
//!      runs synchronously per snapshot (zero `cl_close` burst), in-place storage is 100% race-free
//!      and requires ZERO extra staging ring memory.
//!    - **Static `P380` (`aligned_off >= p380_off`, 100% of 1-slot `g2` GPU bindings, ~3k–6k unique keys)**:
//!      Compact lock-free 2-bank `Big0StaticPool` (`2 * 32,768` CPU staging slots, `MAX_LOAD = 24,576`,
//!      `65,536` buckets = 1 MiB active -> L2/L3-hot, `0` rotations in steady-state 30s) with
//!      on-demand `HEAP0_GPU` 1-slot publish into `HEAP0[360,448..425,984]` (`2 * 32,768` slots)
//!      for zero-copy 1-slot (`g2`) bindings (~5,000–6,240 `CopyDescriptors` eliminated/frame).
//! 3. `HEAP0` layout inside existing `VIEW_SLOTS = 997,920`:
//!    - `0..327,680`: `POOL0` (unchanged)
//!    - `327,680..360,448`: RAGE Global Blocks (unchanged)
//!    - `360,448..425,984`: `BIG0_STATIC_GPU` (2 banks * 32,768 on-demand `P380` 1-slot entries)
//!    - `425,984..997,920`: `TRANSIENT_RING` (`571,936` slots, ~7+ frames headroom)

use parking_lot::Mutex;
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
use windows_core::Interface;

use crate::{big0, descriptors, device, safety};

// =============================================================================
// HEAP0 Partition Constants (inside existing VIEW_SLOTS = 997,920)
// =============================================================================

pub(crate) const BIG0_STATIC_GPU_BASE: u32 = 360_448;
pub(crate) const BIG0_STATIC_GPU_SLOTS_PER_BANK: u32 = 32_768;
pub(crate) const BIG0_STATIC_BANKS: usize = 2;
pub(crate) const BIG0_STATIC_GPU_TOTAL: u32 =
    BIG0_STATIC_GPU_SLOTS_PER_BANK * BIG0_STATIC_BANKS as u32; // 65,536
pub(crate) const TRANSIENT_RING_BASE: u32 = BIG0_STATIC_GPU_BASE + BIG0_STATIC_GPU_TOTAL; // 425,984

// Unified `MASTER_CTX_HEAP` geometry (32 ctxs * 4096 = 131,072 slots; only ~11 ctxs touched = ~1.1 MiB)
const MASTER_CTX_MAX_CTXS: u32 = 32;
const MASTER_CTX_SLOTS_PER_CTX: u32 = 4096;
const MASTER_CTX_TOTAL_SLOTS: u32 = MASTER_CTX_MAX_CTXS * MASTER_CTX_SLOTS_PER_CTX; // 131,072

// Compact L2/L3-hot `P380`-only static pool geometry (~3k–6k unique keys -> 0 rotations in 30s)
const STATIC_STG_SLOTS_PER_BANK: u32 = 32_768; // 2 * 32,768 = 65,536 CPU staging slots (2 MiB RAM, ~100 KiB touched)
const STATIC_MAX_LOAD: u32 = 24_576; // 75% max fill
const STATIC_BUCKETS: usize = 65_536; // 1 MiB active bucket array -> <= 37.5% load (~1.1 avg probes)
const MAX_PROBE: usize = 64;

const VAL_STG_READY: u32 = 1 << 31;
const VAL_SLOT_MASK: u32 = (1 << 31) - 1;

const GPU_PUB_NONE: u32 = u32::MAX;
const GPU_PUB_PUBLISHING: u32 = u32::MAX - 1;

// Bank drain state machine (non-blocking on worker threads; cleaned on Present thread in ~18 us)
const BANK_PRE_CLEANED_FREE: u32 = 0;
const BANK_ACTIVE: u32 = 1;
const BANK_DRAIN_WAIT_FRAME: u32 = 2;
const BANK_DRAIN_WAIT_GPU: u32 = 3;
const BANK_CLEANING: u32 = 4;

// `CtxSlotMeta::state` encodings (strictly disjoint bit ranges):
//   0                       => SLOT_DIRECT_CTX (non-RAW descriptor in MASTER_CTX_HEAP[cslot])
//   1                       => SLOT_MAT_CTX (dynamic BIG0 RAW descriptor materialized in MASTER_CTX_HEAP[cslot])
//   0x0010_0000 .. (1<<62)  => Cached P380 Static pool entry: (epoch << 19) | (bank_id << 18) | slot
//   u64::MAX - 3 ..= MAX    => Lazy pending (`ST_SRV`, `ST_CBV`, `DYN_SRV`, `DYN_CBV`)
const SLOT_DIRECT_CTX: u64 = 0;
const SLOT_MAT_CTX: u64 = 1;
const SLOT_LAZY_DYN_CBV: u64 = u64::MAX;
const SLOT_LAZY_DYN_SRV: u64 = u64::MAX - 1;
const SLOT_LAZY_ST_CBV: u64 = u64::MAX - 2;
const SLOT_LAZY_ST_SRV: u64 = u64::MAX - 3;

#[inline(always)]
fn is_slot_dyn_lazy(state: u64) -> bool {
    state >= SLOT_LAZY_DYN_SRV
}

#[inline(always)]
fn is_slot_st_lazy(state: u64) -> bool {
    state == SLOT_LAZY_ST_CBV || state == SLOT_LAZY_ST_SRV
}

/// Packs `(bank_id: 1b, epoch: 43b, slot: 18b)` into `[0x10_0000 .. (1<<62))`.
#[inline(always)]
pub(crate) fn pack_static_slot_state(bank_id: u32, epoch: u64, slot: u32) -> u64 {
    ((epoch & 0x7FF_FFFF_FFFF) << 19)
        | ((u64::from(bank_id) & 1) << 18)
        | (u64::from(slot) & 0x3_FFFF)
}

#[inline(always)]
pub(crate) fn unpack_static_slot_state(state: u64) -> (usize, u64, u32) {
    let slot = (state & 0x3_FFFF) as u32;
    let bank_id = ((state >> 18) & 1) as usize;
    let epoch = state >> 19;
    (bank_id, epoch, slot)
}

/// Lossless exact 64-bit key for a 16B-aligned `BIG0` view (`(aligned_off, num_dw, is_cbv)`).
/// Bit 63 is always 1 so any valid key is strictly non-zero; bit 62 distinguishes native CBV vs RAW SRV.
#[inline(always)]
pub(crate) fn pack_raw_key(aligned_off: u64, num_dw: u32, is_cbv: bool) -> u64 {
    let off16 = (aligned_off >> 4) & 0x0FFF_FFFF;
    (1u64 << 63) | (u64::from(is_cbv) << 62) | ((u64::from(num_dw) & 0x3FFF_FFFF) << 28) | off16
}

#[inline(always)]
pub(crate) fn unpack_raw_key(key: u64) -> (u64, u32, bool) {
    let off16 = key & 0x0FFF_FFFF;
    let num_dw = ((key >> 28) & 0x3FFF_FFFF) as u32;
    (off16 << 4, num_dw, ((key >> 62) & 1) != 0)
}

#[inline(always)]
fn hash_raw_key(key: u64) -> usize {
    let mut h = key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (h ^ (h >> 27)) as usize
}

// =============================================================================
// PROF=1 Observability Counters (Thread-Local Plain u64, Flushed Per CL Close)
// =============================================================================

#[derive(Clone, Copy, Default)]
pub struct DescPoolProfStats {
    pub direct_1slot_pool0: u64,
    pub direct_1slot_static_gpu: u64,
    pub direct_1slot_static_pub: u64,
    pub raw_lazy_writes: u64,
    pub raw_consec_skip: u64,
    pub raw_static_hit: u64,
    pub raw_static_miss: u64,
    pub raw_dyn_ctx_hit: u64,
    pub raw_dyn_ctx_mat: u64,
    pub raw_fallback_direct: u64,
    pub raw_bank_rotations: u64,
    new_desc_cbv: u64,
    new_desc_srv: u64,
    pending_ops: u32,
}

static STAT_1S_POOL0: AtomicU64 = AtomicU64::new(0);
static STAT_1S_STATIC_GPU: AtomicU64 = AtomicU64::new(0);
static STAT_1S_STATIC_PUB: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_LAZY_WRITES: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_CONSEC_SKIP: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_STATIC_HIT: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_STATIC_MISS: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_DYN_CTX_HIT: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_DYN_CTX_MAT: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_FALLBACK: AtomicU64 = AtomicU64::new(0);
static STAT_RAW_ROTATIONS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static TLS_STATS: Cell<DescPoolProfStats> = Cell::new(DescPoolProfStats::default());
}

#[inline(always)]
fn flush_stats_struct(s: &mut DescPoolProfStats) {
    if s.pending_ops == 0 {
        return;
    }
    if s.direct_1slot_pool0 != 0 {
        STAT_1S_POOL0.fetch_add(s.direct_1slot_pool0, Ordering::Relaxed);
    }
    if s.direct_1slot_static_gpu != 0 {
        STAT_1S_STATIC_GPU.fetch_add(s.direct_1slot_static_gpu, Ordering::Relaxed);
    }
    if s.direct_1slot_static_pub != 0 {
        STAT_1S_STATIC_PUB.fetch_add(s.direct_1slot_static_pub, Ordering::Relaxed);
    }
    if s.raw_lazy_writes != 0 {
        STAT_RAW_LAZY_WRITES.fetch_add(s.raw_lazy_writes, Ordering::Relaxed);
    }
    if s.raw_consec_skip != 0 {
        STAT_RAW_CONSEC_SKIP.fetch_add(s.raw_consec_skip, Ordering::Relaxed);
    }
    if s.raw_static_hit != 0 {
        STAT_RAW_STATIC_HIT.fetch_add(s.raw_static_hit, Ordering::Relaxed);
    }
    if s.raw_static_miss != 0 {
        STAT_RAW_STATIC_MISS.fetch_add(s.raw_static_miss, Ordering::Relaxed);
    }
    if s.raw_dyn_ctx_hit != 0 {
        STAT_RAW_DYN_CTX_HIT.fetch_add(s.raw_dyn_ctx_hit, Ordering::Relaxed);
    }
    if s.raw_dyn_ctx_mat != 0 {
        STAT_RAW_DYN_CTX_MAT.fetch_add(s.raw_dyn_ctx_mat, Ordering::Relaxed);
    }
    if s.raw_fallback_direct != 0 {
        STAT_RAW_FALLBACK.fetch_add(s.raw_fallback_direct, Ordering::Relaxed);
    }
    if s.new_desc_cbv != 0 {
        crate::profile::note_new_desc_created_batch(crate::profile::DESC_NEW_CBV, s.new_desc_cbv);
    }
    if s.new_desc_srv != 0 {
        crate::profile::note_new_desc_created_batch(
            crate::profile::DESC_NEW_BIG0_SRV,
            s.new_desc_srv,
        );
    }
    *s = DescPoolProfStats::default();
}

#[inline(always)]
fn tls_bump(f: impl FnOnce(&mut DescPoolProfStats)) {
    if !crate::profile::in_window() {
        return;
    }
    TLS_STATS.with(|c| {
        let mut s = c.get();
        f(&mut s);
        s.pending_ops = s.pending_ops.wrapping_add(1);
        if s.pending_ops >= 512 {
            flush_stats_struct(&mut s);
        }
        c.set(s);
    });
}

#[inline(always)]
pub(crate) fn flush_tls_stats() {
    TLS_STATS.with(|c| {
        let mut s = c.get();
        if s.pending_ops != 0 {
            flush_stats_struct(&mut s);
            c.set(s);
        }
    });
}

pub fn read_prof_stats() -> DescPoolProfStats {
    flush_tls_stats();
    DescPoolProfStats {
        direct_1slot_pool0: STAT_1S_POOL0.load(Ordering::Relaxed),
        direct_1slot_static_gpu: STAT_1S_STATIC_GPU.load(Ordering::Relaxed),
        direct_1slot_static_pub: STAT_1S_STATIC_PUB.load(Ordering::Relaxed),
        raw_lazy_writes: STAT_RAW_LAZY_WRITES.load(Ordering::Relaxed),
        raw_consec_skip: STAT_RAW_CONSEC_SKIP.load(Ordering::Relaxed),
        raw_static_hit: STAT_RAW_STATIC_HIT.load(Ordering::Relaxed),
        raw_static_miss: STAT_RAW_STATIC_MISS.load(Ordering::Relaxed),
        raw_dyn_ctx_hit: STAT_RAW_DYN_CTX_HIT.load(Ordering::Relaxed),
        raw_dyn_ctx_mat: STAT_RAW_DYN_CTX_MAT.load(Ordering::Relaxed),
        raw_fallback_direct: STAT_RAW_FALLBACK.load(Ordering::Relaxed),
        raw_bank_rotations: STAT_RAW_ROTATIONS.load(Ordering::Relaxed),
        new_desc_cbv: 0,
        new_desc_srv: 0,
        pending_ops: 0,
    }
}

pub fn reset_prof_stats() {
    STAT_1S_POOL0.store(0, Ordering::Relaxed);
    STAT_1S_STATIC_GPU.store(0, Ordering::Relaxed);
    STAT_1S_STATIC_PUB.store(0, Ordering::Relaxed);
    STAT_RAW_LAZY_WRITES.store(0, Ordering::Relaxed);
    STAT_RAW_CONSEC_SKIP.store(0, Ordering::Relaxed);
    STAT_RAW_STATIC_HIT.store(0, Ordering::Relaxed);
    STAT_RAW_STATIC_MISS.store(0, Ordering::Relaxed);
    STAT_RAW_DYN_CTX_HIT.store(0, Ordering::Relaxed);
    STAT_RAW_DYN_CTX_MAT.store(0, Ordering::Relaxed);
    STAT_RAW_FALLBACK.store(0, Ordering::Relaxed);
    STAT_RAW_ROTATIONS.store(0, Ordering::Relaxed);
}

// =============================================================================
// Per-CL `PROF=1` Snapshot Stat Accumulator (32B, Zero Atomics When PROF=0)
// =============================================================================

#[derive(Default)]
pub struct ClDescProfStats {
    prof_snaps: u64,
    prof_copied: u64,
    prof_snap_ns: u64,
    prof_direct_1s_ns: u64,
}

impl ClDescProfStats {
    #[inline(always)]
    pub fn clear(&mut self) {
        self.prof_snaps = 0;
        self.prof_copied = 0;
        self.prof_snap_ns = 0;
        self.prof_direct_1s_ns = 0;
    }

    #[inline(always)]
    pub(crate) fn note_cl_snapshot(&mut self, snaps: u64, copied: u64, ns: u64) {
        self.prof_snaps += snaps;
        self.prof_copied += copied;
        self.prof_snap_ns += ns;
    }

    #[inline(always)]
    pub(crate) fn note_cl_direct_1slot_ns(&mut self, ns: u64) {
        self.prof_direct_1s_ns += ns;
    }

    #[inline]
    pub fn flush_on_close(&mut self) {
        if self.prof_snaps != 0
            || self.prof_copied != 0
            || self.prof_snap_ns != 0
            || self.prof_direct_1s_ns != 0
        {
            descriptors::flush_cl_snapshot_stats(
                self.prof_snaps,
                self.prof_copied,
                self.prof_snap_ns + self.prof_direct_1s_ns,
            );
            self.clear();
        }
        flush_tls_stats();
    }
}

// =============================================================================
// Unified Contiguous `MASTER_CTX_HEAP` + Read-Only 64B Cache Line `MASTER_CTX_FAST`
// =============================================================================

#[repr(align(16))]
pub(crate) struct CtxSlotMeta {
    pub(crate) state: AtomicU64,
    pub(crate) raw_key: AtomicU64,
}

#[repr(C, align(64))]
struct MasterCtxFast {
    base: AtomicU64,
    span: AtomicU64,
    inc: AtomicU32,
    inc_shift: AtomicU32,
    meta_ptr: AtomicPtr<CtxSlotMeta>,
    p380_off: AtomicU64,
}

static MASTER_CTX_FAST: MasterCtxFast = MasterCtxFast {
    base: AtomicU64::new(0),
    span: AtomicU64::new(0),
    inc: AtomicU32::new(32),
    inc_shift: AtomicU32::new(0),
    meta_ptr: AtomicPtr::new(std::ptr::null_mut()),
    p380_off: AtomicU64::new(u64::MAX),
};

/// Hoisted register-resident copy of `MASTER_CTX_FAST` for tight per-slot snapshot loops.
#[derive(Clone, Copy)]
pub(crate) struct MasterCtxSnap {
    base: u64,
    span: u64,
    inc: u64,
    inc_shift: u32,
    meta_ptr: *const CtxSlotMeta,
}

impl MasterCtxSnap {
    #[inline(always)]
    pub(crate) fn load() -> Self {
        let base = MASTER_CTX_FAST.base.load(Ordering::Relaxed);
        let span = MASTER_CTX_FAST.span.load(Ordering::Relaxed);
        let inc = u64::from(MASTER_CTX_FAST.inc.load(Ordering::Relaxed).max(1));
        let inc_shift = MASTER_CTX_FAST.inc_shift.load(Ordering::Relaxed);
        let meta_ptr = MASTER_CTX_FAST.meta_ptr.load(Ordering::Relaxed) as *const CtxSlotMeta;
        Self {
            base,
            span,
            inc,
            inc_shift,
            meta_ptr,
        }
    }

    #[inline(always)]
    pub(crate) fn slot_meta(&self, handle: u64) -> Option<&'static CtxSlotMeta> {
        if self.base == 0 || self.meta_ptr.is_null() {
            return None;
        }
        let rel = handle.wrapping_sub(self.base);
        if rel >= self.span {
            return None;
        }
        let idx = if self.inc_shift != 0 {
            (rel >> self.inc_shift) as usize
        } else {
            (rel / self.inc) as usize
        };
        Some(unsafe { &*self.meta_ptr.add(idx) })
    }

    /// Ultra-hot per-slot CPU descriptor handle resolver for multi-slot `g1` snapshots with
    /// caller-hoisted `prof_win` (avoids per-slot `IN_WINDOW` atomic load across `~200k` slots/f):
    /// - `POOL0`/`NULL`/external (`rel >= span`): 3 instructions, 0 memory loads, returns `ch`.
    /// - Already-materialized `MASTER_CTX_HEAP` (`st <= SLOT_MAT_CTX`): 5 instructions, returns `ch`.
    /// - Lazy dynamic or `P380` static: out-of-line slow path.
    #[inline(always)]
    pub(crate) fn resolve_slot_ptr_fast(&self, ch: u64, prof_win: bool) -> usize {
        let Some(meta) = self.slot_meta(ch) else {
            return ch as usize;
        };
        let st = meta.state.load(Ordering::Relaxed);
        if st <= SLOT_MAT_CTX {
            if prof_win && st == SLOT_MAT_CTX {
                tls_bump(|s| s.raw_dyn_ctx_hit += 1);
            }
            return ch as usize;
        }
        resolve_ctx_slot_slow_ptr(meta, ch, st)
    }

    #[inline(always)]
    pub(crate) fn resolve_slot_ptr(&self, ch: u64) -> usize {
        self.resolve_slot_ptr_fast(ch, crate::profile::in_window())
    }
}

struct MasterCtxHeap {
    heap: ID3D12DescriptorHeap,
    base_ptr: u64,
    inc: u32,
    next_ctx: AtomicU32,
    _slots: Box<[CtxSlotMeta]>,
}

unsafe impl Send for MasterCtxHeap {}
unsafe impl Sync for MasterCtxHeap {}

static MASTER_CTX_HEAP: OnceLock<MasterCtxHeap> = OnceLock::new();

pub(crate) fn note_big0_layout(_r0_sz: u64, _r2_off: u64, p380_off: u64) {
    MASTER_CTX_FAST.p380_off.store(p380_off, Ordering::Release);
}

pub(crate) fn alloc_master_ctx_subslice(
    g: &device::NativeGpu,
) -> Option<(*mut c_void, u64, u32)> {
    let master = MASTER_CTX_HEAP.get_or_init(|| {
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: MASTER_CTX_TOTAL_SLOTS,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        let heap: ID3D12DescriptorHeap = unsafe {
            g.device
                .CreateDescriptorHeap(&desc)
                .expect("MASTER_CTX_HEAP CreateDescriptorHeap failed")
        };
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_desc_heap(
                &g.device,
                &heap,
                crate::vram_ledger::Cat::DescHeap,
            );
        }
        let base_ptr = unsafe { heap.GetCPUDescriptorHandleForHeapStart().ptr as u64 };
        let inc = unsafe {
            g.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        };
        let span = u64::from(MASTER_CTX_TOTAL_SLOTS).saturating_mul(u64::from(inc));
        let inc_shift = if inc.is_power_of_two() {
            inc.trailing_zeros()
        } else {
            0
        };

        descriptors::fill_cpu_heap_null_raw_fast(g, base_ptr as usize, inc, MASTER_CTX_TOTAL_SLOTS);

        let slots: Box<[CtxSlotMeta]> = (0..MASTER_CTX_TOTAL_SLOTS as usize)
            .map(|_| CtxSlotMeta {
                state: AtomicU64::new(SLOT_DIRECT_CTX),
                raw_key: AtomicU64::new(0),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let slots_ptr = slots.as_ptr() as *mut CtxSlotMeta;

        MASTER_CTX_FAST.inc.store(inc, Ordering::Relaxed);
        MASTER_CTX_FAST.inc_shift.store(inc_shift, Ordering::Relaxed);
        MASTER_CTX_FAST.meta_ptr.store(slots_ptr, Ordering::Relaxed);
        MASTER_CTX_FAST.span.store(span, Ordering::Relaxed);
        MASTER_CTX_FAST.base.store(base_ptr, Ordering::Release);

        safety::log_line(&format!(
            "MasterCtxHeap initialized: slots={} ({}x{}), inc={}B (shift={}), base={:#x}",
            MASTER_CTX_TOTAL_SLOTS,
            MASTER_CTX_MAX_CTXS,
            MASTER_CTX_SLOTS_PER_CTX,
            inc,
            inc_shift,
            base_ptr
        ));
        MasterCtxHeap {
            heap,
            base_ptr,
            inc,
            next_ctx: AtomicU32::new(0),
            _slots: slots,
        }
    });
    let idx = master.next_ctx.fetch_add(1, Ordering::AcqRel);
    if idx >= MASTER_CTX_MAX_CTXS {
        return None;
    }
    let sub_base = master.base_ptr.saturating_add(
        u64::from(idx * MASTER_CTX_SLOTS_PER_CTX) * u64::from(master.inc),
    );
    let raw = master.heap.clone().into_raw();
    Some((raw, sub_base, master.inc))
}

#[inline(always)]
pub(crate) fn master_ctx_slot_meta(handle: u64) -> Option<&'static CtxSlotMeta> {
    MasterCtxSnap::load().slot_meta(handle)
}

#[inline(always)]
pub(crate) fn clear_ctx_slot_fast(dest: u64) {
    if let Some(s) = master_ctx_slot_meta(dest) {
        if s.state.load(Ordering::Relaxed) != SLOT_DIRECT_CTX {
            s.state.store(SLOT_DIRECT_CTX, Ordering::Relaxed);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_clear_ctx_slot(dest: u64) {
    clear_ctx_slot_fast(dest);
}

// =============================================================================
// Compact L2/L3-Hot 2-Bank `Big0StaticPool` (`P380` Only)
// =============================================================================

#[repr(C, align(16))]
struct RawBucket {
    key: AtomicU64,
    val: AtomicU32, // 0 = empty/creating, (slot + 1) | VAL_STG_READY = ready
    _pad: u32,
}

struct StaticPoolBank {
    buckets: Box<[RawBucket]>,
    mask: usize,
    stg_slot_base: u32,
    max_load: u32,
    alloc_cursor: AtomicU32,
    gpu_pub: Box<[AtomicU32]>,
    gpu_slot_base: u32,
    gpu_alloc_cursor: AtomicU32,
    pub_epoch: AtomicU64,
    drain_state: AtomicU32,
    switch_frame: AtomicU64,
    retired_fvs: Mutex<[u64; safety::MAX_WATCHED_QUEUES]>,
}

impl StaticPoolBank {
    fn new(
        stg_slot_base: u32,
        gpu_slot_base: u32,
        initial_active: bool,
        initial_epoch: u64,
    ) -> Self {
        let buckets = (0..STATIC_BUCKETS)
            .map(|_| RawBucket {
                key: AtomicU64::new(0),
                val: AtomicU32::new(0),
                _pad: 0,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let gpu_pub = (0..STATIC_STG_SLOTS_PER_BANK as usize)
            .map(|_| AtomicU32::new(GPU_PUB_NONE))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buckets,
            mask: STATIC_BUCKETS - 1,
            stg_slot_base,
            max_load: STATIC_MAX_LOAD,
            alloc_cursor: AtomicU32::new(0),
            gpu_pub,
            gpu_slot_base,
            gpu_alloc_cursor: AtomicU32::new(0),
            pub_epoch: AtomicU64::new(initial_epoch),
            drain_state: AtomicU32::new(if initial_active {
                BANK_ACTIVE
            } else {
                BANK_PRE_CLEANED_FREE
            }),
            switch_frame: AtomicU64::new(0),
            retired_fvs: Mutex::new([0u64; safety::MAX_WATCHED_QUEUES]),
        }
    }

    fn reset_storage_offline(&self) {
        unsafe {
            std::ptr::write_bytes(
                self.buckets.as_ptr() as *mut u8,
                0,
                self.buckets.len() * std::mem::size_of::<RawBucket>(),
            );
            std::ptr::write_bytes(
                self.gpu_pub.as_ptr() as *mut u8,
                0xFF,
                self.gpu_pub.len() * std::mem::size_of::<AtomicU32>(),
            );
        }
        self.alloc_cursor.store(0, Ordering::Relaxed);
        self.gpu_alloc_cursor.store(0, Ordering::Relaxed);
    }
}

struct BankedStaticPool {
    banks: Vec<StaticPoolBank>,
    active_bank: AtomicUsize,
    next_epoch: AtomicU64,
    rotate_lock: Mutex<()>,
}

enum BankLookup {
    Hit {
        bank_id: usize,
        epoch: u64,
        slot: u32,
        created: bool,
    },
    NeedRotate {
        full_bank: usize,
    },
    Fallback,
}

impl BankedStaticPool {
    fn try_rotate(&self, full_bank: usize) -> bool {
        let Some(_g) = self.rotate_lock.try_lock() else {
            return false;
        };
        let cur = self.active_bank.load(Ordering::Acquire);
        if cur != full_bank {
            return true;
        }
        let n = self.banks.len();
        let next = (cur + 1) % n;
        if self.banks[next].drain_state.load(Ordering::Acquire) != BANK_PRE_CLEANED_FREE {
            return false;
        }
        let new_ep = self.next_epoch.fetch_add(2, Ordering::AcqRel);
        self.banks[next].alloc_cursor.store(0, Ordering::Relaxed);
        self.banks[next].gpu_alloc_cursor.store(0, Ordering::Relaxed);
        self.banks[next]
            .drain_state
            .store(BANK_ACTIVE, Ordering::Relaxed);
        self.banks[next].pub_epoch.store(new_ep, Ordering::Release);
        self.active_bank.store(next, Ordering::Release);

        let old = &self.banks[cur];
        old.pub_epoch.fetch_add(1, Ordering::AcqRel);
        old.switch_frame
            .store(crate::present::current_frame(), Ordering::Relaxed);
        old.drain_state
            .store(BANK_DRAIN_WAIT_FRAME, Ordering::Release);
        if crate::profile::in_window() {
            STAT_RAW_ROTATIONS.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    fn poll_present_drain(&self, frame: u64) {
        for bank in &self.banks {
            let st = bank.drain_state.load(Ordering::Acquire);
            if st == BANK_DRAIN_WAIT_FRAME {
                let sw = bank.switch_frame.load(Ordering::Relaxed);
                if frame >= sw.saturating_add(1) {
                    let fvs = safety::capture_all_queue_fvs();
                    *bank.retired_fvs.lock() = fvs;
                    bank.drain_state
                        .store(BANK_DRAIN_WAIT_GPU, Ordering::Release);
                }
            } else if st == BANK_DRAIN_WAIT_GPU {
                let fvs = *bank.retired_fvs.lock();
                if safety::all_queues_completed(&fvs) == Some(true) {
                    bank.drain_state.store(BANK_CLEANING, Ordering::Relaxed);
                    bank.reset_storage_offline();
                    bank.drain_state
                        .store(BANK_PRE_CLEANED_FREE, Ordering::Release);
                }
            }
        }
    }

    #[inline]
    fn lookup_or_insert(
        &self,
        pool: &Big0RawPools,
        key: u64,
        aligned_off: u64,
        num_dw: u32,
        is_cbv: bool,
    ) -> BankLookup {
        let bank_id = self.active_bank.load(Ordering::Acquire);
        let bank = &self.banks[bank_id];
        let ep = bank.pub_epoch.load(Ordering::Acquire);
        if ep == 0 || (ep & 1) != 0 {
            return BankLookup::Fallback;
        }
        let mut idx = hash_raw_key(key) & bank.mask;
        for _ in 0..MAX_PROBE {
            let b = &bank.buckets[idx];
            let k = b.key.load(Ordering::Acquire);
            if k == key {
                for _ in 0..32 {
                    let v = b.val.load(Ordering::Acquire);
                    if v & VAL_STG_READY != 0 {
                        let slot = (v & VAL_SLOT_MASK) - 1;
                        return BankLookup::Hit {
                            bank_id,
                            epoch: ep,
                            slot,
                            created: false,
                        };
                    }
                    core::hint::spin_loop();
                }
                return BankLookup::Fallback;
            }
            if k == 0 {
                if bank.alloc_cursor.load(Ordering::Relaxed) >= bank.max_load {
                    return BankLookup::NeedRotate { full_bank: bank_id };
                }
                match b
                    .key
                    .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => {
                        let slot = bank.alloc_cursor.fetch_add(1, Ordering::Relaxed);
                        let stg_h = pool.static_stg_handle(bank.stg_slot_base + slot);
                        create_big0_view_into(
                            &pool.device,
                            &pool.big0_res,
                            pool.big0_gpu_va,
                            pool.big0_total_sz,
                            aligned_off,
                            num_dw, is_cbv, stg_h,
                        );
                        b.val
                            .store((slot + 1) | VAL_STG_READY, Ordering::Release);
                        tls_bump(|s| {
                            s.raw_static_miss += 1;
                            if is_cbv {
                                s.new_desc_cbv += 1;
                            } else {
                                s.new_desc_srv += 1;
                            }
                        });
                        return BankLookup::Hit {
                            bank_id,
                            epoch: ep,
                            slot,
                            created: true,
                        };
                    }
                    Err(existing) if existing == key => {
                        for _ in 0..32 {
                            let v = b.val.load(Ordering::Acquire);
                            if v & VAL_STG_READY != 0 {
                                let slot = (v & VAL_SLOT_MASK) - 1;
                                return BankLookup::Hit {
                                    bank_id,
                                    epoch: ep,
                                    slot,
                                    created: false,
                                };
                            }
                            core::hint::spin_loop();
                        }
                        return BankLookup::Fallback;
                    }
                    Err(_) => {}
                }
            }
            idx = (idx + 1) & bank.mask;
        }
        BankLookup::NeedRotate { full_bank: bank_id }
    }
}

pub(crate) struct Big0RawPools {
    device: ID3D12Device,
    big0_res: ID3D12Resource,
    big0_gpu_va: u64, big0_total_sz: u64,
    _stg_heap: ID3D12DescriptorHeap,
    static_stg_base: usize,
    gpu_vis_base: usize,
    inc: usize,
    static_pool: BankedStaticPool,
}
unsafe impl Send for Big0RawPools {}
unsafe impl Sync for Big0RawPools {}

static BIG0_POOL: OnceLock<Big0RawPools> = OnceLock::new();

#[inline(always)]
pub(crate) fn create_big0_raw_srv_into(
    device: &ID3D12Device,
    big0_res: &ID3D12Resource,
    aligned_off: u64,
    num_dw: u32,
    dst: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: aligned_off >> 2,
                NumElements: num_dw,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    unsafe {
        device.CreateShaderResourceView(Some(big0_res), Some(&sd), dst);
    }
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_srv_cpu(dst.ptr, big0_res.as_raw() as usize, Some(&sd));
    }
}

impl Big0RawPools {
    pub(crate) fn get() -> Option<&'static Self> {
        if let Some(p) = BIG0_POOL.get() {
            return Some(p);
        }
        let g = device::gpu()?;
        let b0 = big0::state()?;
        let vh = descriptors::try_view_heap()?;
        let total_stg_slots = STATIC_STG_SLOTS_PER_BANK * BIG0_STATIC_BANKS as u32; // 65,536 (2 MiB CPU-only RAM)
        let inc = vh.native_inc as usize;
        let gpu_vis_base = vh.native_cpu_start;
        let p380_off = b0.p380_vbase.saturating_sub(b0.big0_vbase);
        note_big0_layout(
            b0.r1_cpu_base.saturating_sub(b0.big0_vbase),
            b0.r2_cpu_base.saturating_sub(b0.big0_vbase),
            p380_off,
        );

        Some(BIG0_POOL.get_or_init(|| {
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: total_stg_slots,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            };
            let stg_heap: ID3D12DescriptorHeap = unsafe {
                g.device
                    .CreateDescriptorHeap(&desc)
                    .expect("Big0RawPools staging CreateDescriptorHeap failed")
            };
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_desc_heap(
                    &g.device,
                    &stg_heap,
                    crate::vram_ledger::Cat::DescHeap,
                );
            }
            let static_stg_base = unsafe { stg_heap.GetCPUDescriptorHandleForHeapStart().ptr };

            let mut static_banks = Vec::with_capacity(BIG0_STATIC_BANKS);
            for i in 0..BIG0_STATIC_BANKS {
                let stg_off = (i as u32) * STATIC_STG_SLOTS_PER_BANK;
                let gpu_off = BIG0_STATIC_GPU_BASE + (i as u32) * BIG0_STATIC_GPU_SLOTS_PER_BANK;
                static_banks.push(StaticPoolBank::new(
                    stg_off,
                    gpu_off,
                    i == 0,
                    if i == 0 { 2 } else { 0 },
                ));
            }

            safety::log_line(&format!(
                "Big0RawPools initialized (Stage 4): p380_static={}x{} (max_load={}, buckets={}, HEAP0_1slot=[{}..{}]) dyn=in_place_ctx p380_off={:.1}M",
                BIG0_STATIC_BANKS,
                STATIC_STG_SLOTS_PER_BANK,
                STATIC_MAX_LOAD,
                STATIC_BUCKETS,
                BIG0_STATIC_GPU_BASE,
                TRANSIENT_RING_BASE,
                p380_off as f64 / (1024.0 * 1024.0)
            ));

            descriptors::init_startup_null_cbv(g, unsafe { *((big0::exe_base() + 0x075e_7598) as *const u64) });
            Big0RawPools { device: g.device.clone(), big0_res: b0.gpu_res.clone(), big0_gpu_va: b0.gpu_va, big0_total_sz: b0.gpu_total_sz,
                _stg_heap: stg_heap,
                static_stg_base,
                gpu_vis_base,
                inc,
                static_pool: BankedStaticPool {
                    banks: static_banks,
                    active_bank: AtomicUsize::new(0),
                    next_epoch: AtomicU64::new(4),
                    rotate_lock: Mutex::new(()),
                },
            }
        }))
    }

    #[inline(always)]
    fn static_stg_handle(&self, stg_slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.static_stg_base + (stg_slot as usize) * self.inc,
        }
    }

    #[inline(always)]
    fn gpu_vis_handle(&self, heap0_slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.gpu_vis_base + (heap0_slot as usize) * self.inc,
        }
    }

    #[inline(always)]
    fn bank(&self, bank_id: usize) -> &StaticPoolBank {
        &self.static_pool.banks[bank_id]
    }

    /// Materializes a Static `P380` `BIG0` RAW SRV (`aligned_off >= p380_off`) into `static_pool`.
    #[inline]
    fn materialize_static(&self, key: u64) -> Option<(usize, u64, u32, usize)> {
        let (aligned_off, num_dw, is_cbv) = unpack_raw_key(key);
        for attempt in 0..2 {
            match self
                .static_pool
                .lookup_or_insert(self, key, aligned_off, num_dw, is_cbv)
            {
                BankLookup::Hit {
                    bank_id,
                    epoch,
                    slot,
                    created,
                } => {
                    if !created {
                        tls_bump(|s| s.raw_static_hit += 1);
                    }
                    let bank = &self.static_pool.banks[bank_id];
                    let stg_ptr = self.static_stg_handle(bank.stg_slot_base + slot).ptr;
                    return Some((bank_id, epoch, slot, stg_ptr));
                }
                BankLookup::NeedRotate { full_bank } => {
                    if attempt == 0 && self.static_pool.try_rotate(full_bank) {
                        continue;
                    }
                    return None;
                }
                BankLookup::Fallback => return None,
            }
        }
        None
    }

    /// Lazily publishes a Static `P380` slot to its on-demand `HEAP0_GPU` 1-slot entry
    /// on first `count == 1` (`g2`) use; subsequent 1-slot draws get a zero-copy GPU offset!
    #[inline]
    fn ensure_static_gpu_1slot(&self, bank_id: usize, slot: u32) -> Option<u32> {
        let bank = &self.static_pool.banks[bank_id];
        let pub_atom = &bank.gpu_pub[slot as usize];
        let cur = pub_atom.load(Ordering::Acquire);
        if cur < GPU_PUB_PUBLISHING {
            tls_bump(|s| s.direct_1slot_static_gpu += 1);
            return Some(cur * 32);
        }
        if cur == GPU_PUB_NONE
            && pub_atom
                .compare_exchange(
                    GPU_PUB_NONE,
                    GPU_PUB_PUBLISHING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            let idx = bank.gpu_alloc_cursor.fetch_add(1, Ordering::Relaxed);
            if idx >= BIG0_STATIC_GPU_SLOTS_PER_BANK {
                pub_atom.store(GPU_PUB_NONE, Ordering::Release);
                return None;
            }
            let gpu_slot = bank.gpu_slot_base + idx;
            let src = self.static_stg_handle(bank.stg_slot_base + slot);
            let dst = self.gpu_vis_handle(gpu_slot);
            let prof_win = crate::profile::in_window();
            let copy_t = prof_win.then(Instant::now);
            unsafe {
                self.device.CopyDescriptorsSimple(
                    1,
                    dst,
                    src,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
            if crate::diag_shader_capture::enabled() {
                crate::diag_shader_capture::note_desc_mirror(src.ptr, gpu_slot);
            }
            if let Some(t) = copy_t {
                crate::profile::note_pc_table_copy(t.elapsed().as_nanos() as u64);
            }
            if prof_win {
                crate::profile::note_d3d_copy_descs(1);
            }
            pub_atom.store(gpu_slot, Ordering::Release);
            tls_bump(|s| {
                s.direct_1slot_static_pub += 1;
                s.direct_1slot_static_gpu += 1;
            });
            return Some(gpu_slot * 32);
        }
        for _ in 0..32 {
            let v = pub_atom.load(Ordering::Acquire);
            if v < GPU_PUB_PUBLISHING {
                tls_bump(|s| s.direct_1slot_static_gpu += 1);
                return Some(v * 32);
            }
            core::hint::spin_loop();
        }
        None
    }
}

pub(crate) fn on_frame_present_big0_pools(frame: u64) {
    if let Some(pool) = BIG0_POOL.get() {
        pool.static_pool.poll_present_drain(frame);
    }
}

// =============================================================================
// Exported R2-05 Entry Point: `gta6_native_big0_raw_srv`
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_raw_srv(
    aligned_off: u64,
    num_dw: u32,
    dest: u64,
    site_id: u32,
) {
    let is_cbv = site_id < 4;
    if let Some(meta) = master_ctx_slot_meta(dest) {
        let key = pack_raw_key(aligned_off, num_dw, is_cbv);
        let prev_key = meta.raw_key.load(Ordering::Relaxed);
        let prev_st = meta.state.load(Ordering::Relaxed);
        if prev_key == key && prev_st != SLOT_DIRECT_CTX {
            tls_bump(|s| s.raw_consec_skip += 1);
            return;
        }
        let p380_off = MASTER_CTX_FAST.p380_off.load(Ordering::Relaxed);
        let next_st = if aligned_off < p380_off {
            if is_cbv {
                SLOT_LAZY_DYN_CBV
            } else {
                SLOT_LAZY_DYN_SRV
            }
        } else if is_cbv {
            SLOT_LAZY_ST_CBV
        } else {
            SLOT_LAZY_ST_SRV
        };
        meta.raw_key.store(key, Ordering::Relaxed);
        meta.state.store(next_st, Ordering::Relaxed);
        tls_bump(|s| s.raw_lazy_writes += 1);
        return;
    }

    // Rare fallback: `dest` outside `MASTER_CTX_HEAP` -> direct native CBV / RAW SRV
    if let Some(pool) = Big0RawPools::get() {
        create_big0_view_into(
            &pool.device,
            &pool.big0_res,
            pool.big0_gpu_va,
            pool.big0_total_sz,
            aligned_off,
            num_dw,
            is_cbv,
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
        );
    } else if let (Some(g), Some(b0)) = (device::gpu(), big0::state()) {
        create_big0_view_into(
            &g.device,
            &b0.gpu_res,
            b0.gpu_va,
            b0.gpu_total_sz,
            aligned_off,
            num_dw,
            is_cbv,
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dest as usize },
        );
    }
    tls_bump(|s| {
        s.raw_fallback_direct += 1;
        if is_cbv {
            s.new_desc_cbv += 1;
        } else {
            s.new_desc_srv += 1;
        }
    });
}

// =============================================================================
// Fast Resolution of Any Handle (`POOL0` / `MASTER_CTX_HEAP` / Direct)
// =============================================================================

#[inline(never)]
fn resolve_ctx_slot_slow_ptr(meta: &CtxSlotMeta, raw_dest: u64, st: u64) -> usize {
    let Some(pool) = Big0RawPools::get() else {
        return materialize_in_place_fallback(
            meta,
            raw_dest,
            st == SLOT_LAZY_DYN_CBV || st == SLOT_LAZY_ST_CBV,
        );
    };
    // 1. Lazy dynamic (`R0/R1/R2`): materialize ONCE in-place into L2-hot `MASTER_CTX_HEAP[cslot]`.
    if is_slot_dyn_lazy(st) {
        let raw_key = meta.raw_key.load(Ordering::Relaxed);
        if raw_key == 0 {
            meta.state.store(SLOT_DIRECT_CTX, Ordering::Relaxed);
            return raw_dest as usize;
        }
        let (aligned_off, num_dw, is_cbv) = unpack_raw_key(raw_key);
        create_big0_view_into(
            &pool.device,
            &pool.big0_res,
            pool.big0_gpu_va,
            pool.big0_total_sz,
            aligned_off,
            num_dw,
            is_cbv,
            D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: raw_dest as usize,
            },
        );
        meta.state.store(SLOT_MAT_CTX, Ordering::Relaxed);
        tls_bump(|s| {
            s.raw_dyn_ctx_mat += 1;
            if is_cbv {
                s.new_desc_cbv += 1;
            } else {
                s.new_desc_srv += 1;
            }
        });
        return raw_dest as usize;
    }
    // 2. Cached `P380` Static hit (1 epoch check + 1 multiply, 0 hash!).
    if !is_slot_st_lazy(st) {
        let (bank_id, ep, slot) = unpack_static_slot_state(st);
        let bank = pool.bank(bank_id);
        if bank.pub_epoch.load(Ordering::Acquire) == ep {
            return pool.static_stg_handle(bank.stg_slot_base + slot).ptr;
        }
    }
    // 3. Lazy (or rotated) `P380` Static materialization via compact `Big0StaticPool`.
    let raw_key = meta.raw_key.load(Ordering::Relaxed);
    if raw_key == 0 {
        meta.state.store(SLOT_DIRECT_CTX, Ordering::Relaxed);
        return raw_dest as usize;
    }
    if let Some((bank_id, ep, slot, stg_ptr)) = pool.materialize_static(raw_key) {
        meta.state.store(
            pack_static_slot_state(bank_id as u32, ep, slot),
            Ordering::Relaxed,
        );
        return stg_ptr;
    }
    // Wait-free fallback when static bank is draining/contended: materialize directly in-place.
    let (aligned_off, num_dw, is_cbv) = unpack_raw_key(raw_key);
    create_big0_view_into(
        &pool.device,
        &pool.big0_res,
        pool.big0_gpu_va,
        pool.big0_total_sz,
        aligned_off,
        num_dw,
        is_cbv,
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: raw_dest as usize,
        },
    );
    meta.state.store(SLOT_MAT_CTX, Ordering::Relaxed);
    tls_bump(|s| {
        s.raw_fallback_direct += 1;
        if is_cbv {
            s.new_desc_cbv += 1;
        } else {
            s.new_desc_srv += 1;
        }
    });
    raw_dest as usize
}

#[cold]
fn materialize_in_place_fallback(meta: &CtxSlotMeta, raw_dest: u64, _is_cbv: bool) -> usize {
    let raw_key = meta.raw_key.load(Ordering::Relaxed);
    if raw_key != 0 {
        if let (Some(g), Some(b0)) = (device::gpu(), big0::state()) {
            let (aligned_off, num_dw, is_cbv) = unpack_raw_key(raw_key);
            create_big0_view_into(
                &g.device,
                &b0.gpu_res,
                b0.gpu_va,
                b0.gpu_total_sz,
                aligned_off,
                num_dw,
                is_cbv,
                D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: raw_dest as usize,
                },
            );
            tls_bump(|s| {
                s.raw_fallback_direct += 1;
                if is_cbv {
                    s.new_desc_cbv += 1;
                } else {
                    s.new_desc_srv += 1;
                }
            });
            meta.state.store(SLOT_MAT_CTX, Ordering::Relaxed);
            return raw_dest as usize;
        }
    }
    meta.state.store(SLOT_DIRECT_CTX, Ordering::Relaxed);
    raw_dest as usize
}

/// Resolves ANY CPU descriptor handle (used by `write_global_block`, `write_global_srv`, and TLAS slow path)
/// into a valid readable CPU descriptor handle.
#[inline]
pub(crate) fn resolve_any_cpu_handle(ch: u64) -> usize {
    MasterCtxSnap::load().resolve_slot_ptr(ch)
}

pub(crate) enum Direct1SlotResult {
    DirectOffset(u32),
    NeedCopy(usize),
}

/// Fast 1-slot (`g2` / single-slot `g1`) resolver:
/// - `POOL0` (`0..327,680`) -> zero-copy direct `HEAP0` offset `slot * 32`!
/// - `P380` `Big0StaticPool` (~5,000–6,240 calls/f) -> on-demand zero-copy `HEAP0[360,448..425,984]` offset!
/// - Dynamic / non-RAW -> resolves CPU handle for immediate 1-slot `CopyDescriptorsSimple`.
#[inline]
pub(crate) fn try_direct_1slot_offset(
    ch: u64,
    pool0_stg_base: u64,
    pool0_stg_span: u64,
    inc_shift: u32,
    inc: u64,
) -> Direct1SlotResult {
    let rel_p0 = ch.wrapping_sub(pool0_stg_base);
    if rel_p0 < pool0_stg_span {
        let slot = if inc_shift != 0 {
            (rel_p0 >> inc_shift) as u32
        } else {
            (rel_p0 / inc) as u32
        };
        tls_bump(|s| s.direct_1slot_pool0 += 1);
        return Direct1SlotResult::DirectOffset(slot * 32);
    }

    let snap = MasterCtxSnap::load();
    let Some(meta) = snap.slot_meta(ch) else {
        return Direct1SlotResult::NeedCopy(ch as usize);
    };
    let st = meta.state.load(Ordering::Relaxed);
    if st <= SLOT_MAT_CTX {
        if st == SLOT_MAT_CTX && crate::profile::in_window() {
            tls_bump(|s| s.raw_dyn_ctx_hit += 1);
        }
        return Direct1SlotResult::NeedCopy(ch as usize);
    }
    if is_slot_dyn_lazy(st) {
        return Direct1SlotResult::NeedCopy(resolve_ctx_slot_slow_ptr(meta, ch, st));
    }
    let Some(pool) = Big0RawPools::get() else {
        return Direct1SlotResult::NeedCopy(materialize_in_place_fallback(
            meta,
            ch,
            st == SLOT_LAZY_ST_CBV,
        ));
    };
    // Cached `P380` Static hit -> direct zero-copy `HEAP0_GPU` 1-slot offset!
    if !is_slot_st_lazy(st) {
        let (bank_id, ep, slot) = unpack_static_slot_state(st);
        let bank = pool.bank(bank_id);
        if bank.pub_epoch.load(Ordering::Acquire) == ep {
            if let Some(off) = pool.ensure_static_gpu_1slot(bank_id, slot) {
                return Direct1SlotResult::DirectOffset(off);
            }
            return Direct1SlotResult::NeedCopy(pool.static_stg_handle(bank.stg_slot_base + slot).ptr);
        }
    }
    // Lazy (or rotated) `P380` Static -> materialize into compact `Big0StaticPool` + publish 1-slot GPU!
    let raw_key = meta.raw_key.load(Ordering::Relaxed);
    if raw_key == 0 {
        meta.state.store(SLOT_DIRECT_CTX, Ordering::Relaxed);
        return Direct1SlotResult::NeedCopy(ch as usize);
    }
    if let Some((bank_id, ep, slot, stg_ptr)) = pool.materialize_static(raw_key) {
        meta.state.store(
            pack_static_slot_state(bank_id as u32, ep, slot),
            Ordering::Relaxed,
        );
        if let Some(off) = pool.ensure_static_gpu_1slot(bank_id, slot) {
            return Direct1SlotResult::DirectOffset(off);
        }
        return Direct1SlotResult::NeedCopy(stg_ptr);
    }
    Direct1SlotResult::NeedCopy(resolve_ctx_slot_slow_ptr(meta, ch, st))
}

#[inline(always)]
fn create_big0_view_into(
    device: &ID3D12Device,
    big0_res: &ID3D12Resource,
    big0_gpu_va: u64,
    big0_total_sz: u64,
    aligned_off: u64,
    num_dw: u32,
    is_cbv: bool,
    dst: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    if is_cbv {
        crate::diag_hang::note_cbv_create(1);
        let raw_bytes = u64::from(num_dw) << 2;
        if (aligned_off & 255) != 0 {
            static CBV_UNALIGNED_LOG: AtomicU64 = AtomicU64::new(0);
            if CBV_UNALIGNED_LOG.fetch_add(1, Ordering::Relaxed) < 32 {
                safety::log_line(&format!(
                    "WARN: NativeCBV unaligned aligned_off={aligned_off:#x} raw_bytes={raw_bytes} total={big0_total_sz:#x}"
                ));
            }
        }
        if raw_bytes > 65_536 {
            static CBV_OVERSIZE_LOG: AtomicU64 = AtomicU64::new(0);
            if CBV_OVERSIZE_LOG.fetch_add(1, Ordering::Relaxed) < 32 {
                safety::log_line(&format!(
                    "WARN: NativeCBV oversize aligned_off={aligned_off:#x} raw_bytes={raw_bytes} total={big0_total_sz:#x}"
                ));
            }
        }
        let cbv_off = aligned_off & !255;
        let max_avail = big0_total_sz.saturating_sub(cbv_off) & !255;
        let cbv_sz = ((raw_bytes.max(1) + 255) & !255)
            .min(65_536)
            .min(max_avail.max(256)) as u32;
        let cbv_desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: big0_gpu_va + cbv_off,
            SizeInBytes: cbv_sz,
        };
        unsafe {
            device.CreateConstantBufferView(Some(&cbv_desc), dst);
        }
    } else {
        create_big0_raw_srv_into(device, big0_res, aligned_off, num_dw, dst);
    }
}

// =============================================================================
// Unit Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_raw_key_bijection() {
        for &(off, dw, is_cbv) in &[
            (0u64, 1u32, false),
            (16, 4, false),
            (256, 64, true),
            (0x0ae2_0000, 1024, true),
            (0x0fff_fff0, 0x00ff_ffff, false),
        ] {
            let k = pack_raw_key(off, dw, is_cbv);
            assert_ne!(k, 0);
            assert_eq!(k >> 63, 1);
            let (o2, d2, c2) = unpack_raw_key(k);
            assert_eq!(o2, off);
            assert_eq!(d2, dw);
            assert_eq!(c2, is_cbv);
        }
    }

    #[test]
    fn slot_state_pack_unpack_and_sentinel_disjoint() {
        for &(bank_id, epoch, slot) in &[
            (0u32, 2u64, 0u32),
            (1, 0x7FF_FFFF_FFFE, 32_767),
            (0, 12_346, 24_575),
        ] {
            let st = pack_static_slot_state(bank_id, epoch, slot);
            assert!(st > SLOT_MAT_CTX);
            assert!(!is_slot_dyn_lazy(st));
            assert!(!is_slot_st_lazy(st));
            let (bid, ep, sl) = unpack_static_slot_state(st);
            assert_eq!(bid as u32, bank_id);
            assert_eq!(ep, epoch);
            assert_eq!(sl, slot);
        }
        assert!(is_slot_dyn_lazy(SLOT_LAZY_DYN_CBV));
        assert!(is_slot_dyn_lazy(SLOT_LAZY_DYN_SRV));
        assert!(is_slot_st_lazy(SLOT_LAZY_ST_CBV));
        assert!(is_slot_st_lazy(SLOT_LAZY_ST_SRV));
        assert!(!is_slot_dyn_lazy(SLOT_DIRECT_CTX));
        assert!(!is_slot_dyn_lazy(SLOT_MAT_CTX));
        assert!(!is_slot_st_lazy(SLOT_DIRECT_CTX));
        assert!(!is_slot_st_lazy(SLOT_MAT_CTX));
    }

    #[test]
    fn static_pool_bank_rotation_advances_epoch_and_marks_old_odd() {
        let pool = BankedStaticPool {
            banks: vec![
                StaticPoolBank::new(0, BIG0_STATIC_GPU_BASE, true, 2),
                StaticPoolBank::new(
                    STATIC_STG_SLOTS_PER_BANK,
                    BIG0_STATIC_GPU_BASE + BIG0_STATIC_GPU_SLOTS_PER_BANK,
                    false,
                    0,
                ),
            ],
            active_bank: AtomicUsize::new(0),
            next_epoch: AtomicU64::new(4),
            rotate_lock: Mutex::new(()),
        };
        assert!(pool.try_rotate(0));
        assert_eq!(pool.active_bank.load(Ordering::Relaxed), 1);
        assert_eq!(pool.banks[0].pub_epoch.load(Ordering::Relaxed), 3);
        assert_eq!(pool.banks[1].pub_epoch.load(Ordering::Relaxed), 4);
        assert_eq!(
            pool.banks[0].drain_state.load(Ordering::Relaxed),
            BANK_DRAIN_WAIT_FRAME
        );
        assert!(!pool.try_rotate(1));
        assert_eq!(pool.active_bank.load(Ordering::Relaxed), 1);
        pool.banks[0].reset_storage_offline();
        assert_eq!(pool.banks[0].gpu_pub[0].load(Ordering::Relaxed), GPU_PUB_NONE);
        assert_eq!(pool.banks[0].buckets[0].key.load(Ordering::Relaxed), 0);
    }
}
