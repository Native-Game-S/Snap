//! Default-OFF Round 29 Runtime GPU Mechanisms Audit (`GTA6_DIAG_GPU_AUDIT=1`).
//!
//! Strictly opt-in via environment variable `GTA6_DIAG_GPU_AUDIT=1` alongside `GTA6_PROFILE=1`
//! (default OFF: single `OnceLock<bool>` load when disabled, zero allocations, zero overhead).
//!
//! Measures inside the active `GTA6_PROFILE=1` steady-state 3D window:
//!   1. Exact barrier census across every emitter (`cl_flush_barriers_rage`, legacy `ResourceBarrier`,
//!      `depth_blit`, `present`, `sr_clear_radiance`, CPU readback):
//!      - Enhanced vs Legacy, Global vs Texture vs Buffer, `SYNC_ALL` drains, `A->UNDEFINED` alias
//!        deactivations, `UNDEFINED->B (DISCARD)`, `UAV->UAV`, split barriers, no-op barriers,
//!        same-resource duplicates within a call, back-to-back `cl7.Barrier` calls with zero GPU ops
//!        between them, and Top-20 exact barrier signatures.
//!   2. Game `WriteTimestamp` calls, 4K UI composite count, and cross-queue `Signal`/`Wait` counts.
//!   3. Exact async-compute overlap (`Direct ∩ Compute`, `Compute \ Direct`, `Compute` self-overlap)
//!      and microsecond-exact decomposition of `Q_DIRECT_0` intra-frame GPU bubbles by cause
//!      (`same_batch_inter_cl`, `diff_batch_no_wait`, `cross_queue_rage_wait`, `upload_epoch_wait`,
//!      `runtime_dma_wait`, `before_present`) + 1 full single-frame timeline snapshot.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::*;

use crate::profile;

pub const WAIT_RAGE_SYNC: u8 = 1 << 0;
pub const WAIT_UPLOAD_EPOCH: u8 = 1 << 1;
pub const WAIT_RUNTIME_DMA: u8 = 1 << 2;

const MAX_TS_SLOTS: usize = 8 * 32768;

#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_DIAG_GPU_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
fn active() -> bool {
    enabled() && profile::in_window()
}

// =============================================================================
// 1. Barrier Census Counters
// =============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct EnhSig {
    q_comp: u8,
    ty: u8, // 0=Global, 1=Tex, 2=Buf
    sync_before: u32,
    sync_after: u32,
    acc_before: u32,
    acc_after: u32,
    lay_before: i32,
    lay_after: i32,
    flags: u32,
}

#[derive(Default)]
struct AuditMaps {
    enh_sigs: FxHashMap<EnhSig, u64>,
    timeline_sample: String,
    timeline_captured: bool,
    slow_timeline_sample: String,
    slow_timeline_captured: bool,
    slow_timeline_bubble_ns: f64,
}

static MAPS: OnceLock<Mutex<AuditMaps>> = OnceLock::new();
fn maps() -> &'static Mutex<AuditMaps> {
    MAPS.get_or_init(|| Mutex::new(AuditMaps::default()))
}

// Emitter call & barrier counters
static EMIT_CL7_GFX_CALLS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_GFX_GROUPS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_GFX_BARS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_COMP_CALLS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_COMP_GROUPS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_COMP_BARS: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_BACK_TO_BACK_GFX: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_BACK_TO_BACK_COMP: AtomicU64 = AtomicU64::new(0);
static EMIT_CL7_SIZE_BUCKETS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5]; // 1, 2..4, 5..16, 17..64, >64

static LEGACY_CALLS_GFX: AtomicU64 = AtomicU64::new(0);
static LEGACY_CALLS_COMP: AtomicU64 = AtomicU64::new(0);
static LEGACY_TRANS: AtomicU64 = AtomicU64::new(0);
static LEGACY_ALIAS: AtomicU64 = AtomicU64::new(0);
static LEGACY_UAV_RES: AtomicU64 = AtomicU64::new(0);
static LEGACY_UAV_NULL_GFX: AtomicU64 = AtomicU64::new(0);
static LEGACY_UAV_NULL_COMP: AtomicU64 = AtomicU64::new(0);

static DEPTHBLIT_BAR_CALLS: AtomicU64 = AtomicU64::new(0);
static DEPTHBLIT_BARS: AtomicU64 = AtomicU64::new(0);
static PRESENT_BAR_CALLS: AtomicU64 = AtomicU64::new(0);
static PRESENT_BARS: AtomicU64 = AtomicU64::new(0);
static PRESENT_UI_COMP_DRAWS: AtomicU64 = AtomicU64::new(0);
static SRCLEAR_BAR_CALLS: AtomicU64 = AtomicU64::new(0);
static READBACK_BAR_CALLS: AtomicU64 = AtomicU64::new(0);
static GAME_WRITE_TS_CALLS: AtomicU64 = AtomicU64::new(0);

// Enhanced barrier fine breakdown (index 0 = Direct, 1 = Compute)
static ENH_GLOBAL: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static ENH_TEX: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static ENH_BUF: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

static ENH_SB_ALL_GLOB: AtomicU64 = AtomicU64::new(0);
static ENH_SB_ALL_TEX: AtomicU64 = AtomicU64::new(0);
static ENH_SB_ALL_BUF: AtomicU64 = AtomicU64::new(0);
static ENH_SA_ALL_GLOB: AtomicU64 = AtomicU64::new(0);
static ENH_SA_ALL_TEX_ALIAS: AtomicU64 = AtomicU64::new(0);
static ENH_SA_ALL_TEX_OTHER: AtomicU64 = AtomicU64::new(0);
static ENH_SA_ALL_BUF_NOACC: AtomicU64 = AtomicU64::new(0);
static ENH_SA_ALL_BUF_OTHER: AtomicU64 = AtomicU64::new(0);

static ENH_ALIAS_DEACT_TEX: AtomicU64 = AtomicU64::new(0);
static ENH_ALIAS_ACT_TEX_DISCARD: AtomicU64 = AtomicU64::new(0);
static ENH_ALIAS_ACT_TEX_NODISCARD: AtomicU64 = AtomicU64::new(0);
static ENH_UAV_TO_UAV_GLOB: AtomicU64 = AtomicU64::new(0);
static ENH_UAV_TO_UAV_TEX: AtomicU64 = AtomicU64::new(0);
static ENH_UAV_TO_UAV_BUF: AtomicU64 = AtomicU64::new(0);
static ENH_SPLIT_NONE_BEFORE: AtomicU64 = AtomicU64::new(0);
static ENH_SPLIT_NONE_AFTER: AtomicU64 = AtomicU64::new(0);
static ENH_NOOP_READ_READ: AtomicU64 = AtomicU64::new(0);
static ENH_NOOP_SYNC_NONE_BOTH: AtomicU64 = AtomicU64::new(0);
static ENH_SAME_RES_DUP_TEX: AtomicU64 = AtomicU64::new(0);
static ENH_SAME_RES_DUP_BUF: AtomicU64 = AtomicU64::new(0);

// Queue submit & sync counters
static EXEC_BATCH_BY_SLOT: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static EXEC_CLS_BY_SLOT: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static EXEC_WAIT_BUF: AtomicU64 = AtomicU64::new(0);
static EXEC_WAIT_TEX: AtomicU64 = AtomicU64::new(0);
static EXEC_WAIT_DTEX: AtomicU64 = AtomicU64::new(0);
static SYNC_SIG_BY_SLOT: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static SYNC_WAIT_RAGE_BY_SLOT: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static SYNC_WAIT_UPEPOCH_BY_SLOT: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

// Wait already-completed-at-submit diagnostic counters
static WAIT_DONE_RAGE_DIR: AtomicU64 = AtomicU64::new(0);
static WAIT_DONE_RAGE_COMP: AtomicU64 = AtomicU64::new(0);
static WAIT_DONE_UPEPOCH: AtomicU64 = AtomicU64::new(0);
static WAIT_DONE_DMA: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// 2. Per-CL Submission Metadata & Intra-Frame GPU Bubble Decomposition
// =============================================================================

