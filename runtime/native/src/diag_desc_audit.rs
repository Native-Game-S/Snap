//! Default-OFF Round 30 Descriptor Source & Duplication Audit (`GTA6_DIAG_DESC_AUDIT=1`).
//!
//! Strictly opt-in via environment variable `GTA6_DIAG_DESC_AUDIT=1` alongside `GTA6_PROFILE=1`
//! (default OFF: single `OnceLock<bool>` branch, zero allocations, zero overhead in normal runs).
//!
//! Collects inside the `GTA6_PROFILE=1` 3D steady-state window:
//!   1. Exhaustive per-source descriptor creation / copy breakdown (calls/f, descriptors/f,
//!      `rdtsc` CPU-ms/f sum across threads + RenderThread vs WorkerThread split, distinct TIDs):
//!      - `record_roots` (`gfx` / `comp_on_dir` / `async_comp`) & `descriptors::snapshot`
//!      - All 10 R2-05 `.gta6pc` helpers (`cbv_inline1..4`, `big0_lazy_srv_gfx/comp`,
//!        `big0_srv_gfx/comp`, `big0_uav_gfx/comp`)
//!      - `gta6_native_write_global_block` / `write_global_srv` / `write_global_buffer`
//!      - Persistent creators (`create_srv`, `create_tlas_view`, `create_uav`, `create_buf_srv_res`,
//!        `write_direct_image_srv`, `write_direct_image_uav`, `copy_null_srv_rage`, `create_rtv`,
//!        `create_dsv`, `create_sampler`, `alloc_sys_raw_srv`, `ensure_sr_clear_uav_handles`)
//!   2. Exact `snapshot` trigger breakdown (`offset_zero_only`, `dirty_and_offset_zero`,
//!      `dirty_srv_only`, `dirty_uav_only`, `dirty_cbv_only`, `dirty_multi`), slot-count histogram,
//!      contiguous vs scattered, handle composition (`single_pool0_dest0`, `all_pool0_or_null`,
//!      `ctx_cbv`/`ctx_srv`/`ctx_uav`/`tlas`), and exact per-slot write-generation tracking.
//!   3. Exact same-frame & cross-frame duplication rates for `snapshot` (exact-descriptor vs
//!      semantic-content vs pointer-only), `BIG0 CBV` / `BIG0 SRV` / `BIG0 UAV` (exact-args vs
//!      semantic-payload, same-dest vs any-dest, consecutive same-dest no-op overwrites),
//!      `bind_inline`, and `write_global_*`, plus Top-15 `material` hot-table.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::{big0, profile};

#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_DIAG_DESC_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
pub fn active() -> bool {
    enabled() && profile::in_window()
}

/// Lightweight lock-free tail-spike diagnostic (`GTA6_DIAG_DESC_SPIKE=1`, default OFF).
/// Zero mutexes on normal calls, zero payload hashing, zero heap allocation per snapshot.
#[inline]
pub fn spike_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_DIAG_DESC_SPIKE").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
pub fn spike_active() -> bool {
    spike_enabled() && profile::in_window()
}

#[inline(always)]
pub fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

// =============================================================================
// Thread Classification
// =============================================================================

static TID_RT: AtomicU32 = AtomicU32::new(0);
static TID_PRESENT: AtomicU32 = AtomicU32::new(0);
static TID_MAIN: AtomicU32 = AtomicU32::new(0);
static TID_SUB: AtomicU32 = AtomicU32::new(0);

#[inline]
fn cur_tid() -> u32 {
    unsafe { GetCurrentThreadId() }
}

