//! Low-overhead per-frame frame-time recorder and `> 50 ms` stutter breakdown diagnostics.
//!
//! Controlled by environment variable `GTA6_STUTTER_LOG=1` (**default OFF in code**; optional
//! threshold override `GTA6_STUTTER_MS`, default `50.0` ms).
//! - When OFF: `enabled()` is a single relaxed `AtomicU8` load + compare (`0` syscalls, `0` locks,
//!   `0` allocations).
//! - When ON:
//!   1. Appends every frame's exact QPC duration to `<build_dir>/stutter_frame_times.tsv` via a
//!      `64 KiB` `BufWriter` (flushed every 120 frames, on every stutter frame, and on exit).
//!   2. Accumulates per-frame lock-free `AtomicU64` counters across all 7 subsystems:
//!      new textures (`tex_cooked` + `sga::Image`), descriptors, foreground PSO fresh compile vs
//!      disk library load, render-thread file reads & decompression (+ background streaming I/O),
//!      `ExecuteCommandLists`, `Present` (`bb_wait` / `blit_exec` / `dxgi_present`), and CPU
//!      waiting on GPU fences (`fence_wait_rage`, `wait_queue_fence`, `wait_queue_slot`,
//!      `AsyncTexPipe::wait_fence`, plus 60 Hz frame-pacing sleep).
//!   3. Whenever a single frame exceeds `threshold_ms` (`50.0 ms`), logs `STUTTER_FRAME #N` with
//!      the full 7-way time breakdown and immediately emits `MEM_BREAKDOWN [STUTTER_50MS]`
//!      (`GTA6_MEM_STATS` per-source process/VRAM memory accounting).

use parking_lot::Mutex;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use crate::{mem_stats, safety};

unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
}

const STATE_UNINIT: u8 = 0;
const STATE_OFF: u8 = 1;
const STATE_ON: u8 = 2;

static STUTTER_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static DIAG_DEEP_STATE: AtomicU8 = AtomicU8::new(STATE_UNINIT);
static RENDER_TID: AtomicU32 = AtomicU32::new(0);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static RT_EXEC_TID: AtomicU32 = AtomicU32::new(0);
static SUB_TID: AtomicU32 = AtomicU32::new(0);

#[cold]
#[inline(never)]
fn init_diag_deep() -> bool {
    let on = std::env::var("GTA6_DIAG_STUTTER_DEEP")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
    DIAG_DEEP_STATE.store(if on { STATE_ON } else { STATE_OFF }, Ordering::Relaxed);
    on
}

/// Opt-in deep stutter diagnostic (`GTA6_DIAG_STUTTER_DEEP=1`, default OFF).
#[inline(always)]
pub fn diag_deep_enabled() -> bool {
    match DIAG_DEEP_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => init_diag_deep(),
    }
}

pub const DEV_MAIN_SYNC_IN: u16 = 1;
pub const DEV_MAIN_SYNC_OUT: u16 = 2;
pub const DEV_RT_EXEC_IN: u16 = 3;
pub const DEV_RT_EXEC_OUT: u16 = 4;
pub const DEV_FENCE_WAIT_IN: u16 = 5;
pub const DEV_FENCE_WAIT_OUT: u16 = 6;
pub const DEV_SUB_EXEC: u16 = 7;
pub const DEV_PRES_IN: u16 = 8;
pub const DEV_PRES_OUT: u16 = 9;
pub const DEV_WAIT_QSLOT_IN: u16 = 10;
pub const DEV_WAIT_QSLOT_OUT: u16 = 11;
pub const DEV_TEX_SLOW: u16 = 12;
pub const DEV_SUB_SIG: u16 = 13;

struct DeepRingEntry {
    qpc: AtomicU64,
    tid_ev: AtomicU64,
    a0: AtomicU64,
    a1: AtomicU64,
}

const DEEP_RING_LEN: usize = 2048;
static DEEP_RING: OnceLock<Box<[DeepRingEntry]>> = OnceLock::new();
static DEEP_RING_CUR: AtomicU64 = AtomicU64::new(0);
static DEEP_DUMP_CNT: AtomicU64 = AtomicU64::new(0);

