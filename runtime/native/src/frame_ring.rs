//! Package B: Native 3+/4-Slot Per-Frame Resource Rings & Optional `max_inflight = 2`.
//!
//! Strictly gated behind `GTA6_EXP_INFLIGHT_2=1` (default OFF).
//! When OFF, every single patched entry point executes the exact vanilla 1-in-flight /
//! 2-slot / lag-2 semantics bit-for-bit identically to pre-Package-B `master`.
//!
//! When `GTA6_EXP_INFLIGHT_2=1`:
//! 1. `[0x075ddb60]` frame fence ring (`0x02474740`) expands 2 -> 4 slots with `max_inflight = 2`
//!    (waits at `in_flight >= 3`, i.e., for Frame `N-2`).
//! 2. `[0x0a94390c]` / `[0x0a9437b4]` RAGE swapchain backbuffer count (`0x022435f2`) expands 2 -> 3
//!    (matching PC SwapChain `BufferCount = 3`; all 4 pointer tables already have 16 slots).
//! 3. `[0x075d5b60]` deferred-release ring init (`0x0247b4c8`) pushes 2 initial `NULL` sentinels
//!    instead of 1 so Frame `N-2` objects are released after Present `N` waits for Frame `N-2`.
//! 4. `[0x075e7640]` GPU breadcrumb ring (`0x02484204` / `0x02483e50`) expands 2x128B -> 4x128B.
//! 5. `[0x08759f70]` deferred view/image cleanup (`0x006991e0` / `0x033a3ee0`) expands 2x16B -> 4x16B.
//! 6. `BIG0 R1/R2` 6-sub-pool ring (`[0x077ae1d0]`, `[0x077ae280..94]`, `0x00cc8232`/`0x00cc8640`/
//!    `0x026784b0`/`0x05eb2480`) expands slot counts `(1,2,3,3,1,2) -> (1,3,4,4,1,3)` on a 6x4 table
//!    with 1.5x `R1`/`R2` arena headroom in `big0.rs`.
//! 7. `0x035ddb10` (`[0x0ab56020]` 2.12 MiB & `[0x0ab56068]` 240 KiB `DED_KIND_UP_UAV`) expands
//!    GPU buffer array from 2 -> 4 slots (`0x0025f7b0` natively rotates mod `[this+0x18]`).
//! 8. `sga::DynamicBuffer` (`0x024959d0` InitImpl) upgrades all 2-slot Render-only dynamic buffers
//!    (`flags & 2 == 0`) to 3 slots (`flags |= 2`, `buf[2]` & `srv[2]` already exist inline in every
//!    instance); Update-thread writes to 3-slot Update+Render dynamic buffers (`0x05121597`) wait
//!    on the oldest still-in-flight GPU fence (`Frame R-1`) only if not yet completed, eliminating
//!    `Update(R+2)` vs `GPU(R-1)` collisions without stalling Render Thread.
//! 9. All 8 `g_frame_counter` frame-lag-2 checks (`0x00122141`, `0x043c5403`, `0x025f1eae`,
//!    `0x026278ac`, `0x02627946`, `0x02a65af4`, `0x032be16e`, `0x032be727`) bump lag `2 -> 3`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use parking_lot::Mutex;

use crate::big0::exe_base;
use crate::safety;

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_FRAME_FENCE_RING_LEGACY: usize = 0x075d_db60;
const RVA_FRAME_FENCE_HEAD: usize = 0x075d_db74;
const RVA_FRAME_FENCE_TAIL: usize = 0x075d_db78;
const RVA_FENCE_WAIT_RAGE: usize = 0x04fb_0a50;

const RVA_G_FRAME_COUNTER: usize = 0x0a94_37ac;
const RVA_G_CUR_SWAPCHAIN_IDX: usize = 0x0a94_37b0;
const RVA_G_NUM_SWAPCHAIN_BUFS: usize = 0x0a94_37b4;
const RVA_G_INIT_SWAPCHAIN_BUFS: usize = 0x0a94_390c;

const RVA_DEF_REL_HEAD: usize = 0x075d_5b50;
const RVA_DEF_REL_RING: usize = 0x075d_5b60;
const RVA_DEF_REL_PUSH: usize = 0x00bf_b010;

const RVA_BREADCRUMB_RING_LEGACY: usize = 0x075e_7640;
const RVA_BREADCRUMB_FENCE_ARR: usize = 0x075e_6ef8;
const RVA_BREADCRUMB_ID_ARR: usize = 0x075e_7090;

const RVA_DEF_VIEW_SRC: usize = 0x0875_9f00;
const RVA_DEF_VIEW_RING_LEGACY: usize = 0x0875_9f70;
const RVA_DEF_VIEW_REL_HI: usize = 0x0069_9220;
const RVA_DEF_VIEW_REL_LO: usize = 0x0069_9250;

