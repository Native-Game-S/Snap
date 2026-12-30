//! Native PC `StrandMeshHair` Per-Frame Variable-`dt` Time-Based Solver (Round 56).
//!
//! Architecture (zero 30 Hz fixed-step accumulator, zero hold frames, zero display smoothing,
//! zero 2x `g_sim_buf` overhead, zero runtime shader translation):
//! - Offline `tools/shader_compiler/gfx10_dxil/src/emit/smh_time_reparam.rs` converts all 6
//!   30 Hz-calibrated GPU formulas across `smh_sim_*` (both Wave64 & Wave32) to continuous
//!   variable-`dt` formulas anchored identically at `dt = 1/30 s`.
//! - Build-time EXE patch `smh_exp_damping_0x4ed93fa` replaces CPU linear damping
//!   `clamp(1 - k*dt, 1e-6, 1)` in `0x04ed92d0` with exact `dt_0 = 1/30`-anchored continuous
//!   exponential damping `clamp(1 - k/30, 1e-6, 1)^(30 * dt)`.
//! - Build-time EXE patches `cped_hair_dt_direct_0x429d505`, `cped_hair_f16_rne_0x51ee352`, and
//!   `smh_path_b_dt_sync_0x2bd3b5b` eliminate Xbox's 30 Hz 33-frame `dt` EMA & `50 ms` clamp in
//!   `CPedHair::Update` (`0x0429d220`) and synchronize `smh_inst[+0x3c]` (`f16(dt)`) with
//!   `M_frame` (`smh_inst[+0x00..+0x2f]`) across both Path A (`0x053d94f0 -> 0x051ee350`) and
//!   Path B (`0x02bd39a9..0x02bd3b60` raw render-bone fallback), preserving exact Galilean
//!   head-velocity cancellation (`R_n * v_{n-1} + t_n / dt_n == 0`) at high vehicle speed under
//!   arbitrary frame-time swings.
//! - Every active render frame runs `k = 1` single-step directly on stock `1x` `g_inst_buf` slot 0
//!   (`inst_idx`) across `[1/3000, 1/15] s`, keeping `M_frame` strictly in the same `t = 1.0`
//!   coordinate frame as `CS_UpdatePosePosition`'s `g_pose_buf` (`0x02bd5348`).
//! - Preserves stock RAGE's exact `1x g_sim_buf` hazard-free phase order (`0x02bd65c4..0x02bd6fbd`):
//!   all `prev`-reading passes (`CS_CachePrevPosition`, `CS_SolvePerVertConstraint`, paused
//!   `CS_CachePrevVelocity`) complete behind UAV barriers BEFORE `CS_InitSimBuffer` /
//!   `CS_EstimateStartPosition` / `CS_SolvePerSplineConstraint` / `CS_WavePerSplineConstraint_32`
//!   / `CS_RestoreSimVelocity` overwrite `cur` (whose atomic arena range overlaps previous frame's
//!   `prev` slots on `1x g_sim_buf`).
//! - Paused frames (`pass_mask & 0x40`) execute stock RAGE's native `CS_CachePrevPosition` ->
//!   `CS_CachePrevVelocity` -> `CS_RestoreSimVelocity` sequence in-place on stock `1x g_sim_buf`.
//! - Off-screen Cut-Preroll frames (`flags_e8 & 1`) retain exact Console-30 `dt_0 = 1/30` and
//!   `fps_ratio = 1.0` (`0x04ed93f6`) so cut-frame settling duration is FPS-invariant.

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::sync::OnceLock;

use crate::big0;

// =============================================================================
// Verified EXE RVAs (game_scarlett_master.exe)
// =============================================================================

const RVA_DT_GAME: usize = 0x0abb_ef4c;
const RVA_G_TASK_ARR: usize = 0x07c1_7738;
const RVA_G_TASK_CNT: usize = 0x07c1_7744;
const RVA_G_SORT_IDX: usize = 0x07c1_7748;
const RVA_G_INST_BUF_PTR: usize = 0x07c1_77c0;
const RVA_G_INST_BUF_CNT: usize = 0x07c1_77c8;
const RVA_G_SIM_BUF: usize = 0x07c1_77e0;
const RVA_G_POSE_BUF: usize = 0x07c1_77f0;
const RVA_G_HAS_PREROLL: usize = 0x07c1_78d9;
const RVA_G_MAX_PREROLL: usize = 0x07c1_78db;
const RVA_G_USE_WAVE32: usize = 0x07c1_78e0;

const RVA_FN_SMH_CALC_DT: usize = 0x04ed_92d0;
const RVA_FN_SMH_ASSIGN_SLOTS: usize = 0x04ed_9070;
const RVA_FN_SHADER_LOOKUP: usize = 0x02bd_7640;
const RVA_FN_PACK_CB0: usize = 0x055b_5d70;

const TASK_STRIDE: usize = 0xf0;
const INST_STRIDE: usize = 0x150;

/// Default fallback `dt = 1/30 s` when both `dt_inst_raw` and `dt_game` are unavailable.
const DT_DEFAULT: f64 = 1.0 / 30.0;
/// Single-step `k = 1` across the full legal `[1/3000, 1/15] s` range: keeps `M_frame` strictly
/// aligned with `CS_UpdatePosePosition`'s single `t = 1.0` `g_pose_buf` on `< 28 fps` turning
/// frames while continuous exponential damping + XPBD projections remain unconditionally stable.
const MAX_SUBSTEPS: usize = 1;

/// Console-30 `dt = 1/30` in binary16 (`0.033325195`), used ONLY for off-screen Cut-Preroll
/// (`flags_e8 & 1`) so camera-cut settling duration stays FPS-invariant.
const F16_PREROLL_DT: u16 = 0x2844;

// =============================================================================
// IEEE-754 Binary16 & Exponential Damping Helpers
// =============================================================================

#[inline]
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let exp = ((h >> 10) & 0x1F) as u32;
    let mant = (h & 0x03FF) as u32;
    if exp == 0 {
        if mant == 0 {
            return f32::from_bits(sign);
        }
        let mut e = 127 - 14;
        let mut m = mant;
        while (m & 0x0400) == 0 {
            m <<= 1;
            e -= 1;
        }
        m &= 0x03FF;
        f32::from_bits(sign | (e << 23) | (m << 13))
    } else if exp == 31 {
        f32::from_bits(sign | 0x7F80_0000 | (mant << 13))
    } else {
        f32::from_bits(sign | ((exp + (127 - 15)) << 23) | (mant << 13))
    }
}

/// IEEE-754 binary32 -> binary16 (round-to-nearest-even).
/// Across `[1/3000, 1/15]`, every value is a normal binary16 with `< 0.0488%` max relative error.
#[inline]
pub fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;

    if exp == 0xFF {
        // Inf or NaN
        return if mant == 0 {
            sign | 0x7C00
        } else {
            sign | 0x7C00 | ((mant >> 13) as u16).max(1)
        };
    }

    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7C00; // overflow -> Inf
    }
    if unbiased >= -14 {
        // Normal binary16
        let h_exp = ((unbiased + 15) as u32) << 10;
        let round_bit = 0x1000u32;
        let sticky = mant & 0x0FFF;
        let mut h_mant = mant >> 13;
        if (mant & round_bit) != 0 && (sticky != 0 || (h_mant & 1) != 0) {
            h_mant += 1;
            if h_mant == 0x0400 {
                let next_exp = (unbiased + 16) as u32;
                return if next_exp >= 31 {
                    sign | 0x7C00
                } else {
                    sign | ((next_exp << 10) as u16)
                };
            }
        }
        return sign | ((h_exp | h_mant) as u16);
    }
    if unbiased >= -24 {
        // Subnormal binary16
        let shift = (-14 - unbiased) as u32;
        let full_mant = mant | 0x0080_0000;
        let drop = shift + 13;
        let mut h_mant = full_mant >> drop;
        let rem_mask = (1u32 << drop) - 1;
        let rem = full_mant & rem_mask;
        let half = 1u32 << (drop - 1);
        if rem > half || (rem == half && (h_mant & 1) != 0) {
            h_mant += 1;
        }
        return sign | (h_mant as u16);
    }
    sign
}