#[derive(Clone, Copy, Default)]
pub struct ClSubmitMeta {
    pub valid: bool,
    pub batch_id: u32,
    pub wd_slot: u8,
    pub wait_mask: u8,
    pub idx_in_batch: u16,
    pub batch_cl_cnt: u16,
    pub cl_barriers: u16,
    pub cl_ops: u16,
    pub submit_qpc: u64,
}

static NEXT_BATCH_ID: AtomicU32 = AtomicU32::new(1);
static PENDING_WAIT_MASK: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
static CL_META: OnceLock<Mutex<Vec<ClSubmitMeta>>> = OnceLock::new();

fn cl_meta() -> &'static Mutex<Vec<ClSubmitMeta>> {
    CL_META.get_or_init(|| Mutex::new(vec![ClSubmitMeta::default(); MAX_TS_SLOTS]))
}

#[derive(Clone, Copy, Default)]
struct ClockCal {
    valid: bool,
    gpu_ns: f64,
    cpu_qpc: u64,
    qpc_freq: f64,
    gpu_freq: f64,
    samples: u64,
}

static CLOCK_CAL: OnceLock<Mutex<ClockCal>> = OnceLock::new();
fn clock_cal() -> &'static Mutex<ClockCal> {
    CLOCK_CAL.get_or_init(|| Mutex::new(ClockCal::default()))
}

/// Samples `ID3D12CommandQueue::GetClockCalibration` on `direct_queue` to map CPU QPC
/// submission timestamps onto the exact same nanosecond timeline as GPU `TIMESTAMP` queries.
pub fn maybe_refresh_clock_cal(direct_queue: &ID3D12CommandQueue, frame: u64) {
    if !active() {
        return;
    }
    let need = {
        let c = clock_cal().lock();
        !c.valid || frame % 30 == 0
    };
    if !need {
        return;
    }
    let gpu_freq = unsafe { direct_queue.GetTimestampFrequency().unwrap_or(0) } as f64;
    if gpu_freq <= 0.0 {
        return;
    }
    let (mut gpu_ts, mut cpu_ts) = (0u64, 0u64);
    if unsafe { direct_queue.GetClockCalibration(&mut gpu_ts, &mut cpu_ts) }.is_ok()
        && gpu_ts > 0
        && cpu_ts > 0
    {
        let mut c = clock_cal().lock();
        c.valid = true;
        c.gpu_ns = (gpu_ts as f64) * 1e9 / gpu_freq;
        c.cpu_qpc = cpu_ts;
        c.qpc_freq = crate::present::qpc_freq_hz();
        c.gpu_freq = gpu_freq;
        c.samples += 1;
    }
}

#[inline]
fn qpc_to_gpu_ns(cal: ClockCal, qpc: u64) -> Option<f64> {
    if !cal.valid || qpc == 0 || cal.qpc_freq <= 0.0 {
        return None;
    }
    let dq = (qpc as i128) - (cal.cpu_qpc as i128);
    Some(cal.gpu_ns + (dq as f64) * 1e9 / cal.qpc_freq)
}

#[derive(Default)]
struct BubbleAccum {
    frames: u64,
    direct_u_ns: f64,
    compute_u_ns: f64,
    compute_sum_ns: f64,
    global_u_ns: f64,
    direct_span_ns: f64,
    global_span_ns: f64,
    overlap_dc_ns: f64,
    comp_outside_dir_ns: f64,
    comp_self_overlap_ns: f64,
    comp_light_cl_ns: f64,
    comp_light_cl_cnt: u64,
    comp_light_cl_bars: u64,

    gap_same_batch_ns: f64,
    gap_same_batch_cnt: u64,
    gap_diff_nowait_ns: f64,
    gap_diff_nowait_cnt: u64,
    gap_rage_sync_ns: f64,
    gap_rage_sync_cnt: u64,
    gap_rage_sync_comp_busy_ns: f64,
    gap_upload_epoch_ns: f64,
    gap_upload_epoch_cnt: u64,
    gap_runtime_dma_ns: f64,
    gap_runtime_dma_cnt: u64,
    gap_before_present_ns: f64,
    gap_before_present_cnt: u64,
    gap_unknown_ns: f64,
    gap_unknown_cnt: u64,

    // Clock-calibrated orthogonal split: GPU starved waiting for CPU ExecuteCommandLists
    // (`sub_gpu_ns > cur_end`) vs post-submit wait (fence / WDDM / scheduler).
    cal_gap_cpu_late_tot_ns: f64,
    cal_gap_post_sub_tot_ns: f64,
    cal_nowait_cpu_late_ns: f64,
    cal_nowait_post_sub_ns: f64,
    cal_rage_cpu_late_ns: f64,
    cal_rage_post_sub_ns: f64,
    cal_rage_post_sub_comp_busy_ns: f64,
    cal_upepoch_cpu_late_ns: f64,
    cal_upepoch_post_sub_ns: f64,
    cal_dma_cpu_late_ns: f64,
    cal_dma_post_sub_ns: f64,
    cal_present_cpu_late_ns: f64,
    cal_present_post_sub_ns: f64,

    // Inter-frame gap across Present (consecutive harvested frames `bframe == prev_frame + 1`)
    prev_frame: u64,
    prev_dir_end_ns: f64,
    prev_glob_end_ns: f64,
    inter_frames: u64,
    inter_dir_gap_ns: f64,
    inter_glob_gap_ns: f64,
    inter_dir_cpu_late_ns: f64,
    inter_dir_post_sub_ns: f64,

    // Calibration sanity: observed `(gpu_t0 - cpu_submit_gpu_ns)` across all calibrated CLs
    cal_cl_cnt: u64,
    cal_sub_lead_min_ns: f64,
    cal_sub_lead_sum_ns: f64,
    cal_sub_lead_neg_cnt: u64,
}

static BUBBLE: OnceLock<Mutex<BubbleAccum>> = OnceLock::new();
fn bubble() -> &'static Mutex<BubbleAccum> {
    BUBBLE.get_or_init(|| Mutex::new(BubbleAccum::default()))
}

// =============================================================================
// Recording Hooks (all gated behind `enabled()` at call sites)
// =============================================================================

#[inline]
fn is_readonly_access(acc: u32) -> bool {
    const WRITE_MASK: u32 = (D3D12_BARRIER_ACCESS_RENDER_TARGET.0
        | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0
        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
        | D3D12_BARRIER_ACCESS_STREAM_OUTPUT.0
        | D3D12_BARRIER_ACCESS_COPY_DEST.0
        | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0
        | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_DECODE_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_PROCESS_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_ENCODE_WRITE.0) as u32;
    acc != 0 && acc != (D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32) && (acc & WRITE_MASK) == 0
}

