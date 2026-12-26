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
//! - Every active render frame steps using real `dt_game` (`[0x0abbef4c]`, clamped `[1/3000, 1/15]`):
//!   - When `dt <= 1/30 s` (`>= 30 fps`): runs `k = 1` step directly on slot 0 (`inst_idx`) with
//!     step size `dt` in `g_inst_buf[+0x3c]` (IEEE-754 binary16, `< 0.05%` relative error across
//!     `15..3000 fps`).
//!   - When `dt > 1/30 s` (`< 30 fps`): splits intra-frame into `k = ceil(dt / (1/30))` equal steps
//!     (capped at `MAX_SUBSTEPS = 4`), each with `dt_step = dt / k` (`k * dt_step == dt` exact) and
//!     equal `1/k` SE(3) splits of `M_frame`, using stock `1x g_sim_buf` (`Step 0: prev -> cur` with
//!     original `shader_key`, `Steps 1..k-1: cur -> cur` in-place with `shader_key & 3`).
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

/// Maximum per-step duration for substeps when splitting `< 28 fps` frames (`dt_step <= 1/30 s`).
const DT_SUBSTEP_MAX: f64 = 1.0 / 30.0;
/// Single-step hysteresis ceiling (`1/28 s = 35.714 ms`, +7.1% above 33.333 ms): absorbs normal
/// 30.00 fps PresentPacer jitter (`±1.5 ms`) so locked 30 fps stays cleanly at `k = 1` instead of
/// oscillating 50/50 between `k = 1` and `k = 2`. True `< 28 fps` slowdowns still split into
/// `k = ceil(dt / (1/30)).clamp(2, MAX_SUBSTEPS)` equal substeps (each `<= 1/30 s`).
const DT_SINGLE_STEP_MAX: f64 = 1.0 / 28.0;
const MAX_SUBSTEPS: usize = 4;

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

/// Resolves per-frame simulation `dt_frame` in seconds:
/// Uses authoritative `dt_game` (`[0x0abbef4c]`, `fwTimer::sm_fTimeStep` — exact scaled gameplay
/// frame delta matching `M_frame`), falling back to `dt_inst_raw` only if `dt_game` is unavailable.
/// Avoids injecting RAGE's EMA-lagged `smh_inst[+0x3c]` (`dt_inst_raw`) on frame-time jitter,
/// which previously caused `±35%` `M_frame_trans / dt` velocity-impulse mismatches on `13–22%` of
/// unlocked frames.
#[inline]
pub fn resolve_dt_frame(dt_inst_raw: f32, dt_game: f32) -> f64 {
    let dt_src = if dt_game > 1e-4 {
        dt_game as f64
    } else if dt_inst_raw > 1e-4 {
        dt_inst_raw as f64
    } else {
        DT_SUBSTEP_MAX
    };
    dt_src.clamp(1.0 / 3000.0, 1.0 / 15.0)
}

/// Per-frame real-`dt` substep planner (NO cross-frame accumulator, NO hold frames):
/// - `dt <= 1/28 s` (`>= 28 fps`, including jittered 30.00 fps): `(1, dt)`
/// - `dt > 1/28 s` (`< 28 fps`): `(k, dt / k)` where `k = ceil(dt / (1/30)).clamp(2, MAX_SUBSTEPS)`
/// Strictly conserves total time `k * dt_step == dt` every single render frame.
#[inline]
pub fn plan_time_steps(dt_frame: f64) -> (usize, f64) {
    let dt = dt_frame.clamp(1.0 / 3000.0, 1.0 / 15.0);
    if dt <= DT_SINGLE_STEP_MAX {
        (1, dt)
    } else {
        let k = (dt / DT_SUBSTEP_MAX)
            .ceil()
            .clamp(2.0, MAX_SUBSTEPS as f64) as usize;
        (k, dt / (k as f64))
    }
}

// =============================================================================
// SE(3) Row-Major 3x4 Affine Transform Helpers (for `k >= 2` Equal Splits)
// =============================================================================

#[derive(Clone, Copy, Debug)]
struct Affine34 {
    r: [[f64; 3]; 3],
    t: [f64; 3],
}

impl Affine34 {
    const IDENTITY: Self = Self {
        r: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        t: [0.0, 0.0, 0.0],
    };