/// Exact `dt_0 = 1/30`-anchored continuous exponential damping factor:
/// `d(k, dt) = clamp(clamp(1 - k / 30, 1e-6, 1)^(30 * dt), 1e-6, 1)`.
///
/// Properties:
/// - Matches RAGE's original linear formula `clamp(1 - k * dt, 1e-6, 1)` identically at `dt = 1/30`.
/// - Semigroup invariant: `d(k, dt_1) * d(k, dt_2) == d(k, dt_1 + dt_2)` across all FPS.
#[inline]
pub fn compute_exp_damping_factor(k: f32, dt: f32) -> f32 {
    if !k.is_finite() || !dt.is_finite() || dt <= 0.0 || k <= 0.0 {
        return 1.0;
    }
    let d30 = (1.0f64 - (k as f64) / 30.0).clamp(1.0e-6, 1.0);
    let factor = d30.powf(30.0 * (dt as f64));
    (factor as f32).clamp(1.0e-6, 1.0)
}

/// Resolves per-frame simulation `dt_frame` in seconds, strictly matched to `M_frame`:
/// - Both Path A (`cped_hair_dt_direct_0x429d505` + `cped_hair_f16_rne_0x51ee352`) and Path B
///   (`smh_path_b_dt_sync_0x2bd3b5b`) write the exact binary16 `dt` that constructed `M_frame.t`
///   into `smh_inst[+0x3c]` (`dt_inst_f16_orig` / `dt_inst_raw`).
/// - When `dt_inst_raw > 1e-4`:
///   - If `dt_game > 1e-4` and `dt_inst_f16_orig` matches `f32_to_f16(dt_game.min(1/15))` within
///     1 `f16` ULP (same-frame tick), returns full-precision `dt_game` clamped to `[1/3000, 1/15]`.
///   - Otherwise (e.g. multi-frame-ticked NPCs where `M_frame.t` spans `dt_ped != dt_game`, or
///     `[rdi+0x1f0]` step override), returns `dt_inst_raw` so `t_n / dt_n == -R_curr^T * V_eff`
///     holds without Galilean velocity mismatch.
/// - Falls back to `dt_game` (or `1/30 s`) only if `dt_inst_raw <= 1e-4`.
#[inline]
pub fn resolve_dt_frame_with_f16(dt_inst_f16_orig: u16, dt_inst_raw: f32, dt_game: f32) -> f64 {
    let dt_src = if dt_inst_raw > 1e-4 {
        if dt_game > 1e-4 {
            let dt_game_clamped = dt_game.clamp(1.0 / 3000.0, 1.0 / 15.0);
            if dt_inst_f16_orig.abs_diff(f32_to_f16(dt_game_clamped)) <= 1 {
                dt_game_clamped as f64
            } else {
                dt_inst_raw as f64
            }
        } else {
            dt_inst_raw as f64
        }
    } else if dt_game > 1e-4 {
        dt_game as f64
    } else {
        DT_DEFAULT
    };
    dt_src.clamp(1.0 / 3000.0, 1.0 / 15.0)
}

#[cfg(test)]
#[inline]
pub fn resolve_dt_frame(dt_inst_raw: f32, dt_game: f32) -> f64 {
    let f16_orig = if dt_inst_raw > 0.0 && dt_inst_raw.is_finite() {
        f32_to_f16(dt_inst_raw)
    } else {
        0
    };
    resolve_dt_frame_with_f16(f16_orig, dt_inst_raw, dt_game)
}

/// Per-frame real-`dt` single-step planner (NO cross-frame accumulator, NO hold frames, NO
/// intermediate `t < 1.0` `M_step` splits against `t = 1.0` `g_pose_buf`):
/// Always returns `(1, dt.clamp(1/3000, 1/15))`.
#[inline]
pub fn plan_time_steps(dt_frame: f64) -> (usize, f64) {
    let dt = dt_frame.clamp(1.0 / 3000.0, 1.0 / 15.0);
    (1, dt)
}

// =============================================================================
// Per-Frame Dispatch Plan (Zero Cross-Frame Accumulator State)
// =============================================================================

#[derive(Clone, Copy, Default)]
struct TaskDiagMeta {
    inst_uid: u32,
    sim_cur_slot: u32,
    dt_inst_raw: f32,
    dt_game: f32,
    dt_f: f64,
    dt_step: f64,
    is_non_step_sim: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskMode {
    None,
    CutInit,
    ActiveSim,
    Paused,
}

#[derive(Clone, Copy)]
struct TaskPlan {
    mode: TaskMode,
    n_steps: u8,
    step_slots: [u32; MAX_SUBSTEPS],
    diag: TaskDiagMeta,
}

impl Default for TaskPlan {
    fn default() -> Self {
        Self {
            mode: TaskMode::None,
            n_steps: 0,
            step_slots: [0; MAX_SUBSTEPS],
            diag: TaskDiagMeta::default(),
        }
    }
}

struct SmhFrameState {
    frame_seq: u64,
    plans: Vec<TaskPlan>,
    // Read-only diagnostic anonymizer (populated ONLY when `diag_hair_tick::enabled()`).
    diag_next_uid: u32,
    diag_uids: FxHashMap<(usize, u32), (u32, u64)>,
}

impl SmhFrameState {
    fn new() -> Self {
        Self {
            frame_seq: 0,
            plans: Vec::new(),
            diag_next_uid: 1,
            diag_uids: FxHashMap::default(),
        }
    }

    fn diag_uid_for(&mut self, smh_inst_addr: usize, sim_verts: u32) -> u32 {
        let cur = self.frame_seq;
        let entry = self
            .diag_uids
            .entry((smh_inst_addr, sim_verts))
            .or_insert_with(|| {
                let uid = self.diag_next_uid;
                self.diag_next_uid = self.diag_next_uid.wrapping_add(1).max(1);
                (uid, cur)
            });
        entry.1 = cur;
        entry.0
    }
}

static SMH_STATE: OnceLock<Mutex<SmhFrameState>> = OnceLock::new();

fn smh_state() -> &'static Mutex<SmhFrameState> {
    SMH_STATE.get_or_init(|| Mutex::new(SmhFrameState::new()))
}

// =============================================================================
// Build-Time Patched Entry Points
// =============================================================================

/// Called from `0x04ed93fa` inside `0x04ed92d0`: replaces linear damping
/// `clamp(1 - k*dt, 1e-6, 1)` with exact `dt_0 = 1/30`-anchored exponential damping
/// for both `[smh_inst+0x150] -> [smh_inst+0xa6]` and `[smh_inst+0x152] -> [smh_inst+0xc4]`.
pub unsafe fn exp_damping(smh_inst: *mut u8, dt: f32) {
    if smh_inst.is_null() {
        return;
    }
    let k1 = f16_to_f32(unsafe { *(smh_inst.add(0x150) as *const u16) });
    let d1 = compute_exp_damping_factor(k1, dt);
    unsafe { *(smh_inst.add(0xa6) as *mut u16) = f32_to_f16(d1) };

    let k2 = f16_to_f32(unsafe { *(smh_inst.add(0x152) as *const u16) });
    let d2 = compute_exp_damping_factor(k2, dt);
    unsafe { *(smh_inst.add(0xc4) as *mut u16) = f32_to_f16(d2) };
}