#[inline]
pub fn note_rt_tid() {
    if enabled() {
        TID_RT.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn note_present_tid() {
    if enabled() {
        TID_PRESENT.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn note_main_tid() {
    if enabled() {
        TID_MAIN.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn note_sub_tid() {
    if enabled() {
        TID_SUB.store(cur_tid(), Ordering::Relaxed);
    }
}

/// 0 = Worker, 1 = RenderThread, 2 = Present/Sub/Main
#[inline]
fn thread_bucket() -> (usize, u32) {
    let tid = cur_tid();
    let rt = TID_RT.load(Ordering::Relaxed);
    if rt != 0 && tid == rt {
        return (1, tid);
    }
    let pr = TID_PRESENT.load(Ordering::Relaxed);
    let sb = TID_SUB.load(Ordering::Relaxed);
    let mn = TID_MAIN.load(Ordering::Relaxed);
    if (pr != 0 && tid == pr) || (sb != 0 && tid == sb) || (mn != 0 && tid == mn) {
        return (2, tid);
    }
    (0, tid)
}

// =============================================================================
// Fast Hashing
// =============================================================================

#[inline(always)]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
fn hash_step(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x517c_c1b7_2722_0a95).rotate_left(5)
}

fn hash_bytes_fast(ptr: *const u8, len: usize) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ (len as u64);
    let mut i = 0usize;
    unsafe {
        while i + 8 <= len {
            let w = (ptr.add(i) as *const u64).read_unaligned();
            h = hash_step(h, w);
            i += 8;
        }
        if i < len {
            let mut tail = 0u64;
            for b in 0..(len - i) {
                tail |= (*ptr.add(i + b) as u64) << (b * 8);
            }
            h = hash_step(h, tail);
        }
    }
    mix64(h)
}

// =============================================================================
// Lock-Free Per-Heap Slot Generation & Fingerprint Tracking
// =============================================================================

struct Pool0Track {
    cpu_base: u64,
    cpu_end: u64,
    inc: u64,
    gens: Box<[AtomicU64]>,
}

struct CtxHeapTrack {
    base: u64,
    end: u64,
    inc: u64,
    gens: Box<[AtomicU64]>,
    meta_fp: Box<[AtomicU64]>,
    val_fp: Box<[AtomicU64]>,
    last_site: Box<[AtomicU8]>,
}

static POOL0_TRACK: OnceLock<Pool0Track> = OnceLock::new();
const MAX_CTX_HEAPS: usize = 64;
static CTX_HEAPS: [OnceLock<CtxHeapTrack>; MAX_CTX_HEAPS] =
    [const { OnceLock::new() }; MAX_CTX_HEAPS];
static CTX_HEAP_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn on_pool0_init(cpu_base: u64, count: u32, inc: u32) {
    if !enabled() || count == 0 || inc == 0 {
        return;
    }
    let inc64 = u64::from(inc);
    let gens = (0..count as usize)
        .map(|_| AtomicU64::new(1))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let _ = POOL0_TRACK.set(Pool0Track {
        cpu_base,
        cpu_end: cpu_base.saturating_add(u64::from(count).saturating_mul(inc64)),
        inc: inc64,
        gens,
    });
}

pub fn on_ctx_heap_init(cpu_base: u64, count: u32, inc: u32) {
    if !enabled() || count == 0 || inc == 0 {
        return;
    }
    let idx = CTX_HEAP_COUNT.fetch_add(1, Ordering::AcqRel);
    if idx >= MAX_CTX_HEAPS {
        return;
    }
    let n = count as usize;
    let inc64 = u64::from(inc);
    let _ = CTX_HEAPS[idx].set(CtxHeapTrack {
        base: cpu_base,
        end: cpu_base.saturating_add(u64::from(count).saturating_mul(inc64)),
        inc: inc64,
        gens: (0..n).map(|_| AtomicU64::new(1)).collect::<Vec<_>>().into_boxed_slice(),
        meta_fp: (0..n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice(),
        val_fp: (0..n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice(),
        last_site: (0..n).map(|_| AtomicU8::new(255)).collect::<Vec<_>>().into_boxed_slice(),
    });
}

#[inline]
pub fn bump_pool0_slot(slot: u32) {
    if !enabled() {
        return;
    }
    if let Some(p) = POOL0_TRACK.get() {
        if let Some(a) = p.gens.get(slot as usize) {
            a.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[inline]
fn find_ctx_slot(dest: u64) -> Option<(&'static CtxHeapTrack, usize)> {
    let n = CTX_HEAP_COUNT.load(Ordering::Acquire).min(MAX_CTX_HEAPS);
    for i in 0..n {
        if let Some(h) = CTX_HEAPS[i].get() {
            if dest >= h.base && dest < h.end {
                let slot = ((dest - h.base) / h.inc) as usize;
                if slot < h.gens.len() {
                    return Some((h, slot));
                }
            }
        }
    }
    None
}

#[inline]
fn find_pool0_slot(handle: u64) -> Option<(&'static Pool0Track, usize)> {
    let p = POOL0_TRACK.get()?;
    if handle >= p.cpu_base && handle < p.cpu_end {
        let slot = ((handle - p.cpu_base) / p.inc) as usize;
        if slot < p.gens.len() {
            return Some((p, slot));
        }
    }
    None
}

/// Bump generation for any CPU handle written outside R2-05 (e.g. `create_srv`, `copy_null_srv_rage`).
#[inline]
pub fn bump_handle_write(dest: u64) {
    if !enabled() {
        return;
    }
    if let Some((p, slot)) = find_pool0_slot(dest) {
        p.gens[slot].fetch_add(1, Ordering::Relaxed);
    } else if let Some((h, slot)) = find_ctx_slot(dest) {
        let g = h.gens[slot].fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let fp = mix64(dest ^ g.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        h.meta_fp[slot].store(fp, Ordering::Relaxed);
        h.val_fp[slot].store(fp, Ordering::Relaxed);
        h.last_site[slot].store(254, Ordering::Relaxed);
    }
}

// =============================================================================
// Sharded Per-Frame / Cross-Frame Duplication Trackers
// =============================================================================

const SHARDS: usize = 16;

#[derive(Default)]
struct FrameSetShard {
    cur: FxHashSet<u64>,
    prev: FxHashSet<u64>,
}

struct FrameSet {
    shards: [Mutex<FrameSetShard>; SHARDS],
}

impl FrameSet {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(FrameSetShard::default())),
        }
    }

    /// Returns `(seen_this_frame, seen_prev_frame)`.
    #[inline]
    fn record(&self, key: u64) -> (bool, bool) {
        let idx = ((key >> 4) ^ (key >> 20)) as usize & (SHARDS - 1);
        let mut s = self.shards[idx].lock();
        let in_cur = !s.cur.insert(key);
        let in_prev = s.prev.contains(&key);
        (in_cur, in_prev)
    }

    fn flip_frame(&self) {
        for sh in &self.shards {
            let mut s = sh.lock();
            let FrameSetShard { cur, prev } = &mut *s;
            std::mem::swap(cur, prev);
            cur.clear();
        }
    }
}

// =============================================================================
// Section 1: All 10 R2-05 `.gta6pc` Sites (`CBV`, `BIG0_SRV`, `BIG0_UAV`)
// =============================================================================

pub const R2_05_SITE_NAMES: [&str; 10] = [
    "cbv_inline1 (0x04da8efd)",
    "cbv_inline2 (0x04e6d12d)",
    "cbv_inline3 (0x04d9f5dc)",
    "cbv_inline4 (0x04eecd63)",
    "big0_lazy_srv_gfx (0x04d9f34e)",
    "big0_lazy_srv_comp (0x04eecc5e)",
    "big0_srv_gfx (0x04d9dd6b)",
    "big0_srv_comp (0x04e32586)",
    "big0_uav_gfx (0x00a71eb3)",
    "big0_uav_comp (0x0511f241)",
];

#[derive(Default)]
struct R205CatCounters {
    total: AtomicU64,
    dest_ctx: AtomicU64,
    dest_pool0: AtomicU64,
    dest_other: AtomicU64,
    size_over_4k: AtomicU64,
    size_buckets: [AtomicU64; 5], // <=64, 65..256, 257..1024, 1025..4096, >4096
    // Exact descriptor args (dest, byte_off, size, stride, fmt)
    same_dest_exact_same_f: AtomicU64,
    same_dest_exact_consec: AtomicU64,
    same_dest_exact_cross_f: AtomicU64,
    // Exact BIG0 range across any dest (byte_off, size, stride, fmt)
    any_dest_exact_same_f: AtomicU64,
    any_dest_exact_cross_f: AtomicU64,
    // Semantic content (size, stride, fmt, payload_bytes) regardless of byte_off
    same_dest_val_same_f: AtomicU64,
    same_dest_val_consec: AtomicU64,
    same_dest_val_cross_f: AtomicU64,
    any_dest_val_same_f: AtomicU64,
    any_dest_val_cross_f: AtomicU64,
}

static R205_SITE_CALLS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static R205_SITE_RT: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static R205_SITE_WORKER: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static R205_SITE_OTHER_T: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

// Categories: 0 = CBV (sites 0..=3), 1 = BIG0_SRV (sites 4..=7), 2 = BIG0_UAV (sites 8..=9)
static R205_CAT: OnceLock<[R205CatCounters; 3]> = OnceLock::new();
fn r205_cat() -> &'static [R205CatCounters; 3] {
    R205_CAT.get_or_init(|| std::array::from_fn(|_| R205CatCounters::default()))
}

struct R205Sets {
    same_dest_exact: [FrameSet; 3],
    any_dest_exact: [FrameSet; 3],
    same_dest_val: [FrameSet; 3],
    any_dest_val: [FrameSet; 3],
}
static R205_SETS: OnceLock<R205Sets> = OnceLock::new();
fn r205_sets() -> &'static R205Sets {
    R205_SETS.get_or_init(|| R205Sets {
        same_dest_exact: std::array::from_fn(|_| FrameSet::new()),
        any_dest_exact: std::array::from_fn(|_| FrameSet::new()),
        same_dest_val: std::array::from_fn(|_| FrameSet::new()),
        any_dest_val: std::array::from_fn(|_| FrameSet::new()),
    })
}

/// Callback invoked from `.gta6pc` R2-05 helpers ONLY when `[g_pc_big0_meta + 0x38] != 0`.
/// ABI: `rcx = dest_cpu_handle`, `rdx = byte_off`, `r8 = byte_size`,
/// `r9 = (site_id as u64) | ((fmt as u64) << 8) | ((stride as u64) << 16)`.
pub extern "system" fn on_r2_05_view_write(
    dest: u64,
    byte_off: u64,
    byte_size: u64,
    packed_meta: u64,
) {
    let site_id = (packed_meta & 0xFF) as usize;
    let fmt = (packed_meta >> 8) & 0xFF;
    let stride = packed_meta >> 16;
    if site_id >= 10 {
        return;
    }

    let meta_fp = mix64(
        hash_step(
            hash_step(hash_step(0x1357_9bdf_2468_ace0, byte_off), byte_size),
            (stride << 8) | fmt,
        ),
    );

    let val_fp = if site_id <= 7 {
        if let Some(b0) = big0::state() {
            if byte_off < b0.gpu_total_sz {
                let avail = (b0.gpu_total_sz - byte_off) as usize;
                let hlen = (byte_size as usize).min(avail).min(4096);
                let ptr = (b0.big0_vbase + byte_off) as *const u8;
                let ph = hash_bytes_fast(ptr, hlen);
                mix64(hash_step(
                    hash_step(hash_step(0x2468_ace0_1357_9bdf, byte_size), (stride << 8) | fmt),
                    ph,
                ))
            } else {
                meta_fp
            }
        } else {
            meta_fp
        }
    } else {
        meta_fp
    };

    let mut consec_exact = false;
    let mut consec_val = false;
    let mut dest_kind = 2u8; // 0=ctx, 1=pool0, 2=other
    if let Some((h, slot)) = find_ctx_slot(dest) {
        dest_kind = 0;
        let prev_meta = h.meta_fp[slot].swap(meta_fp, Ordering::Relaxed);
        let prev_val = h.val_fp[slot].swap(val_fp, Ordering::Relaxed);
        let prev_site = h.last_site[slot].swap(site_id as u8, Ordering::Relaxed);
        if prev_meta == meta_fp && prev_site == site_id as u8 {
            consec_exact = true;
        }
        if prev_val == val_fp && prev_site == site_id as u8 {
            consec_val = true;
        }
        h.gens[slot].fetch_add(1, Ordering::Relaxed);
    } else if let Some((p, slot)) = find_pool0_slot(dest) {
        dest_kind = 1;
        p.gens[slot].fetch_add(1, Ordering::Relaxed);
    }

    if !profile::in_window() {
        return;
    }

    R205_SITE_CALLS[site_id].fetch_add(1, Ordering::Relaxed);
    let (tb, tid) = thread_bucket();
    match tb {
        1 => { R205_SITE_RT[site_id].fetch_add(1, Ordering::Relaxed); }
        0 => { R205_SITE_WORKER[site_id].fetch_add(1, Ordering::Relaxed); }
        _ => { R205_SITE_OTHER_T[site_id].fetch_add(1, Ordering::Relaxed); }
    }
    record_worker_tid(tid, tb);

    let cat_idx = if site_id <= 3 {
        0
    } else if site_id <= 7 {
        1
    } else {
        2
    };
    let c = &r205_cat()[cat_idx];
    c.total.fetch_add(1, Ordering::Relaxed);
    match dest_kind {
        0 => c.dest_ctx.fetch_add(1, Ordering::Relaxed),
        1 => c.dest_pool0.fetch_add(1, Ordering::Relaxed),
        _ => c.dest_other.fetch_add(1, Ordering::Relaxed),
    };
    let sb = match byte_size {
        0..=64 => 0,
        65..=256 => 1,
        257..=1024 => 2,
        1025..=4096 => 3,
        _ => {
            c.size_over_4k.fetch_add(1, Ordering::Relaxed);
            4
        }
    };
    c.size_buckets[sb].fetch_add(1, Ordering::Relaxed);

    if consec_exact {
        c.same_dest_exact_consec.fetch_add(1, Ordering::Relaxed);
    }
    if consec_val {
        c.same_dest_val_consec.fetch_add(1, Ordering::Relaxed);
    }

    let sets = r205_sets();
    let k_sde = mix64(hash_step(dest, meta_fp));
    let (sf, cf) = sets.same_dest_exact[cat_idx].record(k_sde);
    if sf { c.same_dest_exact_same_f.fetch_add(1, Ordering::Relaxed); }
    if cf { c.same_dest_exact_cross_f.fetch_add(1, Ordering::Relaxed); }

    let (sf2, cf2) = sets.any_dest_exact[cat_idx].record(meta_fp);
    if sf2 { c.any_dest_exact_same_f.fetch_add(1, Ordering::Relaxed); }
    if cf2 { c.any_dest_exact_cross_f.fetch_add(1, Ordering::Relaxed); }

    if cat_idx <= 1 {
        let k_sdv = mix64(hash_step(dest, val_fp));
        let (sf3, cf3) = sets.same_dest_val[cat_idx].record(k_sdv);
        if sf3 { c.same_dest_val_same_f.fetch_add(1, Ordering::Relaxed); }
        if cf3 { c.same_dest_val_cross_f.fetch_add(1, Ordering::Relaxed); }

        let (sf4, cf4) = sets.any_dest_val[cat_idx].record(val_fp);
        if sf4 { c.any_dest_val_same_f.fetch_add(1, Ordering::Relaxed); }
        if cf4 { c.any_dest_val_cross_f.fetch_add(1, Ordering::Relaxed); }
    }
}

// =============================================================================
// Section 2: `record_roots` & `descriptors::snapshot`
// =============================================================================

// Root path kinds: 0 = Gfx, 1 = CompOnDir, 2 = AsyncComp
static RR_CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static RR_GROUP_HITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static RR_CACHE_HITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static RR_GLOBAL_HITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static RR_SNAP_CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

// Trigger kinds (mutually exclusive):
// 0 = offset_zero_only (offset == 0 && (dirty & mask) == 0)
// 1 = dirty_and_offset_zero (offset == 0 && (dirty & mask) != 0)
// 2 = dirty_srv_only (offset != 0, bit 0x0001<<i)
// 3 = dirty_uav_only (offset != 0, bit 0x0010<<i)
// 4 = dirty_cbv_only (offset != 0, bit 0x1000<<i)
// 5 = dirty_multi (offset != 0, >=2 bits)
pub const TRIG_OFFSET0_ONLY: u8 = 0;
pub const TRIG_DIRTY_AND_OFFSET0: u8 = 1;
pub const TRIG_DIRTY_SRV: u8 = 2;
pub const TRIG_DIRTY_UAV: u8 = 3;
pub const TRIG_DIRTY_CBV: u8 = 4;
pub const TRIG_DIRTY_MULTI: u8 = 5;

static SNAP_TRIGGERS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static SNAP_TRIG_BY_PATH: [[AtomicU64; 6]; 3] =
    [const { [const { AtomicU64::new(0) }; 6] }; 3];
static SNAP_BY_GROUP_IDX: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

// Slot count histogram: 0=(1), 1=(2..4), 2=(5..8), 3=(9..16), 4=(17..64), 5=(65..256), 6=(>256)
static SNAP_CNT_BUCKETS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static SNAP_SLOTS_BUCKETS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

static SNAP_CONTIG_CALLS: AtomicU64 = AtomicU64::new(0);
static SNAP_CONTIG_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_SCAT_CALLS: AtomicU64 = AtomicU64::new(0);
static SNAP_SCAT_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_SCAT_DST_RANGES: AtomicU64 = AtomicU64::new(0);

// Source composition per snapshot
static SNAP_SINGLE_POOL0_DEST0: AtomicU64 = AtomicU64::new(0);
static SNAP_SINGLE_NULL_DEST0: AtomicU64 = AtomicU64::new(0);
static SNAP_ALL_POOL0_OR_NULL: AtomicU64 = AtomicU64::new(0);
static SNAP_ALL_POOL0_OR_NULL_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_ALL_POOL0_MULTI_CONTIG: AtomicU64 = AtomicU64::new(0);
static SNAP_HAS_CTX_CBV_ONLY: AtomicU64 = AtomicU64::new(0);
static SNAP_HAS_CTX_SRV_ONLY: AtomicU64 = AtomicU64::new(0);
static SNAP_HAS_CTX_UAV_ONLY: AtomicU64 = AtomicU64::new(0);
static SNAP_HAS_CTX_MIXED: AtomicU64 = AtomicU64::new(0);
static SNAP_HAS_TLAS: AtomicU64 = AtomicU64::new(0);

// Total copied slots by source kind
static SNAP_SLOT_SRC_POOL0: AtomicU64 = AtomicU64::new(0);
static SNAP_SLOT_SRC_NULL: AtomicU64 = AtomicU64::new(0);
static SNAP_SLOT_SRC_CTX_CBV: AtomicU64 = AtomicU64::new(0);
static SNAP_SLOT_SRC_CTX_SRV: AtomicU64 = AtomicU64::new(0);
static SNAP_SLOT_SRC_CTX_UAV: AtomicU64 = AtomicU64::new(0);
static SNAP_SLOT_SRC_OTHER: AtomicU64 = AtomicU64::new(0);

// Timing & thread ownership
static SNAP_TICKS_TOTAL_WORKER: AtomicU64 = AtomicU64::new(0);
static SNAP_TICKS_COPY_WORKER: AtomicU64 = AtomicU64::new(0);
static SNAP_CALLS_WORKER: AtomicU64 = AtomicU64::new(0);
static SNAP_TICKS_TOTAL_RT: AtomicU64 = AtomicU64::new(0);
static SNAP_TICKS_COPY_RT: AtomicU64 = AtomicU64::new(0);
static SNAP_CALLS_RT: AtomicU64 = AtomicU64::new(0);
static SNAP_TICKS_TOTAL_OTHER: AtomicU64 = AtomicU64::new(0);
static SNAP_CALLS_OTHER: AtomicU64 = AtomicU64::new(0);

// Duplication counters
static SNAP_TOTAL: AtomicU64 = AtomicU64::new(0);
static SNAP_TOTAL_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_SAME_MAT_SAME_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_HANDLES_ONLY_SAME_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_SAME_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_SAME_F_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_SAME_F_OFF0: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_SAME_F_DIRTY: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CONSEC_CTX: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CONSEC_CTX_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CONSEC_CTX_OFF0: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CONSEC_CTX_DIRTY: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_VAL_SAME_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_VAL_SAME_F_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CROSS_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_EXACT_CROSS_F_SLOTS: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_VAL_CROSS_F: AtomicU64 = AtomicU64::new(0);
static SNAP_DUP_VAL_CROSS_F_SLOTS: AtomicU64 = AtomicU64::new(0);
// Same-frame & cross-frame exact dup specifically for ALL-POOL0/NULL snapshots
static SNAP_ALL_POOL0_EXACT_SAME_F: AtomicU64 = AtomicU64::new(0);
static SNAP_ALL_POOL0_EXACT_CROSS_F: AtomicU64 = AtomicU64::new(0);

// Consecutive same-material per-slot churn breakdown (same ctx, path_kind, group_idx, material)
static CHURN_SAME_MAT_CALLS: AtomicU64 = AtomicU64::new(0);
static CHURN_SAME_MAT_TOTAL_SLOTS: AtomicU64 = AtomicU64::new(0);
static CHURN_SAME_MAT_CHANGED_SLOTS: AtomicU64 = AtomicU64::new(0);
// Changed slot count buckets: 0=(0), 1=(1), 2=(2), 3=(3..4), 4=(5..8), 5=(>8)
static CHURN_DELTA_BUCKETS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
// Changed slots by source kind: 0=POOL0, 1=NULL, 2=ctx_CBV, 3=ctx_SRV, 4=ctx_UAV, 5=other
static CHURN_CHANGED_BY_KIND: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
// Count of non-(POOL0|NULL) slots per snapshot: 0=(0), 1=(1), 2=(2), 3=(3..4), 4=(5+)
static SNAP_CTX_SLOT_CNT_BUCKETS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

// Lightweight lock-free tail-spike telemetry (GTA6_DIAG_DESC_SPIKE=1)
// Single-call total duration buckets (us): <0.5, 0.5-1, 1-2, 2-5, 5-20, 20-100, 100-500, 500-2000, >=2000
static SPIKE_CALLS: AtomicU64 = AtomicU64::new(0);
static SPIKE_SLOTS: AtomicU64 = AtomicU64::new(0);
static SPIKE_TOT_TICKS: AtomicU64 = AtomicU64::new(0);
static SPIKE_RES_TICKS: AtomicU64 = AtomicU64::new(0);
static SPIKE_SETUP_TICKS: AtomicU64 = AtomicU64::new(0);
static SPIKE_COPY_TICKS: AtomicU64 = AtomicU64::new(0);
static SPIKE_TLS_REFILLS: AtomicU64 = AtomicU64::new(0);
static SPIKE_RING_WRAPS: AtomicU64 = AtomicU64::new(0);
static SPIKE_US_BUCKETS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static SPIKE_COPY_US_BUCKETS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static SPIKE_RES_US_BUCKETS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static SPIKE_SETUP_US_BUCKETS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static SPIKE_TICKS_SUM_BUCKETS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

// Current-frame spike accumulators (swapped on frame boundary)
static SP_F_CALLS: AtomicU64 = AtomicU64::new(0);
static SP_F_SLOTS: AtomicU64 = AtomicU64::new(0);
static SP_F_TOT_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_RES_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_SETUP_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_COPY_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_MAX_TOT_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_MAX_COPY_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_MAX_RES_TICKS: AtomicU64 = AtomicU64::new(0);
static SP_F_GE20US: AtomicU64 = AtomicU64::new(0);
static SP_F_GE100US: AtomicU64 = AtomicU64::new(0);
static SP_F_GE500US: AtomicU64 = AtomicU64::new(0);
static SP_F_REFILLS: AtomicU64 = AtomicU64::new(0);
static SP_F_WRAPS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct SingleSnapSpike {
    frame: u64,
    tid: u32,
    path_kind: u8,
    group_idx: u8,
    contiguous: bool,
    did_refill: bool,
    did_wrap: bool,
    slots: u32,
    tot_ticks: u64,
    res_ticks: u64,
    setup_ticks: u64,
    copy_ticks: u64,
}

#[derive(Clone, Copy)]
struct FrameDescSpike {
    frame: u64,
    calls: u64,
    slots: u64,
    tot_ticks: u64,
    res_ticks: u64,
    setup_ticks: u64,
    copy_ticks: u64,
    max_tot_ticks: u64,
    max_copy_ticks: u64,
    max_res_ticks: u64,
    ge20us: u64,
    ge100us: u64,
    ge500us: u64,
    refills: u64,
    wraps: u64,
}

static TOP_SINGLE_SPIKES: OnceLock<Mutex<Vec<SingleSnapSpike>>> = OnceLock::new();
static TOP_FRAME_SPIKES: OnceLock<Mutex<Vec<FrameDescSpike>>> = OnceLock::new();

#[inline]
fn ticks_per_us_u64() -> u64 {
    static TPU: OnceLock<u64> = OnceLock::new();
    *TPU.get_or_init(|| (profile::tsc_hz() / 1_000_000.0).max(1.0) as u64)
}

#[inline]
fn us_bucket(ticks: u64, tpu: u64) -> usize {
    let half_us = tpu >> 1;
    if ticks < half_us {
        0
    } else if ticks < tpu {
        1
    } else if ticks < tpu * 2 {
        2
    } else if ticks < tpu * 5 {
        3
    } else if ticks < tpu * 20 {
        4
    } else if ticks < tpu * 100 {
        5
    } else if ticks < tpu * 500 {
        6
    } else if ticks < tpu * 2000 {
        7
    } else {
        8
    }
}

#[allow(clippy::too_many_arguments)]
pub fn on_snapshot_spike(
    path_kind: usize,
    group_idx: usize,
    slots: u32,
    contiguous: bool,
    did_refill: bool,
    did_wrap: bool,
    tot_ticks: u64,
    res_ticks: u64,
    setup_ticks: u64,
    copy_ticks: u64,
) {
    if !spike_active() {
        return;
    }
    let tpu = ticks_per_us_u64();
    let b_tot = us_bucket(tot_ticks, tpu);
    let b_cpy = us_bucket(copy_ticks, tpu);
    let b_res = us_bucket(res_ticks, tpu);
    let b_set = us_bucket(setup_ticks, tpu);

    SPIKE_CALLS.fetch_add(1, Ordering::Relaxed);
    SPIKE_SLOTS.fetch_add(u64::from(slots), Ordering::Relaxed);
    SPIKE_TOT_TICKS.fetch_add(tot_ticks, Ordering::Relaxed);
    SPIKE_RES_TICKS.fetch_add(res_ticks, Ordering::Relaxed);
    SPIKE_SETUP_TICKS.fetch_add(setup_ticks, Ordering::Relaxed);
    SPIKE_COPY_TICKS.fetch_add(copy_ticks, Ordering::Relaxed);
    if did_refill {
        SPIKE_TLS_REFILLS.fetch_add(1, Ordering::Relaxed);
        SP_F_REFILLS.fetch_add(1, Ordering::Relaxed);
    }
    if did_wrap {
        SPIKE_RING_WRAPS.fetch_add(1, Ordering::Relaxed);
        SP_F_WRAPS.fetch_add(1, Ordering::Relaxed);
    }
    SPIKE_US_BUCKETS[b_tot].fetch_add(1, Ordering::Relaxed);
    SPIKE_TICKS_SUM_BUCKETS[b_tot].fetch_add(tot_ticks, Ordering::Relaxed);
    SPIKE_COPY_US_BUCKETS[b_cpy].fetch_add(1, Ordering::Relaxed);
    SPIKE_RES_US_BUCKETS[b_res].fetch_add(1, Ordering::Relaxed);
    SPIKE_SETUP_US_BUCKETS[b_set].fetch_add(1, Ordering::Relaxed);

    SP_F_CALLS.fetch_add(1, Ordering::Relaxed);
    SP_F_SLOTS.fetch_add(u64::from(slots), Ordering::Relaxed);
    SP_F_TOT_TICKS.fetch_add(tot_ticks, Ordering::Relaxed);
    SP_F_RES_TICKS.fetch_add(res_ticks, Ordering::Relaxed);
    SP_F_SETUP_TICKS.fetch_add(setup_ticks, Ordering::Relaxed);
    SP_F_COPY_TICKS.fetch_add(copy_ticks, Ordering::Relaxed);
    SP_F_MAX_TOT_TICKS.fetch_max(tot_ticks, Ordering::Relaxed);
    SP_F_MAX_COPY_TICKS.fetch_max(copy_ticks, Ordering::Relaxed);
    SP_F_MAX_RES_TICKS.fetch_max(res_ticks, Ordering::Relaxed);
    if b_tot >= 5 {
        SP_F_GE20US.fetch_add(1, Ordering::Relaxed);
    }
    if b_tot >= 6 {
        SP_F_GE100US.fetch_add(1, Ordering::Relaxed);
    }
    if b_tot >= 7 {
        SP_F_GE500US.fetch_add(1, Ordering::Relaxed);
    }
    if b_tot >= 6 {
        // Rare (>=100us): record top-20 slowest single calls
        let rec = SingleSnapSpike {
            frame: crate::present::current_frame(),
            tid: cur_tid(),
            path_kind: path_kind.min(255) as u8,
            group_idx: group_idx.min(255) as u8,
            contiguous,
            did_refill,
            did_wrap,
            slots,
            tot_ticks,
            res_ticks,
            setup_ticks,
            copy_ticks,
        };
        let mut v = TOP_SINGLE_SPIKES.get_or_init(|| Mutex::new(Vec::with_capacity(24))).lock();
        if v.len() < 20 {
            v.push(rec);
        } else if let Some((mi, m)) = v.iter().enumerate().min_by_key(|(_, x)| x.tot_ticks) {
            if rec.tot_ticks > m.tot_ticks {
                v[mi] = rec;
            }
        }
    }
}

struct LastCtxSnap {
    material: usize,
    exact_key: u64,
    slot_fps: Vec<(u16, u64, u8)>, // (dest, slot_exact_fp, src_kind)
}

#[derive(Default)]
struct MatStat {
    count: u16,
    contiguous: bool,
    calls: u64,
    slots: u64,
    all_pool0: u64,
    off0_only: u64,
    exact_same_f: u64,
    exact_cross_f: u64,
    val_cross_f: u64,
    consec_ctx: u64,
}

struct SnapSets {
    mat_same_f: FrameSet,
    handles_only: FrameSet,
    exact_desc: FrameSet,
    semantic_val: FrameSet,
    last_by_ctx_slot: Mutex<FxHashMap<u64, LastCtxSnap>>, // (ctx, path, group_i) -> last snap
    mat_stats: Mutex<FxHashMap<usize, MatStat>>,
}
static SNAP_SETS: OnceLock<SnapSets> = OnceLock::new();
fn snap_sets() -> &'static SnapSets {
    SNAP_SETS.get_or_init(|| SnapSets {
        mat_same_f: FrameSet::new(),
        handles_only: FrameSet::new(),
        exact_desc: FrameSet::new(),
        semantic_val: FrameSet::new(),
        last_by_ctx_slot: Mutex::new(FxHashMap::default()),
        mat_stats: Mutex::new(FxHashMap::default()),
    })
}

#[inline]
pub fn classify_trigger(dirty: u64, group_idx: usize, offset: u64) -> u8 {
    let srv_bit = (dirty & (0x0001u64 << group_idx)) != 0;
    let uav_bit = (dirty & (0x0010u64 << group_idx)) != 0;
    let cbv_bit = (dirty & (0x1000u64 << group_idx)) != 0;
    let nbits = u8::from(srv_bit) + u8::from(uav_bit) + u8::from(cbv_bit);
    if offset == 0 {
        if nbits == 0 {
            TRIG_OFFSET0_ONLY
        } else {
            TRIG_DIRTY_AND_OFFSET0
        }
    } else if nbits >= 2 {
        TRIG_DIRTY_MULTI
    } else if srv_bit {
        TRIG_DIRTY_SRV
    } else if uav_bit {
        TRIG_DIRTY_UAV
    } else {
        TRIG_DIRTY_CBV
    }
}

#[inline]
pub fn on_record_roots_enter(path_kind: usize) {
    if active() && path_kind < 3 {
        RR_CALLS[path_kind].fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn on_record_roots_group(path_kind: usize, outcome: u8) {
    // outcome: 0 = cache_hit, 1 = global_block_hit, 2 = snapshot_call
    if !active() || path_kind >= 3 {
        return;
    }
    RR_GROUP_HITS[path_kind].fetch_add(1, Ordering::Relaxed);
    match outcome {
        0 => { RR_CACHE_HITS[path_kind].fetch_add(1, Ordering::Relaxed); }
        1 => { RR_GLOBAL_HITS[path_kind].fetch_add(1, Ordering::Relaxed); }
        _ => { RR_SNAP_CALLS[path_kind].fetch_add(1, Ordering::Relaxed); }
    }
}

#[derive(Clone, Copy)]
pub struct SnapSlotInfo {
    pub dest: u16,
    pub source: u16,
    pub is_null: bool,
    pub is_tlas: bool,
    pub cpu_handle: u64,
    pub tlas_va: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn on_snapshot(
    ctx: *const u8,
    material: *const u8,
    path_kind: usize,
    group_idx: usize,
    trigger: u8,
    contiguous: bool,
    n_dst_ranges: u32,
    slots: &[SnapSlotInfo],
    total_ticks: u64,
    copy_ticks: u64,
) {
    if !active() {
        return;
    }
    let cnt = slots.len() as u64;
    SNAP_TOTAL.fetch_add(1, Ordering::Relaxed);
    SNAP_TOTAL_SLOTS.fetch_add(cnt, Ordering::Relaxed);
    if (trigger as usize) < 6 {
        SNAP_TRIGGERS[trigger as usize].fetch_add(1, Ordering::Relaxed);
        if path_kind < 3 {
            SNAP_TRIG_BY_PATH[path_kind][trigger as usize].fetch_add(1, Ordering::Relaxed);
        }
    }
    if group_idx < 4 {
        SNAP_BY_GROUP_IDX[group_idx].fetch_add(1, Ordering::Relaxed);
    }

    let b = match slots.len() {
        0 | 1 => 0,
        2..=4 => 1,
        5..=8 => 2,
        9..=16 => 3,
        17..=64 => 4,
        65..=256 => 5,
        _ => 6,
    };
    SNAP_CNT_BUCKETS[b].fetch_add(1, Ordering::Relaxed);
    SNAP_SLOTS_BUCKETS[b].fetch_add(cnt, Ordering::Relaxed);

    if contiguous {
        SNAP_CONTIG_CALLS.fetch_add(1, Ordering::Relaxed);
        SNAP_CONTIG_SLOTS.fetch_add(cnt, Ordering::Relaxed);
    } else {
        SNAP_SCAT_CALLS.fetch_add(1, Ordering::Relaxed);
        SNAP_SCAT_SLOTS.fetch_add(cnt, Ordering::Relaxed);
        SNAP_SCAT_DST_RANGES.fetch_add(u64::from(n_dst_ranges), Ordering::Relaxed);
    }

    let (tb, tid) = thread_bucket();
    match tb {
        1 => {
            SNAP_CALLS_RT.fetch_add(1, Ordering::Relaxed);
            SNAP_TICKS_TOTAL_RT.fetch_add(total_ticks, Ordering::Relaxed);
            SNAP_TICKS_COPY_RT.fetch_add(copy_ticks, Ordering::Relaxed);
        }
        0 => {
            SNAP_CALLS_WORKER.fetch_add(1, Ordering::Relaxed);
            SNAP_TICKS_TOTAL_WORKER.fetch_add(total_ticks, Ordering::Relaxed);
            SNAP_TICKS_COPY_WORKER.fetch_add(copy_ticks, Ordering::Relaxed);
        }
        _ => {
            SNAP_CALLS_OTHER.fetch_add(1, Ordering::Relaxed);
            SNAP_TICKS_TOTAL_OTHER.fetch_add(total_ticks, Ordering::Relaxed);
        }
    }
    record_worker_tid(tid, tb);

    let mat_addr = material as usize;
    let mut h_ptr = hash_step(0x1111_2222_3333_4444, mat_addr as u64);
    let mut h_exact = hash_step(0x5555_6666_7777_8888, mat_addr as u64);
    let mut h_val = hash_step(0x9999_aaaa_bbbb_cccc, mat_addr as u64);

    let mut n_pool0 = 0u32;
    let mut n_null = 0u32;
    let mut n_ctx_cbv = 0u32;
    let mut n_ctx_srv = 0u32;
    let mut n_ctx_uav = 0u32;
    let mut n_other = 0u32;
    let mut has_tlas = false;
    let mut all_pool0_contig = slots.len() >= 2 && contiguous;
    let mut prev_pool0_slot = usize::MAX;
    let mut cur_slot_fps: Vec<(u16, u64, u8)> = Vec::with_capacity(slots.len());

    for s in slots {
        if s.is_tlas {
            has_tlas = true;
        }
        let d_tag = (u64::from(s.dest) << 1) | u64::from(s.is_tlas);
        h_ptr = hash_step(hash_step(h_ptr, d_tag), s.cpu_handle ^ s.tlas_va);

        if s.is_null {
            n_null += 1;
            all_pool0_contig = false;
            h_exact = hash_step(hash_step(h_exact, d_tag), s.cpu_handle);
            h_val = hash_step(hash_step(h_val, d_tag), s.cpu_handle);
            cur_slot_fps.push((s.dest, s.cpu_handle, 1));
        } else if let Some((p, pslot)) = find_pool0_slot(s.cpu_handle) {
            n_pool0 += 1;
            if all_pool0_contig {
                if prev_pool0_slot != usize::MAX && pslot != prev_pool0_slot + 1 {
                    all_pool0_contig = false;
                }
                prev_pool0_slot = pslot;
            }
            let pgen = p.gens[pslot].load(Ordering::Relaxed);
            let pe = mix64(hash_step(s.cpu_handle, pgen ^ s.tlas_va));
            h_exact = hash_step(hash_step(h_exact, d_tag), pe);
            h_val = hash_step(hash_step(h_val, d_tag), pe);
            cur_slot_fps.push((s.dest, pe, 0));
        } else if let Some((ch, cslot)) = find_ctx_slot(s.cpu_handle) {
            all_pool0_contig = false;
            let sk: u8 = if s.source >= 0x5540 {
                n_ctx_cbv += 1;
                2
            } else if s.source >= 0x39c0 {
                n_ctx_uav += 1;
                4
            } else {
                n_ctx_srv += 1;
                3
            };
            let mfp = ch.meta_fp[cslot].load(Ordering::Relaxed);
            let vfp = ch.val_fp[cslot].load(Ordering::Relaxed);
            let g = ch.gens[cslot].load(Ordering::Relaxed);
            let ef = if mfp != 0 { mfp } else { mix64(hash_step(s.cpu_handle, g)) };
            let vf = if vfp != 0 { vfp } else { ef };
            h_exact = hash_step(hash_step(h_exact, d_tag), ef ^ s.tlas_va);
            h_val = hash_step(hash_step(h_val, d_tag), vf ^ s.tlas_va);
            cur_slot_fps.push((s.dest, ef ^ s.tlas_va, sk));
        } else {
            n_other += 1;
            all_pool0_contig = false;
            h_exact = hash_step(hash_step(h_exact, d_tag), s.cpu_handle ^ s.tlas_va);
            h_val = hash_step(hash_step(h_val, d_tag), s.cpu_handle ^ s.tlas_va);
            cur_slot_fps.push((s.dest, s.cpu_handle ^ s.tlas_va, 5));
        }
    }

    let n_non_p0 = n_ctx_cbv + n_ctx_srv + n_ctx_uav + n_other;
    let cb = match n_non_p0 {
        0 => 0,
        1 => 1,
        2 => 2,
        3..=4 => 3,
        _ => 4,
    };
    SNAP_CTX_SLOT_CNT_BUCKETS[cb].fetch_add(1, Ordering::Relaxed);

    SNAP_SLOT_SRC_POOL0.fetch_add(u64::from(n_pool0), Ordering::Relaxed);
    SNAP_SLOT_SRC_NULL.fetch_add(u64::from(n_null), Ordering::Relaxed);
    SNAP_SLOT_SRC_CTX_CBV.fetch_add(u64::from(n_ctx_cbv), Ordering::Relaxed);
    SNAP_SLOT_SRC_CTX_SRV.fetch_add(u64::from(n_ctx_srv), Ordering::Relaxed);
    SNAP_SLOT_SRC_CTX_UAV.fetch_add(u64::from(n_ctx_uav), Ordering::Relaxed);
    SNAP_SLOT_SRC_OTHER.fetch_add(u64::from(n_other), Ordering::Relaxed);

    if has_tlas {
        SNAP_HAS_TLAS.fetch_add(1, Ordering::Relaxed);
    }
    let all_pool0_or_null = n_ctx_cbv == 0 && n_ctx_srv == 0 && n_ctx_uav == 0 && n_other == 0;
    if slots.len() == 1 && slots[0].dest == 0 && !slots[0].is_tlas {
        if n_pool0 == 1 {
            SNAP_SINGLE_POOL0_DEST0.fetch_add(1, Ordering::Relaxed);
        } else if n_null == 1 {
            SNAP_SINGLE_NULL_DEST0.fetch_add(1, Ordering::Relaxed);
        }
    }
    if all_pool0_or_null {
        SNAP_ALL_POOL0_OR_NULL.fetch_add(1, Ordering::Relaxed);
        SNAP_ALL_POOL0_OR_NULL_SLOTS.fetch_add(cnt, Ordering::Relaxed);
        if all_pool0_contig {
            SNAP_ALL_POOL0_MULTI_CONTIG.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        let kinds = u8::from(n_ctx_cbv > 0) + u8::from(n_ctx_srv > 0) + u8::from(n_ctx_uav > 0);
        if kinds >= 2 {
            SNAP_HAS_CTX_MIXED.fetch_add(1, Ordering::Relaxed);
        } else if n_ctx_cbv > 0 {
            SNAP_HAS_CTX_CBV_ONLY.fetch_add(1, Ordering::Relaxed);
        } else if n_ctx_srv > 0 {
            SNAP_HAS_CTX_SRV_ONLY.fetch_add(1, Ordering::Relaxed);
        } else if n_ctx_uav > 0 {
            SNAP_HAS_CTX_UAV_ONLY.fetch_add(1, Ordering::Relaxed);
        }
    }

    let k_ptr = mix64(h_ptr);
    let k_exact = mix64(h_exact);
    let k_val = mix64(h_val);

    let sets = snap_sets();
    let (mat_sf, _) = sets.mat_same_f.record(mix64(mat_addr as u64));
    if mat_sf {
        SNAP_DUP_SAME_MAT_SAME_F.fetch_add(1, Ordering::Relaxed);
    }
    let (ptr_sf, _) = sets.handles_only.record(k_ptr);
    if ptr_sf {
        SNAP_DUP_HANDLES_ONLY_SAME_F.fetch_add(1, Ordering::Relaxed);
    }

    let (ex_sf, ex_cf) = sets.exact_desc.record(k_exact);
    if ex_sf {
        SNAP_DUP_EXACT_SAME_F.fetch_add(1, Ordering::Relaxed);
        SNAP_DUP_EXACT_SAME_F_SLOTS.fetch_add(cnt, Ordering::Relaxed);
        if trigger == TRIG_OFFSET0_ONLY {
            SNAP_DUP_EXACT_SAME_F_OFF0.fetch_add(1, Ordering::Relaxed);
        } else {
            SNAP_DUP_EXACT_SAME_F_DIRTY.fetch_add(1, Ordering::Relaxed);
        }
        if all_pool0_or_null {
            SNAP_ALL_POOL0_EXACT_SAME_F.fetch_add(1, Ordering::Relaxed);
        }
    }
    if ex_cf {
        SNAP_DUP_EXACT_CROSS_F.fetch_add(1, Ordering::Relaxed);
        SNAP_DUP_EXACT_CROSS_F_SLOTS.fetch_add(cnt, Ordering::Relaxed);
        if all_pool0_or_null {
            SNAP_ALL_POOL0_EXACT_CROSS_F.fetch_add(1, Ordering::Relaxed);
        }
    }

    let (val_sf, val_cf) = sets.semantic_val.record(k_val);
    if val_sf {
        SNAP_DUP_VAL_SAME_F.fetch_add(1, Ordering::Relaxed);
        SNAP_DUP_VAL_SAME_F_SLOTS.fetch_add(cnt, Ordering::Relaxed);
    }
    if val_cf {
        SNAP_DUP_VAL_CROSS_F.fetch_add(1, Ordering::Relaxed);
        SNAP_DUP_VAL_CROSS_F_SLOTS.fetch_add(cnt, Ordering::Relaxed);
    }

    // Consecutive identical re-snapshot & per-slot churn at the same (ctx, path_kind, group_idx)
    let ctx_slot_key = mix64(hash_step(
        ctx as u64,
        ((path_kind as u64) << 8) | (group_idx as u64),
    ));
    let consec = {
        let mut m = sets.last_by_ctx_slot.lock();
        let prev = m.insert(
            ctx_slot_key,
            LastCtxSnap {
                material: mat_addr,
                exact_key: k_exact,
                slot_fps: cur_slot_fps,
            },
        );
        if let Some(p) = prev {
            if p.material == mat_addr {
                let cur_ref = &m[&ctx_slot_key].slot_fps;
                CHURN_SAME_MAT_CALLS.fetch_add(1, Ordering::Relaxed);
                CHURN_SAME_MAT_TOTAL_SLOTS.fetch_add(cur_ref.len() as u64, Ordering::Relaxed);
                let mut n_chg = 0u64;
                if p.slot_fps.len() == cur_ref.len() {
                    for (a, b) in p.slot_fps.iter().zip(cur_ref.iter()) {
                        if a.1 != b.1 || a.0 != b.0 {
                            n_chg += 1;
                            let k = (b.2 as usize).min(5);
                            CHURN_CHANGED_BY_KIND[k].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    n_chg = cur_ref.len() as u64;
                }
                CHURN_SAME_MAT_CHANGED_SLOTS.fetch_add(n_chg, Ordering::Relaxed);
                let db = match n_chg {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3..=4 => 3,
                    5..=8 => 4,
                    _ => 5,
                };
                CHURN_DELTA_BUCKETS[db].fetch_add(1, Ordering::Relaxed);
            }
            p.exact_key == k_exact
        } else {
            false
        }
    };
    if consec {
        SNAP_DUP_EXACT_CONSEC_CTX.fetch_add(1, Ordering::Relaxed);
        SNAP_DUP_EXACT_CONSEC_CTX_SLOTS.fetch_add(cnt, Ordering::Relaxed);
        if trigger == TRIG_OFFSET0_ONLY {
            SNAP_DUP_EXACT_CONSEC_CTX_OFF0.fetch_add(1, Ordering::Relaxed);
        } else {
            SNAP_DUP_EXACT_CONSEC_CTX_DIRTY.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Per-material aggregation
    {
        let mut ms = sets.mat_stats.lock();
        let e = ms.entry(mat_addr).or_insert_with(|| MatStat {
            count: slots.len().min(u16::MAX as usize) as u16,
            contiguous,
            ..Default::default()
        });
        e.calls += 1;
        e.slots += cnt;
        if all_pool0_or_null { e.all_pool0 += 1; }
        if trigger == TRIG_OFFSET0_ONLY { e.off0_only += 1; }
        if ex_sf { e.exact_same_f += 1; }
        if ex_cf { e.exact_cross_f += 1; }
        if val_cf { e.val_cross_f += 1; }
        if consec { e.consec_ctx += 1; }
    }
}

// =============================================================================
// Section 4: Global Block Writers & Persistent Creators
// =============================================================================

static GB_BLOCK_CALLS: AtomicU64 = AtomicU64::new(0);
static GB_BLOCK_SLOTS: AtomicU64 = AtomicU64::new(0);
static GB_BLOCK_TICKS: AtomicU64 = AtomicU64::new(0);
static GB_BLOCK_RT: AtomicU64 = AtomicU64::new(0);
static GB_BLOCK_EXACT_SAME_F: AtomicU64 = AtomicU64::new(0);
static GB_BLOCK_EXACT_CROSS_F: AtomicU64 = AtomicU64::new(0);

static GB_SRV_CALLS: AtomicU64 = AtomicU64::new(0);
static GB_SRV_TICKS: AtomicU64 = AtomicU64::new(0);
static GB_SRV_RT: AtomicU64 = AtomicU64::new(0);
static GB_SRV_EXACT_SAME_F: AtomicU64 = AtomicU64::new(0);
static GB_SRV_EXACT_CROSS_F: AtomicU64 = AtomicU64::new(0);

static GB_BUF_CALLS: AtomicU64 = AtomicU64::new(0);
static GB_BUF_TICKS: AtomicU64 = AtomicU64::new(0);
static GB_BUF_RT: AtomicU64 = AtomicU64::new(0);
static GB_BUF_EXACT_SAME_F: AtomicU64 = AtomicU64::new(0);
static GB_BUF_EXACT_CROSS_F: AtomicU64 = AtomicU64::new(0);
static GB_BUF_VAL_SAME_F: AtomicU64 = AtomicU64::new(0);
static GB_BUF_VAL_CROSS_F: AtomicU64 = AtomicU64::new(0);

struct GlobalSets {
    block: FrameSet,
    srv: FrameSet,
    buf_exact: FrameSet,
    buf_val: FrameSet,
}
static GLOBAL_SETS: OnceLock<GlobalSets> = OnceLock::new();
fn global_sets() -> &'static GlobalSets {
    GLOBAL_SETS.get_or_init(|| GlobalSets {
        block: FrameSet::new(),
        srv: FrameSet::new(),
        buf_exact: FrameSet::new(),
        buf_val: FrameSet::new(),
    })
}

pub fn on_write_global_block(base_slot: u32, handles: &[u64], ticks: u64) {
    if !active() {
        return;
    }
    GB_BLOCK_CALLS.fetch_add(1, Ordering::Relaxed);
    GB_BLOCK_SLOTS.fetch_add(handles.len() as u64, Ordering::Relaxed);
    GB_BLOCK_TICKS.fetch_add(ticks, Ordering::Relaxed);
    let (tb, tid) = thread_bucket();
    if tb == 1 { GB_BLOCK_RT.fetch_add(1, Ordering::Relaxed); }
    record_worker_tid(tid, tb);

    let mut h = hash_step(0x3141_5926_5358_9793, u64::from(base_slot));
    for &ch in handles {
        let g = if let Some((p, ps)) = find_pool0_slot(ch) {
            p.gens[ps].load(Ordering::Relaxed)
        } else if let Some((c, cs)) = find_ctx_slot(ch) {
            c.meta_fp[cs].load(Ordering::Relaxed)
        } else {
            0
        };
        h = hash_step(hash_step(h, ch), g);
    }
    let (sf, cf) = global_sets().block.record(mix64(h));
    if sf { GB_BLOCK_EXACT_SAME_F.fetch_add(1, Ordering::Relaxed); }
    if cf { GB_BLOCK_EXACT_CROSS_F.fetch_add(1, Ordering::Relaxed); }
}

pub fn on_write_global_srv(dst_slot: u32, src_handle: u64, ticks: u64) {
    if !active() {
        return;
    }
    GB_SRV_CALLS.fetch_add(1, Ordering::Relaxed);
    GB_SRV_TICKS.fetch_add(ticks, Ordering::Relaxed);
    let (tb, tid) = thread_bucket();
    if tb == 1 { GB_SRV_RT.fetch_add(1, Ordering::Relaxed); }
    record_worker_tid(tid, tb);

    let g = if let Some((p, ps)) = find_pool0_slot(src_handle) {
        p.gens[ps].load(Ordering::Relaxed)
    } else if let Some((c, cs)) = find_ctx_slot(src_handle) {
        c.meta_fp[cs].load(Ordering::Relaxed)
    } else {
        0
    };
    let k = mix64(hash_step(hash_step(u64::from(dst_slot), src_handle), g));
    let (sf, cf) = global_sets().srv.record(k);
    if sf { GB_SRV_EXACT_SAME_F.fetch_add(1, Ordering::Relaxed); }
    if cf { GB_SRV_EXACT_CROSS_F.fetch_add(1, Ordering::Relaxed); }
}

pub fn on_write_global_buffer(
    dst_slot: u32,
    aligned_off: u64,
    num_dw: u32,
    data_ptr: *const u8,
    ticks: u64,
) {
    if !active() {
        return;
    }
    GB_BUF_CALLS.fetch_add(1, Ordering::Relaxed);
    GB_BUF_TICKS.fetch_add(ticks, Ordering::Relaxed);
    let (tb, tid) = thread_bucket();
    if tb == 1 { GB_BUF_RT.fetch_add(1, Ordering::Relaxed); }
    record_worker_tid(tid, tb);

    let k_ex = mix64(hash_step(
        hash_step(u64::from(dst_slot), aligned_off),
        u64::from(num_dw),
    ));
    let (sf, cf) = global_sets().buf_exact.record(k_ex);
    if sf { GB_BUF_EXACT_SAME_F.fetch_add(1, Ordering::Relaxed); }
    if cf { GB_BUF_EXACT_CROSS_F.fetch_add(1, Ordering::Relaxed); }

    let blen = ((num_dw as usize) * 4).min(2048);
    let ph = if !data_ptr.is_null() && blen > 0 {
        hash_bytes_fast(data_ptr, blen)
    } else {
        0
    };
    let k_val = mix64(hash_step(hash_step(u64::from(dst_slot), u64::from(num_dw)), ph));
    let (sf2, cf2) = global_sets().buf_val.record(k_val);
    if sf2 { GB_BUF_VAL_SAME_F.fetch_add(1, Ordering::Relaxed); }
    if cf2 { GB_BUF_VAL_CROSS_F.fetch_add(1, Ordering::Relaxed); }
}

// Persistent & misc descriptor creators:
pub const PERS_CREATE_SRV: usize = 0;
pub const PERS_CREATE_TLAS_SRV: usize = 1;
pub const PERS_CREATE_UAV: usize = 2;
pub const PERS_CREATE_BUF_SRV: usize = 3;
pub const PERS_DIRECT_IMG_SRV: usize = 4;
#[allow(dead_code)]
pub const PERS_DIRECT_IMG_UAV: usize = 5;
pub const PERS_COPY_NULL_SRV: usize = 6;
pub const PERS_CREATE_RTV: usize = 7;
pub const PERS_CREATE_DSV: usize = 8;
pub const PERS_CREATE_SAMPLER: usize = 9;
pub const PERS_SYS_RAW_SRV: usize = 10;
pub const PERS_SR_CLEAR_UAV: usize = 11;
pub const PERS_COUNT: usize = 12;

const PERS_NAMES: [&str; PERS_COUNT] = [
    "create_srv (non-TLAS)",
    "gta6_native_create_tlas_view",
    "create_uav",
    "create_buf_srv_res",
    "write_direct_image_srv",
    "write_direct_image_uav",
    "copy_null_srv_rage",
    "create_rtv",
    "create_dsv",
    "create_sampler",
    "alloc_sys_raw_srv",
    "ensure_sr_clear_uav_handles",
];

static PERS_CALLS: [AtomicU64; PERS_COUNT] = [const { AtomicU64::new(0) }; PERS_COUNT];
static PERS_TICKS: [AtomicU64; PERS_COUNT] = [const { AtomicU64::new(0) }; PERS_COUNT];
static PERS_RT: [AtomicU64; PERS_COUNT] = [const { AtomicU64::new(0) }; PERS_COUNT];

#[inline]
pub fn on_persistent_create(kind: usize, ticks: u64) {
    if !active() || kind >= PERS_COUNT {
        return;
    }
    PERS_CALLS[kind].fetch_add(1, Ordering::Relaxed);
    PERS_TICKS[kind].fetch_add(ticks, Ordering::Relaxed);
    let (tb, tid) = thread_bucket();
    if tb == 1 {
        PERS_RT[kind].fetch_add(1, Ordering::Relaxed);
    }
    record_worker_tid(tid, tb);
}

// Track distinct worker TIDs observed in window
static WORKER_TIDS: OnceLock<Mutex<FxHashMap<u32, u64>>> = OnceLock::new();
fn record_worker_tid(tid: u32, tb: usize) {
    if tb != 0 {
        return;
    }
    // Sample every 64th call to avoid mutex contention
    static TICK: AtomicU64 = AtomicU64::new(0);
    if (TICK.fetch_add(1, Ordering::Relaxed) & 63) == 0 {
        let mut m = WORKER_TIDS.get_or_init(|| Mutex::new(FxHashMap::default())).lock();
        *m.entry(tid).or_insert(0) += 64;
    }
}

// =============================================================================
// Frame Boundary Flip & Report Generation
// =============================================================================

static AUDIT_FRAMES: AtomicU64 = AtomicU64::new(0);

pub fn on_frame_boundary() {
    if spike_active() {
        let calls = SP_F_CALLS.swap(0, Ordering::Relaxed);
        let slots = SP_F_SLOTS.swap(0, Ordering::Relaxed);
        let tot_ticks = SP_F_TOT_TICKS.swap(0, Ordering::Relaxed);
        let res_ticks = SP_F_RES_TICKS.swap(0, Ordering::Relaxed);
        let setup_ticks = SP_F_SETUP_TICKS.swap(0, Ordering::Relaxed);
        let copy_ticks = SP_F_COPY_TICKS.swap(0, Ordering::Relaxed);
        let max_tot_ticks = SP_F_MAX_TOT_TICKS.swap(0, Ordering::Relaxed);
        let max_copy_ticks = SP_F_MAX_COPY_TICKS.swap(0, Ordering::Relaxed);
        let max_res_ticks = SP_F_MAX_RES_TICKS.swap(0, Ordering::Relaxed);
        let ge20us = SP_F_GE20US.swap(0, Ordering::Relaxed);
        let ge100us = SP_F_GE100US.swap(0, Ordering::Relaxed);
        let ge500us = SP_F_GE500US.swap(0, Ordering::Relaxed);
        let refills = SP_F_REFILLS.swap(0, Ordering::Relaxed);
        let wraps = SP_F_WRAPS.swap(0, Ordering::Relaxed);
        if calls > 0 {
            let rec = FrameDescSpike {
                frame: crate::present::current_frame(),
                calls,
                slots,
                tot_ticks,
                res_ticks,
                setup_ticks,
                copy_ticks,
                max_tot_ticks,
                max_copy_ticks,
                max_res_ticks,
                ge20us,
                ge100us,
                ge500us,
                refills,
                wraps,
            };
            let mut v = TOP_FRAME_SPIKES.get_or_init(|| Mutex::new(Vec::with_capacity(24))).lock();
            if v.len() < 15 {
                v.push(rec);
            } else if let Some((mi, m)) = v.iter().enumerate().min_by_key(|(_, x)| x.tot_ticks) {
                if rec.tot_ticks > m.tot_ticks {
                    v[mi] = rec;
                }
            }
        }
    }
    if !active() {
        return;
    }
    AUDIT_FRAMES.fetch_add(1, Ordering::Relaxed);
    let r2 = r205_sets();
    for i in 0..3 {
        r2.same_dest_exact[i].flip_frame();
        r2.any_dest_exact[i].flip_frame();
        if i <= 1 {
            r2.same_dest_val[i].flip_frame();
            r2.any_dest_val[i].flip_frame();
        }
    }
    let sn = snap_sets();
    sn.mat_same_f.flip_frame();
    sn.handles_only.flip_frame();
    sn.exact_desc.flip_frame();
    sn.semantic_val.flip_frame();
    let gb = global_sets();
    gb.block.flip_frame();
    gb.srv.flip_frame();
    gb.buf_exact.flip_frame();
    gb.buf_val.flip_frame();
}

fn pct(num: u64, den: u64) -> f64 {
    if den == 0 { 0.0 } else { (num as f64) * 100.0 / (den as f64) }
}

pub fn append_report(out: &mut String, nf_prof: f64) {
    let nf = nf_prof.max(1.0);
    let tsc_hz = profile::tsc_hz().max(1.0);
    let ticks_to_ms_f = |t: u64| -> f64 { (t as f64) * 1000.0 / tsc_hz / nf };
    let ticks_to_us = |t: u64| -> f64 { (t as f64) * 1_000_000.0 / tsc_hz };
    let ticks_to_ms = |t: u64| -> f64 { (t as f64) * 1000.0 / tsc_hz };

    if spike_enabled() {
        let sc = SPIKE_CALLS.load(Ordering::Relaxed);
        let ssl = SPIKE_SLOTS.load(Ordering::Relaxed);
        let tot_ms = ticks_to_ms_f(SPIKE_TOT_TICKS.load(Ordering::Relaxed));
        let res_ms = ticks_to_ms_f(SPIKE_RES_TICKS.load(Ordering::Relaxed));
        let set_ms = ticks_to_ms_f(SPIKE_SETUP_TICKS.load(Ordering::Relaxed));
        let cpy_ms = ticks_to_ms_f(SPIKE_COPY_TICKS.load(Ordering::Relaxed));
        let _ = writeln!(
            out,
            "\n[3G-SPIKE. LOCK-FREE SNAPSHOT LATENCY & TAIL-SPIKE ANATOMY (GTA6_DIAG_DESC_SPIKE=1)]"
        );
        let _ = writeln!(
            out,
            "  calls={:.1}/f ({:.1} slots/f) | sum_ms/f: total={:.3} (reserve={:.3} [{:.1}%], setup={:.3} [{:.1}%], CopyDesc={:.3} [{:.1}%], other={:.3}) | tls_refills={:.1}/f, ring_wraps={:.3}/f",
            sc as f64 / nf,
            ssl as f64 / nf,
            tot_ms,
            res_ms, if tot_ms > 0.0 { res_ms * 100.0 / tot_ms } else { 0.0 },
            set_ms, if tot_ms > 0.0 { set_ms * 100.0 / tot_ms } else { 0.0 },
            cpy_ms, if tot_ms > 0.0 { cpy_ms * 100.0 / tot_ms } else { 0.0 },
            (tot_ms - res_ms - set_ms - cpy_ms).max(0.0),
            SPIKE_TLS_REFILLS.load(Ordering::Relaxed) as f64 / nf,
            SPIKE_RING_WRAPS.load(Ordering::Relaxed) as f64 / nf,
        );
        let bnames = ["<0.5us", "0.5-1us", "1-2us", "2-5us", "5-20us", "20-100us", "100-500us", "0.5-2ms", ">=2ms"];
        let _ = writeln!(out, "  Single-call latency histogram (total / CopyDesc / setup / reserve | share of total CPU-ms):");
        for i in 0..9 {
            let ct = SPIKE_US_BUCKETS[i].load(Ordering::Relaxed);
            let cc = SPIKE_COPY_US_BUCKETS[i].load(Ordering::Relaxed);
            let cs = SPIKE_SETUP_US_BUCKETS[i].load(Ordering::Relaxed);
            let cr = SPIKE_RES_US_BUCKETS[i].load(Ordering::Relaxed);
            let bms = ticks_to_ms_f(SPIKE_TICKS_SUM_BUCKETS[i].load(Ordering::Relaxed));
            let _ = writeln!(
                out,
                "    {:<10}: tot={:8.1}/f ({:5.2}%, {:6.3} ms/f [{:4.1}%]) | copy={:8.1}/f | setup={:8.1}/f | reserve={:8.1}/f",
                bnames[i], ct as f64 / nf, pct(ct, sc), bms,
                if tot_ms > 0.0 { bms * 100.0 / tot_ms } else { 0.0 },
                cc as f64 / nf, cs as f64 / nf, cr as f64 / nf,
            );
        }
        if let Some(m) = TOP_FRAME_SPIKES.get() {
            let mut v = m.lock().clone();
            v.sort_by(|a, b| b.tot_ticks.cmp(&a.tot_ticks));
            let _ = writeln!(out, "  Top-15 Frames by total snapshot CPU-ms:");
            for (idx, f) in v.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "    #{:2} Frame #{:<6} calls={:5} slots={:6} | tot={:6.2}ms (res={:5.2} set={:5.2} cpy={:5.2}) | max1=(tot={:7.1}us cpy={:7.1}us res={:6.1}us) | >=20u={} >=100u={} >=500u={} | ref={} wrap={}",
                    idx + 1, f.frame, f.calls, f.slots,
                    ticks_to_ms(f.tot_ticks), ticks_to_ms(f.res_ticks), ticks_to_ms(f.setup_ticks), ticks_to_ms(f.copy_ticks),
                    ticks_to_us(f.max_tot_ticks), ticks_to_us(f.max_copy_ticks), ticks_to_us(f.max_res_ticks),
                    f.ge20us, f.ge100us, f.ge500us, f.refills, f.wraps,
                );
            }
        }
        if let Some(m) = TOP_SINGLE_SPIKES.get() {
            let mut v = m.lock().clone();
            v.sort_by(|a, b| b.tot_ticks.cmp(&a.tot_ticks));
            let _ = writeln!(out, "  Top-20 Slowest single snapshot() calls (>=100us):");
            for (idx, s) in v.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "    #{:2} Frame #{:<6} tid={:<6} path={} g={} n={:3} {} ref={} wrp={} | tot={:8.1}us (res={:7.1}us set={:7.1}us cpy={:8.1}us)",
                    idx + 1, s.frame, s.tid, s.path_kind, s.group_idx, s.slots,
                    if s.contiguous { "ctg" } else { "sct" },
                    u8::from(s.did_refill), u8::from(s.did_wrap),
                    ticks_to_us(s.tot_ticks), ticks_to_us(s.res_ticks), ticks_to_us(s.setup_ticks), ticks_to_us(s.copy_ticks),
                );
            }
        }
    }

    if !enabled() {
        return;
    }

    let _ = writeln!(
        out,
        "\n[3G. ROUND 30 DESCRIPTOR SOURCE & DUPLICATION AUDIT (GTA6_DIAG_DESC_AUDIT=1)]"
    );
    let _ = writeln!(
        out,
        "  Window frames: prof={:.0}, audit_flips={}, ctx_heaps_registered={}, TSC={:.3} GHz",
        nf_prof,
        AUDIT_FRAMES.load(Ordering::Relaxed),
        CTX_HEAP_COUNT.load(Ordering::Relaxed),
        tsc_hz / 1e9,
    );
    if let Some(wm) = WORKER_TIDS.get() {
        let g = wm.lock();
        let mut tids: Vec<(u32, u64)> = g.iter().map(|(&k, &v)| (k, v)).collect();
        tids.sort_by(|a, b| b.1.cmp(&a.1));
        let _ = writeln!(
            out,
            "  Thread IDs: RT={} Present={} Sub={} Main={} | Distinct Worker TIDs={} ({:?})",
            TID_RT.load(Ordering::Relaxed),
            TID_PRESENT.load(Ordering::Relaxed),
            TID_SUB.load(Ordering::Relaxed),
            TID_MAIN.load(Ordering::Relaxed),
            tids.len(),
            &tids[..tids.len().min(12)],
        );
    }

    // --- 1. record_roots & snapshot ---
    let _ = writeln!(out, "\n  --- 1. record_roots & descriptors::snapshot ---");
    let path_names = ["Gfx (0x0003216f)", "CompOnDir (0x0248c396)", "AsyncComp (0x0248c76a)"];
    for p in 0..3 {
        let rc = RR_CALLS[p].load(Ordering::Relaxed);
        let gh = RR_GROUP_HITS[p].load(Ordering::Relaxed);
        let ch = RR_CACHE_HITS[p].load(Ordering::Relaxed);
        let gb = RR_GLOBAL_HITS[p].load(Ordering::Relaxed);
        let sn = RR_SNAP_CALLS[p].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "    {:<24}: calls={:8.1}/f | groups={:8.1}/f (cache_hit={:8.1}/f [{:4.1}%], global_blk={:7.1}/f [{:4.1}%], snapshot={:8.1}/f [{:4.1}%])",
            path_names[p],
            rc as f64 / nf,
            gh as f64 / nf,
            ch as f64 / nf, pct(ch, gh),
            gb as f64 / nf, pct(gb, gh),
            sn as f64 / nf, pct(sn, gh),
        );
    }

    let snap_tot = SNAP_TOTAL.load(Ordering::Relaxed);
    let snap_slots = SNAP_TOTAL_SLOTS.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    snapshot TOTAL: {:.1} calls/f, {:.1} slots/f (avg {:.2} slots/snap)",
        snap_tot as f64 / nf,
        snap_slots as f64 / nf,
        if snap_tot > 0 { snap_slots as f64 / snap_tot as f64 } else { 0.0 },
    );

    let rt_c = SNAP_CALLS_RT.load(Ordering::Relaxed);
    let wk_c = SNAP_CALLS_WORKER.load(Ordering::Relaxed);
    let ot_c = SNAP_CALLS_OTHER.load(Ordering::Relaxed);
    let wk_tot_ms = ticks_to_ms_f(SNAP_TICKS_TOTAL_WORKER.load(Ordering::Relaxed));
    let wk_cpy_ms = ticks_to_ms_f(SNAP_TICKS_COPY_WORKER.load(Ordering::Relaxed));
    let rt_tot_ms = ticks_to_ms_f(SNAP_TICKS_TOTAL_RT.load(Ordering::Relaxed));
    let rt_cpy_ms = ticks_to_ms_f(SNAP_TICKS_COPY_RT.load(Ordering::Relaxed));
    let ot_tot_ms = ticks_to_ms_f(SNAP_TICKS_TOTAL_OTHER.load(Ordering::Relaxed));
    let _ = writeln!(
        out,
        "    snapshot THREAD & rdtsc TIMING (sum across threads): Worker={:.1}/f ({:.3} ms/f total, CopyDesc={:.3} ms/f, setup={:.3} ms/f) | RT={:.1}/f ({:.3} ms/f, CopyDesc={:.3} ms/f) | Other={:.1}/f ({:.3} ms/f)",
        wk_c as f64 / nf, wk_tot_ms, wk_cpy_ms, (wk_tot_ms - wk_cpy_ms).max(0.0),
        rt_c as f64 / nf, rt_tot_ms, rt_cpy_ms,
        ot_c as f64 / nf, ot_tot_ms,
    );

    let trig_names = [
        "offset==0 ONLY (dirty==0)",
        "dirty!=0 AND offset==0",
        "dirty_srv_only (0x0001<<i)",
        "dirty_uav_only (0x0010<<i)",
        "dirty_cbv_only (0x1000<<i)",
        "dirty_multi (>=2 bits)",
    ];
    let _ = writeln!(out, "    snapshot TRIGGER breakdown:");
    for t in 0..6 {
        let v = SNAP_TRIGGERS[t].load(Ordering::Relaxed);
        let p0 = SNAP_TRIG_BY_PATH[0][t].load(Ordering::Relaxed);
        let p1 = SNAP_TRIG_BY_PATH[1][t].load(Ordering::Relaxed);
        let p2 = SNAP_TRIG_BY_PATH[2][t].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "      {:<28}: {:8.1}/f ({:5.1}%)  [gfx={:7.1}, comp_dir={:6.1}, async={:6.1}]",
            trig_names[t], v as f64 / nf, pct(v, snap_tot),
            p0 as f64 / nf, p1 as f64 / nf, p2 as f64 / nf,
        );
    }
    let _ = writeln!(
        out,
        "    snapshot BY GROUP IDX: g0={:.1}/f, g1={:.1}/f, g2={:.1}/f, g3={:.1}/f",
        SNAP_BY_GROUP_IDX[0].load(Ordering::Relaxed) as f64 / nf,
        SNAP_BY_GROUP_IDX[1].load(Ordering::Relaxed) as f64 / nf,
        SNAP_BY_GROUP_IDX[2].load(Ordering::Relaxed) as f64 / nf,
        SNAP_BY_GROUP_IDX[3].load(Ordering::Relaxed) as f64 / nf,
    );

    let b_names = ["1", "2..4", "5..8", "9..16", "17..64", "65..256", ">256"];
    let _ = writeln!(out, "    snapshot SLOT COUNT histogram:");
    for i in 0..7 {
        let c = SNAP_CNT_BUCKETS[i].load(Ordering::Relaxed);
        let sl = SNAP_SLOTS_BUCKETS[i].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "      slots {:<7}: {:8.1} calls/f ({:5.1}%), {:9.1} slots/f ({:5.1}%)",
            b_names[i], c as f64 / nf, pct(c, snap_tot), sl as f64 / nf, pct(sl, snap_slots),
        );
    }
    let cc = SNAP_CONTIG_CALLS.load(Ordering::Relaxed);
    let cs = SNAP_CONTIG_SLOTS.load(Ordering::Relaxed);
    let sc = SNAP_SCAT_CALLS.load(Ordering::Relaxed);
    let ss = SNAP_SCAT_SLOTS.load(Ordering::Relaxed);
    let sr = SNAP_SCAT_DST_RANGES.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    snapshot LAYOUT: contiguous(tag=2)={:.1}/f ({:.1}%, {:.1} slots/f) | scattered(tag=1)={:.1}/f ({:.1}%, {:.1} slots/f, avg {:.2} dst_ranges/call)",
        cc as f64 / nf, pct(cc, snap_tot), cs as f64 / nf,
        sc as f64 / nf, pct(sc, snap_tot), ss as f64 / nf,
        if sc > 0 { sr as f64 / sc as f64 } else { 0.0 },
    );

    let sp0 = SNAP_SINGLE_POOL0_DEST0.load(Ordering::Relaxed);
    let sn0 = SNAP_SINGLE_NULL_DEST0.load(Ordering::Relaxed);
    let ap0 = SNAP_ALL_POOL0_OR_NULL.load(Ordering::Relaxed);
    let ap0_sl = SNAP_ALL_POOL0_OR_NULL_SLOTS.load(Ordering::Relaxed);
    let ap0_mc = SNAP_ALL_POOL0_MULTI_CONTIG.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    snapshot HANDLE COMPOSITION (per call): single_POOL0_dest0={:.1}/f ({:.1}%) | single_NULL_dest0={:.1}/f ({:.1}%) | ALL_POOL0_or_NULL={:.1}/f ({:.1}%, {:.1} slots/f [{:.1}%], multi_contig_in_POOL0={:.1}/f) | ctx_CBV_only={:.1}/f ({:.1}%) | ctx_SRV_only={:.1}/f ({:.1}%) | ctx_UAV_only={:.1}/f ({:.1}%) | ctx_mixed={:.1}/f ({:.1}%) | has_TLAS={:.1}/f ({:.1}%)",
        sp0 as f64 / nf, pct(sp0, snap_tot),
        sn0 as f64 / nf, pct(sn0, snap_tot),
        ap0 as f64 / nf, pct(ap0, snap_tot), ap0_sl as f64 / nf, pct(ap0_sl, snap_slots), ap0_mc as f64 / nf,
        SNAP_HAS_CTX_CBV_ONLY.load(Ordering::Relaxed) as f64 / nf, pct(SNAP_HAS_CTX_CBV_ONLY.load(Ordering::Relaxed), snap_tot),
        SNAP_HAS_CTX_SRV_ONLY.load(Ordering::Relaxed) as f64 / nf, pct(SNAP_HAS_CTX_SRV_ONLY.load(Ordering::Relaxed), snap_tot),
        SNAP_HAS_CTX_UAV_ONLY.load(Ordering::Relaxed) as f64 / nf, pct(SNAP_HAS_CTX_UAV_ONLY.load(Ordering::Relaxed), snap_tot),
        SNAP_HAS_CTX_MIXED.load(Ordering::Relaxed) as f64 / nf, pct(SNAP_HAS_CTX_MIXED.load(Ordering::Relaxed), snap_tot),
        SNAP_HAS_TLAS.load(Ordering::Relaxed) as f64 / nf, pct(SNAP_HAS_TLAS.load(Ordering::Relaxed), snap_tot),
    );
    let s_p0 = SNAP_SLOT_SRC_POOL0.load(Ordering::Relaxed);
    let s_nl = SNAP_SLOT_SRC_NULL.load(Ordering::Relaxed);
    let s_cc = SNAP_SLOT_SRC_CTX_CBV.load(Ordering::Relaxed);
    let s_cs = SNAP_SLOT_SRC_CTX_SRV.load(Ordering::Relaxed);
    let s_cu = SNAP_SLOT_SRC_CTX_UAV.load(Ordering::Relaxed);
    let s_ot = SNAP_SLOT_SRC_OTHER.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    snapshot COPIED SLOTS BY SOURCE: POOL0={:.1}/f ({:.1}%) | NULL={:.1}/f ({:.1}%) | ctx_CBV={:.1}/f ({:.1}%) | ctx_SRV={:.1}/f ({:.1}%) | ctx_UAV={:.1}/f ({:.1}%) | other={:.1}/f ({:.1}%)",
        s_p0 as f64 / nf, pct(s_p0, snap_slots),
        s_nl as f64 / nf, pct(s_nl, snap_slots),
        s_cc as f64 / nf, pct(s_cc, snap_slots),
        s_cs as f64 / nf, pct(s_cs, snap_slots),
        s_cu as f64 / nf, pct(s_cu, snap_slots),
        s_ot as f64 / nf, pct(s_ot, snap_slots),
    );

    let d_mat = SNAP_DUP_SAME_MAT_SAME_F.load(Ordering::Relaxed);
    let d_ptr = SNAP_DUP_HANDLES_ONLY_SAME_F.load(Ordering::Relaxed);
    let d_ex_sf = SNAP_DUP_EXACT_SAME_F.load(Ordering::Relaxed);
    let d_ex_sf_sl = SNAP_DUP_EXACT_SAME_F_SLOTS.load(Ordering::Relaxed);
    let d_ex_sf_o0 = SNAP_DUP_EXACT_SAME_F_OFF0.load(Ordering::Relaxed);
    let d_ex_sf_dt = SNAP_DUP_EXACT_SAME_F_DIRTY.load(Ordering::Relaxed);
    let d_con = SNAP_DUP_EXACT_CONSEC_CTX.load(Ordering::Relaxed);
    let d_con_sl = SNAP_DUP_EXACT_CONSEC_CTX_SLOTS.load(Ordering::Relaxed);
    let d_con_o0 = SNAP_DUP_EXACT_CONSEC_CTX_OFF0.load(Ordering::Relaxed);
    let d_con_dt = SNAP_DUP_EXACT_CONSEC_CTX_DIRTY.load(Ordering::Relaxed);
    let d_val_sf = SNAP_DUP_VAL_SAME_F.load(Ordering::Relaxed);
    let d_val_sf_sl = SNAP_DUP_VAL_SAME_F_SLOTS.load(Ordering::Relaxed);
    let d_ex_cf = SNAP_DUP_EXACT_CROSS_F.load(Ordering::Relaxed);
    let d_ex_cf_sl = SNAP_DUP_EXACT_CROSS_F_SLOTS.load(Ordering::Relaxed);
    let d_val_cf = SNAP_DUP_VAL_CROSS_F.load(Ordering::Relaxed);
    let d_val_cf_sl = SNAP_DUP_VAL_CROSS_F_SLOTS.load(Ordering::Relaxed);
    let _ = writeln!(out, "    snapshot DUPLICATION (gen+meta_fp exact vs semantic payload):");
    let _ = writeln!(
        out,
        "      same-frame same-material repeat      : {:8.1}/f ({:5.1}%)",
        d_mat as f64 / nf, pct(d_mat, snap_tot),
    );
    let _ = writeln!(
        out,
        "      same-frame naive handle-ptr repeat   : {:8.1}/f ({:5.1}%) [unaware of ctx_heap rewrites]",
        d_ptr as f64 / nf, pct(d_ptr, snap_tot),
    );
    let _ = writeln!(
        out,
        "      same-frame EXACT-DESC repeat         : {:8.1}/f ({:5.1}%), {:8.1} slots/f ({:5.1}%) [off0_only={:.1}/f, dirty={:.1}/f]",
        d_ex_sf as f64 / nf, pct(d_ex_sf, snap_tot), d_ex_sf_sl as f64 / nf, pct(d_ex_sf_sl, snap_slots),
        d_ex_sf_o0 as f64 / nf, d_ex_sf_dt as f64 / nf,
    );
    let _ = writeln!(
        out,
        "      same-ctx-slot CONSECUTIVE EXACT dup  : {:8.1}/f ({:5.1}%), {:8.1} slots/f ({:5.1}%) [off0_only={:.1}/f, dirty={:.1}/f]",
        d_con as f64 / nf, pct(d_con, snap_tot), d_con_sl as f64 / nf, pct(d_con_sl, snap_slots),
        d_con_o0 as f64 / nf, d_con_dt as f64 / nf,
    );
    let _ = writeln!(
        out,
        "      same-frame SEMANTIC-VAL repeat       : {:8.1}/f ({:5.1}%), {:8.1} slots/f ({:5.1}%)",
        d_val_sf as f64 / nf, pct(d_val_sf, snap_tot), d_val_sf_sl as f64 / nf, pct(d_val_sf_sl, snap_slots),
    );
    let _ = writeln!(
        out,
        "      cross-frame EXACT-DESC unchanged     : {:8.1}/f ({:5.1}%), {:8.1} slots/f ({:5.1}%)",
        d_ex_cf as f64 / nf, pct(d_ex_cf, snap_tot), d_ex_cf_sl as f64 / nf, pct(d_ex_cf_sl, snap_slots),
    );
    let _ = writeln!(
        out,
        "      cross-frame SEMANTIC-VAL unchanged   : {:8.1}/f ({:5.1}%), {:8.1} slots/f ({:5.1}%) [changed={:.1}%]",
        d_val_cf as f64 / nf, pct(d_val_cf, snap_tot), d_val_cf_sl as f64 / nf, pct(d_val_cf_sl, snap_slots),
        100.0 - pct(d_val_cf, snap_tot),
    );
    let _ = writeln!(
        out,
        "      ALL_POOL0_or_NULL exact dup          : same_f={:.1}/f ({:.1}% of all_pool0), cross_f={:.1}/f ({:.1}% of all_pool0)",
        SNAP_ALL_POOL0_EXACT_SAME_F.load(Ordering::Relaxed) as f64 / nf,
        pct(SNAP_ALL_POOL0_EXACT_SAME_F.load(Ordering::Relaxed), ap0),
        SNAP_ALL_POOL0_EXACT_CROSS_F.load(Ordering::Relaxed) as f64 / nf,
        pct(SNAP_ALL_POOL0_EXACT_CROSS_F.load(Ordering::Relaxed), ap0),
    );
    let _ = writeln!(
        out,
        "    snapshot NON-(POOL0|NULL) SLOT COUNT per call: 0={:.1}/f ({:.1}%) | 1={:.1}/f ({:.1}%) | 2={:.1}/f ({:.1}%) | 3..4={:.1}/f ({:.1}%) | 5+={:.1}/f ({:.1}%)",
        SNAP_CTX_SLOT_CNT_BUCKETS[0].load(Ordering::Relaxed) as f64 / nf, pct(SNAP_CTX_SLOT_CNT_BUCKETS[0].load(Ordering::Relaxed), snap_tot),
        SNAP_CTX_SLOT_CNT_BUCKETS[1].load(Ordering::Relaxed) as f64 / nf, pct(SNAP_CTX_SLOT_CNT_BUCKETS[1].load(Ordering::Relaxed), snap_tot),
        SNAP_CTX_SLOT_CNT_BUCKETS[2].load(Ordering::Relaxed) as f64 / nf, pct(SNAP_CTX_SLOT_CNT_BUCKETS[2].load(Ordering::Relaxed), snap_tot),
        SNAP_CTX_SLOT_CNT_BUCKETS[3].load(Ordering::Relaxed) as f64 / nf, pct(SNAP_CTX_SLOT_CNT_BUCKETS[3].load(Ordering::Relaxed), snap_tot),
        SNAP_CTX_SLOT_CNT_BUCKETS[4].load(Ordering::Relaxed) as f64 / nf, pct(SNAP_CTX_SLOT_CNT_BUCKETS[4].load(Ordering::Relaxed), snap_tot),
    );
    let ch_calls = CHURN_SAME_MAT_CALLS.load(Ordering::Relaxed);
    let ch_tot_sl = CHURN_SAME_MAT_TOTAL_SLOTS.load(Ordering::Relaxed);
    let ch_chg_sl = CHURN_SAME_MAT_CHANGED_SLOTS.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    snapshot CONSECUTIVE SAME-MATERIAL SLOT CHURN: calls={:.1}/f ({:.1}% of snaps) | changed_slots={:.1}/{:.1}/f ({:.1}% changed, {:.1}% UNCHANGED)",
        ch_calls as f64 / nf, pct(ch_calls, snap_tot),
        ch_chg_sl as f64 / nf, ch_tot_sl as f64 / nf,
        pct(ch_chg_sl, ch_tot_sl), 100.0 - pct(ch_chg_sl, ch_tot_sl),
    );
    let _ = writeln!(
        out,
        "      changed_slots/call hist: 0={:.1}% | 1={:.1}% | 2={:.1}% | 3..4={:.1}% | 5..8={:.1}% | >8={:.1}%",
        pct(CHURN_DELTA_BUCKETS[0].load(Ordering::Relaxed), ch_calls),
        pct(CHURN_DELTA_BUCKETS[1].load(Ordering::Relaxed), ch_calls),
        pct(CHURN_DELTA_BUCKETS[2].load(Ordering::Relaxed), ch_calls),
        pct(CHURN_DELTA_BUCKETS[3].load(Ordering::Relaxed), ch_calls),
        pct(CHURN_DELTA_BUCKETS[4].load(Ordering::Relaxed), ch_calls),
        pct(CHURN_DELTA_BUCKETS[5].load(Ordering::Relaxed), ch_calls),
    );
    let _ = writeln!(
        out,
        "      changed_slots by src: POOL0={:.1}% | NULL={:.1}% | ctx_CBV={:.1}% | ctx_SRV={:.1}% | ctx_UAV={:.1}% | other={:.1}%",
        pct(CHURN_CHANGED_BY_KIND[0].load(Ordering::Relaxed), ch_chg_sl),
        pct(CHURN_CHANGED_BY_KIND[1].load(Ordering::Relaxed), ch_chg_sl),
        pct(CHURN_CHANGED_BY_KIND[2].load(Ordering::Relaxed), ch_chg_sl),
        pct(CHURN_CHANGED_BY_KIND[3].load(Ordering::Relaxed), ch_chg_sl),
        pct(CHURN_CHANGED_BY_KIND[4].load(Ordering::Relaxed), ch_chg_sl),
        pct(CHURN_CHANGED_BY_KIND[5].load(Ordering::Relaxed), ch_chg_sl),
    );

    // Top-15 materials
    {
        let ms = snap_sets().mat_stats.lock();
        let mut v: Vec<(usize, &MatStat)> = ms.iter().map(|(&k, st)| (k, st)).collect();
        v.sort_by(|a, b| b.1.slots.cmp(&a.1.slots));
        let _ = writeln!(out, "    snapshot TOP-15 MATERIALS (sorted by copied slots/f; total distinct materials={}):", v.len());
        for (idx, (addr, st)) in v.iter().take(15).enumerate() {
            let _ = writeln!(
                out,
                "      #{:2} mat={:#014x} n={:3} {} calls={:6.1}/f slots={:7.1}/f | allP0={:4.1}% off0={:4.1}% consec={:4.1}% exSF={:4.1}% exCF={:4.1}% valCF={:4.1}%",
                idx + 1, addr, st.count, if st.contiguous { "ctg" } else { "sct" },
                st.calls as f64 / nf, st.slots as f64 / nf,
                pct(st.all_pool0, st.calls), pct(st.off0_only, st.calls),
                pct(st.consec_ctx, st.calls), pct(st.exact_same_f, st.calls),
                pct(st.exact_cross_f, st.calls), pct(st.val_cross_f, st.calls),
            );
        }
    }

    // --- 2. All 10 R2-05 `.gta6pc` sites ---
    let _ = writeln!(out, "\n  --- 2. R2-05 .gta6pc Direct BIG0 View Creation (10 sites) ---");
    for s in 0..10 {
        let c = R205_SITE_CALLS[s].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "    site[{s}] {:<32}: {:8.1}/f  [Wk={:7.1}, RT={:6.1}, Oth={:5.1}]",
            R2_05_SITE_NAMES[s],
            c as f64 / nf,
            R205_SITE_WORKER[s].load(Ordering::Relaxed) as f64 / nf,
            R205_SITE_RT[s].load(Ordering::Relaxed) as f64 / nf,
            R205_SITE_OTHER_T[s].load(Ordering::Relaxed) as f64 / nf,
        );
    }
    let cat_names = ["CBV (sites 0..3)", "BIG0_SRV (sites 4..7)", "BIG0_UAV (sites 8..9)"];
    let cats = r205_cat();
    for i in 0..3 {
        let c = &cats[i];
        let tot = c.total.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "    CATEGORY {:<22}: {:.1}/f | dest: ctx={:.1}% pool0={:.1}% oth={:.1}% | size(<=64/256/1K/4K/>4K)={:.0}/{:.0}/{:.0}/{:.0}/{:.0}/f",
            cat_names[i], tot as f64 / nf,
            pct(c.dest_ctx.load(Ordering::Relaxed), tot),
            pct(c.dest_pool0.load(Ordering::Relaxed), tot),
            pct(c.dest_other.load(Ordering::Relaxed), tot),
            c.size_buckets[0].load(Ordering::Relaxed) as f64 / nf,
            c.size_buckets[1].load(Ordering::Relaxed) as f64 / nf,
            c.size_buckets[2].load(Ordering::Relaxed) as f64 / nf,
            c.size_buckets[3].load(Ordering::Relaxed) as f64 / nf,
            c.size_buckets[4].load(Ordering::Relaxed) as f64 / nf,
        );
        let _ = writeln!(
            out,
            "      exact(dest,off,sz,str,fmt): consec={:.1}% same_f={:.1}% cross_f={:.1}% | any_dest(off,sz,str,fmt): same_f={:.1}% cross_f={:.1}%",
            pct(c.same_dest_exact_consec.load(Ordering::Relaxed), tot),
            pct(c.same_dest_exact_same_f.load(Ordering::Relaxed), tot),
            pct(c.same_dest_exact_cross_f.load(Ordering::Relaxed), tot),
            pct(c.any_dest_exact_same_f.load(Ordering::Relaxed), tot),
            pct(c.any_dest_exact_cross_f.load(Ordering::Relaxed), tot),
        );
        if i <= 1 {
            let _ = writeln!(
                out,
                "      payload(sz,str,fmt,bytes) : same_dest(consec={:.1}% sf={:.1}% cf={:.1}%) | any_dest(sf={:.1}% cf={:.1}%) [>4K hashed@4K: {:.1}%]",
                pct(c.same_dest_val_consec.load(Ordering::Relaxed), tot),
                pct(c.same_dest_val_same_f.load(Ordering::Relaxed), tot),
                pct(c.same_dest_val_cross_f.load(Ordering::Relaxed), tot),
                pct(c.any_dest_val_same_f.load(Ordering::Relaxed), tot),
                pct(c.any_dest_val_cross_f.load(Ordering::Relaxed), tot),
                pct(c.size_over_4k.load(Ordering::Relaxed), tot),
            );
        }
    }

    // --- 4. Global Block Writers ---
    let _ = writeln!(out, "\n  --- 4. Global Block Writers (HEAP0[327680..360448]) ---");
    let gbc = GB_BLOCK_CALLS.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    write_global_block : {:7.1}/f ({:7.1} slots/f) | {:.3} rdtsc-ms/f | RT={:.1}/f | exact dup: sf={:.1}% cf={:.1}%",
        gbc as f64 / nf, GB_BLOCK_SLOTS.load(Ordering::Relaxed) as f64 / nf,
        ticks_to_ms_f(GB_BLOCK_TICKS.load(Ordering::Relaxed)),
        GB_BLOCK_RT.load(Ordering::Relaxed) as f64 / nf,
        pct(GB_BLOCK_EXACT_SAME_F.load(Ordering::Relaxed), gbc),
        pct(GB_BLOCK_EXACT_CROSS_F.load(Ordering::Relaxed), gbc),
    );
    let gsc = GB_SRV_CALLS.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    write_global_srv   : {:7.1}/f | {:.3} rdtsc-ms/f | RT={:.1}/f | exact dup: sf={:.1}% cf={:.1}%",
        gsc as f64 / nf, ticks_to_ms_f(GB_SRV_TICKS.load(Ordering::Relaxed)),
        GB_SRV_RT.load(Ordering::Relaxed) as f64 / nf,
        pct(GB_SRV_EXACT_SAME_F.load(Ordering::Relaxed), gsc),
        pct(GB_SRV_EXACT_CROSS_F.load(Ordering::Relaxed), gsc),
    );
    let gfc = GB_BUF_CALLS.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "    write_global_buffer: {:7.1}/f | {:.3} rdtsc-ms/f | RT={:.1}/f | exact(off): sf={:.1}% cf={:.1}% | payload: sf={:.1}% cf={:.1}%",
        gfc as f64 / nf, ticks_to_ms_f(GB_BUF_TICKS.load(Ordering::Relaxed)),
        GB_BUF_RT.load(Ordering::Relaxed) as f64 / nf,
        pct(GB_BUF_EXACT_SAME_F.load(Ordering::Relaxed), gfc),
        pct(GB_BUF_EXACT_CROSS_F.load(Ordering::Relaxed), gfc),
        pct(GB_BUF_VAL_SAME_F.load(Ordering::Relaxed), gfc),
        pct(GB_BUF_VAL_CROSS_F.load(Ordering::Relaxed), gfc),
    );

    // --- 5. Persistent & Misc Descriptor Creators ---
    let _ = writeln!(out, "\n  --- 5. Persistent & Misc Descriptor Creators (3D steady-state) ---");
    for k in 0..PERS_COUNT {
        let c = PERS_CALLS[k].load(Ordering::Relaxed);
        let t = PERS_TICKS[k].load(Ordering::Relaxed);
        let r = PERS_RT[k].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "    {:<30}: {:7.2}/f (tot={:6}) | {:.4} rdtsc-ms/f | RT={:.2}/f",
            PERS_NAMES[k], c as f64 / nf, c, ticks_to_ms_f(t), r as f64 / nf,
        );
    }
}