    unsafe fn read_from_inst(smh_inst: *const u8) -> Self {
        let f = unsafe { std::slice::from_raw_parts(smh_inst as *const f32, 12) };
        let m = Self {
            r: [
                [f[0] as f64, f[1] as f64, f[2] as f64],
                [f[4] as f64, f[5] as f64, f[6] as f64],
                [f[8] as f64, f[9] as f64, f[10] as f64],
            ],
            t: [f[3] as f64, f[7] as f64, f[11] as f64],
        };
        if m.is_finite() { m } else { Self::IDENTITY }
    }

    unsafe fn write_to_inst(&self, dst: *mut u8) {
        let f = unsafe { std::slice::from_raw_parts_mut(dst as *mut f32, 12) };
        f[0] = self.r[0][0] as f32;
        f[1] = self.r[0][1] as f32;
        f[2] = self.r[0][2] as f32;
        f[3] = self.t[0] as f32;
        f[4] = self.r[1][0] as f32;
        f[5] = self.r[1][1] as f32;
        f[6] = self.r[1][2] as f32;
        f[7] = self.t[1] as f32;
        f[8] = self.r[2][0] as f32;
        f[9] = self.r[2][1] as f32;
        f[10] = self.r[2][2] as f32;
        f[11] = self.t[2] as f32;
    }

    fn is_finite(&self) -> bool {
        self.r.iter().flatten().all(|v| v.is_finite()) && self.t.iter().all(|v| v.is_finite())
    }
}

fn mat3_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

fn mat3_mul_vec(a: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

fn mat3_det(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

fn mat3_inv(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let det = mat3_det(m);
    if det.abs() < 1e-10 {
        return Affine34::IDENTITY.r;
    }
    let inv_d = 1.0 / det;
    [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv_d,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv_d,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv_d,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv_d,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv_d,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv_d,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv_d,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv_d,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv_d,
        ],
    ]
}

fn affine_mul(a: &Affine34, b: &Affine34) -> Affine34 {
    let r = mat3_mul(&a.r, &b.r);
    let rt = mat3_mul_vec(&a.r, b.t);
    Affine34 {
        r,
        t: [rt[0] + a.t[0], rt[1] + a.t[1], rt[2] + a.t[2]],
    }
}

fn affine_inv(a: &Affine34) -> Affine34 {
    let ri = mat3_inv(&a.r);
    let nt = mat3_mul_vec(&ri, [-a.t[0], -a.t[1], -a.t[2]]);
    Affine34 { r: ri, t: nt }
}

fn mat3_is_proper_rotation(m: &[[f64; 3]; 3]) -> bool {
    let det = mat3_det(m);
    if (det - 1.0).abs() > 0.05 {
        return false;
    }
    let mut max_err = 0.0f64;
    for i in 0..3 {
        for j in 0..3 {
            let dot = m[0][i] * m[0][j] + m[1][i] * m[1][j] + m[2][i] * m[2][j];
            let target = if i == j { 1.0 } else { 0.0 };
            max_err = max_err.max((dot - target).abs());
        }
    }
    max_err < 0.05
}

fn mat3_to_quat(m: &[[f64; 3]; 3]) -> [f64; 4] {
    let tr = m[0][0] + m[1][1] + m[2][2];
    let (mut w, mut x, mut y, mut z) = if tr > 0.0 {
        let s = (tr + 1.0).sqrt() * 2.0;
        (
            0.25 * s,
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
        )
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).max(1e-12).sqrt() * 2.0;
        (
            (m[2][1] - m[1][2]) / s,
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
        )
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).max(1e-12).sqrt() * 2.0;
        (
            (m[0][2] - m[2][0]) / s,
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
        )
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).max(1e-12).sqrt() * 2.0;
        (
            (m[1][0] - m[0][1]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
        )
    };
    let n = (w * w + x * x + y * y + z * z).sqrt().max(1e-12);
    w /= n;
    x /= n;
    y /= n;
    z /= n;
    if w < 0.0 {
        w = -w;
        x = -x;
        y = -y;
        z = -z;
    }
    [w, x, y, z]
}