/// Called once per frame from `0x00c1e9c5` (before worker jobs): prepares per-frame `TaskPlan`
/// buffer and returns stock `1x` (`inst_count * 0x150`) bytes for `g_inst_buf`.
pub fn begin_frame(inst_count: u32) -> u32 {
    let mut st = smh_state().lock();
    st.frame_seq = st.frame_seq.wrapping_add(1);
    if (st.frame_seq & 63) == 0 && !st.diag_uids.is_empty() {
        let cur = st.frame_seq;
        st.diag_uids
            .retain(|_, &mut (_, last)| cur.saturating_sub(last) <= 120);
    }
    st.plans.clear();
    st.plans.resize(inst_count as usize, TaskPlan::default());
    inst_count.saturating_mul(INST_STRIDE as u32)
}

/// Replaces `0x04ed8d15..0x04ed8d4d` inside worker job `0x04ed8b80`:
/// - Resolves per-frame `dt_step` strictly synchronized with `M_frame` (`smh_inst[+0x3c]`)
///   before invoking stock `0x04ed92d0` (with our `exp_damping` & `fps_ratio=1`) and stock
///   `0x04ed9070` (native `1x g_sim_buf` ping-pong `[+0xf0]`/`[+0xf4]`).
/// - Writes slot 0 (`inst_idx`) directly into stock `1x` `g_inst_buf`.
pub unsafe fn prep_instance(smh_inst: *mut u8, task: *mut u8) {
    let base = big0::exe_base();
    if base == 0 || smh_inst.is_null() || task.is_null() {
        return;
    }

    let dt_game = unsafe { *((base + RVA_DT_GAME) as *const f32) };
    let dt_inst_f16_orig = unsafe { *(smh_inst.add(0x3c) as *const u16) };
    let dt_inst_raw = f16_to_f32(dt_inst_f16_orig);
    let is_sim = unsafe { (*task.add(0xe8) & 2) != 0 };

    let mut dt_frame = 0.0f64;
    let mut n_steps = 1usize;
    let mut dt_step = 0.0f64;

    if is_sim && (dt_inst_raw > 1e-4 || dt_game > 1e-4) {
        dt_frame = resolve_dt_frame_with_f16(dt_inst_f16_orig, dt_inst_raw, dt_game);
        let (k, step_dt) = plan_time_steps(dt_frame);
        n_steps = k;
        dt_step = step_dt;
        unsafe {
            *(smh_inst.add(0x3c) as *mut u16) = f32_to_f16(dt_step as f32);
        }
    }

    let calc_dt: unsafe extern "C" fn(*mut u8, *mut u8) =
        unsafe { std::mem::transmute(base + RVA_FN_SMH_CALC_DT) };
    let assign_slots: unsafe extern "C" fn(*mut u8, *mut u8) =
        unsafe { std::mem::transmute(base + RVA_FN_SMH_ASSIGN_SLOTS) };
    unsafe {
        calc_dt(smh_inst, task);
        assign_slots(smh_inst, task);
    }

    let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
    let inst_buf_ptr = unsafe { *((base + RVA_G_INST_BUF_PTR) as *const *mut u8) };
    let inst_buf_cnt = unsafe { *((base + RVA_G_INST_BUF_CNT) as *const u32) };
    if inst_buf_ptr.is_null() || inst_idx >= inst_buf_cnt {
        return;
    }

    let sim_vert_count = unsafe { *(task.add(0x84) as *const u32) };
    if !is_sim || sim_vert_count == 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(
                smh_inst,
                inst_buf_ptr.add((inst_idx as usize) * INST_STRIDE),
                INST_STRIDE,
            );
        }
        return;
    }

    let pass_mask = unsafe { *task.add(0xeb) };
    let flags_e8 = unsafe { *task.add(0xe8) };
    let cur_slot = unsafe { *(smh_inst.add(0xf0) as *const u32) };
    let prev_slot = unsafe { *(smh_inst.add(0xf4) as *const u32) };

    let _ = prev_slot;

    // Off-screen Cut-Preroll (`flags_e8 & 1`): keep slot 0 at exact Console-30 `dt_0 = 1/30` so
    // the preroll settling loop (`Phase C`) runs for identical physical time across all FPS.
    let is_preroll = (flags_e8 & 1) != 0;
    let is_cut = is_preroll || (pass_mask & 0x06) != 0;
    if is_preroll {
        unsafe {
            *(smh_inst.add(0x3c) as *mut u16) = F16_PREROLL_DT;
            *(task.add(0x64) as *mut f32) = (1.0 / 30.0) as f32;
            exp_damping(smh_inst, (1.0 / 30.0) as f32);
        }
    }

    // Slot 0 (`inst_idx`) always holds the frame's native `smh_inst` (used directly for `k == 1`,
    // `CutInit`, `Preroll`, `Paused`, `LodBlend`, and rendering).
    unsafe {
        std::ptr::copy_nonoverlapping(
            smh_inst,
            inst_buf_ptr.add((inst_idx as usize) * INST_STRIDE),
            INST_STRIDE,
        );
    }

    let diag_on = crate::diag_hair_tick::enabled();
    let make_diag = |st: &mut SmhFrameState, dt_f_v: f64, dt_s_v: f64, non_step: bool| {
        if diag_on {
            TaskDiagMeta {
                inst_uid: st.diag_uid_for(smh_inst as usize, sim_vert_count),
                sim_cur_slot: cur_slot,
                dt_inst_raw,
                dt_game,
                dt_f: dt_f_v,
                dt_step: dt_s_v,
                is_non_step_sim: non_step,
            }
        } else {
            TaskDiagMeta::default()
        }
    };

    if is_cut {
        let mut st = smh_state().lock();
        if (inst_idx as usize) < st.plans.len() {
            let diag = make_diag(&mut st, 0.0, if is_preroll { 1.0 / 30.0 } else { dt_step }, false);
            st.plans[inst_idx as usize] = TaskPlan {
                mode: TaskMode::CutInit,
                n_steps: 0,
                step_slots: [inst_idx; MAX_SUBSTEPS],
                diag,
            };
        }
        return;
    }

    let is_paused = (pass_mask & 0x40) != 0 || ((pass_mask & 0x01) != 0 && dt_game <= 1e-4);
    if is_paused {
        let mut st = smh_state().lock();
        if (inst_idx as usize) < st.plans.len() {
            let diag = make_diag(&mut st, 0.0, 0.0, false);
            st.plans[inst_idx as usize] = TaskPlan {
                mode: TaskMode::Paused,
                n_steps: 0,
                step_slots: [inst_idx; MAX_SUBSTEPS],
                diag,
            };
        }
        return;
    }

    if (pass_mask & 0x08) == 0 {
        let mut st = smh_state().lock();
        if (inst_idx as usize) < st.plans.len() {
            let diag = make_diag(&mut st, 0.0, 0.0, true);
            st.plans[inst_idx as usize] = TaskPlan {
                mode: TaskMode::None,
                n_steps: 0,
                step_slots: [inst_idx; MAX_SUBSTEPS],
                diag,
            };
        }
        return;
    }

    // Normal 3D active simulation: EVERY render frame executes `n_steps == 1` on slot 0 (ZERO hold frames).
    let step_slots = [inst_idx; MAX_SUBSTEPS];

    let mut st = smh_state().lock();
    if (inst_idx as usize) < st.plans.len() {
        let diag = make_diag(&mut st, dt_frame, dt_step, false);
        st.plans[inst_idx as usize] = TaskPlan {
            mode: TaskMode::ActiveSim,
            n_steps: n_steps as u8,
            step_slots,
            diag,
        };
    }
}

// =============================================================================
// Engine-Side Compute Dispatch Helpers (using RAGE's own vtable & PSO table)
// =============================================================================

#[inline]
unsafe fn rage_cl_set_pso(rage_cl: *mut u8, pso: *const u8) {
    let vtbl = unsafe { *(rage_cl as *const *const usize) };
    let f: unsafe extern "C" fn(*mut u8, *const u8) = unsafe { std::mem::transmute(*vtbl.add(0x60 / 8)) };
    unsafe { f(rage_cl, pso) };
}