const RVA_BIG0_SRV: usize = 0x075d_f128;
const RVA_BIG0_R1_BASE_SRC: usize = 0x075d_f148;
const RVA_BIG0_R2_BASE_SRC: usize = 0x075d_f150;
const RVA_BIG0_R1_SZ_SRC: usize = 0x075d_f170;
const RVA_BIG0_R2_SZ_SRC: usize = 0x075d_f178;
const RVA_BIG0_R1_BASE_DST: usize = 0x077a_eb08;
const RVA_BIG0_R2_BASE_DST: usize = 0x077a_eb10;
const RVA_BIG0_R1_SZ_DST: usize = 0x077a_eb18;
const RVA_BIG0_R2_SZ_DST: usize = 0x077a_eb20;
const RVA_DESC_HEAP_BASE: usize = 0x0a94_3aa0;
const RVA_BIG0_SRV_DESC_IDX: usize = 0x08d7_ab7c;

const RVA_BIG0_SUBPOOL_TBL_LEGACY: usize = 0x077a_e1d0;
const RVA_BIG0_SUBPOOL_CAPS_LO: usize = 0x077a_e260; // 4 x u32
const RVA_BIG0_SUBPOOL_CAPS_HI: usize = 0x077a_e270; // 2 x u32
const RVA_BIG0_SUBPOOL_COUNTS: usize = 0x077a_e280; // 6 x u32
const RVA_BIG0_SUBPOOL_CUR_IDX: usize = 0x077a_e304; // 6 x u8
const RVA_BIG0_SUBPOOL_CUR_PTR: usize = 0x077a_e310; // 6 x u64
const RVA_BIG0_SUBPOOL_CURSORS_LO: usize = 0x077a_e340; // 4 x u64
const RVA_BIG0_SUBPOOL_CURSORS_HI: usize = 0x077a_e360; // 2 x u64

const RVA_UP_UAV_RESET: usize = 0x05ed_eca0;
const RVA_UP_UAV_GROW2: usize = 0x05d5_df30;
const RVA_RAGE_ALIGNED_ALLOC: usize = 0x04d9_c140;
const RVA_RAGE_HEAP_ALLOC: usize = 0x04f9_7130;
const RVA_UP_UAV_BUF_CTOR: usize = 0x035d_d8e0;

const RVA_UPDATE_FRAME_CTR: usize = 0x0abc_e29c;

static EXP_INFLIGHT_2: OnceLock<bool> = OnceLock::new();

#[inline]
pub fn exp_inflight_2() -> bool {
    *EXP_INFLIGHT_2.get_or_init(|| {
        let on = std::env::var("GTA6_EXP_INFLIGHT_2").is_ok_and(|v| v.trim() == "1");
        if on {
            safety::log_line(
                "FRAME_RING: GTA6_EXP_INFLIGHT_2=1 active (4-slot fence ring max_inflight=2, \
                 3-backbuffer swapchain, 2-sentinel deferred release, 4-slot breadcrumb/view rings, \
                 BIG0 R1/R2 1.5x (1,3,4,4,1,3), 4-slot UP_UAV ring, 3-slot DynamicBuffer + update fence guard, lag=3)",
            );
        }
        on
    })
}

#[inline]
pub fn frame_lag_min() -> u32 {
    if exp_inflight_2() { 3 } else { 2 }
}

// =============================================================================
// 1. 4-Slot Frame Fence Ring (`0x02474740`) + Input-Latency Queue Depth Telemetry
// =============================================================================

struct FrameFenceRing {
    ring: [u64; 4],
    head: u32,
    tail: u32,
}

impl FrameFenceRing {
    const fn new() -> Self {
        Self {
            ring: [u64::MAX; 4],
            head: 0,
            tail: 0,
        }
    }

    /// Pushes `fence` and returns `(fences_to_wait, in_flight_after_wait, oldest_still_inflight)`.
    /// `wait_thresh` is `2` for `max_inflight=1` (OFF) and `3` for `max_inflight=2` (ON).
    fn tick_step(&mut self, fence: u64, wait_thresh: u32) -> ([u64; 4], usize, u32, u64) {
        let slot = (self.tail & 3) as usize;
        self.ring[slot] = fence;
        self.tail = self.tail.wrapping_add(1);
        let mut in_flight = self.tail.wrapping_sub(self.head);
        let mut to_wait = [u64::MAX; 4];
        let mut wait_n = 0usize;
        while in_flight >= wait_thresh {
            let f = self.ring[(self.head & 3) as usize];
            if f != u64::MAX && wait_n < 4 {
                to_wait[wait_n] = f;
                wait_n += 1;
            }
            self.head = self.head.wrapping_add(1);
            in_flight -= 1;
        }
        let oldest = if in_flight >= 2 {
            self.ring[(self.head & 3) as usize]
        } else {
            u64::MAX
        };
        (to_wait, wait_n, in_flight, oldest)
    }
}

static FRAME_RING: Mutex<FrameFenceRing> = Mutex::new(FrameFenceRing::new());
static INFLIGHT_OLDEST_FENCE: AtomicU64 = AtomicU64::new(u64::MAX);