// Per-frame deep texture & fence sub-counters (active only when `GTA6_DIAG_STUTTER_DEEP=1`)
static D_SP_CNT: AtomicU64 = AtomicU64::new(0);
static D_SP_RES_US: AtomicU64 = AtomicU64::new(0);
static D_SP_ALLOC_US: AtomicU64 = AtomicU64::new(0);
static D_SP_MAP_US: AtomicU64 = AtomicU64::new(0);
static D_SP_STAGE_US: AtomicU64 = AtomicU64::new(0);
static D_PL_CNT: AtomicU64 = AtomicU64::new(0);
static D_PL_RES_US: AtomicU64 = AtomicU64::new(0);
static D_PL_STAGE_US: AtomicU64 = AtomicU64::new(0);
static D_PL_SUB_US: AtomicU64 = AtomicU64::new(0);
static D_PL_BYTES: AtomicU64 = AtomicU64::new(0);
static D_TEX_FIRST_TID: AtomicU32 = AtomicU32::new(0);
static D_TEX_OTHER_TID_CNT: AtomicU64 = AtomicU64::new(0);
static D_FENCE_CALL_CNT: AtomicU64 = AtomicU64::new(0);
static D_FENCE_BLOCK_CNT: AtomicU64 = AtomicU64::new(0);
static D_FENCE_CALL_TIDS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn note_main_tid() {
    if diag_deep_enabled() {
        MAIN_TID.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn note_rt_exec_tid() {
    if diag_deep_enabled() {
        RT_EXEC_TID.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn note_sub_tid() {
    if diag_deep_enabled() {
        SUB_TID.store(cur_tid(), Ordering::Relaxed);
    }
}

#[inline]
pub fn deep_event(ev: u16, a0: u64, a1: u64) {
    if !diag_deep_enabled() {
        return;
    }
    let ring = DEEP_RING.get_or_init(|| {
        (0..DEEP_RING_LEN)
            .map(|_| DeepRingEntry {
                qpc: AtomicU64::new(0),
                tid_ev: AtomicU64::new(0),
                a0: AtomicU64::new(0),
                a1: AtomicU64::new(0),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    let idx = (DEEP_RING_CUR.fetch_add(1, Ordering::Relaxed) as usize) & (DEEP_RING_LEN - 1);
    let qpc = crate::present::qpc_now_raw();
    let tid = cur_tid() as u64;
    let slot = &ring[idx];
    slot.a0.store(a0, Ordering::Relaxed);
    slot.a1.store(a1, Ordering::Relaxed);
    slot.tid_ev.store((tid << 16) | (ev as u64), Ordering::Relaxed);
    slot.qpc.store(qpc, Ordering::Release);
}

#[inline]
pub fn deep_note_fence_call(blocked: bool) {
    if !diag_deep_enabled() {
        return;
    }
    D_FENCE_CALL_CNT.fetch_add(1, Ordering::Relaxed);
    if blocked {
        D_FENCE_BLOCK_CNT.fetch_add(1, Ordering::Relaxed);
    }
    let tid = cur_tid();
    let bit = if tid == MAIN_TID.load(Ordering::Relaxed) {
        1u64
    } else if tid == RT_EXEC_TID.load(Ordering::Relaxed) {
        2u64
    } else if tid == SUB_TID.load(Ordering::Relaxed) {
        4u64
    } else {
        8u64
    };
    D_FENCE_CALL_TIDS.fetch_or(bit, Ordering::Relaxed);
}

#[inline]
pub fn deep_note_sparse_tex(res_us: u64, alloc_us: u64, map_us: u64, stage_us: u64) {
    if !diag_deep_enabled() {
        return;
    }
    D_SP_CNT.fetch_add(1, Ordering::Relaxed);
    D_SP_RES_US.fetch_add(res_us, Ordering::Relaxed);
    D_SP_ALLOC_US.fetch_add(alloc_us, Ordering::Relaxed);
    D_SP_MAP_US.fetch_add(map_us, Ordering::Relaxed);
    D_SP_STAGE_US.fetch_add(stage_us, Ordering::Relaxed);
    let tid = cur_tid();
    let prev = D_TEX_FIRST_TID.compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed);
    if let Err(first) = prev && first != tid {
        D_TEX_OTHER_TID_CNT.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn deep_note_placed_tex(res_us: u64, stage_us: u64, sub_us: u64, bytes: u64) {
    if !diag_deep_enabled() {
        return;
    }
    D_PL_CNT.fetch_add(1, Ordering::Relaxed);
    D_PL_RES_US.fetch_add(res_us, Ordering::Relaxed);
    D_PL_STAGE_US.fetch_add(stage_us, Ordering::Relaxed);
    D_PL_SUB_US.fetch_add(sub_us, Ordering::Relaxed);
    D_PL_BYTES.fetch_add(bytes, Ordering::Relaxed);
    let tid = cur_tid();
    let prev = D_TEX_FIRST_TID.compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed);
    if let Err(first) = prev && first != tid {
        D_TEX_OTHER_TID_CNT.fetch_add(1, Ordering::Relaxed);
    }
}

fn deep_tid_tag(tid: u32) -> &'static str {
    if tid != 0 && tid == MAIN_TID.load(Ordering::Relaxed) {
        "MAIN"
    } else if tid != 0 && tid == RT_EXEC_TID.load(Ordering::Relaxed) {
        "RT  "
    } else if tid != 0 && tid == SUB_TID.load(Ordering::Relaxed) {
        "SUB "
    } else {
        "WRK "
    }
}

fn deep_ev_name(ev: u16) -> &'static str {
    match ev {
        DEV_MAIN_SYNC_IN => "MAIN_SYNC_IN",
        DEV_MAIN_SYNC_OUT => "MAIN_SYNC_OUT",
        DEV_RT_EXEC_IN => "RT_EXEC_IN",
        DEV_RT_EXEC_OUT => "RT_EXEC_OUT",
        DEV_FENCE_WAIT_IN => "FENCE_WAIT_IN",
        DEV_FENCE_WAIT_OUT => "FENCE_WAIT_OUT",
        DEV_SUB_EXEC => "SUB_EXEC",
        DEV_PRES_IN => "PRES_IN",
        DEV_PRES_OUT => "PRES_OUT",
        DEV_WAIT_QSLOT_IN => "WAIT_QSLOT_IN",
        DEV_WAIT_QSLOT_OUT => "WAIT_QSLOT_OUT",
        DEV_TEX_SLOW => "TEX_SLOW",
        DEV_SUB_SIG => "SUB_SIG",
        _ => "EV",
    }
}

fn deep_on_frame(frame: u64, t_anc: f64, frame_ms: f64, new_ck_cnt: u64, new_ck_us: u64) {
    if !diag_deep_enabled() {
        return;
    }
    let sp_cnt = D_SP_CNT.swap(0, Ordering::Relaxed);
    let sp_res = D_SP_RES_US.swap(0, Ordering::Relaxed);
    let sp_alloc = D_SP_ALLOC_US.swap(0, Ordering::Relaxed);
    let sp_map = D_SP_MAP_US.swap(0, Ordering::Relaxed);
    let sp_stg = D_SP_STAGE_US.swap(0, Ordering::Relaxed);
    let pl_cnt = D_PL_CNT.swap(0, Ordering::Relaxed);
    let pl_res = D_PL_RES_US.swap(0, Ordering::Relaxed);
    let pl_stg = D_PL_STAGE_US.swap(0, Ordering::Relaxed);
    let pl_sub = D_PL_SUB_US.swap(0, Ordering::Relaxed);
    let pl_bytes = D_PL_BYTES.swap(0, Ordering::Relaxed);
    let first_tid = D_TEX_FIRST_TID.swap(0, Ordering::Relaxed);
    let oth_tids = D_TEX_OTHER_TID_CNT.swap(0, Ordering::Relaxed);
    let fnc_calls = D_FENCE_CALL_CNT.swap(0, Ordering::Relaxed);
    let fnc_blks = D_FENCE_BLOCK_CNT.swap(0, Ordering::Relaxed);
    let fnc_tmask = D_FENCE_CALL_TIDS.swap(0, Ordering::Relaxed);

    if t_anc >= 14.0 && (new_ck_us >= 3000 || sp_cnt >= 10 || frame_ms >= 32.0 || (t_anc >= 34.8 && t_anc <= 35.4)) {
        safety::log_line(&format!(
            "DIAG_DEEP_FRAME f#{frame} t={t_anc:.2}s ms={frame_ms:.2} | fnc=(calls={fnc_calls} blk={fnc_blks} tmask={fnc_tmask:#x}) | tex=({new_ck_cnt}/{:.2}ms) sp={sp_cnt}(res={:.2} alloc={:.2} map={:.2} stg={:.2}) pl={pl_cnt}/{:.1}M(res={:.2} stg={:.2} sub={:.2}) tex_tid={}({}+oth={oth_tids})",
            new_ck_us as f64 / 1000.0,
            sp_res as f64 / 1000.0,
            sp_alloc as f64 / 1000.0,
            sp_map as f64 / 1000.0,
            sp_stg as f64 / 1000.0,
            pl_bytes as f64 / (1024.0 * 1024.0),
            pl_res as f64 / 1000.0,
            pl_stg as f64 / 1000.0,
            pl_sub as f64 / 1000.0,
            first_tid,
            deep_tid_tag(first_tid).trim(),
        ));
    }

    let lf_mode = crate::profile::diag_lowframe_enabled();
    let max_dumps = if lf_mode { 8u64 } else { 6u64 };
    let want_dump = if lf_mode {
        crate::present::secs_since_teleport_settled()
            .is_some_and(|s| (2.0..=32.5).contains(&s))
            && frame_ms >= 24.5
    } else {
        t_anc >= 15.0
            && ((t_anc >= 34.85 && t_anc <= 35.30 && (frame_ms >= 30.0 || frame_ms <= 8.5))
                || (frame_ms >= 34.0 && (new_ck_us >= 5000 || frame_ms >= 35.0)))
    };
    if want_dump && DEEP_DUMP_CNT.load(Ordering::Relaxed) < max_dumps {
        let dseq = DEEP_DUMP_CNT.fetch_add(1, Ordering::Relaxed) + 1;
        if dseq <= max_dumps
            && let Some(ring) = DEEP_RING.get()
        {
            let cur = DEEP_RING_CUR.load(Ordering::Acquire);
            let n = 220usize.min(cur as usize).min(DEEP_RING_LEN);
            let start = cur.saturating_sub(n as u64);
            let qf = crate::present::qpc_freq_hz();
            let mut snap: Vec<(u64, u32, u16, u64, u64)> = Vec::with_capacity(n);
            for i in 0..n {
                let s = &ring[((start + i as u64) as usize) & (DEEP_RING_LEN - 1)];
                let qpc = s.qpc.load(Ordering::Acquire);
                let te = s.tid_ev.load(Ordering::Relaxed);
                let a0 = s.a0.load(Ordering::Relaxed);
                let a1 = s.a1.load(Ordering::Relaxed);
                if qpc != 0 {
                    snap.push((qpc, (te >> 16) as u32, (te & 0xffff) as u16, a0, a1));
                }
            }
            snap.sort_by_key(|x| x.0);
            let t0 = snap.first().map_or(0, |x| x.0);
            safety::log_line(&format!(
                "=== DIAG_DEEP_TIMELINE #{dseq} f#{frame} t={t_anc:.2}s ms={frame_ms:.2} (main={} rt={} sub={}) ===",
                MAIN_TID.load(Ordering::Relaxed),
                RT_EXEC_TID.load(Ordering::Relaxed),
                SUB_TID.load(Ordering::Relaxed),
            ));
            for (qpc, tid, ev, a0, a1) in snap {
                let dt_ms = (qpc.saturating_sub(t0) as f64) * 1000.0 / qf;
                safety::log_line(&format!(
                    "  +{dt_ms:7.3}ms [{}:{tid:5}] {:14} a0={a0:#x}({a0}) a1={a1:#x}({a1})",
                    deep_tid_tag(tid),
                    deep_ev_name(ev),
                ));
            }
        }
    }
}

#[inline]
fn log_stutter_only_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| {
        std::env::var("GTA6_STUTTER_LOG")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
    })
}

#[cold]
#[inline(never)]
fn init_enabled() -> bool {
    let on = log_stutter_only_enabled() || crate::profile::full_enabled();
    STUTTER_STATE.store(if on { STATE_ON } else { STATE_OFF }, Ordering::Relaxed);
    on
}

#[inline(always)]
pub fn enabled() -> bool {
    match STUTTER_STATE.load(Ordering::Relaxed) {
        STATE_OFF => false,
        STATE_ON => true,
        _ => init_enabled(),
    }
}

/// Low-frequency streaming/texture/PSO counters (also enabled in `GTA6_PROFILE=lite`
/// and `GTA6_USER_MARK=1`, without turning on per-descriptor `Instant::now()` timers).
#[inline(always)]
pub fn io_tex_enabled() -> bool {
    enabled() || crate::profile::lite_mode() || crate::profile::trace_mode() || crate::user_mark::enabled()
}

pub fn threshold_ms() -> f64 {
    static THRESH: OnceLock<f64> = OnceLock::new();
    *THRESH.get_or_init(|| {
        std::env::var("GTA6_STUTTER_MS")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v >= 5.0 && v <= 10_000.0)
            .unwrap_or(50.0)
    })
}

#[inline]
pub fn cur_tid() -> u32 {
    unsafe { GetCurrentThreadId() }
}

#[inline]
pub fn mark_render_thread() {
    if io_tex_enabled() {
        let tid = cur_tid();
        if RENDER_TID.load(Ordering::Relaxed) != tid {
            RENDER_TID.store(tid, Ordering::Relaxed);
        }
    }
}

#[inline]
pub fn is_render_thread() -> bool {
    let rtid = RENDER_TID.load(Ordering::Relaxed);
    rtid != 0 && cur_tid() == rtid
}

// =============================================================================
// Per-frame lock-free atomic accumulators (swapped to 0 once per Present)
// =============================================================================

// 1. New textures & mip re-uploads
static F_NEW_COOKED_CNT: AtomicU64 = AtomicU64::new(0);
static F_NEW_COOKED_US: AtomicU64 = AtomicU64::new(0);
static F_REUP_COOKED_CNT: AtomicU64 = AtomicU64::new(0);
static F_REUP_COOKED_US: AtomicU64 = AtomicU64::new(0);
static F_NEW_IMG_CNT: AtomicU64 = AtomicU64::new(0);
static F_NEW_IMG_US: AtomicU64 = AtomicU64::new(0);

// 2. Descriptors
static F_DESC_POP_CNT: AtomicU64 = AtomicU64::new(0);
static F_SNAPSHOT_NS: AtomicU64 = AtomicU64::new(0);

// 3. PSO fresh compilation vs disk library load vs render-thread ready-wait (foreground)
static F_PSO_FRESH_CNT: AtomicU64 = AtomicU64::new(0);
static F_PSO_FRESH_US: AtomicU64 = AtomicU64::new(0);
static F_PSO_DISK_CNT: AtomicU64 = AtomicU64::new(0);
static F_PSO_DISK_US: AtomicU64 = AtomicU64::new(0);
static F_PSO_WAIT_CNT: AtomicU64 = AtomicU64::new(0);
static F_PSO_WAIT_US: AtomicU64 = AtomicU64::new(0);

// 4. Render-thread file reads & decompression (+ background streaming workers for context)
static F_RT_READ_CNT: AtomicU64 = AtomicU64::new(0);
static F_RT_READ_BYTES: AtomicU64 = AtomicU64::new(0);
static F_RT_READ_US: AtomicU64 = AtomicU64::new(0);
static F_RT_DECOMP_CNT: AtomicU64 = AtomicU64::new(0);
static F_RT_DECOMP_BYTES: AtomicU64 = AtomicU64::new(0);
static F_RT_DECOMP_US: AtomicU64 = AtomicU64::new(0);
static F_RT_DS_WAIT_CNT: AtomicU64 = AtomicU64::new(0);
static F_RT_DS_WAIT_US: AtomicU64 = AtomicU64::new(0);

static F_BG_READ_CNT: AtomicU64 = AtomicU64::new(0);
static F_BG_READ_BYTES: AtomicU64 = AtomicU64::new(0);
static F_BG_READ_US: AtomicU64 = AtomicU64::new(0);
static F_BG_DECOMP_CNT: AtomicU64 = AtomicU64::new(0);
static F_BG_DECOMP_BYTES: AtomicU64 = AtomicU64::new(0);
static F_BG_DECOMP_US: AtomicU64 = AtomicU64::new(0);

// 5. ExecuteCommandLists
static F_ECL_RT_CNT: AtomicU64 = AtomicU64::new(0);
static F_ECL_RT_US: AtomicU64 = AtomicU64::new(0);
static F_ECL_OTHER_CNT: AtomicU64 = AtomicU64::new(0);
static F_ECL_OTHER_US: AtomicU64 = AtomicU64::new(0);

// 6. Present sub-stages (recorded directly in present_resource)
static F_PRES_WAITABLE_US: AtomicU64 = AtomicU64::new(0);
static F_PRES_BB_WAIT_US: AtomicU64 = AtomicU64::new(0);
static F_PRES_BLIT_US: AtomicU64 = AtomicU64::new(0);
static F_PRES_DXGI_US: AtomicU64 = AtomicU64::new(0);
static F_PRES_TOTAL_US: AtomicU64 = AtomicU64::new(0);

// 7. CPU waiting on GPU fences (+ 60 Hz frame pacing sleep)
static F_FENCE_RT_CNT: AtomicU64 = AtomicU64::new(0);
static F_FENCE_RT_US: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTHER_CNT: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTHER_US: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_RAGE_CNT: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_RAGE_US: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_TEX_CNT: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_TEX_US: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_Q_CNT: AtomicU64 = AtomicU64::new(0);
static F_FENCE_OTH_Q_US: AtomicU64 = AtomicU64::new(0);
static F_FRAME_PACE_US: AtomicU64 = AtomicU64::new(0);

pub const FENCE_SRC_RAGE: u8 = 0;
pub const FENCE_SRC_TEX: u8 = 1;
pub const FENCE_SRC_QUEUE: u8 = 2;

// 8. Lightweight frame-trace counters (vmem, DMA, Main/Render/Sub thread boundaries)
static F_VMEM_CMT_US: AtomicU64 = AtomicU64::new(0);
static F_VMEM_ZERO_US: AtomicU64 = AtomicU64::new(0);
static F_VMEM_PG: AtomicU64 = AtomicU64::new(0);
static F_VMEM_UNMAP_US: AtomicU64 = AtomicU64::new(0);
static F_DMA_BYTES: AtomicU64 = AtomicU64::new(0);
static F_SUB_FIRST_QPC: AtomicU64 = AtomicU64::new(0);
static F_SUB_LAST_QPC: AtomicU64 = AtomicU64::new(0);
static F_PREV_PRES_END_QPC: AtomicU64 = AtomicU64::new(0);
static F_MAIN_UPD_US: AtomicU64 = AtomicU64::new(0);
static F_MAIN_SYNC_US: AtomicU64 = AtomicU64::new(0);
static F_RT_REC_US: AtomicU64 = AtomicU64::new(0);
static F_RT_IDLE_US: AtomicU64 = AtomicU64::new(0);
static F_RT_CYC_US: AtomicU64 = AtomicU64::new(0);
static F_MAIN_CYC_US: AtomicU64 = AtomicU64::new(0);
static F_PRES_POST_US: AtomicU64 = AtomicU64::new(0);
static F_ALLOC_NEW_CNT: AtomicU64 = AtomicU64::new(0);
static F_ALLOC_NEW_US: AtomicU64 = AtomicU64::new(0);
static F_HEAP_NEW_CNT: AtomicU64 = AtomicU64::new(0);
static F_HEAP_NEW_US: AtomicU64 = AtomicU64::new(0);

// Cumulative session summary counters
static TOT_RECORDED_FRAMES: AtomicU64 = AtomicU64::new(0);
static TOT_3D_FRAMES: AtomicU64 = AtomicU64::new(0);
static TOT_STUTTER_50_CNT: AtomicU64 = AtomicU64::new(0);
static TOT_STUTTER_100_CNT: AtomicU64 = AtomicU64::new(0);
static MAX_FRAME_US: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn note_new_cooked_tex(us: u64) {
    if io_tex_enabled() {
        F_NEW_COOKED_CNT.fetch_add(1, Ordering::Relaxed);
        F_NEW_COOKED_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_reup_cooked_tex(us: u64) {
    if io_tex_enabled() {
        F_REUP_COOKED_CNT.fetch_add(1, Ordering::Relaxed);
        F_REUP_COOKED_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_new_img(us: u64) {
    if io_tex_enabled() {
        F_NEW_IMG_CNT.fetch_add(1, Ordering::Relaxed);
        F_NEW_IMG_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_snapshot_ns(ns: u64) {
    if enabled() {
        F_DESC_POP_CNT.fetch_add(1, Ordering::Relaxed);
        F_SNAPSHOT_NS.fetch_add(ns, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_snapshot_batch(pops: u64, ns: u64) {
    if enabled() {
        if pops != 0 {
            F_DESC_POP_CNT.fetch_add(pops, Ordering::Relaxed);
        }
        if ns != 0 {
            F_SNAPSHOT_NS.fetch_add(ns, Ordering::Relaxed);
        }
    }
}

#[inline]
pub fn note_fg_pso(disk_hit: bool, us: u64) {
    if io_tex_enabled() {
        if disk_hit {
            F_PSO_DISK_CNT.fetch_add(1, Ordering::Relaxed);
            F_PSO_DISK_US.fetch_add(us, Ordering::Relaxed);
        } else {
            F_PSO_FRESH_CNT.fetch_add(1, Ordering::Relaxed);
            F_PSO_FRESH_US.fetch_add(us, Ordering::Relaxed);
        }
    }
}

#[inline]
pub fn note_rt_pso_wait(us: u64) {
    if io_tex_enabled() {
        F_PSO_WAIT_CNT.fetch_add(1, Ordering::Relaxed);
        F_PSO_WAIT_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_file_read(bytes: u64, us: u64) {
    if io_tex_enabled() {
        F_RT_READ_CNT.fetch_add(1, Ordering::Relaxed);
        F_RT_READ_BYTES.fetch_add(bytes, Ordering::Relaxed);
        F_RT_READ_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_bg_file_read(bytes: u64, us: u64) {
    if io_tex_enabled() {
        F_BG_READ_CNT.fetch_add(1, Ordering::Relaxed);
        F_BG_READ_BYTES.fetch_add(bytes, Ordering::Relaxed);
        F_BG_READ_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_decomp(bytes: u64, us: u64) {
    if io_tex_enabled() {
        F_RT_DECOMP_CNT.fetch_add(1, Ordering::Relaxed);
        F_RT_DECOMP_BYTES.fetch_add(bytes, Ordering::Relaxed);
        F_RT_DECOMP_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_bg_decomp(bytes: u64, us: u64) {
    if io_tex_enabled() {
        F_BG_DECOMP_CNT.fetch_add(1, Ordering::Relaxed);
        F_BG_DECOMP_BYTES.fetch_add(bytes, Ordering::Relaxed);
        F_BG_DECOMP_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_ds_submit_wait(us: u64) {
    if io_tex_enabled() {
        F_RT_DS_WAIT_CNT.fetch_add(1, Ordering::Relaxed);
        F_RT_DS_WAIT_US.fetch_add(us, Ordering::Relaxed);
    }
}

/// Cross-DLL hook called by `gta6_platform.dll`
/// (`0 = fg_file_read`, `1 = fg_zlib_decomp`, `2 = fg_ds_submit_wait`, `10 = bg_worker_read`, `11 = bg_worker_decomp`).
pub extern "C" fn note_platform_io(kind: u32, bytes: u64, us: u64) {
    if !io_tex_enabled() {
        return;
    }
    match kind {
        0 => note_file_read(bytes, us),
        1 => note_decomp(bytes, us),
        2 => note_ds_submit_wait(us),
        10 => note_bg_file_read(bytes, us),
        11 => note_bg_decomp(bytes, us),
        _ => {}
    }
}

#[inline]
pub fn note_exec_cl(us: u64) {
    if io_tex_enabled() {
        if is_render_thread() {
            F_ECL_RT_CNT.fetch_add(1, Ordering::Relaxed);
            F_ECL_RT_US.fetch_add(us, Ordering::Relaxed);
        } else {
            F_ECL_OTHER_CNT.fetch_add(1, Ordering::Relaxed);
            F_ECL_OTHER_US.fetch_add(us, Ordering::Relaxed);
        }
    }
}

#[inline]
pub fn note_present_stages(waitable_us: u64, bb_wait_us: u64, blit_us: u64, dxgi_us: u64, total_us: u64) {
    if io_tex_enabled() {
        F_PRES_WAITABLE_US.fetch_add(waitable_us, Ordering::Relaxed);
        F_PRES_BB_WAIT_US.fetch_add(bb_wait_us, Ordering::Relaxed);
        F_PRES_BLIT_US.fetch_add(blit_us, Ordering::Relaxed);
        F_PRES_DXGI_US.fetch_add(dxgi_us, Ordering::Relaxed);
        F_PRES_TOTAL_US.fetch_add(total_us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_cpu_fence_wait_tagged(src: u8, us: u64) {
    if io_tex_enabled() {
        if is_render_thread() {
            F_FENCE_RT_CNT.fetch_add(1, Ordering::Relaxed);
            F_FENCE_RT_US.fetch_add(us, Ordering::Relaxed);
        } else {
            F_FENCE_OTHER_CNT.fetch_add(1, Ordering::Relaxed);
            F_FENCE_OTHER_US.fetch_add(us, Ordering::Relaxed);
            match src {
                FENCE_SRC_RAGE => {
                    F_FENCE_OTH_RAGE_CNT.fetch_add(1, Ordering::Relaxed);
                    F_FENCE_OTH_RAGE_US.fetch_add(us, Ordering::Relaxed);
                }
                FENCE_SRC_TEX => {
                    F_FENCE_OTH_TEX_CNT.fetch_add(1, Ordering::Relaxed);
                    F_FENCE_OTH_TEX_US.fetch_add(us, Ordering::Relaxed);
                }
                _ => {
                    F_FENCE_OTH_Q_CNT.fetch_add(1, Ordering::Relaxed);
                    F_FENCE_OTH_Q_US.fetch_add(us, Ordering::Relaxed);
                }
            }
        }
    }
}

#[inline]
#[allow(dead_code)]
pub fn note_cpu_fence_wait(us: u64) {
    note_cpu_fence_wait_tagged(FENCE_SRC_QUEUE, us);
}

#[inline]
pub fn note_vmem_commit(cmt_us: u64, zero_us: u64, pages: u64) {
    if io_tex_enabled() {
        F_VMEM_CMT_US.fetch_add(cmt_us, Ordering::Relaxed);
        F_VMEM_ZERO_US.fetch_add(zero_us, Ordering::Relaxed);
        F_VMEM_PG.fetch_add(pages, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_vmem_unmap(unmap_us: u64) {
    if io_tex_enabled() {
        F_VMEM_UNMAP_US.fetch_add(unmap_us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_dma_bytes(bytes: u64) {
    if io_tex_enabled() {
        F_DMA_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_sub_exec_qpc(qpc: u64) {
    let _ = F_SUB_FIRST_QPC.compare_exchange(0, qpc, Ordering::Relaxed, Ordering::Relaxed);
    F_SUB_LAST_QPC.store(qpc, Ordering::Relaxed);
}

#[inline]
pub fn note_main_thread_us(upd_us: u64, sync_us: u64) {
    F_MAIN_UPD_US.store(upd_us, Ordering::Relaxed);
    F_MAIN_SYNC_US.store(sync_us, Ordering::Relaxed);
}

#[inline]
pub fn note_rt_thread_us(rec_us: u64, idle_us: u64) {
    F_RT_REC_US.store(rec_us, Ordering::Relaxed);
    F_RT_IDLE_US.store(idle_us, Ordering::Relaxed);
}

#[inline]
pub fn note_rt_cyc_us(cyc_us: u64) {
    F_RT_CYC_US.store(cyc_us, Ordering::Relaxed);
}

#[inline]
pub fn note_main_cyc_us(cyc_us: u64) {
    F_MAIN_CYC_US.store(cyc_us, Ordering::Relaxed);
}

#[inline]
pub fn note_pres_post_us(us: u64) {
    if io_tex_enabled() {
        F_PRES_POST_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_alloc_new(us: u64) {
    if io_tex_enabled() {
        F_ALLOC_NEW_CNT.fetch_add(1, Ordering::Relaxed);
        F_ALLOC_NEW_US.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn note_heap_new(us: u64) {
    if io_tex_enabled() {
        F_HEAP_NEW_CNT.fetch_add(1, Ordering::Relaxed);
        F_HEAP_NEW_US.fetch_add(us, Ordering::Relaxed);
    }
}

// =============================================================================
// Buffered per-frame TSV writer (`<build_dir>/stutter_frame_times.tsv`)
// =============================================================================

static FRAME_TSV: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

fn frame_tsv() -> Option<&'static Mutex<BufWriter<File>>> {
    FRAME_TSV
        .get_or_init(|| {
            let path = safety::build_dir().join("stutter_frame_times.tsv");
            let f = File::create(&path).ok()?;
            let mut bw = BufWriter::with_capacity(64 * 1024, f);
            let _ = writeln!(bw, "frame\twf_idx\tt_sec\tt_anc_sec\tframe_ms");
            Some(Mutex::new(bw))
        })
        .as_ref()
}

/// Called once per frame at the end of `present::present_resource`.
/// Returns lightweight drained subsystem counters for optional `user_mark` telemetry.
pub fn on_frame_complete(
    frame: u64,
    wf_cur: u64,
    t_anc: f64,
    frame_ms: f64,
) -> crate::user_mark::MarkSubsysCounters {
    if !enabled() {
        let lite_or_trace = crate::profile::lite_mode() || crate::profile::trace_mode();
        let mark = crate::user_mark::enabled();
        if !lite_or_trace && !mark {
            return crate::user_mark::MarkSubsysCounters::default();
        }
        let new_ck_cnt = F_NEW_COOKED_CNT.swap(0, Ordering::Relaxed);
        let new_ck_us = F_NEW_COOKED_US.swap(0, Ordering::Relaxed);
        let reup_cnt = F_REUP_COOKED_CNT.swap(0, Ordering::Relaxed);
        let reup_us = F_REUP_COOKED_US.swap(0, Ordering::Relaxed);
        let new_img_cnt = F_NEW_IMG_CNT.swap(0, Ordering::Relaxed);
        let new_img_us = F_NEW_IMG_US.swap(0, Ordering::Relaxed);
        let pso_fresh_cnt = F_PSO_FRESH_CNT.swap(0, Ordering::Relaxed);
        let pso_fresh_us = F_PSO_FRESH_US.swap(0, Ordering::Relaxed);
        let pso_disk_cnt = F_PSO_DISK_CNT.swap(0, Ordering::Relaxed);
        let pso_disk_us = F_PSO_DISK_US.swap(0, Ordering::Relaxed);
        let _pso_wait_cnt = F_PSO_WAIT_CNT.swap(0, Ordering::Relaxed);
        let _pso_wait_us = F_PSO_WAIT_US.swap(0, Ordering::Relaxed);
        let rt_rd_cnt = F_RT_READ_CNT.swap(0, Ordering::Relaxed);
        let rt_rd_bytes = F_RT_READ_BYTES.swap(0, Ordering::Relaxed);
        let rt_rd_us = F_RT_READ_US.swap(0, Ordering::Relaxed);
        let rt_dec_cnt = F_RT_DECOMP_CNT.swap(0, Ordering::Relaxed);
        let rt_dec_bytes = F_RT_DECOMP_BYTES.swap(0, Ordering::Relaxed);
        let rt_dec_us = F_RT_DECOMP_US.swap(0, Ordering::Relaxed);
        let rt_dsw_cnt = F_RT_DS_WAIT_CNT.swap(0, Ordering::Relaxed);
        let rt_dsw_us = F_RT_DS_WAIT_US.swap(0, Ordering::Relaxed);
        let bg_rd_cnt = F_BG_READ_CNT.swap(0, Ordering::Relaxed);
        let bg_rd_bytes = F_BG_READ_BYTES.swap(0, Ordering::Relaxed);
        let bg_rd_us = F_BG_READ_US.swap(0, Ordering::Relaxed);
        let bg_dec_cnt = F_BG_DECOMP_CNT.swap(0, Ordering::Relaxed);
        let bg_dec_bytes = F_BG_DECOMP_BYTES.swap(0, Ordering::Relaxed);
        let bg_dec_us = F_BG_DECOMP_US.swap(0, Ordering::Relaxed);
        let ecl_rt_cnt = F_ECL_RT_CNT.swap(0, Ordering::Relaxed);
        let ecl_rt_us = F_ECL_RT_US.swap(0, Ordering::Relaxed);
        let ecl_oth_cnt = F_ECL_OTHER_CNT.swap(0, Ordering::Relaxed);
        let ecl_oth_us = F_ECL_OTHER_US.swap(0, Ordering::Relaxed);
        let pres_waitable_us = F_PRES_WAITABLE_US.swap(0, Ordering::Relaxed);
        let pres_bb_us = F_PRES_BB_WAIT_US.swap(0, Ordering::Relaxed);
        let pres_blit_us = F_PRES_BLIT_US.swap(0, Ordering::Relaxed);
        let pres_dxgi_us = F_PRES_DXGI_US.swap(0, Ordering::Relaxed);
        let pres_tot_us = F_PRES_TOTAL_US.swap(0, Ordering::Relaxed);
        let fnc_rt_cnt = F_FENCE_RT_CNT.swap(0, Ordering::Relaxed);
        let fnc_rt_us = F_FENCE_RT_US.swap(0, Ordering::Relaxed);
        let fnc_oth_cnt = F_FENCE_OTHER_CNT.swap(0, Ordering::Relaxed);
        let fnc_oth_us = F_FENCE_OTHER_US.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_RAGE_CNT.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_RAGE_US.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_TEX_CNT.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_TEX_US.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_Q_CNT.swap(0, Ordering::Relaxed);
        let _ = F_FENCE_OTH_Q_US.swap(0, Ordering::Relaxed);
        let vmem_cmt_us = F_VMEM_CMT_US.swap(0, Ordering::Relaxed);
        let vmem_zero_us = F_VMEM_ZERO_US.swap(0, Ordering::Relaxed);
        let vmem_pg = F_VMEM_PG.swap(0, Ordering::Relaxed);
        let vmem_unmap_us = F_VMEM_UNMAP_US.swap(0, Ordering::Relaxed);
        let dma_bytes = F_DMA_BYTES.swap(0, Ordering::Relaxed);
        let main_upd_us = F_MAIN_UPD_US.load(Ordering::Relaxed);
        let main_sync_us = F_MAIN_SYNC_US.load(Ordering::Relaxed);
        let rt_rec_us = F_RT_REC_US.load(Ordering::Relaxed);
        let rt_idle_us = F_RT_IDLE_US.load(Ordering::Relaxed);
        let rt_cyc_us = F_RT_CYC_US.load(Ordering::Relaxed);
        let main_cyc_us = F_MAIN_CYC_US.load(Ordering::Relaxed);
        let pres_post_us = F_PRES_POST_US.swap(0, Ordering::Relaxed);
        let alloc_new_cnt = F_ALLOC_NEW_CNT.swap(0, Ordering::Relaxed);
        let alloc_new_us = F_ALLOC_NEW_US.swap(0, Ordering::Relaxed);
        let heap_new_cnt = F_HEAP_NEW_CNT.swap(0, Ordering::Relaxed);
        let heap_new_us = F_HEAP_NEW_US.swap(0, Ordering::Relaxed);
        let first_qpc = F_SUB_FIRST_QPC.swap(0, Ordering::Relaxed);
        let last_qpc = F_SUB_LAST_QPC.swap(0, Ordering::Relaxed);
        let now_qpc = crate::present::qpc_now_raw();
        let prev_pres_qpc = F_PREV_PRES_END_QPC.swap(now_qpc, Ordering::Relaxed);
        let qf = crate::present::qpc_freq_hz();
        let sub_wait_us = if first_qpc > prev_pres_qpc && prev_pres_qpc > 0 {
            ((first_qpc - prev_pres_qpc) as f64 * 1e6 / qf) as u64
        } else {
            0
        };
        let sub_to_pres_us = if last_qpc > 0 && now_qpc >= last_qpc {
            ((now_qpc - last_qpc) as f64 * 1e6 / qf) as u64
        } else {
            0
        };
        deep_on_frame(frame, t_anc, frame_ms, new_ck_cnt, new_ck_us);
        if lite_or_trace {
            crate::profile::on_frame_subsys_snap(crate::profile::FrameSubsysSnap {
                frame,
                wf_cur,
                t_anc,
                frame_ms,
                new_ck_cnt,
                new_ck_us,
                reup_cnt,
                reup_us,
                new_img_cnt,
                new_img_us,
                desc_view_cnt: 0,
                pso_fresh_cnt,
                pso_fresh_us,
                pso_disk_cnt,
                pso_disk_us,
                rt_rd_cnt,
                rt_rd_bytes,
                rt_rd_us,
                rt_dec_cnt,
                rt_dec_bytes,
                rt_dec_us,
                rt_dsw_cnt,
                rt_dsw_us,
                bg_rd_cnt,
                bg_rd_bytes,
                bg_rd_us,
                bg_dec_cnt,
                bg_dec_bytes,
                bg_dec_us,
                ecl_rt_cnt,
                ecl_rt_us,
                ecl_oth_cnt,
                ecl_oth_us,
                pres_waitable_us,
                pres_bb_us,
                pres_blit_us,
                pres_dxgi_us,
                pres_tot_us,
                fnc_rt_cnt,
                fnc_rt_us,
                fnc_oth_cnt,
                fnc_oth_us,
                vmem_cmt_us,
                vmem_zero_us,
                vmem_pg,
                vmem_unmap_us,
                dma_bytes,
                main_upd_us,
                main_sync_us,
                rt_rec_us,
                rt_idle_us,
                sub_wait_us,
                sub_to_pres_us,
                rt_cyc_us,
                main_cyc_us,
                pres_post_us,
                alloc_new_cnt,
                alloc_new_us,
                heap_new_cnt,
                heap_new_us,
                ..Default::default()
            });
        }
        return crate::user_mark::MarkSubsysCounters {
            new_cooked: new_ck_cnt,
            new_img: new_img_cnt,
            reup: reup_cnt,
            pso_fresh_cnt,
            pso_fresh_us,
            pso_disk_cnt,
            pso_disk_us,
            rt_rd_bytes,
            bg_rd_bytes,
            bg_dec_bytes,
        };
    }

    // Drain all per-frame accumulators unconditionally so every frame starts at 0.
    let new_ck_cnt = F_NEW_COOKED_CNT.swap(0, Ordering::Relaxed);
    let new_ck_us = F_NEW_COOKED_US.swap(0, Ordering::Relaxed);
    let reup_cnt = F_REUP_COOKED_CNT.swap(0, Ordering::Relaxed);
    let reup_us = F_REUP_COOKED_US.swap(0, Ordering::Relaxed);
    let new_img_cnt = F_NEW_IMG_CNT.swap(0, Ordering::Relaxed);
    let new_img_us = F_NEW_IMG_US.swap(0, Ordering::Relaxed);

    let desc_pop_cnt = F_DESC_POP_CNT.swap(0, Ordering::Relaxed);
    let desc_pop_us = F_SNAPSHOT_NS.swap(0, Ordering::Relaxed) / 1000;

    let pso_fresh_cnt = F_PSO_FRESH_CNT.swap(0, Ordering::Relaxed);
    let pso_fresh_us = F_PSO_FRESH_US.swap(0, Ordering::Relaxed);
    let pso_disk_cnt = F_PSO_DISK_CNT.swap(0, Ordering::Relaxed);
    let pso_disk_us = F_PSO_DISK_US.swap(0, Ordering::Relaxed);
    let pso_wait_cnt = F_PSO_WAIT_CNT.swap(0, Ordering::Relaxed);
    let pso_wait_us = F_PSO_WAIT_US.swap(0, Ordering::Relaxed);

    let rt_rd_cnt = F_RT_READ_CNT.swap(0, Ordering::Relaxed);
    let rt_rd_bytes = F_RT_READ_BYTES.swap(0, Ordering::Relaxed);
    let rt_rd_us = F_RT_READ_US.swap(0, Ordering::Relaxed);
    let rt_dec_cnt = F_RT_DECOMP_CNT.swap(0, Ordering::Relaxed);
    let rt_dec_bytes = F_RT_DECOMP_BYTES.swap(0, Ordering::Relaxed);
    let rt_dec_us = F_RT_DECOMP_US.swap(0, Ordering::Relaxed);
    let rt_dsw_cnt = F_RT_DS_WAIT_CNT.swap(0, Ordering::Relaxed);
    let rt_dsw_us = F_RT_DS_WAIT_US.swap(0, Ordering::Relaxed);

    let bg_rd_cnt = F_BG_READ_CNT.swap(0, Ordering::Relaxed);
    let bg_rd_bytes = F_BG_READ_BYTES.swap(0, Ordering::Relaxed);
    let bg_rd_us = F_BG_READ_US.swap(0, Ordering::Relaxed);
    let bg_dec_cnt = F_BG_DECOMP_CNT.swap(0, Ordering::Relaxed);
    let bg_dec_bytes = F_BG_DECOMP_BYTES.swap(0, Ordering::Relaxed);
    let bg_dec_us = F_BG_DECOMP_US.swap(0, Ordering::Relaxed);

    let ecl_rt_cnt = F_ECL_RT_CNT.swap(0, Ordering::Relaxed);
    let ecl_rt_us = F_ECL_RT_US.swap(0, Ordering::Relaxed);
    let ecl_oth_cnt = F_ECL_OTHER_CNT.swap(0, Ordering::Relaxed);
    let ecl_oth_us = F_ECL_OTHER_US.swap(0, Ordering::Relaxed);

    let pres_waitable_us = F_PRES_WAITABLE_US.swap(0, Ordering::Relaxed);
    let pres_bb_us = F_PRES_BB_WAIT_US.swap(0, Ordering::Relaxed);
    let pres_blit_us = F_PRES_BLIT_US.swap(0, Ordering::Relaxed);
    let pres_dxgi_us = F_PRES_DXGI_US.swap(0, Ordering::Relaxed);
    let pres_tot_us = F_PRES_TOTAL_US.swap(0, Ordering::Relaxed);

    let fnc_rt_cnt = F_FENCE_RT_CNT.swap(0, Ordering::Relaxed);
    let fnc_rt_us = F_FENCE_RT_US.swap(0, Ordering::Relaxed);
    let fnc_oth_cnt = F_FENCE_OTHER_CNT.swap(0, Ordering::Relaxed);
    let fnc_oth_us = F_FENCE_OTHER_US.swap(0, Ordering::Relaxed);
    let fnc_oth_rage_cnt = F_FENCE_OTH_RAGE_CNT.swap(0, Ordering::Relaxed);
    let fnc_oth_rage_us = F_FENCE_OTH_RAGE_US.swap(0, Ordering::Relaxed);
    let fnc_oth_tex_cnt = F_FENCE_OTH_TEX_CNT.swap(0, Ordering::Relaxed);
    let fnc_oth_tex_us = F_FENCE_OTH_TEX_US.swap(0, Ordering::Relaxed);
    let fnc_oth_q_cnt = F_FENCE_OTH_Q_CNT.swap(0, Ordering::Relaxed);
    let fnc_oth_q_us = F_FENCE_OTH_Q_US.swap(0, Ordering::Relaxed);
    let pace_us = F_FRAME_PACE_US.swap(0, Ordering::Relaxed);
    let main_upd_us = F_MAIN_UPD_US.load(Ordering::Relaxed);
    let main_sync_us = F_MAIN_SYNC_US.load(Ordering::Relaxed);
    let rt_rec_us = F_RT_REC_US.load(Ordering::Relaxed);
    let rt_idle_us = F_RT_IDLE_US.load(Ordering::Relaxed);

    if crate::profile::enabled() {
        crate::profile::on_frame_subsys_snap(crate::profile::FrameSubsysSnap {
            frame,
            wf_cur,
            t_anc,
            frame_ms,
            new_ck_cnt,
            new_ck_us,
            reup_cnt,
            reup_us,
            new_img_cnt,
            new_img_us,
            desc_pop_cnt,
            desc_pop_us,
            desc_view_cnt: 0,
            desc_view_ns: 0,
            pso_fresh_cnt,
            pso_fresh_us,
            pso_disk_cnt,
            pso_disk_us,
            rt_rd_cnt,
            rt_rd_bytes,
            rt_rd_us,
            rt_dec_cnt,
            rt_dec_bytes,
            rt_dec_us,
            rt_dsw_cnt,
            rt_dsw_us,
            bg_rd_cnt,
            bg_rd_bytes,
            bg_rd_us,
            bg_dec_cnt,
            bg_dec_bytes,
            bg_dec_us,
            ecl_rt_cnt,
            ecl_rt_us,
            ecl_oth_cnt,
            ecl_oth_us,
            pres_waitable_us,
            pres_bb_us,
            pres_blit_us,
            pres_dxgi_us,
            pres_tot_us,
            fnc_rt_cnt,
            fnc_rt_us,
            fnc_oth_cnt,
            fnc_oth_us,
            pace_us,
            main_upd_us,
            main_sync_us,
            rt_rec_us,
            rt_idle_us,
            ..Default::default()
        });
    }

    let mark_cnts = crate::user_mark::MarkSubsysCounters {
        new_cooked: new_ck_cnt,
        new_img: new_img_cnt,
        reup: reup_cnt,
        pso_fresh_cnt,
        pso_fresh_us,
        pso_disk_cnt,
        pso_disk_us,
        rt_rd_bytes,
        bg_rd_bytes,
        bg_dec_bytes,
    };

    if !log_stutter_only_enabled() || frame < 2 {
        return mark_cnts;
    }

    let t_sec = safety::elapsed_ms() as f64 / 1000.0;
    let thresh = threshold_ms();
    let is_stutter = frame_ms > thresh;

    TOT_RECORDED_FRAMES.fetch_add(1, Ordering::Relaxed);
    if wf_cur > 0 {
        TOT_3D_FRAMES.fetch_add(1, Ordering::Relaxed);
        if wf_cur > 1 && (wf_cur == 2 || wf_cur % 300 == 0) {
            let avg = t_anc * 1000.0 / (wf_cur - 1) as f64;
            safety::log_line(&format!("PLAY_3D frames={wf_cur} elapsed={t_anc:.3}s avg={avg:.2}ms fps={:.2}", 1000.0 / avg));
        }
    }
    let frame_us = (frame_ms * 1000.0) as u64;
    MAX_FRAME_US.fetch_max(frame_us, Ordering::Relaxed);

    if let Some(mtx) = frame_tsv() {
        let mut bw = mtx.lock();
        let _ = writeln!(bw, "{frame}\t{wf_cur}\t{t_sec:.4}\t{t_anc:.4}\t{frame_ms:.4}");
        if is_stutter || frame % 120 == 0 {
            let _ = bw.flush();
        }
    }

    if !is_stutter {
        return mark_cnts;
    }

    let st_seq = TOT_STUTTER_50_CNT.fetch_add(1, Ordering::Relaxed) + 1;
    if frame_ms > 100.0 {
        TOT_STUTTER_100_CNT.fetch_add(1, Ordering::Relaxed);
    }

    let new_tex_tot_cnt = new_ck_cnt + new_img_cnt;
    let new_tex_tot_ms = (new_ck_us + new_img_us + reup_us) as f64 / 1000.0;
    let desc_tot_ms = desc_pop_us as f64 / 1000.0;
    let pso_fresh_ms = pso_fresh_us as f64 / 1000.0;
    let pso_disk_ms = pso_disk_us as f64 / 1000.0;
    let pso_wait_ms = pso_wait_us as f64 / 1000.0;
    let rt_read_ms = (rt_rd_us + rt_dsw_us) as f64 / 1000.0;
    let rt_decomp_ms = rt_dec_us as f64 / 1000.0;
    let ecl_tot_cnt = ecl_rt_cnt + ecl_oth_cnt;
    let ecl_tot_ms = (ecl_rt_us + ecl_oth_us) as f64 / 1000.0;
    let ecl_rt_ms = ecl_rt_us as f64 / 1000.0;
    let pres_tot_ms = pres_tot_us as f64 / 1000.0;
    // Total CPU fence-wait time on the render thread includes `pres_bb_us` (backbuffer fence wait)
    // plus explicit `fence_wait_rage` / `wait_queue_slot` / `AsyncTexPipe::wait_fence` waits.
    let fence_rt_tot_ms = (fnc_rt_us + pres_bb_us) as f64 / 1000.0;
    let fence_oth_ms = fnc_oth_us as f64 / 1000.0;
    let pace_ms = pace_us as f64 / 1000.0;

    // Note: `new_tex_tot_ms` (`tex_cooked::create_for_image`) already encloses `extract_sidecar_idx`
    // (`rt_rd_us + rt_dec_us`), so avoid double-counting them in `rt_accounted_ms`.
    let extra_rt_io_ms = ((rt_read_ms + rt_decomp_ms) - new_tex_tot_ms).max(0.0);
    let rt_accounted_ms = new_tex_tot_ms
        + extra_rt_io_ms
        + desc_tot_ms
        + pso_fresh_ms
        + pso_disk_ms
        + pso_wait_ms
        + ecl_rt_ms
        + pres_tot_ms
        + (fnc_rt_us as f64 / 1000.0)
        + pace_ms;
    let engine_other_ms = (frame_ms - rt_accounted_ms).max(0.0);

    let pso_fmt = if pso_wait_cnt > 0 {
        format!("wait={pso_wait_cnt}/{pso_wait_ms:.2}ms fresh={pso_fresh_cnt}/{pso_fresh_ms:.2}ms disk={pso_disk_cnt}/{pso_disk_ms:.2}ms")
    } else {
        format!("fresh={pso_fresh_cnt}/{pso_fresh_ms:.2}ms disk={pso_disk_cnt}/{pso_disk_ms:.2}ms")
    };
    safety::log_line(&format!(
        "STUTTER_FRAME [#{st_seq}] Frame #{frame} (wf=#{wf_cur}, t_anc={t_anc:.2}s): 1f={frame_ms:.2}ms (> {thresh:.1}ms) | \
new_tex=({new_tex_tot_cnt}/{new_tex_tot_ms:.2}ms: cooked={new_ck_cnt}/{:.2}ms img={new_img_cnt}/{:.2}ms reup={reup_cnt}/{:.2}ms) | \
desc={desc_tot_ms:.2}ms(pop={desc_pop_cnt}/{:.2}ms) | \
pso=({pso_fmt}) | \
rt_io=(read={}({:.2}M)/{rt_read_ms:.2}ms[ds_wait={rt_dsw_cnt}/{:.2}ms] decomp={rt_dec_cnt}({:.2}M)/{rt_decomp_ms:.2}ms | bg_read={bg_rd_cnt}({:.2}M)/{:.2}ms bg_decomp={bg_dec_cnt}({:.2}M)/{:.2}ms) | \
ecl=({ecl_tot_cnt}/{ecl_tot_ms:.2}ms: rt={ecl_rt_cnt}/{ecl_rt_ms:.2}ms other={ecl_oth_cnt}/{:.2}ms) | \
present={pres_tot_ms:.2}ms(waitable={:.2}ms bb_wait={:.2}ms blit={:.2}ms dxgi={:.2}ms) | \
fence_wait=(rt={}/{fence_rt_tot_ms:.2}ms[ non_pres={fnc_rt_cnt}/{:.2}ms] other_th={fnc_oth_cnt}/{fence_oth_ms:.2}ms[rage={fnc_oth_rage_cnt}/{:.2}ms,tex={fnc_oth_tex_cnt}/{:.2}ms,q={fnc_oth_q_cnt}/{:.2}ms] pace={pace_ms:.2}ms) | \
unaccounted_engine_cpu={engine_other_ms:.2}ms",
        new_ck_us as f64 / 1000.0,
        new_img_us as f64 / 1000.0,
        reup_us as f64 / 1000.0,
        desc_pop_us as f64 / 1000.0,
        rt_rd_cnt + rt_dsw_cnt,
        rt_rd_bytes as f64 / (1024.0 * 1024.0),
        rt_dsw_us as f64 / 1000.0,
        rt_dec_bytes as f64 / (1024.0 * 1024.0),
        bg_rd_bytes as f64 / (1024.0 * 1024.0),
        bg_rd_us as f64 / 1000.0,
        bg_dec_bytes as f64 / (1024.0 * 1024.0),
        bg_dec_us as f64 / 1000.0,
        ecl_oth_us as f64 / 1000.0,
        pres_waitable_us as f64 / 1000.0,
        pres_bb_us as f64 / 1000.0,
        pres_blit_us as f64 / 1000.0,
        pres_dxgi_us as f64 / 1000.0,
        fnc_rt_cnt + u64::from(pres_bb_us > 0),
        fnc_rt_us as f64 / 1000.0,
        fnc_oth_rage_us as f64 / 1000.0,
        fnc_oth_tex_us as f64 / 1000.0,
        fnc_oth_q_us as f64 / 1000.0,
    ));

    mem_stats::log_stutter_breakdown_fast(frame, t_anc);
    mark_cnts
}

pub fn flush_on_exit(reason: &str) {
    crate::tex_cooked::flush_tex_audit_summary(reason);
    crate::diag_vram_fail::flush_summary(reason);
    if !log_stutter_only_enabled() {
        return;
    }
    if let Some(mtx) = frame_tsv() {
        let _ = mtx.lock().flush();
    }
    let tot = TOT_RECORDED_FRAMES.load(Ordering::Relaxed);
    let tot_3d = TOT_3D_FRAMES.load(Ordering::Relaxed);
    let s50 = TOT_STUTTER_50_CNT.load(Ordering::Relaxed);
    let s100 = TOT_STUTTER_100_CNT.load(Ordering::Relaxed);
    let max_ms = MAX_FRAME_US.load(Ordering::Relaxed) as f64 / 1000.0;
    safety::log_line(&format!(
        "STUTTER_SUMMARY [{reason}]: recorded_frames={tot} (3d_frames={tot_3d}) stutter_gt_{:.1}ms={s50} stutter_gt_100ms={s100} max_1f={max_ms:.2}ms tsv={}",
        threshold_ms(),
        safety::build_dir().join("stutter_frame_times.tsv").display(),
    ));
}