#[inline]
unsafe fn rage_cl_set_smh_cb0(rage_cl: *mut u8, c: [u32; 4]) {
    let vtbl = unsafe { *(rage_cl as *const *const usize) };
    let f: unsafe extern "C" fn(*mut u8, u32, u32, u32, u32) =
        unsafe { std::mem::transmute(*vtbl.add(0x70 / 8)) };
    unsafe { f(rage_cl, c[0], c[1], c[2], c[3]) };
}

#[inline]
unsafe fn rage_cl_dispatch(rage_cl: *mut u8, gx: u32) {
    if gx == 0 {
        return;
    }
    let vtbl = unsafe { *(rage_cl as *const *const usize) };
    let f: unsafe extern "C" fn(*mut u8, u32, u32, u32) =
        unsafe { std::mem::transmute(*vtbl.add(0x160 / 8)) };
    unsafe { f(rage_cl, gx, 1, 1) };
}

#[inline]
unsafe fn rage_cl_barrier_srv(rage_cl: *mut u8, sga_buf: *mut u8) {
    let vtbl = unsafe { *(rage_cl as *const *const usize) };
    let f: unsafe extern "C" fn(*mut u8, *mut u8, u16) =
        unsafe { std::mem::transmute(*vtbl.add(0x1b0 / 8)) };
    unsafe { f(rage_cl, sga_buf, 1) };
}

#[inline]
unsafe fn rage_cl_barrier_uav(rage_cl: *mut u8, sga_buf: *mut u8) {
    let vtbl = unsafe { *(rage_cl as *const *const usize) };
    let f: unsafe extern "C" fn(*mut u8, *mut u8, u16) =
        unsafe { std::mem::transmute(*vtbl.add(0x200 / 8)) };
    unsafe { f(rage_cl, sga_buf, 5) };
}

/// Exact replica of RAGE's shader-key -> PSO lookup (`0x02bd6619..0x02bd6656`).
#[inline]
unsafe fn lookup_smh_pso(base: usize, shader_key: u16, pass_slot_off: usize) -> *const u8 {
    let lookup_fn: unsafe extern "C" fn(u32) -> *const u8 =
        unsafe { std::mem::transmute(base + RVA_FN_SHADER_LOOKUP) };
    let entry = unsafe { lookup_fn(shader_key as u32) };
    if entry.is_null() {
        return std::ptr::null();
    }
    let prog = unsafe { *(entry as *const *const u8) };
    let idx = unsafe { *entry.add(pass_slot_off) } as usize;
    let r8 = unsafe { *(prog.add(0xc68) as *const *const u32) };
    let rdx = unsafe { *(prog.add(0xc60) as *const *const *const u8) };
    let rcx = unsafe { *(prog.add(0xc70) as *const *const u8) };
    let packed = unsafe { *r8.add(idx) };
    let tech = ((packed >> 15) & 0x1ff) as usize;
    let pso_idx = unsafe { *rcx.add(tech * 24 + 5) } as usize;
    unsafe { *rdx.add(pso_idx) }
}

#[inline]
unsafe fn pack_smh_cb0(base: usize, inst_slot: u32, iters: u8, dt_sub: f32) -> [u32; 4] {
    let pack_fn: unsafe extern "C" fn(*mut [u32; 4], u32, u8, f32) =
        unsafe { std::mem::transmute(base + RVA_FN_PACK_CB0) };
    let mut out = [0u32; 4];
    unsafe { pack_fn(&mut out, inst_slot, iters, dt_sub) };
    out
}

#[inline]
fn ceil_div64(v: u32) -> u32 {
    (v + 63) >> 6
}

#[inline]
fn ceil_div32(v: u32) -> u32 {
    (v + 31) >> 5
}

// =============================================================================
// Unified Per-Frame Variable-dt GPU Simulation + Preroll + Paused Orchestrator
// Replaces `0x02bd65c4..0x02bd6fbd` (`disp1`) + `0x03295cbc` (`disp2`).
// =============================================================================