fn axis_angle_to_mat3(axis: [f64; 3], angle: f64) -> [[f64; 3]; 3] {
    let half = 0.5 * angle;
    let s = half.sin();
    let w = half.cos();
    let x = axis[0] * s;
    let y = axis[1] * s;
    let z = axis[2] * s;
    let xx = x * x;
    let yy = y * y;
    let zz = z * z;
    let xy = x * y;
    let xz = x * z;
    let yz = y * z;
    let wx = w * x;
    let wy = w * y;
    let wz = w * z;
    [
        [1.0 - 2.0 * (yy + zz), 2.0 * (xy - wz), 2.0 * (xz + wy)],
        [2.0 * (xy + wz), 1.0 - 2.0 * (xx + zz), 2.0 * (yz - wx)],
        [2.0 * (xz - wy), 2.0 * (yz + wx), 1.0 - 2.0 * (xx + yy)],
    ]
}

/// Exact world-space SLERP rotation + linear world translation expressed in local relative form:
/// Given `M_frame = inv(M_curr) * M_prev = (R_f, t_f)`, returns `M_{prev -> s} = (R_f^s, s * R_f^{s-1} * t_f)`.
fn se3_interp(m_frame: &Affine34, s: f64) -> Affine34 {
    if s <= 1e-9 {
        return Affine34::IDENTITY;
    }
    if s >= 1.0 - 1e-9 {
        return *m_frame;
    }
    if mat3_is_proper_rotation(&m_frame.r) {
        let q = mat3_to_quat(&m_frame.r);
        let sin_h = (q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
        if sin_h < 1e-8 {
            return Affine34 {
                r: Affine34::IDENTITY.r,
                t: [m_frame.t[0] * s, m_frame.t[1] * s, m_frame.t[2] * s],
            };
        }
        let axis = [q[1] / sin_h, q[2] / sin_h, q[3] / sin_h];
        let theta = 2.0 * sin_h.atan2(q[0]);
        let r_s = axis_angle_to_mat3(axis, s * theta);
        let r_sm1 = axis_angle_to_mat3(axis, (s - 1.0) * theta);
        let t_rot = mat3_mul_vec(&r_sm1, m_frame.t);
        Affine34 {
            r: r_s,
            t: [t_rot[0] * s, t_rot[1] * s, t_rot[2] * s],
        }
    } else {
        let mut r = Affine34::IDENTITY.r;
        for i in 0..3 {
            for j in 0..3 {
                r[i][j] = (1.0 - s) * r[i][j] + s * m_frame.r[i][j];
            }
        }
        Affine34 {
            r,
            t: [m_frame.t[0] * s, m_frame.t[1] * s, m_frame.t[2] * s],
        }
    }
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
/// buffer and returns `5 * inst_count * 0x150` bytes for `g_inst_buf` (slot 0 + up to 4
/// intra-frame equal-split substep slots when `dt_frame > 1/30 s`).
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
    inst_count.saturating_mul((INST_STRIDE * 5) as u32)
}

/// Replaces `0x04ed8d15..0x04ed8d4d` inside worker job `0x04ed8b80`:
/// - Feeds real per-step `dt_step` (`dt_frame` when `dt <= 1/30 s`, `dt_frame / k` when `dt > 1/30 s`)
///   into `smh_inst[+0x3c]` before invoking stock `0x04ed92d0` (with our `exp_damping` & `fps_ratio=1`)
///   and stock `0x04ed9070` (native `1x g_sim_buf` ping-pong `[+0xf0]`/`[+0xf4]`).
/// - Writes slot 0 (`inst_idx`), and if `k >= 2` writes equal `1/k` SE(3) substep entries into
///   slots `1..=k` (`Step 0: prev -> cur`, `Steps 1..k-1: cur -> cur` in-place).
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

    if is_sim && dt_game > 1e-4 {
        dt_frame = resolve_dt_frame(dt_inst_raw, dt_game);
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

    // Normal 3D active simulation: EVERY render frame executes `n_steps >= 1` (ZERO hold frames).
    let mut step_slots = [inst_idx; MAX_SUBSTEPS];
    if n_steps >= 2 {
        let m_frame = unsafe { Affine34::read_from_inst(smh_inst) };
        let mut prev_m_s = Affine34::IDENTITY;
        for s in 0..n_steps {
            let frac = ((s + 1) as f64) / (n_steps as f64);
            let m_s = se3_interp(&m_frame, frac);
            let m_step = if s == 0 {
                m_s
            } else {
                affine_mul(&m_s, &affine_inv(&prev_m_s))
            };
            prev_m_s = m_s;

            let slot_s = inst_idx + ((s as u32) + 1) * inst_buf_cnt;
            step_slots[s] = slot_s;
            unsafe {
                let dst = inst_buf_ptr.add((slot_s as usize) * INST_STRIDE);
                std::ptr::copy_nonoverlapping(smh_inst, dst, INST_STRIDE);
                m_step.write_to_inst(dst);
                *(dst.add(0xf0) as *mut u32) = cur_slot;
                *(dst.add(0xf4) as *mut u32) = if s == 0 { prev_slot } else { cur_slot };
            }
        }
    }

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
    fn se3_equal_k_split_composes_exact_m_frame() {
        let m = Affine34 {
            r: axis_angle_to_mat3([0.26726124, 0.53452248, 0.80178373], 0.42),
            t: [0.15, -0.08, 0.23],
        };
        for k in 1..=MAX_SUBSTEPS {
            let mut acc = Affine34::IDENTITY;
            let mut prev_m_s = Affine34::IDENTITY;
            for s in 0..k {
                let m_s = se3_interp(&m, (s + 1) as f64 / k as f64);
                let m_step = if s == 0 {
                    m_s
                } else {
                    affine_mul(&m_s, &affine_inv(&prev_m_s))
                };
                prev_m_s = m_s;
                acc = affine_mul(&m_step, &acc);
            }
            for i in 0..3 {
                for j in 0..3 {
                    assert!(
                        (acc.r[i][j] - m.r[i][j]).abs() < 1e-9,
                        "k={k} R[{i}][{j}] diff"
                    );
                }
                assert!((acc.t[i] - m.t[i]).abs() < 1e-9, "k={k} t[{i}] diff");
            }
        }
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
        // >= 28 fps (including 30.00 fps with ±1.5 ms pacer jitter): always k=1, dt_step == dt
        for fps in [28.1f64, 29.0, 30.0, 46.0, 60.0, 120.0, 144.0, 240.0, 1000.0] {
            let dt = 1.0 / fps;
            let (k, dt_step) = plan_time_steps(dt);
            assert_eq!(k, 1, "fps={fps} must run k=1");
            assert!((dt_step - dt).abs() < 1e-12);
        }
        // Exact f32 1/30 and 34.5ms jitter frame stay k=1
        for dt in [(1.0f32 / 30.0f32) as f64, 0.033531, 0.0345] {
            let (k, dt_s) = plan_time_steps(dt);
            assert_eq!(k, 1, "dt={dt} should absorb 30fps jitter as k=1");
            assert!((dt_s - dt).abs() < 1e-12);
        }

        // < 28 fps: equal intra-frame split k = ceil(dt / (1/30)), strict k * dt_step == dt
        for &(fps, exp_k) in &[(27.0f64, 2usize), (20.0, 2), (16.0, 2), (15.0, 2)] {
            let dt = 1.0 / fps;
            let (k, dt_step) = plan_time_steps(dt);
            assert_eq!(k, exp_k, "fps={fps} expected k={exp_k}, got {k}");
            assert!(dt_step <= DT_SUBSTEP_MAX + 1e-9);
            assert!(((k as f64) * dt_step - dt).abs() < 1e-12);
        }
        // Always uses authoritative `dt_game` when valid (eliminating EMA-lagged `dt_inst_raw`
        // spikes on jitter frames), falling back to `dt_inst_raw` only when `dt_game <= 1e-4`.
        assert!((resolve_dt_frame(0.021, 0.015) - 0.015).abs() < 1e-6);
        assert!((resolve_dt_frame(0.021, 0.032) - 0.032).abs() < 1e-6);
        assert!((resolve_dt_frame((1.0 / 30.0) * 1.11, 1.0 / 30.0) - (1.0 / 30.0)).abs() < 1e-6);
        assert!((resolve_dt_frame(1.0 / 60.0, 0.0) - (1.0 / 60.0)).abs() < 1e-6);
    }
}