// Input-latency & sync telemetry (zero overhead relaxed atomics)
static TELEM_TICKS: AtomicU64 = AtomicU64::new(0);
static TELEM_WAITS: AtomicU64 = AtomicU64::new(0);
static TELEM_WAIT_NS: AtomicU64 = AtomicU64::new(0);
static TELEM_INFLIGHT_SUM: AtomicU64 = AtomicU64::new(0);
static TELEM_UPD_GUARDS: AtomicU64 = AtomicU64::new(0);
static TELEM_UPD_WAIT_NS: AtomicU64 = AtomicU64::new(0);

pub fn log_telemetry_summary(tag: &str) {
    let ticks = TELEM_TICKS.load(Ordering::Relaxed);
    if ticks == 0 {
        return;
    }
    let waits = TELEM_WAITS.load(Ordering::Relaxed);
    let wait_ms = TELEM_WAIT_NS.load(Ordering::Relaxed) as f64 / 1e6;
    let avg_inf = TELEM_INFLIGHT_SUM.load(Ordering::Relaxed) as f64 / ticks as f64;
    let avg_wait_ms = wait_ms / ticks as f64;
    let upd_g = TELEM_UPD_GUARDS.load(Ordering::Relaxed);
    let upd_ms = TELEM_UPD_WAIT_NS.load(Ordering::Relaxed) as f64 / 1e6;
    safety::log_line(&format!(
        "FRAME_RING_TELEM[{tag}]: exp_inflight_2={} ticks={ticks} avg_inflight_after_present={avg_inf:.3} \
         present_fence_waits={waits} wait_sum={wait_ms:.2}ms ({avg_wait_ms:.3}ms/f) \
         upd_dynbuf_guards={upd_g} upd_wait_sum={upd_ms:.2}ms ({:.3}ms/f)",
        u8::from(exp_inflight_2()),
        upd_ms / ticks as f64,
    ));
}

#[inline]
unsafe fn call_rage_fence_wait(fence: u64) {
    let wait_fn: extern "C" fn(u64, u8) =
        unsafe { std::mem::transmute(exe_base() + RVA_FENCE_WAIT_RAGE) };
    wait_fn(fence, 1);
}

/// Replaces `0x02474740` (`fence_and_slot_tick(fence: u64)`).
pub unsafe fn frame_fence_tick(fence: u64) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let inflight2 = exp_inflight_2();
    let wait_thresh: u32 = if inflight2 { 3 } else { 2 };

    let (to_wait, wait_n, in_flight_after, oldest, head_now, tail_now, legacy0, legacy1) = {
        let mut r = FRAME_RING.lock();
        let (tw, wn, inf, old) = r.tick_step(fence, wait_thresh);
        (tw, wn, inf, old, r.head, r.tail, r.ring[0], r.ring[1])
    };

    // Perform GPU waits outside the ring lock.
    if wait_n > 0 {
        let t0 = Instant::now();
        for &f in &to_wait[..wait_n] {
            unsafe { call_rage_fence_wait(f) };
        }
        let dt_ns = t0.elapsed().as_nanos() as u64;
        TELEM_WAITS.fetch_add(wait_n as u64, Ordering::Relaxed);
        TELEM_WAIT_NS.fetch_add(dt_ns, Ordering::Relaxed);
    }

    if fence != u64::MAX {
        let t = TELEM_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        TELEM_INFLIGHT_SUM.fetch_add(in_flight_after as u64, Ordering::Relaxed);
        if t % 600 == 0 && (inflight2 || crate::profile::enabled()) {
            log_telemetry_summary("TICK");
        }
    }

    if inflight2 {
        INFLIGHT_OLDEST_FENCE.store(oldest, Ordering::Release);
    }

    unsafe {
        // Mirror ring cursors & low slots back to RAGE globals for observability.
        let leg = (base + RVA_FRAME_FENCE_RING_LEGACY) as *mut u64;
        leg.write(legacy0);
        leg.add(1).write(legacy1);
        ((base + RVA_FRAME_FENCE_HEAD) as *mut u32).write(head_now);
        ((base + RVA_FRAME_FENCE_TAIL) as *mut u32).write(tail_now);

        // Advance `g_frame_counter` and `g_cur_swapchain_idx` (`0x024747c0..0x024747e5`).
        let fc_ptr = (base + RVA_G_FRAME_COUNTER) as *mut u32;
        fc_ptr.write(fc_ptr.read().wrapping_add(1));

        let idx_ptr = (base + RVA_G_CUR_SWAPCHAIN_IDX) as *mut u32;
        let num_bufs = ((base + RVA_G_NUM_SWAPCHAIN_BUFS) as *const u32).read();
        let next_idx = idx_ptr.read().wrapping_add(1);
        idx_ptr.write(if next_idx == num_bufs { 0 } else { next_idx });

        // Drain one NULL-delimited batch from `[0x075d5b60]` (`0x024747e6..0x02474824`).
        let head_ptr = (base + RVA_DEF_REL_HEAD) as *mut u32;
        let ring_ptr = (base + RVA_DEF_REL_RING) as *const *mut c_void;
        let mut h = head_ptr.read().wrapping_add(1) & 0xfff;
        head_ptr.write(h);
        loop {
            let obj = ring_ptr.add(h as usize).read();
            if obj.is_null() {
                break;
            }
            let vtbl = *(obj as *const *const usize);
            let rel_fn: extern "C" fn(*mut c_void) = std::mem::transmute(*vtbl.add(1));
            rel_fn(obj);
            h = head_ptr.read().wrapping_add(1) & 0xfff;
            head_ptr.write(h);
        }

        // Push NULL delimiter for the current frame (`0x0247482e: jmp 0x00bfb010(0)`).
        let push_fn: extern "C" fn(*mut c_void) =
            std::mem::transmute(base + RVA_DEF_REL_PUSH);
        push_fn(std::ptr::null_mut());
    }
}