pub fn note_enh_barrier_groups(
    is_comp: bool,
    gs: &[D3D12_BARRIER_GROUP],
    nb: u64,
    back_to_back: bool,
) {
    if !active() {
        return;
    }
    let qi = usize::from(is_comp);
    if is_comp {
        EMIT_CL7_COMP_CALLS.fetch_add(1, Ordering::Relaxed);
        EMIT_CL7_COMP_GROUPS.fetch_add(gs.len() as u64, Ordering::Relaxed);
        EMIT_CL7_COMP_BARS.fetch_add(nb, Ordering::Relaxed);
        if back_to_back {
            EMIT_CL7_BACK_TO_BACK_COMP.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        EMIT_CL7_GFX_CALLS.fetch_add(1, Ordering::Relaxed);
        EMIT_CL7_GFX_GROUPS.fetch_add(gs.len() as u64, Ordering::Relaxed);
        EMIT_CL7_GFX_BARS.fetch_add(nb, Ordering::Relaxed);
        if back_to_back {
            EMIT_CL7_BACK_TO_BACK_GFX.fetch_add(1, Ordering::Relaxed);
        }
    }
    let bkt = match nb {
        0..=1 => 0,
        2..=4 => 1,
        5..=16 => 2,
        17..=64 => 3,
        _ => 4,
    };
    EMIT_CL7_SIZE_BUCKETS[bkt].fetch_add(1, Ordering::Relaxed);

    let mut seen_tex: Vec<usize> = Vec::with_capacity(16);
    let mut seen_buf: Vec<usize> = Vec::with_capacity(16);
    let mut sig_batch: Vec<EnhSig> = Vec::with_capacity(nb.min(256) as usize);

    for g in gs {
        let cnt = g.NumBarriers as usize;
        if cnt == 0 {
            continue;
        }
        if g.Type == D3D12_BARRIER_TYPE_GLOBAL {
            let ptr = unsafe { g.Anonymous.pGlobalBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            ENH_GLOBAL[qi].fetch_add(cnt as u64, Ordering::Relaxed);
            for b in bs {
                let sb = b.SyncBefore.0 as u32;
                let sa = b.SyncAfter.0 as u32;
                let ab = b.AccessBefore.0 as u32;
                let aa = b.AccessAfter.0 as u32;
                if sb == 1 {
                    ENH_SB_ALL_GLOB.fetch_add(1, Ordering::Relaxed);
                }
                if sa == 1 {
                    ENH_SA_ALL_GLOB.fetch_add(1, Ordering::Relaxed);
                }
                if (ab & 0x10) != 0 && (aa & 0x10) != 0 {
                    ENH_UAV_TO_UAV_GLOB.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 {
                    ENH_SPLIT_NONE_BEFORE.fetch_add(1, Ordering::Relaxed);
                }
                if sa == 0 {
                    ENH_SPLIT_NONE_AFTER.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 && sa == 0 {
                    ENH_NOOP_SYNC_NONE_BOTH.fetch_add(1, Ordering::Relaxed);
                }
                sig_batch.push(EnhSig {
                    q_comp: qi as u8,
                    ty: 0,
                    sync_before: sb,
                    sync_after: sa,
                    acc_before: ab,
                    acc_after: aa,
                    lay_before: 0,
                    lay_after: 0,
                    flags: 0,
                });
            }
        } else if g.Type == D3D12_BARRIER_TYPE_TEXTURE {
            let ptr = unsafe { g.Anonymous.pTextureBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            ENH_TEX[qi].fetch_add(cnt as u64, Ordering::Relaxed);
            for b in bs {
                let sb = b.SyncBefore.0 as u32;
                let sa = b.SyncAfter.0 as u32;
                let ab = b.AccessBefore.0 as u32;
                let aa = b.AccessAfter.0 as u32;
                let lb = b.LayoutBefore.0;
                let la = b.LayoutAfter.0;
                let fl = b.Flags.0 as u32;
                let raw = unsafe { std::mem::transmute_copy::<_, usize>(&b.pResource) };
                if raw != 0 {
                    if seen_tex.contains(&raw) {
                        ENH_SAME_RES_DUP_TEX.fetch_add(1, Ordering::Relaxed);
                    } else {
                        seen_tex.push(raw);
                    }
                }
                if sb == 1 {
                    ENH_SB_ALL_TEX.fetch_add(1, Ordering::Relaxed);
                }
                if la == -1 {
                    ENH_ALIAS_DEACT_TEX.fetch_add(1, Ordering::Relaxed);
                    if sa == 1 {
                        ENH_SA_ALL_TEX_ALIAS.fetch_add(1, Ordering::Relaxed);
                    }
                } else if sa == 1 {
                    ENH_SA_ALL_TEX_OTHER.fetch_add(1, Ordering::Relaxed);
                }
                if lb == -1 {
                    if (fl & 1) != 0 {
                        ENH_ALIAS_ACT_TEX_DISCARD.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ENH_ALIAS_ACT_TEX_NODISCARD.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if (ab & 0x10) != 0 && (aa & 0x10) != 0 {
                    ENH_UAV_TO_UAV_TEX.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 {
                    ENH_SPLIT_NONE_BEFORE.fetch_add(1, Ordering::Relaxed);
                }
                if sa == 0 {
                    ENH_SPLIT_NONE_AFTER.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 && sa == 0 {
                    ENH_NOOP_SYNC_NONE_BOTH.fetch_add(1, Ordering::Relaxed);
                } else if lb == la && ab == aa && is_readonly_access(ab) {
                    ENH_NOOP_READ_READ.fetch_add(1, Ordering::Relaxed);
                }
                sig_batch.push(EnhSig {
                    q_comp: qi as u8,
                    ty: 1,
                    sync_before: sb,
                    sync_after: sa,
                    acc_before: ab,
                    acc_after: aa,
                    lay_before: lb,
                    lay_after: la,
                    flags: fl,
                });
            }
        } else if g.Type == D3D12_BARRIER_TYPE_BUFFER {
            let ptr = unsafe { g.Anonymous.pBufferBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            ENH_BUF[qi].fetch_add(cnt as u64, Ordering::Relaxed);
            for b in bs {
                let sb = b.SyncBefore.0 as u32;
                let sa = b.SyncAfter.0 as u32;
                let ab = b.AccessBefore.0 as u32;
                let aa = b.AccessAfter.0 as u32;
                let raw = unsafe { std::mem::transmute_copy::<_, usize>(&b.pResource) };
                if raw != 0 {
                    if seen_buf.contains(&raw) {
                        ENH_SAME_RES_DUP_BUF.fetch_add(1, Ordering::Relaxed);
                    } else {
                        seen_buf.push(raw);
                    }
                }
                if sb == 1 {
                    ENH_SB_ALL_BUF.fetch_add(1, Ordering::Relaxed);
                }
                if sa == 1 {
                    if aa == (D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32) {
                        ENH_SA_ALL_BUF_NOACC.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ENH_SA_ALL_BUF_OTHER.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if (ab & 0x10) != 0 && (aa & 0x10) != 0 {
                    ENH_UAV_TO_UAV_BUF.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 {
                    ENH_SPLIT_NONE_BEFORE.fetch_add(1, Ordering::Relaxed);
                }
                if sa == 0 {
                    ENH_SPLIT_NONE_AFTER.fetch_add(1, Ordering::Relaxed);
                }
                if sb == 0 && sa == 0 {
                    ENH_NOOP_SYNC_NONE_BOTH.fetch_add(1, Ordering::Relaxed);
                } else if ab == aa && is_readonly_access(ab) {
                    ENH_NOOP_READ_READ.fetch_add(1, Ordering::Relaxed);
                }
                sig_batch.push(EnhSig {
                    q_comp: qi as u8,
                    ty: 2,
                    sync_before: sb,
                    sync_after: sa,
                    acc_before: ab,
                    acc_after: aa,
                    lay_before: 0,
                    lay_after: 0,
                    flags: 0,
                });
            }
        }
    }

    if !sig_batch.is_empty() {
        let mut m = maps().lock();
        for s in sig_batch {
            *m.enh_sigs.entry(s).or_insert(0) += 1;
        }
    }
}

pub fn note_legacy_barriers(is_comp: bool, bs: &[D3D12_RESOURCE_BARRIER]) {
    if !active() {
        return;
    }
    if is_comp {
        LEGACY_CALLS_COMP.fetch_add(1, Ordering::Relaxed);
    } else {
        LEGACY_CALLS_GFX.fetch_add(1, Ordering::Relaxed);
    }
    for b in bs {
        if b.Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION {
            LEGACY_TRANS.fetch_add(1, Ordering::Relaxed);
        } else if b.Type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING {
            LEGACY_ALIAS.fetch_add(1, Ordering::Relaxed);
        } else if b.Type == D3D12_RESOURCE_BARRIER_TYPE_UAV {
            let p_raw = unsafe {
                let uav = &*b.Anonymous.UAV;
                std::mem::transmute_copy::<_, usize>(&uav.pResource)
            };
            if p_raw == 0 {
                if is_comp {
                    LEGACY_UAV_NULL_COMP.fetch_add(1, Ordering::Relaxed);
                } else {
                    LEGACY_UAV_NULL_GFX.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                LEGACY_UAV_RES.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[allow(dead_code)]
pub fn note_depthblit_barriers(bars: u64) {
    if !active() {
        return;
    }
    DEPTHBLIT_BAR_CALLS.fetch_add(1, Ordering::Relaxed);
    DEPTHBLIT_BARS.fetch_add(bars, Ordering::Relaxed);
}

pub fn note_present_barrier() {
    if !active() {
        return;
    }
    PRESENT_BAR_CALLS.fetch_add(1, Ordering::Relaxed);
    PRESENT_BARS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_present_ui_comp() {
    if !active() {
        return;
    }
    PRESENT_UI_COMP_DRAWS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_srclear_barrier() {
    if !active() {
        return;
    }
    SRCLEAR_BAR_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_readback_barrier() {
    if !active() {
        return;
    }
    READBACK_BAR_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_game_write_ts() {
    if !active() {
        return;
    }
    GAME_WRITE_TS_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_wait_already_done(is_dir: bool, is_upepoch: bool, is_dma: bool) {
    if !active() {
        return;
    }
    if is_dma {
        WAIT_DONE_DMA.fetch_add(1, Ordering::Relaxed);
    } else if is_upepoch {
        WAIT_DONE_UPEPOCH.fetch_add(1, Ordering::Relaxed);
    } else if is_dir {
        WAIT_DONE_RAGE_DIR.fetch_add(1, Ordering::Relaxed);
    } else {
        WAIT_DONE_RAGE_COMP.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn note_sync_node(wd_slot: u32, is_signal: bool, is_upload_epoch: bool) {
    if !enabled() {
        return;
    }
    let s = wd_slot as usize;
    if s < 16 {
        if !is_signal {
            let bit = if is_upload_epoch {
                WAIT_UPLOAD_EPOCH
            } else {
                WAIT_RAGE_SYNC
            } as u32;
            PENDING_WAIT_MASK[s].fetch_or(bit, Ordering::Relaxed);
        }
        if active() {
            if is_signal {
                SYNC_SIG_BY_SLOT[s].fetch_add(1, Ordering::Relaxed);
            } else if is_upload_epoch {
                SYNC_WAIT_UPEPOCH_BY_SLOT[s].fetch_add(1, Ordering::Relaxed);
            } else {
                SYNC_WAIT_RAGE_BY_SLOT[s].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

pub fn note_exec_batch_begin(
    wd_slot: u32,
    cl_cnt: usize,
    waited_buf: bool,
    waited_tex: bool,
    waited_dtex: bool,
) -> (u32, u8) {
    if !enabled() {
        return (0, 0);
    }
    let s = wd_slot as usize;
    let mut wmask = if s < 16 {
        PENDING_WAIT_MASK[s].swap(0, Ordering::Relaxed) as u8
    } else {
        0
    };
    if waited_buf || waited_tex || waited_dtex {
        wmask |= WAIT_RUNTIME_DMA;
    }
    if active() {
        if s < 16 {
            EXEC_BATCH_BY_SLOT[s].fetch_add(1, Ordering::Relaxed);
            EXEC_CLS_BY_SLOT[s].fetch_add(cl_cnt as u64, Ordering::Relaxed);
        }
        if waited_buf {
            EXEC_WAIT_BUF.fetch_add(1, Ordering::Relaxed);
        }
        if waited_tex {
            EXEC_WAIT_TEX.fetch_add(1, Ordering::Relaxed);
        }
        if waited_dtex {
            EXEC_WAIT_DTEX.fetch_add(1, Ordering::Relaxed);
        }
    }
    let bid = NEXT_BATCH_ID.fetch_add(1, Ordering::Relaxed);
    (bid, wmask)
}

pub fn tag_cl_submit(
    q0: u32,
    batch_id: u32,
    wd_slot: u8,
    wait_mask: u8,
    idx_in_batch: u16,
    batch_cl_cnt: u16,
    cl_barriers: u16,
    cl_ops: u16,
) {
    if !enabled() || (q0 as usize) >= MAX_TS_SLOTS {
        return;
    }
    let mut tbl = cl_meta().lock();
    tbl[q0 as usize] = ClSubmitMeta {
        valid: true,
        batch_id,
        wd_slot,
        wait_mask,
        idx_in_batch,
        batch_cl_cnt,
        cl_barriers,
        cl_ops,
        submit_qpc: crate::present::qpc_now_raw(),
    };
}

pub fn tag_present_submit(q0: u32) {
    if !enabled() || (q0 as usize) >= MAX_TS_SLOTS {
        return;
    }
    let bid = NEXT_BATCH_ID.fetch_add(1, Ordering::Relaxed);
    let mut tbl = cl_meta().lock();
    tbl[q0 as usize] = ClSubmitMeta {
        valid: true,
        batch_id: bid,
        wd_slot: 0,
        wait_mask: 0,
        idx_in_batch: 0,
        batch_cl_cnt: 1,
        cl_barriers: 0,
        cl_ops: 1,
        submit_qpc: crate::present::qpc_now_raw(),
    };
}

// =============================================================================
// 3. Per-Frame GPU Bubble & Async Overlap Harvester
// =============================================================================

fn overlap_with_intervals(a: f64, b: f64, ivs: &[(f64, f64)]) -> f64 {
    if b <= a || ivs.is_empty() {
        return 0.0;
    }
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for &(s, e) in ivs {
        let cs = s.max(a);
        let ce = e.min(b);
        if ce > cs {
            merged.push((cs, ce));
        }
    }
    if merged.is_empty() {
        return 0.0;
    }
    merged.sort_by(|x, y| x.0.total_cmp(&y.0));
    let mut tot = 0.0;
    let (mut cs, mut ce) = merged[0];
    for &(s, e) in &merged[1..] {
        if s <= ce {
            if e > ce {
                ce = e;
            }
        } else {
            tot += ce - cs;
            cs = s;
            ce = e;
        }
    }
    tot + (ce - cs)
}

pub fn on_frame_harvested(
    frame: u64,
    dir_spans: &[(f64, f64, u32, u8)],  // (t0_ns, t1_ns, q0, tag)
    comp_spans: &[(f64, f64, u32, u8)], // (t0_ns, t1_ns, q0, tag)
    d_u: f64,
    c_u: f64,
    g_u: f64,
    d_span: f64,
    g_span: f64,
) {
    if !enabled() {
        return;
    }
    let meta_snap: Vec<ClSubmitMeta> = {
        let tbl = cl_meta().lock();
        dir_spans
            .iter()
            .map(|x| {
                let idx = x.2 as usize;
                if idx < MAX_TS_SLOTS {
                    tbl[idx]
                } else {
                    ClSubmitMeta::default()
                }
            })
            .collect()
    };
    let comp_meta_snap: Vec<ClSubmitMeta> = {
        let tbl = cl_meta().lock();
        comp_spans
            .iter()
            .map(|x| {
                let idx = x.2 as usize;
                if idx < MAX_TS_SLOTS {
                    tbl[idx]
                } else {
                    ClSubmitMeta::default()
                }
            })
            .collect()
    };

    let mut d_order: Vec<(f64, f64, u8, ClSubmitMeta)> = dir_spans
        .iter()
        .zip(meta_snap.into_iter())
        .map(|(&(t0, t1, _, tag), m)| (t0, t1, tag, m))
        .collect();
    d_order.sort_by(|a, b| a.0.total_cmp(&b.0));

    let comp_ivs: Vec<(f64, f64)> = comp_spans.iter().map(|&(t0, t1, _, _)| (t0, t1)).collect();
    let c_sum: f64 = comp_ivs.iter().map(|&(t0, t1)| (t1 - t0).max(0.0)).sum();

    let cal = *clock_cal().lock();

    let mut acc = bubble().lock();
    acc.frames += 1;
    acc.direct_u_ns += d_u;
    acc.compute_u_ns += c_u;
    acc.compute_sum_ns += c_sum;
    acc.global_u_ns += g_u;
    acc.direct_span_ns += d_span;
    acc.global_span_ns += g_span;
    acc.overlap_dc_ns += (d_u + c_u - g_u).max(0.0);
    acc.comp_outside_dir_ns += (g_u - d_u).max(0.0);
    acc.comp_self_overlap_ns += (c_sum - c_u).max(0.0);
    for (&(t0, t1, _, _), m) in comp_spans.iter().zip(comp_meta_snap.iter()) {
        if m.valid && m.cl_ops > 0 && m.cl_ops <= 32 {
            acc.comp_light_cl_ns += (t1 - t0).max(0.0);
            acc.comp_light_cl_cnt += 1;
            acc.comp_light_cl_bars += m.cl_barriers as u64;
        }
    }

    // Track calibration lead sanity & inter-frame gap across consecutive harvested frames
    if cal.valid {
        for &(t0, _, _, m) in &d_order {
            if m.valid && let Some(sub_ns) = qpc_to_gpu_ns(cal, m.submit_qpc) {
                let lead = t0 - sub_ns;
                if acc.cal_cl_cnt == 0 || lead < acc.cal_sub_lead_min_ns {
                    acc.cal_sub_lead_min_ns = lead;
                }
                acc.cal_sub_lead_sum_ns += lead;
                acc.cal_cl_cnt += 1;
                if lead < -100_000.0 {
                    acc.cal_sub_lead_neg_cnt += 1;
                }
            }
        }
    }

    let d_first_t0 = d_order.first().map(|x| x.0).unwrap_or(0.0);
    let d_last_t1 = d_order.iter().map(|x| x.1).fold(0.0f64, f64::max);
    let g_first_t0 = d_order
        .iter()
        .map(|x| x.0)
        .chain(comp_ivs.iter().map(|x| x.0))
        .fold(f64::INFINITY, f64::min);
    let g_last_t1 = d_order
        .iter()
        .map(|x| x.1)
        .chain(comp_ivs.iter().map(|x| x.1))
        .fold(0.0f64, f64::max);

    if acc.prev_frame > 0 && frame == acc.prev_frame + 1 && !d_order.is_empty() && acc.prev_dir_end_ns > 0.0 {
        let ig_dir = (d_first_t0 - acc.prev_dir_end_ns).max(0.0);
        let ig_glob = if g_first_t0.is_finite() && acc.prev_glob_end_ns > 0.0 {
            (g_first_t0 - acc.prev_glob_end_ns).max(0.0)
        } else {
            0.0
        };
        // Ignore abnormal multi-second pauses
        if ig_dir < 200e6 {
            acc.inter_frames += 1;
            acc.inter_dir_gap_ns += ig_dir;
            acc.inter_glob_gap_ns += ig_glob;
            if let Some(first_sub_ns) = d_order.first().and_then(|x| if x.3.valid { qpc_to_gpu_ns(cal, x.3.submit_qpc) } else { None }) {
                let cpu_late = (first_sub_ns - acc.prev_dir_end_ns).clamp(0.0, ig_dir);
                acc.inter_dir_cpu_late_ns += cpu_late;
                acc.inter_dir_post_sub_ns += (ig_dir - cpu_late).max(0.0);
            }
        }
    }
    if !d_order.is_empty() {
        acc.prev_frame = frame;
        acc.prev_dir_end_ns = d_last_t1;
        acc.prev_glob_end_ns = g_last_t1;
    }

    let mut cur_end = if let Some(first) = d_order.first() {
        first.1
    } else {
        0.0
    };
    let mut prev_meta = d_order.first().map(|x| x.3).unwrap_or_default();

    for &(t0, t1, tag, m) in d_order.iter().skip(1) {
        if t0 > cur_end {
            let gap = t0 - cur_end;
            let sub_ns_opt = if m.valid {
                qpc_to_gpu_ns(cal, m.submit_qpc)
            } else {
                None
            };
            let (cpu_late, post_sub) = if let Some(sub_ns) = sub_ns_opt {
                let cl = (sub_ns - cur_end).clamp(0.0, gap);
                (cl, (gap - cl).max(0.0))
            } else {
                (0.0, gap)
            };
            if sub_ns_opt.is_some() {
                acc.cal_gap_cpu_late_tot_ns += cpu_late;
                acc.cal_gap_post_sub_tot_ns += post_sub;
            }
            if tag == profile::GPU_TAG_NATIVE_PRESENT_BLIT {
                acc.gap_before_present_ns += gap;
                acc.gap_before_present_cnt += 1;
                if sub_ns_opt.is_some() {
                    acc.cal_present_cpu_late_ns += cpu_late;
                    acc.cal_present_post_sub_ns += post_sub;
                }
            } else if !m.valid {
                acc.gap_unknown_ns += gap;
                acc.gap_unknown_cnt += 1;
            } else if prev_meta.valid && m.batch_id == prev_meta.batch_id {
                acc.gap_same_batch_ns += gap;
                acc.gap_same_batch_cnt += 1;
            } else if (m.wait_mask & WAIT_RAGE_SYNC) != 0 {
                acc.gap_rage_sync_ns += gap;
                acc.gap_rage_sync_cnt += 1;
                acc.gap_rage_sync_comp_busy_ns += overlap_with_intervals(cur_end, t0, &comp_ivs);
                if let Some(sub_ns) = sub_ns_opt {
                    acc.cal_rage_cpu_late_ns += cpu_late;
                    acc.cal_rage_post_sub_ns += post_sub;
                    let ps_start = cur_end.max(sub_ns).min(t0);
                    acc.cal_rage_post_sub_comp_busy_ns += overlap_with_intervals(ps_start, t0, &comp_ivs);
                }
            } else if (m.wait_mask & WAIT_UPLOAD_EPOCH) != 0 {
                acc.gap_upload_epoch_ns += gap;
                acc.gap_upload_epoch_cnt += 1;
                if sub_ns_opt.is_some() {
                    acc.cal_upepoch_cpu_late_ns += cpu_late;
                    acc.cal_upepoch_post_sub_ns += post_sub;
                }
            } else if (m.wait_mask & WAIT_RUNTIME_DMA) != 0 {
                acc.gap_runtime_dma_ns += gap;
                acc.gap_runtime_dma_cnt += 1;
                if sub_ns_opt.is_some() {
                    acc.cal_dma_cpu_late_ns += cpu_late;
                    acc.cal_dma_post_sub_ns += post_sub;
                }
            } else {
                acc.gap_diff_nowait_ns += gap;
                acc.gap_diff_nowait_cnt += 1;
                if sub_ns_opt.is_some() {
                    acc.cal_nowait_cpu_late_ns += cpu_late;
                    acc.cal_nowait_post_sub_ns += post_sub;
                }
            }
        }
        if t1 > cur_end {
            cur_end = t1;
            prev_meta = m;
        }
    }

    let dir_bubble_ns = (d_span - d_u).max(0.0);
    let should_snap = acc.frames == 300;
    let should_slow_snap = acc.frames >= 80 && (dir_bubble_ns >= 3.0e6 || d_span >= 22.0e6);
    drop(acc);

    let format_timeline = |title: &str| -> String {
        let mut s = String::with_capacity(8192);
        let base_t = d_order
            .iter()
            .map(|x| x.0)
            .chain(comp_spans.iter().map(|x| x.0))
            .fold(f64::INFINITY, f64::min);
        let _ = writeln!(
            s,
            "  {title} (Frame #{frame}, Q_DIR={} CLs, Q_COMP={} CLs):",
            d_order.len(),
            comp_spans.len()
        );
        let _ = writeln!(
            s,
            "    Frame totals: Global={:.3}ms (span={:.3}ms) | Q_DIR={:.3}ms (span={:.3}ms, bubble={:.3}ms) | Q_COMP_u={:.3}ms (sum={:.3}ms)",
            g_u / 1e6,
            g_span / 1e6,
            d_u / 1e6,
            d_span / 1e6,
            (d_span - d_u).max(0.0) / 1e6,
            c_u / 1e6,
            c_sum / 1e6,
        );
        let mut c_order: Vec<(f64, f64, ClSubmitMeta)> = comp_spans
            .iter()
            .zip(comp_meta_snap.iter().copied())
            .map(|(&(t0, t1, _, _), m)| (t0, t1, m))
            .collect();
        c_order.sort_by(|a, b| a.0.total_cmp(&b.0));
        let _ = writeln!(s, "    Q_COMPUTE CLs (sorted by GPU start t0 relative to frame start):");
        for (i, &(t0, t1, m)) in c_order.iter().enumerate() {
            let sub_rel = if m.valid {
                qpc_to_gpu_ns(cal, m.submit_qpc)
                    .map(|sn| format!("{:7.3}ms", (sn - base_t) / 1e6))
                    .unwrap_or_else(|| "    N/A".to_string())
            } else {
                "    N/A".to_string()
            };
            let _ = writeln!(
                s,
                "      COMP#{:02}: {:7.3}..{:7.3} ms (dt={:6.3} ms, sub={sub_rel}) | slot={} batch={} ({}/{}) wmask={:#x} bars={} ops={}",
                i,
                (t0 - base_t) / 1e6,
                (t1 - base_t) / 1e6,
                (t1 - t0) / 1e6,
                m.wd_slot,
                m.batch_id,
                m.idx_in_batch,
                m.batch_cl_cnt,
                m.wait_mask,
                m.cl_barriers,
                m.cl_ops,
            );
        }
        let _ = writeln!(s, "    Q_DIRECT_0 gaps >= 0.015 ms (sorted by GPU time, clock-calibrated CPU submit):");
        let qpc_freq = crate::present::qpc_freq_hz();
        let mut ce = d_order[0].1;
        let mut pm = d_order[0].3;
        let mut g_idx = 0usize;
        for (idx, &(t0, t1, tag, m)) in d_order.iter().enumerate().skip(1) {
            if t0 > ce {
                let gap = t0 - ce;
                let gap_ms = gap / 1e6;
                if gap_ms >= 0.015 {
                    g_idx += 1;
                    let comp_ov = overlap_with_intervals(ce, t0, &comp_ivs) / 1e6;
                    let sub_dt_ms = if pm.valid && m.valid && pm.submit_qpc > 0 && m.submit_qpc >= pm.submit_qpc {
                        (m.submit_qpc - pm.submit_qpc) as f64 * 1000.0 / qpc_freq
                    } else {
                        0.0
                    };
                    let (sub_rel_s, cpu_late_ms, post_sub_ms) = if m.valid
                        && let Some(sub_ns) = qpc_to_gpu_ns(cal, m.submit_qpc)
                    {
                        let cl = (sub_ns - ce).clamp(0.0, gap);
                        (format!("{:7.3}", (sub_ns - base_t) / 1e6), cl / 1e6, (gap - cl).max(0.0) / 1e6)
                    } else {
                        ("    N/A".to_string(), 0.0, gap_ms)
                    };
                    let kind = if tag == profile::GPU_TAG_NATIVE_PRESENT_BLIT {
                        "BEFORE_PRESENT"
                    } else if !m.valid {
                        "UNKNOWN"
                    } else if pm.valid && m.batch_id == pm.batch_id {
                        "SAME_BATCH"
                    } else if (m.wait_mask & WAIT_RAGE_SYNC) != 0 {
                        "RAGE_SYNC_WAIT"
                    } else if (m.wait_mask & WAIT_UPLOAD_EPOCH) != 0 {
                        "UPLOAD_EPOCH_WAIT"
                    } else if (m.wait_mask & WAIT_RUNTIME_DMA) != 0 {
                        "RUNTIME_DMA_WAIT"
                    } else {
                        "DIFF_BATCH_NOWAIT"
                    };
                    let _ = writeln!(
                        s,
                        "      GAP#{:02}: {:7.3}..{:7.3} ms (gap={:6.3}ms | cpu_late={:6.3}ms post_sub={:6.3}ms | sub={sub_rel_s}ms comp_ov={:5.3}ms sub_dt={:6.3}ms) | {:17} | cl#{:03} b {}->{} ({}/{}) wm={:#x} next={:.3}ms",
                        g_idx,
                        (ce - base_t) / 1e6,
                        (t0 - base_t) / 1e6,
                        gap_ms,
                        cpu_late_ms,
                        post_sub_ms,
                        comp_ov,
                        sub_dt_ms,
                        kind,
                        idx,
                        pm.batch_id,
                        m.batch_id,
                        m.idx_in_batch,
                        m.batch_cl_cnt,
                        m.wait_mask,
                        (t1 - t0) / 1e6,
                    );
                }
            }
            if t1 > ce {
                ce = t1;
                pm = m;
            }
        }
        s
    };

    if should_snap && !d_order.is_empty() {
        let mut mp = maps().lock();
        if !mp.timeline_captured {
            mp.timeline_captured = true;
            mp.timeline_sample = format_timeline("[3F-5] Representative Single-Frame GPU+CPU Timeline");
        }
    }
    if should_slow_snap && !d_order.is_empty() {
        let mut mp = maps().lock();
        if !mp.slow_timeline_captured || dir_bubble_ns > mp.slow_timeline_bubble_ns * 1.25 {
            mp.slow_timeline_captured = true;
            mp.slow_timeline_bubble_ns = dir_bubble_ns;
            mp.slow_timeline_sample = format_timeline("[3F-6] High-Bubble / Slow-Frame GPU+CPU Timeline");
        }
    }
}

// =============================================================================
// 4. Report Formatter (Appended to profile_report.txt as Section [3F])
// =============================================================================

pub fn append_report(out: &mut String, nf: f64) {
    if !enabled() {
        return;
    }
    let _ = writeln!(
        out,
        "\n=== [3F] RUNTIME GPU MECHANISMS AUDIT (GTA6_DIAG_GPU_AUDIT=1, nf={nf:.0}) ==="
    );

    // [3F-1] Barrier Emitter Breakdown
    let cg_c = EMIT_CL7_GFX_CALLS.load(Ordering::Relaxed);
    let cg_g = EMIT_CL7_GFX_GROUPS.load(Ordering::Relaxed);
    let cg_b = EMIT_CL7_GFX_BARS.load(Ordering::Relaxed);
    let cc_c = EMIT_CL7_COMP_CALLS.load(Ordering::Relaxed);
    let cc_g = EMIT_CL7_COMP_GROUPS.load(Ordering::Relaxed);
    let cc_b = EMIT_CL7_COMP_BARS.load(Ordering::Relaxed);
    let b2b_g = EMIT_CL7_BACK_TO_BACK_GFX.load(Ordering::Relaxed);
    let b2b_c = EMIT_CL7_BACK_TO_BACK_COMP.load(Ordering::Relaxed);

    let lg_c = LEGACY_CALLS_GFX.load(Ordering::Relaxed);
    let lc_c = LEGACY_CALLS_COMP.load(Ordering::Relaxed);
    let l_tr = LEGACY_TRANS.load(Ordering::Relaxed);
    let l_al = LEGACY_ALIAS.load(Ordering::Relaxed);
    let l_ur = LEGACY_UAV_RES.load(Ordering::Relaxed);
    let l_ung = LEGACY_UAV_NULL_GFX.load(Ordering::Relaxed);
    let l_unc = LEGACY_UAV_NULL_COMP.load(Ordering::Relaxed);
    let l_tot = l_tr + l_al + l_ur + l_ung + l_unc;

    let db_c = DEPTHBLIT_BAR_CALLS.load(Ordering::Relaxed);
    let db_b = DEPTHBLIT_BARS.load(Ordering::Relaxed);
    let pr_c = PRESENT_BAR_CALLS.load(Ordering::Relaxed);
    let pr_b = PRESENT_BARS.load(Ordering::Relaxed);
    let pr_ui = PRESENT_UI_COMP_DRAWS.load(Ordering::Relaxed);
    let sr_c = SRCLEAR_BAR_CALLS.load(Ordering::Relaxed);
    let rb_c = READBACK_BAR_CALLS.load(Ordering::Relaxed);
    let gts_c = GAME_WRITE_TS_CALLS.load(Ordering::Relaxed);

    let _ = writeln!(out, "  [3F-1] Barriers by Emitter & API (Enhanced cl7.Barrier vs Legacy ResourceBarrier):");
    let _ = writeln!(
        out,
        "    cl_flush_barriers_rage (GFX,  Enhanced): {:7.1} calls/f | {:7.1} groups/f | {:7.1} bars/f | back_to_back={:.1}/f",
        cg_c as f64 / nf,
        cg_g as f64 / nf,
        cg_b as f64 / nf,
        b2b_g as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    cl_flush_barriers_rage (COMP, Enhanced): {:7.1} calls/f | {:7.1} groups/f | {:7.1} bars/f | back_to_back={:.1}/f",
        cc_c as f64 / nf,
        cc_g as f64 / nf,
        cc_b as f64 / nf,
        b2b_c as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    cl7.Barrier call-size buckets          : 1={:.1}/f | 2..4={:.1}/f | 5..16={:.1}/f | 17..64={:.1}/f | >64={:.1}/f",
        EMIT_CL7_SIZE_BUCKETS[0].load(Ordering::Relaxed) as f64 / nf,
        EMIT_CL7_SIZE_BUCKETS[1].load(Ordering::Relaxed) as f64 / nf,
        EMIT_CL7_SIZE_BUCKETS[2].load(Ordering::Relaxed) as f64 / nf,
        EMIT_CL7_SIZE_BUCKETS[3].load(Ordering::Relaxed) as f64 / nf,
        EMIT_CL7_SIZE_BUCKETS[4].load(Ordering::Relaxed) as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    gta6_native_cl_barrier (Legacy RB)     : {:7.1} calls/f (gfx={:.1}, comp={:.1}) | {:7.1} bars/f [TRANS={:.1}, ALIAS={:.1}, UAV_RES={:.1}, UAV_NULL_GFX={:.1}, UAV_NULL_COMP={:.1}]",
        (lg_c + lc_c) as f64 / nf,
        lg_c as f64 / nf,
        lc_c as f64 / nf,
        l_tot as f64 / nf,
        l_tr as f64 / nf,
        l_al as f64 / nf,
        l_ur as f64 / nf,
        l_ung as f64 / nf,
        l_unc as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    Runtime-injected barriers (uncounted in [2] unless via emit_single_tex): depth_blit={:.1} calls/{:.1} bars | present={:.1} calls/{:.1} bars (ui_comp={:.2}/f) | sr_clear={:.1}/f | readback={:.1}/f",
        db_c as f64 / nf,
        db_b as f64 / nf,
        pr_c as f64 / nf,
        pr_b as f64 / nf,
        pr_ui as f64 / nf,
        sr_c as f64 / nf,
        rb_c as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    Game WriteTimestamp (EndQuery+Resolve) : {:.2}/f",
        gts_c as f64 / nf
    );

    // [3F-2] Enhanced Barrier Type & Drain Classification
    let eg0 = ENH_GLOBAL[0].load(Ordering::Relaxed) as f64 / nf;
    let eg1 = ENH_GLOBAL[1].load(Ordering::Relaxed) as f64 / nf;
    let et0 = ENH_TEX[0].load(Ordering::Relaxed) as f64 / nf;
    let et1 = ENH_TEX[1].load(Ordering::Relaxed) as f64 / nf;
    let eb0 = ENH_BUF[0].load(Ordering::Relaxed) as f64 / nf;
    let eb1 = ENH_BUF[1].load(Ordering::Relaxed) as f64 / nf;
    let _ = writeln!(out, "\n  [3F-2] Enhanced Barriers Breakdown (cl_flush_barriers_rage):");
    let _ = writeln!(
        out,
        "    By Type   : GLOBAL={:.1}/f (gfx={eg0:.1}, comp={eg1:.1}) | TEXTURE={:.1}/f (gfx={et0:.1}, comp={et1:.1}) | BUFFER={:.1}/f (gfx={eb0:.1}, comp={eb1:.1})",
        eg0 + eg1,
        et0 + et1,
        eb0 + eb1,
    );
    let _ = writeln!(
        out,
        "    SYNC_ALL  : SyncBefore=ALL (glob={:.1}, tex={:.1}, buf={:.1}) | SyncAfter=ALL (glob={:.1}, tex_alias={:.1}, tex_other={:.1}, buf_noacc={:.1}, buf_other={:.1})",
        ENH_SB_ALL_GLOB.load(Ordering::Relaxed) as f64 / nf,
        ENH_SB_ALL_TEX.load(Ordering::Relaxed) as f64 / nf,
        ENH_SB_ALL_BUF.load(Ordering::Relaxed) as f64 / nf,
        ENH_SA_ALL_GLOB.load(Ordering::Relaxed) as f64 / nf,
        ENH_SA_ALL_TEX_ALIAS.load(Ordering::Relaxed) as f64 / nf,
        ENH_SA_ALL_TEX_OTHER.load(Ordering::Relaxed) as f64 / nf,
        ENH_SA_ALL_BUF_NOACC.load(Ordering::Relaxed) as f64 / nf,
        ENH_SA_ALL_BUF_OTHER.load(Ordering::Relaxed) as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    Alias/UAV : tex_deact(->UNDEF)={:.1}/f | tex_act(UNDEF->, DISCARD)={:.1}/f | tex_act(no_discard)={:.1}/f | UAV->UAV (glob={:.1}, tex={:.1}, buf={:.1})",
        ENH_ALIAS_DEACT_TEX.load(Ordering::Relaxed) as f64 / nf,
        ENH_ALIAS_ACT_TEX_DISCARD.load(Ordering::Relaxed) as f64 / nf,
        ENH_ALIAS_ACT_TEX_NODISCARD.load(Ordering::Relaxed) as f64 / nf,
        ENH_UAV_TO_UAV_GLOB.load(Ordering::Relaxed) as f64 / nf,
        ENH_UAV_TO_UAV_TEX.load(Ordering::Relaxed) as f64 / nf,
        ENH_UAV_TO_UAV_BUF.load(Ordering::Relaxed) as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    Split/Dup : SyncBefore=NONE={:.1}/f | SyncAfter=NONE={:.1}/f | noop(sync_none_both)={:.1}/f | noop(read->read_same)={:.1}/f | same_res_dup_in_call (tex={:.1}, buf={:.1})",
        ENH_SPLIT_NONE_BEFORE.load(Ordering::Relaxed) as f64 / nf,
        ENH_SPLIT_NONE_AFTER.load(Ordering::Relaxed) as f64 / nf,
        ENH_NOOP_SYNC_NONE_BOTH.load(Ordering::Relaxed) as f64 / nf,
        ENH_NOOP_READ_READ.load(Ordering::Relaxed) as f64 / nf,
        ENH_SAME_RES_DUP_TEX.load(Ordering::Relaxed) as f64 / nf,
        ENH_SAME_RES_DUP_BUF.load(Ordering::Relaxed) as f64 / nf,
    );

    let mp = maps().lock();
    let mut sigs: Vec<_> = mp.enh_sigs.iter().map(|(&k, &v)| (k, v)).collect();
    sigs.sort_by(|a, b| b.1.cmp(&a.1));
    let _ = writeln!(out, "    Top-20 Enhanced Barrier Signatures:");
    for (i, (s, c)) in sigs.iter().take(20).enumerate() {
        let q = if s.q_comp != 0 { "COMP" } else { "GFX " };
        let ty = match s.ty {
            0 => "GLOB",
            1 => "TEX ",
            _ => "BUF ",
        };
        let _ = writeln!(
            out,
            "      #{:02} {:7.1}/f | {q} {ty} | sync={:#x}->{:#x} acc={:#x}->{:#x} lay={}->{} fl={:#x}",
            i + 1,
            *c as f64 / nf,
            s.sync_before,
            s.sync_after,
            s.acc_before,
            s.acc_after,
            s.lay_before,
            s.lay_after,
            s.flags,
        );
    }

    // [3F-4] Queue Submit, Sync, Async Compute Overlap & Q_DIRECT Bubble Decomposition
    let _ = writeln!(out, "\n  [3F-4] Queue Submissions, Cross-Queue Sync, Async Overlap & Q_DIRECT Bubble Decomposition:");
    for s in 0..16 {
        let b = EXEC_BATCH_BY_SLOT[s].load(Ordering::Relaxed);
        let c = EXEC_CLS_BY_SLOT[s].load(Ordering::Relaxed);
        let sig = SYNC_SIG_BY_SLOT[s].load(Ordering::Relaxed);
        let wr = SYNC_WAIT_RAGE_BY_SLOT[s].load(Ordering::Relaxed);
        let wu = SYNC_WAIT_UPEPOCH_BY_SLOT[s].load(Ordering::Relaxed);
        if b > 0 || sig > 0 || wr > 0 || wu > 0 {
            let _ = writeln!(
                out,
                "    wd_slot[{s:2}]: exec_batches={:5.1}/f ({:6.1} CLs/f) | rage_sig={:5.1}/f | rage_wait={:5.1}/f | upload_epoch_wait={:5.1}/f",
                b as f64 / nf,
                c as f64 / nf,
                sig as f64 / nf,
                wr as f64 / nf,
                wu as f64 / nf,
            );
        }
    }
    let _ = writeln!(
        out,
        "    Runtime DMA Waits in queue_exec_rage: buf={:.2}/f | tex={:.2}/f | dtex={:.2}/f",
        EXEC_WAIT_BUF.load(Ordering::Relaxed) as f64 / nf,
        EXEC_WAIT_TEX.load(Ordering::Relaxed) as f64 / nf,
        EXEC_WAIT_DTEX.load(Ordering::Relaxed) as f64 / nf,
    );
    let _ = writeln!(
        out,
        "    Wait Already-Completed at Submit: rage_dir={:.2}/f | rage_comp={:.2}/f | upload_epoch={:.2}/f | dma_lock={:.2}/f",
        WAIT_DONE_RAGE_DIR.load(Ordering::Relaxed) as f64 / nf,
        WAIT_DONE_RAGE_COMP.load(Ordering::Relaxed) as f64 / nf,
        WAIT_DONE_UPEPOCH.load(Ordering::Relaxed) as f64 / nf,
        WAIT_DONE_DMA.load(Ordering::Relaxed) as f64 / nf,
    );

    let acc = bubble().lock();
    if acc.frames > 0 {
        let gf = acc.frames as f64;
        let d_u = acc.direct_u_ns / (1e6 * gf);
        let c_u = acc.compute_u_ns / (1e6 * gf);
        let c_sum = acc.compute_sum_ns / (1e6 * gf);
        let g_u = acc.global_u_ns / (1e6 * gf);
        let d_sp = acc.direct_span_ns / (1e6 * gf);
        let g_sp = acc.global_span_ns / (1e6 * gf);
        let ov_dc = acc.overlap_dc_ns / (1e6 * gf);
        let c_out = acc.comp_outside_dir_ns / (1e6 * gf);
        let c_self = acc.comp_self_overlap_ns / (1e6 * gf);
        let _ = writeln!(
            out,
            "    Async Compute Overlap (n={}): Q_DIR={d_u:.3}ms | Q_COMP_union={c_u:.3}ms (sum={c_sum:.3}ms, self_ov={c_self:.3}ms) | Global={g_u:.3}ms | Overlap(Dir∩Comp)={ov_dc:.3}ms ({:.1}% of Comp_u) | NonOverlapped(Comp\\Dir)={c_out:.3}ms ({:.1}% of Comp_u)",
            acc.frames,
            100.0 * ov_dc / c_u.max(1e-6),
            100.0 * c_out / c_u.max(1e-6),
        );
        let _ = writeln!(
            out,
            "    Q_COMPUTE Light CLs (1..=32 ops, incl. COMP#00/#01): {:.3} ms/f ({:.1} CLs/f, {:.1} bars/f)",
            acc.comp_light_cl_ns / (1e6 * gf),
            acc.comp_light_cl_cnt as f64 / gf,
            acc.comp_light_cl_bars as f64 / gf,
        );
        let _ = writeln!(
            out,
            "    Intra-Frame Bubble Totals: Q_DIR span-busy={:.3}ms (span={d_sp:.3}ms) | Global span-busy={:.3}ms (span={g_sp:.3}ms)",
            (d_sp - d_u).max(0.0),
            (g_sp - g_u).max(0.0),
        );
        let _ = writeln!(
            out,
            "      - Same-batch inter-CL gaps       : {:6.3} ms/f ({:5.1} gaps/f)",
            acc.gap_same_batch_ns / (1e6 * gf),
            acc.gap_same_batch_cnt as f64 / gf,
        );
        let _ = writeln!(
            out,
            "      - Diff-batch (NO wait) gaps      : {:6.3} ms/f ({:5.1} gaps/f) [cpu_late={:.3}ms | post_sub={:.3}ms]",
            acc.gap_diff_nowait_ns / (1e6 * gf),
            acc.gap_diff_nowait_cnt as f64 / gf,
            acc.cal_nowait_cpu_late_ns / (1e6 * gf),
            acc.cal_nowait_post_sub_ns / (1e6 * gf),
        );
        let _ = writeln!(
            out,
            "      - Diff-batch RAGE cross-Q WAIT   : {:6.3} ms/f ({:5.1} gaps/f, Q_COMP busy={:.3} ms/f) [cpu_late={:.3}ms | post_sub={:.3}ms (comp_busy={:.3}ms)]",
            acc.gap_rage_sync_ns / (1e6 * gf),
            acc.gap_rage_sync_cnt as f64 / gf,
            acc.gap_rage_sync_comp_busy_ns / (1e6 * gf),
            acc.cal_rage_cpu_late_ns / (1e6 * gf),
            acc.cal_rage_post_sub_ns / (1e6 * gf),
            acc.cal_rage_post_sub_comp_busy_ns / (1e6 * gf),
        );
        let _ = writeln!(
            out,
            "      - Diff-batch upload_epoch WAIT   : {:6.3} ms/f ({:5.1} gaps/f) [cpu_late={:.3}ms | post_sub={:.3}ms]",
            acc.gap_upload_epoch_ns / (1e6 * gf),
            acc.gap_upload_epoch_cnt as f64 / gf,
            acc.cal_upepoch_cpu_late_ns / (1e6 * gf),
            acc.cal_upepoch_post_sub_ns / (1e6 * gf),
        );
        let _ = writeln!(
            out,
            "      - Diff-batch runtime DMA WAIT    : {:6.3} ms/f ({:5.1} gaps/f) [cpu_late={:.3}ms | post_sub={:.3}ms]",
            acc.gap_runtime_dma_ns / (1e6 * gf),
            acc.gap_runtime_dma_cnt as f64 / gf,
            acc.cal_dma_cpu_late_ns / (1e6 * gf),
            acc.cal_dma_post_sub_ns / (1e6 * gf),
        );
        let _ = writeln!(
            out,
            "      - Gap before Present Copy/Blit   : {:6.3} ms/f ({:5.1} gaps/f) [cpu_late={:.3}ms | post_sub={:.3}ms]",
            acc.gap_before_present_ns / (1e6 * gf),
            acc.gap_before_present_cnt as f64 / gf,
            acc.cal_present_cpu_late_ns / (1e6 * gf),
            acc.cal_present_post_sub_ns / (1e6 * gf),
        );
        if acc.gap_unknown_cnt > 0 {
            let _ = writeln!(
                out,
                "      - Unknown-meta gaps              : {:6.3} ms/f ({:5.1} gaps/f)",
                acc.gap_unknown_ns / (1e6 * gf),
                acc.gap_unknown_cnt as f64 / gf,
            );
        }
        let cal_snap = *clock_cal().lock();
        let _ = writeln!(
            out,
            "    Clock-Calibrated Bubble Summary (GetClockCalibration samples={}, cl_n={}, sub->gpu lead min={:.3}ms avg={:.3}ms neg>0.1ms={}):",
            cal_snap.samples,
            acc.cal_cl_cnt,
            acc.cal_sub_lead_min_ns / 1e6,
            if acc.cal_cl_cnt > 0 { acc.cal_sub_lead_sum_ns / (1e6 * acc.cal_cl_cnt as f64) } else { 0.0 },
            acc.cal_sub_lead_neg_cnt,
        );
        let _ = writeln!(
            out,
            "      - Intra-frame Q_DIR split        : cpu_late (waiting CPU ECL) = {:6.3} ms/f | post_sub (fence/WDDM/sched) = {:6.3} ms/f",
            acc.cal_gap_cpu_late_tot_ns / (1e6 * gf),
            acc.cal_gap_post_sub_tot_ns / (1e6 * gf),
        );
        let _ = writeln!(
            out,
            "      - Completed GPU waits elided     : {}",
            crate::queue::completed_waits_elided(),
        );
        if acc.inter_frames > 0 {
            let inf = acc.inter_frames as f64;
            let _ = writeln!(
                out,
                "      - Inter-frame gap (n={})        : Q_DIR={:6.3} ms/f [cpu_late={:.3}ms | post_sub={:.3}ms] | Global={:6.3} ms/f",
                acc.inter_frames,
                acc.inter_dir_gap_ns / (1e6 * inf),
                acc.inter_dir_cpu_late_ns / (1e6 * inf),
                acc.inter_dir_post_sub_ns / (1e6 * inf),
                acc.inter_glob_gap_ns / (1e6 * inf),
            );
        }
    }
    if !mp.timeline_sample.is_empty() {
        let _ = writeln!(out, "\n{}", mp.timeline_sample);
    }
    if !mp.slow_timeline_sample.is_empty() {
        let _ = writeln!(out, "\n{}", mp.slow_timeline_sample);
    }
}