pub unsafe fn dispatch_sim(rage_cl: *mut u8) {
    let base = big0::exe_base();
    if base == 0 || rage_cl.is_null() {
        return;
    }

    let task_cnt = unsafe { *((base + RVA_G_TASK_CNT) as *const u32) } as usize;
    let task_arr = unsafe { *((base + RVA_G_TASK_ARR) as *const *mut u8) };
    let sort_idx = unsafe { *((base + RVA_G_SORT_IDX) as *const *const u16) };
    let sim_buf = unsafe { *((base + RVA_G_SIM_BUF) as *const *mut u8) };
    let pose_buf = unsafe { *((base + RVA_G_POSE_BUF) as *const *mut u8) };
    let use_wave32 = unsafe { *((base + RVA_G_USE_WAVE32) as *const u8) } != 0;

    // Stock parity (`0x02bd65cb -> 0x02bd66d4..0x02bd66fe`): always transition `g_pose_buf`
    // UAV -> SRV and emit `g_sim_buf` UAV barrier even when `task_cnt == 0`.
    if !pose_buf.is_null() {
        unsafe { rage_cl_barrier_srv(rage_cl, pose_buf) };
    }
    if !sim_buf.is_null() {
        unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
    }

    if task_cnt == 0
        || task_arr.is_null()
        || sort_idx.is_null()
        || sim_buf.is_null()
        || pose_buf.is_null()
    {
        return;
    }

    let plans = {
        let st = smh_state().lock();
        st.plans.clone()
    };

    let diag_on = crate::diag_hair_tick::enabled();
    let mut diag_stages: Vec<u16> = if diag_on {
        vec![0u16; plans.len()]
    } else {
        Vec::new()
    };
    let note_stage = |stages: &mut Vec<u16>, inst_idx: u32, bit: u16| {
        if let Some(slot) = stages.get_mut(inst_idx as usize) {
            *slot |= bit;
        }
    };

    let get_plan = |task: *mut u8| -> Option<TaskPlan> {
        let inst_idx = unsafe { *(task.add(0xac) as *const u32) } as usize;
        plans.get(inst_idx).copied()
    };

    let mut max_steps: usize = 0;
    let mut has_cut_init_or_est = false;
    let mut has_cut_step0_cache = false;
    let mut has_cut_step0_solve = false;
    let mut has_paused = false;
    let mut has_lod_blend = false;

    for i in 0..task_cnt {
        let tid = unsafe { *sort_idx.add(i) } as usize;
        let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
        let pass_mask = unsafe { *task.add(0xeb) };
        if let Some(p) = get_plan(task) {
            match p.mode {
                TaskMode::CutInit => {
                    if (pass_mask & 0x06) != 0 {
                        has_cut_init_or_est = true;
                    }
                    if (pass_mask & 0x01) != 0 {
                        has_cut_step0_cache = true;
                    }
                    if (pass_mask & 0x08) != 0 {
                        has_cut_step0_solve = true;
                    }
                    if (pass_mask & 0x20) != 0 {
                        has_lod_blend = true;
                    }
                    unsafe { *task.add(0xec) |= 2 };
                }
                TaskMode::ActiveSim => {
                    max_steps = max_steps.max(p.n_steps as usize);
                    if (pass_mask & 0x20) != 0 {
                        has_lod_blend = true;
                    }
                    unsafe { *task.add(0xec) |= 2 };
                }
                TaskMode::Paused => {
                    has_paused = true;
                    unsafe { *task.add(0xec) |= 2 };
                }
                TaskMode::None => {}
            }
        }
    }

    // -------------------------------------------------------------------------
    // Phase B (Step 0 .. total_steps) with Stock `1x g_sim_buf` Hazard-Free Ordering
    //
    // On stock `1x g_sim_buf`, worker threads allocate `cur_slot` (`[0x07c17598]`) from `0` every
    // frame in non-deterministic thread order, so `cur` slots of spawning/active tasks routinely
    // overlap `prev` slots of active tasks. Stock RAGE (`0x02bd65c4..0x02bd6fbd`) prevents data
    // corruption via strict phase ordering on Step 0:
    //   1. `B1: CS_CachePrevPosition` (ActiveSim + CutInit&0x01 + Paused): reads ONLY `prev[+0..+11]`
    //      (`.pos`), writes ONLY `cur[+12..+23]` (`.prev_pos`) — disjoint byte ranges -> UAV barrier.
    //   2. `B2: CS_SolvePerVertConstraint` (ActiveSim + CutInit&0x08) + `E2: CS_CachePrevVelocity`
    //      (Paused): reads `prev[+24..+29]` (`.vel`), writes `cur[+0..+11]` and preserves
    //      `cur[+24..+29]` -> UAV barrier. After this barrier, ALL `prev` reads for the frame are
    //      complete (`prev` slots are dead).
    //   3. `Phase A: CS_InitSimBuffer` (bit 0x02) & `CS_EstimateStartPosition` (bit 0x04) [CutInit]:
    //      NOW safe to overwrite all 36 bytes of `cur` without clobbering any active hair's `prev`!
    //   4. `B3a/B3b: SolvePerSplineConstraint` / `WavePerSplineConstraint_32` + `E3: RestoreSimVelocity`
    //      (Paused): operates strictly on each task's disjoint `cur` -> UAV barrier.
    // Steps `1..k-1` (`< 28 fps` only) run `B1 -> B2 -> B3` in-place on each task's disjoint `cur`.
    // -------------------------------------------------------------------------
    let total_steps = max_steps.max(
        if has_cut_step0_cache || has_cut_step0_solve || has_cut_init_or_est || has_paused {
            1
        } else {
            0
        },
    );

    for step in 0..total_steps {
        // 1. B1: CS_CachePrevPosition (entry + 0x0a)
        let mut did_cache = false;
        let mut last_key = u16::MAX;
        for i in 0..task_cnt {
            let tid = unsafe { *sort_idx.add(i) } as usize;
            let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
            let Some(plan) = get_plan(task) else { continue };
            let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
            let (run, slot, iters, phase_tag, stage_bit) = match plan.mode {
                TaskMode::ActiveSim if step < (plan.n_steps as usize) => (
                    true,
                    plan.step_slots[step],
                    0u8,
                    crate::diag_hair_tick::SmhDispatchPhase::Normal3dSolver,
                    crate::diag_hair_tick::STAGE_BIT_B1_CACHE_PREV,
                ),
                TaskMode::CutInit if step == 0 && (unsafe { *task.add(0xeb) } & 0x01) != 0 => (
                    true,
                    inst_idx,
                    unsafe { *task.add(0xe5) },
                    crate::diag_hair_tick::SmhDispatchPhase::CutInit,
                    crate::diag_hair_tick::STAGE_BIT_B1_CACHE_PREV,
                ),
                TaskMode::Paused if step == 0 => (
                    true,
                    inst_idx,
                    unsafe { *task.add(0xe5) },
                    crate::diag_hair_tick::SmhDispatchPhase::Paused,
                    crate::diag_hair_tick::STAGE_BIT_D_PAUSED_CACHE_PREV,
                ),
                _ => (
                    false,
                    0,
                    0,
                    crate::diag_hair_tick::SmhDispatchPhase::Normal3dSolver,
                    0,
                ),
            };
            if !run {
                continue;
            }
            let orig_key = unsafe { *(task.add(0xd2) as *const u16) };
            let key = if step == 0 { orig_key } else { orig_key & 3 };
            if key != last_key {
                let pso = unsafe { lookup_smh_pso(base, key, 0x0a) };
                if !pso.is_null() {
                    unsafe { rage_cl_set_pso(rage_cl, pso) };
                }
                last_key = key;
            }
            let verts = unsafe { *(task.add(0x84) as *const u32) };
            let cb0 = unsafe { pack_smh_cb0(base, slot, iters, 0.0) };
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(phase_tag);
            unsafe {
                rage_cl_set_smh_cb0(rage_cl, cb0);
                rage_cl_dispatch(rage_cl, ceil_div64(verts));
            }
            if diag_on {
                note_stage(&mut diag_stages, inst_idx, stage_bit);
            }
            did_cache = true;
        }
        if did_cache {
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
        }

        // 2. B2: CS_SolvePerVertConstraint (entry + 0x0d) + Paused E2: CS_CachePrevVelocity (entry + 0x0b)
        let mut did_solve_or_pvel = false;
        last_key = u16::MAX;
        for i in 0..task_cnt {
            let tid = unsafe { *sort_idx.add(i) } as usize;
            let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
            let Some(plan) = get_plan(task) else { continue };
            let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
            let (run, slot, iters) = match plan.mode {
                TaskMode::ActiveSim if step < (plan.n_steps as usize) => {
                    (true, plan.step_slots[step], 0u8)
                }
                TaskMode::CutInit if step == 0 && (unsafe { *task.add(0xeb) } & 0x08) != 0 => {
                    (true, inst_idx, unsafe { *task.add(0xe5) })
                }
                _ => (false, 0, 0),
            };
            if !run {
                continue;
            }
            let orig_key = unsafe { *(task.add(0xd2) as *const u16) };
            let key = if step == 0 { orig_key } else { orig_key & 3 };
            if key != last_key {
                let pso = unsafe { lookup_smh_pso(base, key, 0x0d) };
                if !pso.is_null() {
                    unsafe { rage_cl_set_pso(rage_cl, pso) };
                }
                last_key = key;
            }
            let verts = unsafe { *(task.add(0x84) as *const u32) };
            let cb0 = unsafe { pack_smh_cb0(base, slot, iters, 0.0) };
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                if plan.mode == TaskMode::CutInit {
                    crate::diag_hair_tick::SmhDispatchPhase::CutInit
                } else {
                    crate::diag_hair_tick::SmhDispatchPhase::Normal3dSolver
                },
            );
            unsafe {
                rage_cl_set_smh_cb0(rage_cl, cb0);
                rage_cl_dispatch(rage_cl, ceil_div64(verts));
            }
            if diag_on {
                note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_B2_SOLVE_VERT);
            }
            did_solve_or_pvel = true;
        }
        if step == 0 && has_paused {
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                crate::diag_hair_tick::SmhDispatchPhase::Paused,
            );
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let Some(plan) = get_plan(task) else { continue };
                if plan.mode != TaskMode::Paused {
                    continue;
                }
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0b) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
                let iters = unsafe { *task.add(0xe5) };
                let cb0 = unsafe { pack_smh_cb0(base, inst_idx, iters, 0.0) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div64(verts));
                }
                if diag_on {
                    note_stage(
                        &mut diag_stages,
                        inst_idx,
                        crate::diag_hair_tick::STAGE_BIT_E_PAUSED_CACHE_VEL,
                    );
                }
                did_solve_or_pvel = true;
            }
        }
        if did_solve_or_pvel {
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
        }

        // 3. Step 0 Phase A: CutInit `CS_InitSimBuffer` (0x02) & `CS_EstimateStartPosition` (0x04)
        // Exact stock RAGE ordering (`0x02bd6859..0x02bd6a50`): runs strictly AFTER Step 0 B1+B2+E2
        // UAV barrier so overwriting `cur` can NEVER clobber any active/paused task's `prev` slot.
        let mut did_post_b2 = false;
        if step == 0 && has_cut_init_or_est {
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                crate::diag_hair_tick::SmhDispatchPhase::CutInit,
            );
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let Some(plan) = get_plan(task) else { continue };
                if plan.mode != TaskMode::CutInit || (unsafe { *task.add(0xeb) } & 0x02) == 0 {
                    continue;
                }
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x08) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
                let iters = unsafe { *task.add(0xe5) };
                let cb0 = unsafe { pack_smh_cb0(base, inst_idx, iters, 0.0) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div64(verts));
                }
                if diag_on {
                    note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_A_INIT_SIM);
                }
                did_post_b2 = true;
            }

            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                if (unsafe { *task.add(0xeb) } & 0x04) == 0 {
                    continue;
                }
                let Some(plan) = get_plan(task) else { continue };
                if plan.mode != TaskMode::CutInit {
                    continue;
                }
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x09) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
                let vps = (unsafe { *task.add(0xd7) } as u32).max(1);
                let iters = unsafe { *task.add(0xe5) };
                let cb0 = unsafe { pack_smh_cb0(base, inst_idx, iters, 0.0) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div32(verts / vps));
                }
                if diag_on {
                    note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_A_EST_START);
                }
                did_post_b2 = true;
            }

            // Guard hypothetical task with both CutInit (0x06) and Solve (0x08).
            if did_post_b2 && has_cut_step0_solve {
                unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
                did_post_b2 = false;
            }
        }

        // 4. B3a: CS_SolvePerSplineConstraint (entry + 0x0e, when bit 0x18 == 0x08)
        last_key = u16::MAX;
        for i in 0..task_cnt {
            let tid = unsafe { *sort_idx.add(i) } as usize;
            let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
            let pass_mask = unsafe { *task.add(0xeb) };
            if (pass_mask & 0x18) != 0x08 {
                continue;
            }
            let Some(plan) = get_plan(task) else { continue };
            let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
            let (run, slot, iters) = match plan.mode {
                TaskMode::ActiveSim if step < (plan.n_steps as usize) => {
                    (true, plan.step_slots[step], 0u8)
                }
                TaskMode::CutInit if step == 0 => {
                    (true, inst_idx, unsafe { *task.add(0xe5) })
                }
                _ => (false, 0, 0),
            };
            if !run {
                continue;
            }
            let orig_key = unsafe { *(task.add(0xd2) as *const u16) };
            let key = if step == 0 { orig_key } else { orig_key & 3 };
            if key != last_key {
                let pso = unsafe { lookup_smh_pso(base, key, 0x0e) };
                if !pso.is_null() {
                    unsafe { rage_cl_set_pso(rage_cl, pso) };
                }
                last_key = key;
            }
            let splines = unsafe { *(task.add(0xc4) as *const u16) } as u32;
            let cb0 = unsafe { pack_smh_cb0(base, slot, iters, 0.0) };
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                if plan.mode == TaskMode::CutInit {
                    crate::diag_hair_tick::SmhDispatchPhase::CutInit
                } else {
                    crate::diag_hair_tick::SmhDispatchPhase::Normal3dSolver
                },
            );
            unsafe {
                rage_cl_set_smh_cb0(rage_cl, cb0);
                rage_cl_dispatch(rage_cl, (splines + 7) >> 3);
            }
            if diag_on {
                note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_B3A_SOLVE_SPLINE);
            }
            did_post_b2 = true;
        }

        // 5. B3b: CS_WavePerSplineConstraint_32 (entry + 0x0f, when bit 0x18 == 0x18 && use_wave32)
        if use_wave32 {
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let pass_mask = unsafe { *task.add(0xeb) };
                if (pass_mask & 0x18) != 0x18 {
                    continue;
                }
                let Some(plan) = get_plan(task) else { continue };
                let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
                let (run, slot, iters) = match plan.mode {
                    TaskMode::ActiveSim if step < (plan.n_steps as usize) => {
                        (true, plan.step_slots[step], 0u8)
                    }
                    TaskMode::CutInit if step == 0 => {
                        (true, inst_idx, unsafe { *task.add(0xe5) })
                    }
                    _ => (false, 0, 0),
                };
                if !run {
                    continue;
                }
                let orig_key = unsafe { *(task.add(0xd2) as *const u16) };
                let key = if step == 0 { orig_key } else { orig_key & 3 };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0f) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let splines = unsafe { *(task.add(0xc4) as *const u16) } as u32;
                let cb0 = unsafe { pack_smh_cb0(base, slot, iters, 0.0) };
                let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                    if plan.mode == TaskMode::CutInit {
                        crate::diag_hair_tick::SmhDispatchPhase::CutInit
                    } else {
                        crate::diag_hair_tick::SmhDispatchPhase::Normal3dSolver
                    },
                );
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, splines);
                }
                if diag_on {
                    note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_B3B_WAVE32);
                }
                did_post_b2 = true;
            }
        }

        // 6. Step 0 Paused E3: CS_RestoreSimVelocity (entry + 0x0c) on disjoint `cur`
        if step == 0 && has_paused {
            let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
                crate::diag_hair_tick::SmhDispatchPhase::Paused,
            );
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let Some(plan) = get_plan(task) else { continue };
                if plan.mode != TaskMode::Paused {
                    continue;
                }
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0c) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
                let iters = unsafe { *task.add(0xe5) };
                let cb0 = unsafe { pack_smh_cb0(base, inst_idx, iters, 0.0) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div64(verts));
                }
                if diag_on {
                    note_stage(
                        &mut diag_stages,
                        inst_idx,
                        crate::diag_hair_tick::STAGE_BIT_E_PAUSED_RESTORE_VEL,
                    );
                }
                did_post_b2 = true;
            }
        }

        if did_post_b2 {
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
        }
    }

    // -------------------------------------------------------------------------
    // Phase C: Off-screen Cut-Preroll (`disp2` exact Console-30 replica on slot 0)
    // -------------------------------------------------------------------------
    let has_preroll = unsafe { *((base + RVA_G_HAS_PREROLL) as *const u8) } == 1;
    let raw_max_preroll = unsafe { *((base + RVA_G_MAX_PREROLL) as *const u8) };
    if has_preroll && raw_max_preroll > 0 {
        let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
            crate::diag_hair_tick::SmhDispatchPhase::Preroll,
        );
        let max_preroll = raw_max_preroll.min(120);
        unsafe { *((base + RVA_G_MAX_PREROLL) as *mut u8) = max_preroll };

        for iter in 0..(max_preroll as u32) {
            // C1: CachePrevPosition
            let mut last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let iters = unsafe { *task.add(0xe5) };
                let flags_e8 = unsafe { *task.add(0xe8) };
                if iter >= (iters as u32) || (flags_e8 & 1) == 0 {
                    continue;
                }
                let slot = unsafe { *(task.add(0xac) as *const u32) };
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0a) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let cb0 = unsafe { pack_smh_cb0(base, slot, iters, 0.0) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div64(verts));
                }
                if diag_on {
                    note_stage(&mut diag_stages, slot, crate::diag_hair_tick::STAGE_BIT_C_PREROLL);
                }
            }
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };

            // C2: SolvePerVertConstraint with Console-30 lerp(1.8*dt0, dt0, iter/iters)
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let iters = unsafe { *task.add(0xe5) };
                let flags_e8 = unsafe { *task.add(0xe8) };
                if iter >= (iters as u32) || (flags_e8 & 1) == 0 {
                    continue;
                }
                let slot = unsafe { *(task.add(0xac) as *const u32) };
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0d) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let dt0 = unsafe { *(task.add(0x64) as *const f32) };
                let dt1 = (dt0 * 1.8f32).max(dt0);
                let dt_sub = dt1 + (dt0 - dt1) * (iter as f32) / (iters as f32);
                let verts = unsafe { *(task.add(0x84) as *const u32) };
                let cb0 = unsafe { pack_smh_cb0(base, slot, iters, dt_sub) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, ceil_div64(verts));
                }
            }
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };

            // C3a: SolvePerSplineConstraint (bit 0x10 == 0)
            last_key = u16::MAX;
            for i in 0..task_cnt {
                let tid = unsafe { *sort_idx.add(i) } as usize;
                let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                let iters = unsafe { *task.add(0xe5) };
                let flags_e8 = unsafe { *task.add(0xe8) };
                if iter >= (iters as u32) || (flags_e8 & 1) == 0 {
                    continue;
                }
                if (unsafe { *task.add(0xeb) } & 0x10) != 0 {
                    continue;
                }
                let slot = unsafe { *(task.add(0xac) as *const u32) };
                let key = unsafe { *(task.add(0xd2) as *const u16) };
                if key != last_key {
                    let pso = unsafe { lookup_smh_pso(base, key, 0x0e) };
                    if !pso.is_null() {
                        unsafe { rage_cl_set_pso(rage_cl, pso) };
                    }
                    last_key = key;
                }
                let dt0 = unsafe { *(task.add(0x64) as *const f32) };
                let dt1 = (dt0 * 1.8f32).max(dt0);
                let dt_sub = dt1 + (dt0 - dt1) * (iter as f32) / (iters as f32);
                let splines = unsafe { *(task.add(0xc4) as *const u16) } as u32;
                let cb0 = unsafe { pack_smh_cb0(base, slot, iters, dt_sub) };
                unsafe {
                    rage_cl_set_smh_cb0(rage_cl, cb0);
                    rage_cl_dispatch(rage_cl, (splines + 7) >> 3);
                }
            }

            // C3b: WavePerSplineConstraint_32 (bit 0x10 != 0 && use_wave32)
            if use_wave32 {
                last_key = u16::MAX;
                for i in 0..task_cnt {
                    let tid = unsafe { *sort_idx.add(i) } as usize;
                    let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
                    let iters = unsafe { *task.add(0xe5) };
                    let flags_e8 = unsafe { *task.add(0xe8) };
                    if iter >= (iters as u32) || (flags_e8 & 1) == 0 {
                        continue;
                    }
                    if (unsafe { *task.add(0xeb) } & 0x10) == 0 {
                        continue;
                    }
                    let slot = unsafe { *(task.add(0xac) as *const u32) };
                    let key = unsafe { *(task.add(0xd2) as *const u16) };
                    if key != last_key {
                        let pso = unsafe { lookup_smh_pso(base, key, 0x0f) };
                        if !pso.is_null() {
                            unsafe { rage_cl_set_pso(rage_cl, pso) };
                        }
                        last_key = key;
                    }
                    let dt0 = unsafe { *(task.add(0x64) as *const f32) };
                    let dt1 = (dt0 * 1.8f32).max(dt0);
                    let dt_sub = dt1 + (dt0 - dt1) * (iter as f32) / (iters as f32);
                    let splines = unsafe { *(task.add(0xc4) as *const u16) } as u32;
                    let cb0 = unsafe { pack_smh_cb0(base, slot, iters, dt_sub) };
                    unsafe {
                        rage_cl_set_smh_cb0(rage_cl, cb0);
                        rage_cl_dispatch(rage_cl, splines);
                    }
                }
            }
            unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
        }
    }

    // -------------------------------------------------------------------------
    // Phase D: `CS_LodBlend` (bit 0x20, stateless pose-distance blend on slot 0)
    // -------------------------------------------------------------------------
    if has_lod_blend {
        let _ph = crate::diag_hair_tick::ScopedSmhPhase::enter(
            crate::diag_hair_tick::SmhDispatchPhase::LodBlend,
        );
        let mut last_key = u16::MAX;
        for i in 0..task_cnt {
            let tid = unsafe { *sort_idx.add(i) } as usize;
            let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
            if (unsafe { *task.add(0xeb) } & 0x20) == 0 {
                continue;
            }
            let Some(plan) = get_plan(task) else { continue };
            if !matches!(plan.mode, TaskMode::CutInit | TaskMode::ActiveSim) {
                continue;
            }
            let key = unsafe { *(task.add(0xd2) as *const u16) };
            if key != last_key {
                let pso = unsafe { lookup_smh_pso(base, key, 0x10) };
                if !pso.is_null() {
                    unsafe { rage_cl_set_pso(rage_cl, pso) };
                }
                last_key = key;
            }
            let verts = unsafe { *(task.add(0x84) as *const u32) };
            let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
            let iters = unsafe { *task.add(0xe5) };
            let cb0 = unsafe { pack_smh_cb0(base, inst_idx, iters, 0.0) };
            unsafe {
                rage_cl_set_smh_cb0(rage_cl, cb0);
                rage_cl_dispatch(rage_cl, ceil_div64(verts));
            }
            if diag_on {
                note_stage(&mut diag_stages, inst_idx, crate::diag_hair_tick::STAGE_BIT_E_LOD_BLEND);
            }
        }
        unsafe { rage_cl_barrier_uav(rage_cl, sim_buf) };
    }

    if diag_on {
        let mut inst_samples = Vec::with_capacity(task_cnt);
        for i in 0..task_cnt {
            let tid = unsafe { *sort_idx.add(i) } as usize;
            let task = unsafe { task_arr.add(tid * TASK_STRIDE) };
            let flags_e8 = unsafe { *task.add(0xe8) };
            let is_sim = (flags_e8 & 2) != 0;
            let sim_verts = unsafe { *(task.add(0x84) as *const u32) };
            if !is_sim || sim_verts == 0 {
                continue;
            }
            let inst_idx = unsafe { *(task.add(0xac) as *const u32) };
            let pass_mask = unsafe { *task.add(0xeb) };
            let preroll_iters = unsafe { *task.add(0xe5) };
            let plan = get_plan(task).unwrap_or_default();
            let stages_mask = diag_stages.get(inst_idx as usize).copied().unwrap_or(0);
            let is_paused = matches!(plan.mode, TaskMode::Paused);
            let is_cut_init = matches!(plan.mode, TaskMode::CutInit);
            let is_normal_3d = matches!(plan.mode, TaskMode::ActiveSim);
            let is_hold = is_normal_3d && plan.n_steps == 0;
            let is_preroll = (stages_mask & crate::diag_hair_tick::STAGE_BIT_C_PREROLL) != 0
                || (has_preroll && raw_max_preroll > 0 && (flags_e8 & 1) != 0 && preroll_iters > 0);
            let is_lod_blend = (stages_mask & crate::diag_hair_tick::STAGE_BIT_E_LOD_BLEND) != 0;
            let mode_str = match plan.mode {
                TaskMode::ActiveSim => "ActiveSim",
                TaskMode::CutInit => "CutInit",
                TaskMode::Paused => "Paused",
                TaskMode::None => {
                    if plan.diag.is_non_step_sim {
                        "NonStepSim"
                    } else {
                        "None"
                    }
                }
            };
            inst_samples.push(crate::diag_hair_tick::HairInstanceSample {
                inst_uid: plan.diag.inst_uid,
                inst_slot: inst_idx,
                auth_base: plan.diag.sim_cur_slot,
                sim_vert_count: sim_verts,
                active: is_normal_3d || is_cut_init || is_paused,
                mode: mode_str,
                n_steps: plan.n_steps,
                is_hold,
                is_paused,
                is_cut_init,
                is_preroll,
                is_lod_blend,
                is_normal_3d,
                dt_inst_raw: plan.diag.dt_inst_raw,
                dt_game: plan.diag.dt_game,
                dt_f: plan.diag.dt_f,
                dt_step: plan.diag.dt_step,
                dt_stepped_total: plan.diag.dt_step * (plan.n_steps as f64),
                preroll_iters,
                pass_mask,
                flags_e8,
                stages_mask,
            });
        }
        crate::diag_hair_tick::record_smh_frame_snapshot(
            task_cnt as u32,
            raw_max_preroll,
            inst_samples,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn galilean_velocity_cancellation_eliminates_high_speed_jitter_kick() {
        // Exact GPU recurrence from `SolvePerVertConstraint.ll:807..869` &
        // `SolvePerSplineConstraint.ll:760..823` at constant scooter velocity V = 12.0 m/s
        // under `mark_005`'s observed frame-time jitter sequence.
        let v_scooter = 12.0f32;
        let d1_k = 4.0f32;
        let v_max = 35.0f32;
        let frame_dts_ms: [f32; 12] = [
            28.11, 8.87, 58.23, 12.72, 77.93, 6.39, 44.19, 13.20, 52.96, 9.10, 46.17, 16.67,
        ];

        // 1. Verify Path A + Path B + `resolve_dt_frame_with_f16`:
        //    CPU `0x0429d505` clamps `dt_ped = min(dt_raw, 1/15)` and `0x051ee352` / `0x02bd3b5b`
        //    encodes `f32_to_f16(dt_ped)` into `smh_inst[+0x3c]`, while `M_frame.t = -V * dt_ped`.
        let mut v_prev_f16 = f32_to_f16(v_scooter);
        let mut max_fict_vel = 0.0f32;
        let mut net_fict_disp = 0.0f32;
        for &ms in &frame_dts_ms {
            let dt_game = ms * 1.0e-3;
            let dt_cpu = dt_game.min(1.0 / 15.0);
            let t_n = -v_scooter * dt_cpu;
            let f16_orig = f32_to_f16(dt_cpu);
            let dt_inst_raw = f16_to_f32(f16_orig);

            let dt_frame = resolve_dt_frame_with_f16(f16_orig, dt_inst_raw, dt_game);
            let (k, dt_step) = plan_time_steps(dt_frame);
            assert_eq!(k, 1);
            let dt_gpu = f16_to_f32(f32_to_f16(dt_step as f32));
            let d1 = f16_to_f32(f32_to_f16(compute_exp_damping_factor(d1_k, dt_gpu)));

            let v_prev = f16_to_f32(v_prev_f16);
            let u = v_prev + t_n / dt_gpu;
            let u_damped = (d1 * u).clamp(-v_max, v_max);
            let dx_pred = u_damped * dt_gpu;
            max_fict_vel = max_fict_vel.max(u_damped.abs());
            net_fict_disp += dx_pred;

            // Strand pinned to steady rest pose `x_solved == x_prev == 0`:
            // `SolvePerSplineConstraint` stores `(0 - (0 + t_n)) / dt_gpu = -t_n / dt_gpu` in f16.
            v_prev_f16 = f32_to_f16(-t_n / dt_gpu);
        }
        assert!(
            max_fict_vel < 0.015,
            "expected near-zero f16-ULP residual (<0.015 m/s), got {max_fict_vel} m/s"
        );
        assert!(
            net_fict_disp.abs() < 1.0e-3,
            "expected zero rectified forward drift (<1 mm), got {net_fict_disp} m"
        );

        // 2. Multi-frame-ticked NPC (`dt_ped = 2 * dt_game != dt_game`): `resolve_dt_frame_with_f16`
        //    must preserve `dt_inst_raw` (`2 * dt_game`) rather than forcing `dt_game`!
        let dt_game = 1.0f32 / 60.0;
        let dt_npc = 2.0f32 * dt_game;
        let npc_f16 = f32_to_f16(dt_npc);
        let resolved_npc = resolve_dt_frame_with_f16(npc_f16, f16_to_f32(npc_f16), dt_game) as f32;
        let dt_gpu_npc = f16_to_f32(f32_to_f16(resolved_npc));
        let t_npc = -v_scooter * dt_npc;
        assert!(
            ((t_npc / dt_gpu_npc) + v_scooter).abs() < 0.015,
            "multi-frame NPC Galilean velocity mismatch: got {}",
            (t_npc / dt_gpu_npc) + v_scooter
        );
    }

    #[test]
    fn f32_to_f16_roundtrip_sub_005pct_across_15_to_3000_fps() {
        assert_eq!(f32_to_f16(1.0 / 30.0), F16_PREROLL_DT);
        assert_eq!(f32_to_f16(0.0), 0);
        assert_eq!(f32_to_f16(1.0), 0x3C00);
        for fps in [15.0f32, 20.0, 29.0, 30.0, 46.0, 60.0, 90.0, 120.0, 144.0, 240.0, 360.0, 1000.0, 3000.0] {
            let dt = 1.0f32 / fps;
            let rt = f16_to_f32(f32_to_f16(dt));
            let rel_err = (rt - dt).abs() / dt;
            assert!(
                rel_err < 5.0e-4,
                "fps={fps}: dt={dt} rt={rt} rel_err={rel_err:.6}"
            );
        }
    }

    #[test]
    fn exp_damping_exact_30hz_anchor_and_semigroup_invariant() {
        for k in [0.0f32, 0.5, 1.5, 4.0, 10.0, 20.0, 29.5, 35.0] {
            // Exact match to RAGE linear formula at dt = 1/30
            let expected_30 = (1.0f32 - k / 30.0).clamp(1.0e-6, 1.0);
            let got_30 = compute_exp_damping_factor(k, 1.0 / 30.0);
            assert!(
                (got_30 - expected_30).abs() < 1.0e-6,
                "k={k}: got_30={got_30} expected_30={expected_30}"
            );
            // Semigroup invariance across 30/46/60/120/240 fps over 1 full second
            let per_sec_30 = (got_30 as f64).powi(30);
            for fps in [46.0f32, 60.0, 120.0, 240.0] {
                let d_f = compute_exp_damping_factor(k, 1.0 / fps) as f64;
                let per_sec_f = d_f.powf(fps as f64);
                assert!(
                    (per_sec_f - per_sec_30).abs() < 1.0e-4,
                    "k={k} fps={fps}: per_sec_f={per_sec_f} vs per_sec_30={per_sec_30}"
                );
            }
        }
    }

    #[test]
    fn time_step_planner_zero_hold_and_strict_time_conservation() {
        assert_eq!(begin_frame(10), 10 * (INST_STRIDE as u32));
        for fps in [15.0f64, 16.0, 20.0, 27.0, 28.1, 29.0, 30.0, 46.0, 60.0, 120.0, 144.0, 240.0, 1000.0] {
            let dt = 1.0 / fps;
            let (k, dt_step) = plan_time_steps(dt);
            assert_eq!(k, 1, "fps={fps} must run k=1 single-step");
            assert!((dt_step - dt).abs() < 1e-12);
        }
        // Extreme < 15 fps stall clamps cleanly to 1/15 s with k=1
        let (k_slow, dt_slow) = plan_time_steps(0.100);
        assert_eq!(k_slow, 1);
        assert!((dt_slow - (1.0 / 15.0)).abs() < 1e-12);

        // Same-tick f16 snaps to full-precision dt_game; distinct multi-frame dt_inst_raw is preserved!
        let dt_g = 0.016_666_668f32;
        let f16_same = f32_to_f16(dt_g);
        assert!((resolve_dt_frame_with_f16(f16_same, f16_to_f32(f16_same), dt_g) - (dt_g as f64)).abs() < 1e-9);
        let dt_npc_f16 = f32_to_f16(0.0333);
        let dt_npc_raw = f16_to_f32(dt_npc_f16);
        assert!((resolve_dt_frame_with_f16(dt_npc_f16, dt_npc_raw, 0.0166) - (dt_npc_raw as f64)).abs() < 1e-9);
        assert!((resolve_dt_frame(0.0333, 0.0166) - (0.0333f32 as f64)).abs() < 1e-9);
        assert!((resolve_dt_frame(0.0, 0.0166) - (0.0166f32 as f64)).abs() < 1e-9);
        assert!((resolve_dt_frame(1.0 / 60.0, 0.0) - ((1.0f32 / 60.0) as f64)).abs() < 1e-9);
    }
}