// =============================================================================
// 2. Swapchain / Backbuffer Count (`0x022435f2`) & Deferred Release Init (`0x0247b4c8`)
// =============================================================================

/// Replaces `0x022435f2..0x02243602`: writes `[0x0a94390c]` = `3` when `INFLIGHT_2=1`,
/// or vanilla `(flag_byte | 2)` when OFF.
pub unsafe fn swapchain_buf_count(flag_byte: u32) -> u32 {
    let cnt = if exp_inflight_2() {
        3
    } else {
        (flag_byte & 0xff) | 2
    };
    let base = exe_base();
    if base != 0 {
        unsafe { ((base + RVA_G_INIT_SWAPCHAIN_BUFS) as *mut u32).write(cnt) };
    }
    cnt
}

/// Replaces `call 0x00bfb010(0)` at `0x0247b4c8`: pushes 2 NULL sentinels when `INFLIGHT_2=1`
/// so deferred COM/RAGE releases lag by 2 frames instead of 1; pushes 1 sentinel when OFF.
pub unsafe fn deferred_rel_init_sentinel(ptr: *mut c_void) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let push_fn: extern "C" fn(*mut c_void) =
            std::mem::transmute(base + RVA_DEF_REL_PUSH);
        push_fn(ptr);
        if exp_inflight_2() && ptr.is_null() {
            push_fn(std::ptr::null_mut());
        }
    }
}

// =============================================================================
// 3. GPU Breadcrumb Ring (`0x075e7640`, 2x128B -> 4x128B)
// =============================================================================

#[repr(align(32))]
struct BreadcrumbRing {
    slots: [[u8; 128]; 4],
}

static mut BREADCRUMB_RING: BreadcrumbRing = BreadcrumbRing {
    slots: [[0xff; 128]; 4],
};

/// Replaces `0x02484204..0x02484232`: clears the 128-byte slot for `frame_val` to `0xFF`
/// and returns its pointer (stored into `[0x075e6ef0]` by `0x02484239`).
pub unsafe fn breadcrumb_clear(frame_val: u32) -> *mut u8 {
    let dst = if exp_inflight_2() {
        let slot = (frame_val & 3) as usize;
        unsafe { (&raw mut BREADCRUMB_RING.slots[slot]).cast::<u8>() }
    } else {
        let slot = (frame_val & 1) as usize;
        ((exe_base() + RVA_BREADCRUMB_RING_LEGACY) + (slot << 7)) as *mut u8
    };
    unsafe { std::ptr::write_bytes(dst, 0xff, 128) };
    dst
}

/// Replaces `0x02483e50`: looks up the first incomplete GPU breadcrumb marker for `checkpoint_val`.
pub unsafe fn breadcrumb_query(checkpoint_val: u32) -> u32 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let slot_ptr: *const u8 = if exp_inflight_2() {
        let slot = (checkpoint_val & 3) as usize;
        unsafe { (&raw const BREADCRUMB_RING.slots[slot]).cast::<u8>() }
    } else {
        let slot = (checkpoint_val & 1) as usize;
        ((base + RVA_BREADCRUMB_RING_LEGACY) + (slot << 7)) as *const u8
    };
    unsafe {
        let fence_arr = ((base + RVA_BREADCRUMB_FENCE_ARR) as *const *const u64).read();
        let id_arr = (base + RVA_BREADCRUMB_ID_ARR) as *const u32;
        let target = checkpoint_val as u64;
        for i in 0..128usize {
            let idx = slot_ptr.add(i).read() as i8;
            if idx < 0 {
                return 0;
            }
            let r9 = idx as usize;
            if fence_arr.add(r9).read() != target {
                return id_arr.add(r9).read();
            }
        }
    }
    0
}

// =============================================================================
// 4. Deferred View/Image Cleanup Ring (`0x08759f70`, 2x16B -> 4x16B)
// =============================================================================

static mut DEFERRED_VIEW_RING: [[u64; 2]; 4] = [[0; 2]; 4];

#[inline]
unsafe fn deferred_view_slot_ptr(fc: u32) -> *mut u64 {
    if exp_inflight_2() {
        let slot = (fc & 3) as usize;
        unsafe { (&raw mut DEFERRED_VIEW_RING[slot]).cast::<u64>() }
    } else {
        let slot = (fc & 1) as usize;
        ((exe_base() + RVA_DEF_VIEW_RING_LEGACY) + (slot << 4)) as *mut u64
    }
}

/// Replaces `0x006991e0`: drains the `[lo, hi]` deferred GPU view/image pair for the current slot.
pub unsafe fn deferred_view_drain() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let fc = ((base + RVA_G_FRAME_COUNTER) as *const u32).read();
        let slot = deferred_view_slot_ptr(fc);
        let rel_hi: extern "C" fn(*mut u64) = std::mem::transmute(base + RVA_DEF_VIEW_REL_HI);
        let rel_lo: extern "C" fn(*mut u64) = std::mem::transmute(base + RVA_DEF_VIEW_REL_LO);
        rel_hi(slot.add(1));
        rel_lo(slot);
    }
}

/// Replaces `0x033a3ee0`: moves 16 bytes from `[0x08759f00]` into the current deferred-view slot.
pub unsafe fn deferred_view_write() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let src = (base + RVA_DEF_VIEW_SRC) as *mut u64;
        let v0 = src.read();
        let v1 = src.add(1).read();
        let fc = ((base + RVA_G_FRAME_COUNTER) as *const u32).read();
        let slot = deferred_view_slot_ptr(fc);
        slot.write(v0);
        slot.add(1).write(v1);
        src.write(0);
        src.add(1).write(0);
    }
}

// =============================================================================
// 5. BIG0 R1/R2 6-Sub-Pool Ring (`(1,2,3,3,1,2)` -> `(1,3,4,4,1,3)` on 6x4 table)
// =============================================================================

static mut BIG0_SUBPOOL_SLOTS: [[u64; 4]; 6] = [[0; 4]; 6];

/// Replaces `0x05eb2480`: publishes real `big0::state()` R1/R2 base & size into `[0x077aeb08..20]`
/// (ensuring 1.5x expanded sizes under `INFLIGHT_2=1` are never clobbered by `0x05c5ffdf`).
pub unsafe fn big0_publish_r1r2() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let (r1_base, r1_sz, r2_base, r2_sz) = if let Some(s) = crate::big0::state() {
            (s.r1_cpu_base, s.r1_sz, s.r2_cpu_base, s.r2_sz)
        } else {
            (
                ((base + RVA_BIG0_R1_BASE_SRC) as *const u64).read(),
                ((base + RVA_BIG0_R1_SZ_SRC) as *const u64).read(),
                ((base + RVA_BIG0_R2_BASE_SRC) as *const u64).read(),
                ((base + RVA_BIG0_R2_SZ_SRC) as *const u64).read(),
            )
        };
        ((base + RVA_BIG0_R1_BASE_DST) as *mut u64).write(r1_base);
        ((base + RVA_BIG0_R1_SZ_DST) as *mut u64).write(r1_sz);
        ((base + RVA_BIG0_R2_BASE_DST) as *mut u64).write(r2_base);
        ((base + RVA_BIG0_R2_SZ_DST) as *mut u64).write(r2_sz);

        let big0_srv = ((base + RVA_BIG0_SRV) as *const *const u64).read();
        let desc_ptr = big0_srv.add(3).read(); // [rax + 0x18]
        let heap_base = ((base + RVA_DESC_HEAP_BASE) as *const u64).read();
        let desc_idx = (desc_ptr.wrapping_sub(heap_base) >> 5) as u32;
        ((base + RVA_BIG0_SRV_DESC_IDX) as *mut u32).write(desc_idx);
    }
}

/// Replaces `0x00cc8232..0x00cc8241`: writes `[0x077ae280..94]` slot counts:
/// `(1, 3, 4, 4, 1, 3)` when `INFLIGHT_2=1`, or vanilla `(1, 2, 3, 3, 1, 2)` when OFF.
pub unsafe fn big0_subpool_init_counts() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let counts: [u32; 6] = if exp_inflight_2() {
        [1, 3, 4, 4, 1, 3]
    } else {
        [1, 2, 3, 3, 1, 2]
    };
    unsafe {
        let dst = (base + RVA_BIG0_SUBPOOL_COUNTS) as *mut u32;
        for (i, &c) in counts.iter().enumerate() {
            dst.add(i).write(c);
        }
        BIG0_SUBPOOL_SLOTS = [[0; 4]; 6];
    }
}

/// Replaces `0x00cc8640..0x00cc865d`: writes all `count` (1..=4) slot pointers for `subpool`
/// into `BIG0_SUBPOOL_SLOTS[subpool]` (and the first `min(count, 3)` into legacy `legacy_dst`),
/// returning the updated offset `r13`.
pub unsafe fn big0_subpool_write_slots(
    subpool: u64,
    arena_base: u64,
    start_off: u64,
    stride: u64,
    count: u64,
    legacy_dst: *mut u64,
) -> u64 {
    let base = exe_base();
    unsafe {
        // Ensure sub-pool 0 slot 0 (initialized earlier at `0x00cc826a`) is mirrored.
        if base != 0 {
            BIG0_SUBPOOL_SLOTS[0][0] = ((base + RVA_BIG0_SUBPOOL_TBL_LEGACY) as *const u64).read();
        }
        let sp = subpool as usize;
        let mut off = start_off;
        for i in 0..(count as usize) {
            let ptr = arena_base.wrapping_add(off);
            if sp < 6 && i < 4 {
                BIG0_SUBPOOL_SLOTS[sp][i] = ptr;
            }
            if !legacy_dst.is_null() && i < 3 {
                legacy_dst.add(i).write(ptr);
            }
            off = off.wrapping_add(stride);
        }
        off
    }
}

/// Replaces `0x026784b0..0x026785db` (`BIG0_R1R2_Flip`): rotates all 6 sub-pools modulo
/// `[0x077ae280..94]`, updates `[0x077ae310..38]`, and resets `[0x077ae340..6f]` cursors.
pub unsafe fn big0_r1r2_flip() {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let use_6x4 = exp_inflight_2();
    unsafe {
        let counts = (base + RVA_BIG0_SUBPOOL_COUNTS) as *const u32;
        let cur_idx = (base + RVA_BIG0_SUBPOOL_CUR_IDX) as *mut u8;
        let cur_ptr = (base + RVA_BIG0_SUBPOOL_CUR_PTR) as *mut u64;
        let legacy_tbl = (base + RVA_BIG0_SUBPOOL_TBL_LEGACY) as *const u64;

        if use_6x4 && BIG0_SUBPOOL_SLOTS[0][0] == 0 {
            BIG0_SUBPOOL_SLOTS[0][0] = legacy_tbl.read();
        }

        for k in 0..6usize {
            let cnt = counts.add(k).read().max(1);
            let next = ((cur_idx.add(k).read() as u32).wrapping_add(1)) % cnt;
            cur_idx.add(k).write(next as u8);
            let ptr = if use_6x4 && (next as usize) < 4 {
                BIG0_SUBPOOL_SLOTS[k][next as usize]
            } else {
                legacy_tbl.add(k * 3 + next as usize).read()
            };
            cur_ptr.add(k).write(ptr);
        }

        // Reset alloc cursors (`[0x077ae340..5f]` and `[0x077ae360..6f]`) to `(cap << 32) | 0`.
        let caps_lo = (base + RVA_BIG0_SUBPOOL_CAPS_LO) as *const u32;
        let curs_lo = (base + RVA_BIG0_SUBPOOL_CURSORS_LO) as *mut u64;
        for i in 0..4usize {
            curs_lo.add(i).write((caps_lo.add(i).read() as u64) << 32);
        }
        let caps_hi = (base + RVA_BIG0_SUBPOOL_CAPS_HI) as *const u32;
        let curs_hi = (base + RVA_BIG0_SUBPOOL_CURSORS_HI) as *mut u64;
        for i in 0..2usize {
            curs_hi.add(i).write((caps_hi.add(i).read() as u64) << 32);
        }
    }
}

// =============================================================================
// 6. `0x035ddb10` (`[0x0ab56020]` & `[0x0ab56068]` `DED_KIND_UP_UAV` Ring, 2 -> 4 GPU slots)
// =============================================================================

/// Replaces `0x035ddb10`: keeps 2 CPU objects in `[this+0x00]`, allocates 4 GPU buffers into
/// `[this+0x10]` when `INFLIGHT_2=1` (2 when OFF). `0x0025f7b0` natively rotates mod `[this+0x18]`.
pub unsafe fn up_uav_ring_init(
    this: *mut u8,
    a: u32,
    b: u32,
    c: u32,
    cpu_pair: *const u64,
) {
    let base = exe_base();
    if base == 0 || this.is_null() {
        return;
    }
    unsafe {
        let reset_fn: extern "C" fn(*mut u8) = std::mem::transmute(base + RVA_UP_UAV_RESET);
        let grow2_fn: extern "C" fn(*mut u8, u32) = std::mem::transmute(base + RVA_UP_UAV_GROW2);
        let aligned_alloc: extern "C" fn(u32, u32) -> *mut u64 =
            std::mem::transmute(base + RVA_RAGE_ALIGNED_ALLOC);
        let heap_alloc: extern "C" fn(u32) -> *mut u8 =
            std::mem::transmute(base + RVA_RAGE_HEAP_ALLOC);
        let buf_ctor: extern "C" fn(*mut u8, u32, u32, u32) =
            std::mem::transmute(base + RVA_UP_UAV_BUF_CTOR);

        reset_fn(this);

        // CPU array `[this + 0x00]`, count `[this + 0x08]`, cap `[this + 0x0a]` (exact vanilla: 2).
        if *(this.add(0x0a) as *const u16) <= 1 {
            let cur_len = *(this.add(0x08) as *const u16) as u32;
            grow2_fn(this, cur_len);
        }
        let cpu_len = *(this.add(0x08) as *const u16) as usize;
        let cpu_arr = *(this as *const *mut u64);
        cpu_arr.add(cpu_len).write(cpu_pair.read());
        cpu_arr.add(cpu_len + 1).write(cpu_pair.add(1).read());
        *(this.add(0x08) as *mut u16) = (cpu_len + 2) as u16;

        // GPU buffer array `[this + 0x10]`, count `[this + 0x18]`, cap `[this + 0x1a]`.
        let n_gpu: usize = if exp_inflight_2() { 4 } else { 2 };
        let gpu_cap = *(this.add(0x1a) as *const u16) as usize;
        if gpu_cap < n_gpu {
            if n_gpu == 2 {
                let cur_len = *(this.add(0x18) as *const u16) as u32;
                grow2_fn(this.add(0x10), cur_len);
            } else {
                let arr = aligned_alloc(8, (n_gpu * 8) as u32);
                *(this.add(0x10) as *mut *mut u64) = arr;
                *(this.add(0x1a) as *mut u16) = n_gpu as u16;
            }
        }
        for _ in 0..n_gpu {
            let obj = heap_alloc(0x48);
            if !obj.is_null() {
                buf_ctor(obj, a, b, c);
            }
            let cur_len = *(this.add(0x18) as *const u16) as usize;
            let gpu_arr = *(this.add(0x10) as *const *mut u64);
            gpu_arr.add(cur_len).write(obj as u64);
            *(this.add(0x18) as *mut u16) = (cur_len + 1) as u16;
        }

        // Initial ring indices (`0x035ddbd7..0x035ddbe5`): `[+0x20]=0, [+0x24]=1, [+0x28]=0, [+0x2c]=1`.
        *(this.add(0x20) as *mut u32) = 0;
        *(this.add(0x24) as *mut u32) = 1;
        *(this.add(0x28) as *mut u32) = 0;
        *(this.add(0x2c) as *mut u32) = 1;
    }
}

// =============================================================================
// 7. `sga::DynamicBuffer` (`0x024959dd` 2->3 slot upgrade & `0x05121597` Update fence guard)
// =============================================================================

/// Called at `0x024959dd`: upgrades 2-slot `DynamicBuffer` (`flags & 2 == 0`) to 3 slots
/// (`flags |= 2`) when `INFLIGHT_2=1`; returns `flags` untouched when OFF.
#[inline]
pub fn dynbuf_adjust_flags(flags: u32) -> u32 {
    if exp_inflight_2() { flags | 2 } else { flags }
}

thread_local! {
    /// Set by `dynbuf_update_fence_guard` (Update-thread branch `0x05121597` of
    /// `sga::DynamicBuffer::Map`) immediately before `sga::Buffer::Map` (`0x05121690`), so
    /// `buffer::res_map` knows with 100% precision that a `BufClass::StagedDefault` buffer is
    /// written 1 frame ahead on the Update thread (consumed at `Present #(prev + 2)`).
    static TLS_UPDATE_DYNBUF_MAP_HINT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Consumes the one-shot TLS hint set by `dynbuf_update_fence_guard` right before `res_map`.
#[inline]
pub(crate) fn take_update_thread_dynbuf_map_hint() -> bool {
    TLS_UPDATE_DYNBUF_MAP_HINT.with(|c| c.replace(false))
}

/// Called ONLY on the Update Thread path (`0x05121597`) of `sga::DynamicBuffer::Map` (`0x05121550`):
/// when `INFLIGHT_2=1`, ensures GPU Frame `R-1` (slot `(R-1)%3 == (R+2)%3`) has completed before
/// Update writes to its 3-slot `DynamicBuffer`, then returns `&[0x0abce29c]`.
pub unsafe fn dynbuf_update_fence_guard() -> *const u32 {
    TLS_UPDATE_DYNBUF_MAP_HINT.with(|c| c.set(true));
    if exp_inflight_2() {
        let oldest = INFLIGHT_OLDEST_FENCE.swap(u64::MAX, Ordering::AcqRel);
        if oldest != u64::MAX {
            let t0 = Instant::now();
            unsafe { call_rage_fence_wait(oldest) };
            let dt_ns = t0.elapsed().as_nanos() as u64;
            TELEM_UPD_GUARDS.fetch_add(1, Ordering::Relaxed);
            TELEM_UPD_WAIT_NS.fetch_add(dt_ns, Ordering::Relaxed);
        }
    }
    (exe_base() + RVA_UPDATE_FRAME_CTR) as *const u32
}

// =============================================================================
// 8. `g_frame_counter` Frame-Lag-2 -> Frame-Lag-3 Helpers (8 sites)
// =============================================================================

#[inline]
pub unsafe fn frame_counter_plus_lag() -> u32 {
    let fc = unsafe { ((exe_base() + RVA_G_FRAME_COUNTER) as *const u32).read() };
    fc.wrapping_add(frame_lag_min())
}

#[inline]
pub fn add_frame_lag(frame: u32) -> u32 {
    frame.wrapping_add(frame_lag_min())
}

#[inline]
pub unsafe fn frame_elapsed_ge_lag(stamp: u32) -> u32 {
    let fc = unsafe { ((exe_base() + RVA_G_FRAME_COUNTER) as *const u32).read() };
    u32::from(fc.wrapping_sub(stamp) >= frame_lag_min())
}

/// Returns `((ge_lag as u64) << 32) | (fc as u64)`.
#[inline]
pub unsafe fn frame_elapsed_rva_ge_lag(stamp_rva: u32) -> u64 {
    let base = exe_base();
    let fc = unsafe { ((base + RVA_G_FRAME_COUNTER) as *const u32).read() };
    let stamp = unsafe { ((base + stamp_rva as usize) as *const u32).read() };
    let ge = u64::from(fc.wrapping_sub(stamp) >= frame_lag_min());
    (ge << 32) | (fc as u64)
}

#[inline]
pub unsafe fn frame_elapsed_rva_ge_lag_signed(stamp_rva: u32) -> u32 {
    let base = exe_base();
    let fc = unsafe { ((base + RVA_G_FRAME_COUNTER) as *const u32).read() } as u64 as i64;
    let stamp = unsafe { ((base + stamp_rva as usize) as *const u32).read() } as u64 as i64;
    u32::from(fc.wrapping_sub(stamp) >= frame_lag_min() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_ring_off_matches_vanilla_max_inflight_1() {
        let mut r = FrameFenceRing::new();
        // Frame 0: push 10 -> in_flight=1 < 2 -> no wait
        let (tw, wn, inf, old) = r.tick_step(10, 2);
        assert_eq!((wn, inf, old), (0, 1, u64::MAX));
        assert_eq!(tw[0], u64::MAX);
        // Frame 1: push 20 -> in_flight=2 >= 2 -> waits for 10, leaves 1 in-flight
        let (tw, wn, inf, old) = r.tick_step(20, 2);
        assert_eq!((wn, tw[0], inf, old), (1, 10, 1, u64::MAX));
        // Frame 2: push 30 -> waits for 20
        let (tw, wn, inf, old) = r.tick_step(30, 2);
        assert_eq!((wn, tw[0], inf, old), (1, 20, 1, u64::MAX));
        // Flush-all (2 calls with u64::MAX) drains 30 without hanging
        let (tw, wn, inf, _) = r.tick_step(u64::MAX, 2);
        assert_eq!((wn, tw[0], inf), (1, 30, 1));
        let (_, wn, inf, _) = r.tick_step(u64::MAX, 2);
        assert_eq!((wn, inf), (0, 1));
    }

    #[test]
    fn fence_ring_on_tracks_max_inflight_2_and_oldest_fence() {
        let mut r = FrameFenceRing::new();
        // Frame 0: push 10 -> in_flight=1 < 3 -> no wait, no oldest collision yet
        let (_, wn, inf, old) = r.tick_step(10, 3);
        assert_eq!((wn, inf, old), (0, 1, u64::MAX));
        // Frame 1: push 20 -> in_flight=2 < 3 -> no wait, oldest=10 (Frame 0)
        let (_, wn, inf, old) = r.tick_step(20, 3);
        assert_eq!((wn, inf, old), (0, 2, 10));
        // Frame 2: push 30 -> in_flight=3 >= 3 -> waits for 10, leaves [20, 30], oldest=20
        let (tw, wn, inf, old) = r.tick_step(30, 3);
        assert_eq!((wn, tw[0], inf, old), (1, 10, 2, 20));
        // Frame 3: push 40 -> waits for 20, leaves [30, 40], oldest=30
        let (tw, wn, inf, old) = r.tick_step(40, 3);
        assert_eq!((wn, tw[0], inf, old), (1, 20, 2, 30));
        // Frame 4: push 50 -> wraps 4-slot ring cleanly, waits for 30, oldest=40
        let (tw, wn, inf, old) = r.tick_step(50, 3);
        assert_eq!((wn, tw[0], inf, old), (1, 30, 2, 40));
        // Flush-all (3 calls with u64::MAX matching [0x0a9437b4]=3) drains 40 and 50 cleanly
        let (tw, wn, inf, old) = r.tick_step(u64::MAX, 3);
        assert_eq!((wn, tw[0], inf, old), (1, 40, 2, 50));
        let (tw, wn, inf, old) = r.tick_step(u64::MAX, 3);
        assert_eq!((wn, tw[0], inf, old), (1, 50, 2, u64::MAX));
        let (_, wn, inf, old) = r.tick_step(u64::MAX, 3);
        assert_eq!((wn, inf, old), (0, 2, u64::MAX));
    }
}
