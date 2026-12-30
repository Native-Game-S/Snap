//! R55 Default-OFF, Read-Only Hair 30 Hz Tick & Compute Dispatch Diagnostics.
//!
//! Strictly read-only telemetry gated by `GTA6_DIAG_TIMING_DISPATCH=1` or
//! `GTA6_DIAG_HAIR_TICK=1` (default OFF). When OFF, every entry point is a single
//! `OnceLock<bool>` load: zero file I/O, zero allocations, zero locks, zero
//! descriptor tracking, and zero behavior change.
//!
//! When ON:
//! - Resolves real `u64` `comp_prog_hash` values (CityHash64 written into `SGD0`/`SGD2`
//!   `inline_hash` and `G6PR` by `rpf9_cooker cook-shaders`) via a build-time `G6CN1`
//!   TSV mapping (`assets/shaders.comp_names.w{64,32}.tsv`) generated offline by
//!   `rpf9_cooker export-comp-names`. Zero zero-padding, zero runtime DXBC parsing.
//! - Normalizes Direct `Dispatch` and compute `ExecuteIndirect` keys through the exact
//!   same helper and counts both paths separately and combined.
//! - Uses an explainable `TELEPORT_SETTLED` (`timeout=false`) steady-state window
//!   (default `t_settle = 2.0..32.0s`), failing explicitly (`EMPTY_DATA` /
//!   `FAILED_KEY_MAP` / `INVALID_NO_SETTLE` / `INVALID_TELEPORT_TIMEOUT` /
//!   `INVALID_INCOMPLETE_WINDOW`) instead of emitting header-only fake-success TSVs.
//! - Records bounded per-frame, per-instance (anonymized monotonic `inst_uid` + slot),
//!   per-stage (`CS_CachePrevPosition`, `CS_SolvePerVertConstraint`,
//!   `CS_SolvePerSplineConstraint`, `CS_WavePerSplineConstraint_32`, `CS_LodBlend`),
//!   phase-classified (`cut_init`, `preroll`, `paused`, `hold_n_steps_0`, `lod_blend`,
//!   `normal_3d_solver`, `unclassified_external`), and `slot 22` collision input binding
//!   telemetry, while marking GPU-UAV hit counters honestly as `not_available`.

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::safety;

pub const MAX_FRAME_ROWS: usize = 10_000;
pub const MAX_INSTANCE_ROWS: usize = 200_000;
pub const DEFAULT_WIN_SETTLE_START_SEC: f64 = 2.0;
pub const DEFAULT_WIN_SETTLE_END_SEC: f64 = 32.0;

pub const SLOT22_SOURCE_TAG: &str =
    "cmdlist::record_roots[word=0,slot=22](transient=pc_slots.view!=null,global=write_global_bitmap)";
pub const HIT_COUNT_NOT_AVAILABLE_REASON: &str =
    "not_available: requires GPU-UAV readback of g_sim_buf(slot33,stride=36B,+0x20.bit31) or atomic counter, forbidden in zero-sync/zero-behavior-change read-only diag";

/// Slot 22 binding state observed in `cmdlist::record_roots` for compute group `word == 0`.
pub const SLOT22_UNKNOWN: u8 = 0;
pub const SLOT22_TRANSIENT_BOUND: u8 = 1;
pub const SLOT22_TRANSIENT_NULL: u8 = 2;
pub const SLOT22_GLOBAL_BOUND: u8 = 3;
pub const SLOT22_GLOBAL_NULL: u8 = 4;

#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let check = |k: &str| {
            std::env::var(k)
                .is_ok_and(|s| matches!(s.trim(), "1" | "true" | "TRUE" | "yes"))
        };
        check("GTA6_DIAG_TIMING_DISPATCH") || check("GTA6_DIAG_HAIR_TICK")
    })
}

fn window_settle_bounds() -> (f64, f64, String) {
    static BOUNDS: OnceLock<(f64, f64, String)> = OnceLock::new();
    BOUNDS
        .get_or_init(|| {
            if let Ok(raw) = std::env::var("GTA6_DIAG_HAIR_WINDOW_SETTLE") {
                let t = raw.trim();
                if let Some((a, b)) = t.split_once(':') {
                    if let (Ok(s), Ok(e)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
                        if s >= 0.0 && e > s {
                            return (s, e, format!("t_settle={s:.2}..{e:.2}s(env)"));
                        }
                    }
                }
            }
            (
                DEFAULT_WIN_SETTLE_START_SEC,
                DEFAULT_WIN_SETTLE_END_SEC,
                format!(
                    "t_settle={DEFAULT_WIN_SETTLE_START_SEC:.2}..{DEFAULT_WIN_SETTLE_END_SEC:.2}s(default)"
                ),
            )
        })
        .clone()
}

// =============================================================================
// Section 1: Real `comp_prog_hash (u64)` Key Normalization & Build-Time `G6CN1` Map
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompKeyError {
    InvalidZeroHash,
    Missing(u64),
    Conflict { hash: u64, aliases: String },
    InvalidFormat(String),
    DuplicateEntry { hash: u64, line: usize },
    WaveMismatch { expected: u32, got: u32 },
    IoError(String),
}

impl std::fmt::Display for CompKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidZeroHash => write!(f, "invalid_zero_comp_prog_hash"),
            Self::Missing(h) => write!(f, "missing_comp_prog_hash({h:016x})"),
            Self::Conflict { hash, aliases } => {
                write!(f, "conflict_comp_prog_hash({hash:016x}:{aliases})")
            }
            Self::InvalidFormat(msg) => write!(f, "invalid_key_map_format({msg})"),
            Self::DuplicateEntry { hash, line } => {
                write!(f, "duplicate_key_map_entry({hash:016x} at line {line})")
            }
            Self::WaveMismatch { expected, got } => {
                write!(f, "key_map_wave_mismatch(expected={expected},got={got})")
            }
            Self::IoError(msg) => write!(f, "key_map_io_error({msg})"),
        }
    }
}

/// Shared key normalizer used identically by BOTH Direct `Dispatch` and compute `ExecuteIndirect`.
/// Rejects `0` explicitly; never zero-pads or truncates a `u64` into an MD5 key.
#[inline]
pub fn normalize_comp_prog_hash(raw: u64) -> Result<u64, CompKeyError> {
    if raw == 0 {
        Err(CompKeyError::InvalidZeroHash)
    } else {
        Ok(raw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompMapEntry {
    Unique(String),
    Conflict(String),
}

#[derive(Debug, Clone)]
pub struct CompHashMap {
    pub wave: u32,
    pub rpf_sha256: String,
    pub unique_cnt: usize,
    pub conflict_cnt: usize,
    pub source_path: String,
    entries: FxHashMap<u64, CompMapEntry>,
}

impl CompHashMap {
    /// Strict parser for build-time `G6CN1` TSV (`comp_prog_hash_hex\tstatus\tshader_name`).
    /// Fails explicitly on missing header, wave mismatch, malformed 16-hex key, unknown status,
    /// or duplicate hash rows.
    pub fn parse_tsv(
        text: &str,
        expected_wave: Option<u32>,
        source_path: impl Into<String>,
    ) -> Result<Self, CompKeyError> {
        let mut lines = text.lines().enumerate();
        let Some((_, hdr)) = lines.next() else {
            return Err(CompKeyError::InvalidFormat("empty TSV".into()));
        };
        let hdr = hdr.trim_start_matches('\u{feff}').trim();
        if !hdr.starts_with("# format=G6CN1") {
            return Err(CompKeyError::InvalidFormat(format!(
                "missing '# format=G6CN1' header (got '{hdr}')"
            )));
        }
        let mut wave: Option<u32> = None;
        let mut rpf_sha256 = String::new();
        for tok in hdr.trim_start_matches('#').split_whitespace() {
            if let Some(v) = tok.strip_prefix("wave=") {
                wave = v.parse::<u32>().ok();
            } else if let Some(v) = tok.strip_prefix("rpf_sha256=") {
                rpf_sha256 = v.to_string();
            }
        }
        let wave = wave.ok_or_else(|| {
            CompKeyError::InvalidFormat(format!("header missing wave=32|64: '{hdr}'"))
        })?;
        if wave != 32 && wave != 64 {
            return Err(CompKeyError::InvalidFormat(format!("invalid wave={wave}")));
        }
        if let Some(exp) = expected_wave {
            if exp != wave {
                return Err(CompKeyError::WaveMismatch {
                    expected: exp,
                    got: wave,
                });
            }
        }

        let Some((_, col_hdr)) = lines.next() else {
            return Err(CompKeyError::InvalidFormat("missing column header row".into()));
        };
        if col_hdr.trim() != "comp_prog_hash_hex\tstatus\tshader_name" {
            return Err(CompKeyError::InvalidFormat(format!(
                "unexpected column header '{}'",
                col_hdr.trim()
            )));
        }

        let mut entries = FxHashMap::default();
        let mut unique_cnt = 0usize;
        let mut conflict_cnt = 0usize;

        for (idx, raw_line) in lines {
            let line_no = idx + 1;
            let line = raw_line.trim_end_matches(['\r', '\n']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split('\t');
            let hex = parts.next().unwrap_or("");
            let status = parts.next().unwrap_or("");
            let name = parts.next().unwrap_or("");
            if parts.next().is_some() {
                return Err(CompKeyError::InvalidFormat(format!(
                    "line {line_no}: expected 3 tab columns"
                )));
            }
            if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(CompKeyError::InvalidFormat(format!(
                    "line {line_no}: key '{hex}' is not 16 hex digits"
                )));
            }
            let hash = u64::from_str_radix(hex, 16).map_err(|_| {
                CompKeyError::InvalidFormat(format!("line {line_no}: invalid u64 hex '{hex}'"))
            })?;
            if hash == 0 {
                return Err(CompKeyError::InvalidFormat(format!(
                    "line {line_no}: zero comp_prog_hash forbidden"
                )));
            }
            if name.trim().is_empty() {
                return Err(CompKeyError::InvalidFormat(format!(
                    "line {line_no}: empty shader_name"
                )));
            }
            let entry = match status {
                "unique" => {
                    unique_cnt += 1;
                    CompMapEntry::Unique(name.to_string())
                }
                "conflict" => {
                    conflict_cnt += 1;
                    CompMapEntry::Conflict(name.to_string())
                }
                other => {
                    return Err(CompKeyError::InvalidFormat(format!(
                        "line {line_no}: invalid status '{other}' (expected unique|conflict)"
                    )));
                }
            };
            if entries.insert(hash, entry).is_some() {
                return Err(CompKeyError::DuplicateEntry { hash, line: line_no });
            }
        }

        if entries.is_empty() {
            return Err(CompKeyError::InvalidFormat("zero entries in G6CN1 TSV".into()));
        }

        Ok(Self {
            wave,
            rpf_sha256,
            unique_cnt,
            conflict_cnt,
            source_path: source_path.into(),
            entries,
        })
    }

    pub fn load_from_file(path: &Path, expected_wave: Option<u32>) -> Result<Self, CompKeyError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            CompKeyError::IoError(format!("{}: {e}", path.display()))
        })?;
        Self::parse_tsv(&text, expected_wave, path.display().to_string())
    }

    /// Resolves a normalized `comp_prog_hash`. Returns `Err(Conflict)` or `Err(Missing)`
    /// explicitly so ambiguous or unknown hashes are never silently classified.
    #[inline]
    pub fn resolve(&self, raw_hash: u64) -> Result<&str, CompKeyError> {
        let hash = normalize_comp_prog_hash(raw_hash)?;
        match self.entries.get(&hash) {
            Some(CompMapEntry::Unique(name)) => Ok(name.as_str()),
            Some(CompMapEntry::Conflict(aliases)) => Err(CompKeyError::Conflict {
                hash,
                aliases: aliases.clone(),
            }),
            None => Err(CompKeyError::Missing(hash)),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn default_comp_names_path(wave: u32) -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_DIAG_COMP_NAMES_TSV") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let fname = if wave == 32 {
        "shaders.comp_names.w32.tsv"
    } else {
        "shaders.comp_names.w64.tsv"
    };
    crate::shaders::assets_dir().join(fname)
}

static COMP_HASH_MAP: OnceLock<Result<CompHashMap, CompKeyError>> = OnceLock::new();

fn comp_hash_map() -> &'static Result<CompHashMap, CompKeyError> {
    COMP_HASH_MAP.get_or_init(|| {
        let wave = crate::shaders::selected_wave();
        let path = default_comp_names_path(wave);
        let res = CompHashMap::load_from_file(&path, Some(wave));
        match &res {
            Ok(m) => {
                safety::log_line(&format!(
                    "DIAG_HAIR_KEYMAP: loaded G6CN1 wave={} unique={} conflict={} rpf_sha256={} path={}",
                    m.wave, m.unique_cnt, m.conflict_cnt, m.rpf_sha256, m.source_path
                ));
            }
            Err(e) => {
                safety::log_line(&format!(
                    "DIAG_HAIR_KEYMAP_ERROR: failed to load {} (wave={wave}): {e}",
                    path.display()
                ));
            }
        }
        res
    })
}

// =============================================================================
// Section 2: Strict Shader Stage & Phase Classification
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SmhSolverStage {
    CachePrevPosition,
    SolvePerVertConstraint,
    SolvePerSplineConstraint,
    WavePerSplineConstraint32,
    LodBlend,
    InitSimBuffer,
    EstimateStartPosition,
    OtherSmhSim,
}

impl SmhSolverStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CachePrevPosition => "CS_CachePrevPosition",
            Self::SolvePerVertConstraint => "CS_SolvePerVertConstraint",
            Self::SolvePerSplineConstraint => "CS_SolvePerSplineConstraint",
            Self::WavePerSplineConstraint32 => "CS_WavePerSplineConstraint_32",
            Self::LodBlend => "CS_LodBlend",
            Self::InitSimBuffer => "CS_InitSimBuffer",
            Self::EstimateStartPosition => "CS_EstimateStartPosition",
            Self::OtherSmhSim => "OtherSmhSim",
        }
    }

    pub const CORE_FIVE: [SmhSolverStage; 5] = [
        Self::CachePrevPosition,
        Self::SolvePerVertConstraint,
        Self::SolvePerSplineConstraint,
        Self::WavePerSplineConstraint32,
        Self::LodBlend,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderCategory {
    SmhSolver(SmhSolverStage),
    SmhPose,
    HairOther,
    OtherSim,
    NonSim,
}

/// Strictly classifies a unique compute shader name.
/// Only `smh_sim_*` names can enter `ShaderCategory::SmhSolver(_)`.
/// Non-SMH shaders (including `smh_pose_*`, `hair_resolve:*`, `WindNew:*`,
/// `GpuParticleUpdate:*`, etc.) are NEVER classified as hair solver stages.
pub fn classify_shader_name(name: &str) -> ShaderCategory {
    if let Some((_, rest)) = name.split_once(':') {
        if name.starts_with("smh_sim_") {
            let st = if rest.starts_with("CS_CachePrevPosition_") || rest == "CS_CachePrevPosition" {
                SmhSolverStage::CachePrevPosition
            } else if rest.starts_with("CS_SolvePerVertConstraint_") || rest == "CS_SolvePerVertConstraint" {
                SmhSolverStage::SolvePerVertConstraint
            } else if rest.starts_with("CS_SolvePerSplineConstraint_") || rest == "CS_SolvePerSplineConstraint" {
                SmhSolverStage::SolvePerSplineConstraint
            } else if rest.starts_with("CS_WavePerSplineConstraint_32_") || rest == "CS_WavePerSplineConstraint_32" {
                SmhSolverStage::WavePerSplineConstraint32
            } else if rest.starts_with("CS_LodBlend_") || rest == "CS_LodBlend" {
                SmhSolverStage::LodBlend
            } else if rest.starts_with("CS_InitSimBuffer_") || rest == "CS_InitSimBuffer" {
                SmhSolverStage::InitSimBuffer
            } else if rest.starts_with("CS_EstimateStartPosition_") || rest == "CS_EstimateStartPosition" {
                SmhSolverStage::EstimateStartPosition
            } else {
                SmhSolverStage::OtherSmhSim
            };
            return ShaderCategory::SmhSolver(st);
        }
    }
    if name.starts_with("smh_pose_") {
        ShaderCategory::SmhPose
    } else if name.starts_with("hair_resolve:")
        || name.starts_with("smh_gen_")
        || name.starts_with("smh_strand")
    {
        ShaderCategory::HairOther
    } else if name.starts_with("WindNew:")
        || name.starts_with("GpuParticleUpdate:")
        || name.starts_with("clothcompute:")
        || name.contains("SecMotion")
    {
        ShaderCategory::OtherSim
    } else {
        ShaderCategory::NonSim
    }
}

/// Caller phase context set strictly inside `smh_hair::dispatch_sim` ONLY when `enabled()`.
/// Any `smh_sim_*` dispatch arriving outside `smh_hair::dispatch_sim` receives
/// `SmhDispatchPhase::UnclassifiedExternal` and is never merged into `Normal3dSolver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum SmhDispatchPhase {
    UnclassifiedExternal = 0,
    CutInit = 1,
    Preroll = 2,
    Paused = 3,
    HoldNSteps0 = 4,
    LodBlend = 5,
    Normal3dSolver = 6,
}

impl SmhDispatchPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnclassifiedExternal => "unclassified_external",
            Self::CutInit => "cut_init",
            Self::Preroll => "preroll",
            Self::Paused => "paused",
            Self::HoldNSteps0 => "hold_n_steps_0",
            Self::LodBlend => "lod_blend",
            Self::Normal3dSolver => "normal_3d_solver",
        }
    }

    pub const ALL: [SmhDispatchPhase; 7] = [
        Self::CutInit,
        Self::Preroll,
        Self::Paused,
        Self::HoldNSteps0,
        Self::LodBlend,
        Self::Normal3dSolver,
        Self::UnclassifiedExternal,
    ];
}

thread_local! {
    static CURRENT_SMH_PHASE: Cell<SmhDispatchPhase> = const { Cell::new(SmhDispatchPhase::UnclassifiedExternal) };
}

pub struct ScopedSmhPhase {
    prev: SmhDispatchPhase,
    active: bool,
}

impl ScopedSmhPhase {
    #[inline]
    pub fn enter(phase: SmhDispatchPhase) -> Self {
        if !enabled() {
            return Self {
                prev: SmhDispatchPhase::UnclassifiedExternal,
                active: false,
            };
        }
        let prev = CURRENT_SMH_PHASE.with(|c| c.replace(phase));
        Self { prev, active: true }
    }
}

impl Drop for ScopedSmhPhase {
    #[inline]
    fn drop(&mut self) {
        if self.active {
            CURRENT_SMH_PHASE.with(|c| c.set(self.prev));
        }
    }
}

#[inline]
fn current_smh_phase() -> SmhDispatchPhase {
    CURRENT_SMH_PHASE.with(|c| c.get())
}

// =============================================================================
// Section 3: Per-Frame, Per-Instance & Per-Dispatch Bounded Accumulators
// =============================================================================

#[derive(Default, Clone)]
pub struct DispatchStat {
    pub direct_count: u64,
    pub indirect_count: u64,
    pub sum_gx: u64,
    pub sum_iters: u64,
    pub min_iters: u32,
    pub max_iters: u32,
    pub sum_vel_scale: f64,
    pub sum_dt_sub: f64,
    pub nonzero_dt_cnt: u64,
    pub slot22_bound_calls: u64,
    pub slot22_null_calls: u64,
    pub slot22_unknown_calls: u64,
}

impl DispatchStat {
    fn new() -> Self {
        Self {
            min_iters: u32::MAX,
            ..Default::default()
        }
    }

    #[inline]
    pub fn total_count(&self) -> u64 {
        self.direct_count + self.indirect_count
    }

    fn add(
        &mut self,
        is_indirect: bool,
        gx: u32,
        is_smh_sim: bool,
        cb1: [u32; 4],
        slot22_state: u8,
    ) {
        if is_indirect {
            self.indirect_count += 1;
        } else {
            self.direct_count += 1;
        }
        self.sum_gx += gx as u64;
        if is_smh_sim {
            let iters = cb1[2];
            self.sum_iters += iters as u64;
            if iters < self.min_iters {
                self.min_iters = iters;
            }
            if iters > self.max_iters {
                self.max_iters = iters;
            }
            let v = f32::from_bits(cb1[1]);
            if v.is_finite() {
                self.sum_vel_scale += v as f64;
            }
            let raw_dt = cb1[0] & 0xfff;
            if raw_dt != 0 {
                self.sum_dt_sub += (raw_dt as f64) / 4095.0;
                self.nonzero_dt_cnt += 1;
            }
        }
        match slot22_state {
            SLOT22_TRANSIENT_BOUND | SLOT22_GLOBAL_BOUND => self.slot22_bound_calls += 1,
            SLOT22_TRANSIENT_NULL | SLOT22_GLOBAL_NULL => self.slot22_null_calls += 1,
            _ => self.slot22_unknown_calls += 1,
        }
    }
}

#[derive(Clone)]
pub struct HairInstanceSample {
    pub inst_uid: u32,
    pub inst_slot: u32,
    pub auth_base: u32,
    pub sim_vert_count: u32,
    pub active: bool,
    pub mode: &'static str,
    pub n_steps: u8,
    pub is_hold: bool,
    pub is_paused: bool,
    pub is_cut_init: bool,
    pub is_preroll: bool,
    pub is_lod_blend: bool,
    pub is_normal_3d: bool,
    pub dt_inst_raw: f32,
    pub dt_game: f32,
    pub dt_f: f64,
    pub dt_step: f64,
    pub dt_stepped_total: f64,
    pub preroll_iters: u8,
    pub pass_mask: u8,
    pub flags_e8: u8,
    pub stages_mask: u16,
}

// Bitmask for `stages_mask` in `HairInstanceSample`
pub const STAGE_BIT_A_INIT_SIM: u16 = 1 << 0;
pub const STAGE_BIT_A_EST_START: u16 = 1 << 1;
pub const STAGE_BIT_B1_CACHE_PREV: u16 = 1 << 2;
pub const STAGE_BIT_B2_SOLVE_VERT: u16 = 1 << 3;
pub const STAGE_BIT_B3A_SOLVE_SPLINE: u16 = 1 << 4;
pub const STAGE_BIT_B3B_WAVE32: u16 = 1 << 5;
pub const STAGE_BIT_C_PREROLL: u16 = 1 << 6;
pub const STAGE_BIT_D_HOLD_CACHE_PREV: u16 = 1 << 7;
pub const STAGE_BIT_D_PAUSED_CACHE_PREV: u16 = 1 << 8;
pub const STAGE_BIT_E_LOD_BLEND: u16 = 1 << 9;
pub const STAGE_BIT_E_PAUSED_CACHE_VEL: u16 = 1 << 10;
pub const STAGE_BIT_E_PAUSED_RESTORE_VEL: u16 = 1 << 11;
pub const STAGE_BIT_B4_RESTORE_PREV_POS: u16 = 1 << 12;

fn format_stages_mask(mask: u16) -> String {
    if mask == 0 {
        return "none".to_string();
    }
    let mut parts = Vec::with_capacity(6);
    if (mask & STAGE_BIT_A_INIT_SIM) != 0 { parts.push("A_InitSim"); }
    if (mask & STAGE_BIT_A_EST_START) != 0 { parts.push("A_EstStart"); }
    if (mask & STAGE_BIT_B1_CACHE_PREV) != 0 { parts.push("B1_CachePrev"); }
    if (mask & STAGE_BIT_B2_SOLVE_VERT) != 0 { parts.push("B2_SolveVert"); }
    if (mask & STAGE_BIT_B3A_SOLVE_SPLINE) != 0 { parts.push("B3a_SolveSpline"); }
    if (mask & STAGE_BIT_B3B_WAVE32) != 0 { parts.push("B3b_Wave32"); }
    if (mask & STAGE_BIT_B4_RESTORE_PREV_POS) != 0 { parts.push("B4_RestorePrevPos"); }
    if (mask & STAGE_BIT_C_PREROLL) != 0 { parts.push("C_Preroll"); }
    if (mask & STAGE_BIT_D_HOLD_CACHE_PREV) != 0 { parts.push("D_HoldCachePrev"); }
    if (mask & STAGE_BIT_D_PAUSED_CACHE_PREV) != 0 { parts.push("D_PausedCachePrev"); }
    if (mask & STAGE_BIT_E_LOD_BLEND) != 0 { parts.push("E_LodBlend"); }
    if (mask & STAGE_BIT_E_PAUSED_CACHE_VEL) != 0 { parts.push("E_PausedCacheVel"); }
    if (mask & STAGE_BIT_E_PAUSED_RESTORE_VEL) != 0 { parts.push("E_PausedRestoreVel"); }
    parts.join("|")
}

#[derive(Clone)]
struct PendingSmhFrame {
    active_hair_instances: u32,
    hold_instances_n_steps_0: u32,
    step_instances_n_steps_1: u32,
    step_instances_n_steps_2_plus: u32,
    n_steps_hist: BTreeMap<u8, u32>,
    paused_instances: u32,
    cut_init_instances: u32,
    preroll_instances: u32,
    lod_blend_instances: u32,
    normal_3d_instances: u32,
    non_step_or_other_instances: u32,
    smh_task_cnt_global: u32,
    smh_max_preroll_global: u8,
    instances: Vec<HairInstanceSample>,
}

struct HairFrameRow {
    frame: u64,
    t_anc: f64,
    t_settle: f64,
    frame_ms: f64,
    dt_game: f32,
    active_hair_instances: u32,
    hold_instances_n_steps_0: u32,
    step_instances_n_steps_1: u32,
    step_instances_n_steps_2_plus: u32,
    n_steps_hist: BTreeMap<u8, u32>,
    paused_instances: u32,
    cut_init_instances: u32,
    preroll_instances: u32,
    lod_blend_instances: u32,
    normal_3d_instances: u32,
    non_step_or_other_instances: u32,
    smh_task_cnt_global: u32,
    smh_max_preroll_global: u8,
}

struct HairInstanceRow {
    frame: u64,
    t_anc: f64,
    t_settle: f64,
    s: HairInstanceSample,
}

#[derive(Default)]
struct HairDiagState {
    // Window tracking
    excluded_pre_settle_frames: u64,
    excluded_warmup_frames: u64,
    excluded_post_window_frames: u64,
    win_frames: u64,
    win_sum_frame_ms: f64,
    win_t_anc_start: f64,
    win_t_anc_end: f64,
    win_t_settle_start: f64,
    win_t_settle_end: f64,
    smh_max_preroll_sum: u64,
    smh_max_preroll_min: u8,
    smh_max_preroll_max: u8,
    smh_inst_sum: u64,

    // Pending SMH dispatch snapshot waiting for Present frame_ms commit
    pending_smh: Option<PendingSmhFrame>,

    // Bounded per-frame & per-instance rows inside window
    frame_rows: Vec<HairFrameRow>,
    frame_rows_dropped: u64,
    inst_rows: Vec<HairInstanceRow>,
    inst_rows_dropped: u64,

    // Window-aggregated instance counts
    win_n_steps_hist: BTreeMap<u8, u64>,
    win_paused_inst_frames: u64,
    win_cut_init_inst_frames: u64,
    win_preroll_inst_frames: u64,
    win_lod_blend_inst_frames: u64,
    win_normal_3d_inst_frames: u64,
    win_non_step_inst_frames: u64,
    win_dt_f_used_game_cnt: u64,
    win_dt_f_used_inst_cnt: u64,
    win_sum_dt_f: f64,
    win_sum_dt_game: f64,

    // Per-shader dispatch stats (window & all_3d)
    win_shaders: BTreeMap<String, DispatchStat>,
    all_shaders: BTreeMap<String, DispatchStat>,

    // Per-(stage, phase) dispatch stats inside window
    win_stage_phase: BTreeMap<(SmhSolverStage, SmhDispatchPhase), DispatchStat>,
    // Unclassified / conflict / missing / zero-hash error counters inside window
    win_unclassified_smh: BTreeMap<(String, bool), u64>,
    win_conflict_keys: BTreeMap<(u64, String, bool), u64>,
    win_missing_keys: BTreeMap<(u64, bool), u64>,
    win_zero_hash_dispatches: u64,
}

static HAIR_DIAG: OnceLock<Mutex<HairDiagState>> = OnceLock::new();

fn diag_state() -> &'static Mutex<HairDiagState> {
    HAIR_DIAG.get_or_init(|| {
        Mutex::new(HairDiagState {
            smh_max_preroll_min: u8::MAX,
            ..Default::default()
        })
    })
}

#[inline]
fn in_settle_window(t_settle: f64) -> bool {
    let (s, e, _) = window_settle_bounds();
    t_settle >= s && t_settle <= e
}

// =============================================================================
// Section 4: Runtime Read-Only Hooks (Called ONLY when `enabled()`)
// =============================================================================

/// Called from BOTH `cmdlist::gta6_native_cl_dispatch` (`is_indirect=false`) and
/// `cmdlist::gta6_native_cl_execute_indirect` (`is_indirect=true`, compute only).
pub fn note_compute_dispatch(
    comp_prog_hash: u64,
    cb1: [u32; 4],
    gx: u32,
    is_indirect: bool,
    slot22_state: u8,
) {
    if !enabled() {
        return;
    }
    let Some(_t_anc) = crate::present::secs_since_world_anchor() else {
        return;
    };
    let in_win = crate::present::secs_since_teleport_settled().is_some_and(in_settle_window);

    let map_res = comp_hash_map();
    let Ok(map) = map_res else {
        // Key map failed to load; window summary will explicitly fail with `FAILED_KEY_MAP`.
        return;
    };

    let phase = current_smh_phase();
    match map.resolve(comp_prog_hash) {
        Ok(name) => {
            let cat = classify_shader_name(name);
            let is_interesting = !matches!(cat, ShaderCategory::NonSim);
            if !is_interesting {
                return;
            }
            let is_smh_sim = matches!(cat, ShaderCategory::SmhSolver(_));
            let mut g = diag_state().lock();
            g.all_shaders
                .entry(name.to_string())
                .or_insert_with(DispatchStat::new)
                .add(is_indirect, gx, is_smh_sim, cb1, slot22_state);
            if in_win {
                g.win_shaders
                    .entry(name.to_string())
                    .or_insert_with(DispatchStat::new)
                    .add(is_indirect, gx, is_smh_sim, cb1, slot22_state);
                if let ShaderCategory::SmhSolver(stage) = cat {
                    g.win_stage_phase
                        .entry((stage, phase))
                        .or_insert_with(DispatchStat::new)
                        .add(is_indirect, gx, true, cb1, slot22_state);
                    if phase == SmhDispatchPhase::UnclassifiedExternal {
                        *g.win_unclassified_smh
                            .entry((name.to_string(), is_indirect))
                            .or_insert(0) += 1;
                    }
                }
            }
        }
        Err(CompKeyError::InvalidZeroHash) => {
            if in_win {
                diag_state().lock().win_zero_hash_dispatches += 1;
            }
        }
        Err(CompKeyError::Conflict { hash, aliases }) => {
            if in_win {
                *diag_state()
                    .lock()
                    .win_conflict_keys
                    .entry((hash, aliases, is_indirect))
                    .or_insert(0) += 1;
            }
        }
        Err(CompKeyError::Missing(hash)) => {
            if in_win {
                *diag_state()
                    .lock()
                    .win_missing_keys
                    .entry((hash, is_indirect))
                    .or_insert(0) += 1;
            }
        }
        Err(_) => {}
    }
}

/// Called once per frame at the end of `smh_hair::dispatch_sim` ONLY when `enabled()`.
pub fn record_smh_frame_snapshot(
    smh_task_cnt_global: u32,
    smh_max_preroll_global: u8,
    instances: Vec<HairInstanceSample>,
) {
    if !enabled() {
        return;
    }
    let Some(t_settle) = crate::present::secs_since_teleport_settled() else {
        return;
    };
    if !in_settle_window(t_settle) {
        return;
    }
    let mut active_hair_instances = 0u32;
    let mut hold_instances_n_steps_0 = 0u32;
    let mut step_instances_n_steps_1 = 0u32;
    let mut step_instances_n_steps_2_plus = 0u32;
    let mut n_steps_hist: BTreeMap<u8, u32> = BTreeMap::new();
    let mut paused_instances = 0u32;
    let mut cut_init_instances = 0u32;
    let mut preroll_instances = 0u32;
    let mut lod_blend_instances = 0u32;
    let mut normal_3d_instances = 0u32;
    let mut non_step_or_other_instances = 0u32;

    for s in &instances {
        if s.active {
            active_hair_instances += 1;
        }
        if s.is_paused {
            paused_instances += 1;
        }
        if s.is_cut_init {
            cut_init_instances += 1;
        }
        if s.is_preroll {
            preroll_instances += 1;
        }
        if s.is_lod_blend {
            lod_blend_instances += 1;
        }
        if s.is_normal_3d {
            normal_3d_instances += 1;
            *n_steps_hist.entry(s.n_steps).or_insert(0) += 1;
            match s.n_steps {
                0 => hold_instances_n_steps_0 += 1,
                1 => step_instances_n_steps_1 += 1,
                _ => step_instances_n_steps_2_plus += 1,
            }
        } else if !s.is_paused && !s.is_cut_init {
            non_step_or_other_instances += 1;
        }
    }

    let pending = PendingSmhFrame {
        active_hair_instances,
        hold_instances_n_steps_0,
        step_instances_n_steps_1,
        step_instances_n_steps_2_plus,
        n_steps_hist,
        paused_instances,
        cut_init_instances,
        preroll_instances,
        lod_blend_instances,
        normal_3d_instances,
        non_step_or_other_instances,
        smh_task_cnt_global,
        smh_max_preroll_global,
        instances,
    };
    diag_state().lock().pending_smh = Some(pending);
}

/// Called once per Present frame in `present.rs` ONLY when `enabled()`.
pub fn on_present_frame(
    base: usize,
    frame: u64,
    t_anc: f64,
    t_settle: f64,
    frame_ms: f64,
    dt_game: f32,
) {
    if !enabled() {
        return;
    }
    if t_anc < 0.0 {
        return;
    }
    let (win_s, win_e, _) = window_settle_bounds();
    let mut g = diag_state().lock();
    if t_settle < 0.0 {
        g.excluded_pre_settle_frames += 1;
        g.pending_smh = None;
        return;
    }
    if t_settle < win_s {
        g.excluded_warmup_frames += 1;
        g.pending_smh = None;
        return;
    }
    if t_settle > win_e {
        g.excluded_post_window_frames += 1;
        g.pending_smh = None;
        return;
    }

    let (max_preroll_live, inst_cnt_live) = if base != 0 {
        unsafe {
            (
                std::ptr::read_volatile((base + 0x07c1_78db) as *const u8),
                std::ptr::read_volatile((base + 0x07c1_7744) as *const u32),
            )
        }
    } else {
        (0, 0)
    };

    if g.win_frames == 0 {
        g.win_t_anc_start = t_anc;
        g.win_t_settle_start = t_settle;
    }
    g.win_t_anc_end = t_anc;
    g.win_t_settle_end = t_settle;
    g.win_frames += 1;
    g.win_sum_frame_ms += frame_ms;

    let pend = g.pending_smh.take();
    let max_preroll = pend
        .as_ref()
        .map_or(max_preroll_live, |p| p.smh_max_preroll_global.max(max_preroll_live));
    let inst_cnt = pend
        .as_ref()
        .map_or(inst_cnt_live, |p| p.smh_task_cnt_global);

    g.smh_max_preroll_sum += max_preroll as u64;
    if max_preroll < g.smh_max_preroll_min {
        g.smh_max_preroll_min = max_preroll;
    }
    if max_preroll > g.smh_max_preroll_max {
        g.smh_max_preroll_max = max_preroll;
    }
    g.smh_inst_sum += inst_cnt as u64;

    if let Some(p) = pend {
        for (&k, &v) in &p.n_steps_hist {
            *g.win_n_steps_hist.entry(k).or_insert(0) += v as u64;
        }
        g.win_paused_inst_frames += p.paused_instances as u64;
        g.win_cut_init_inst_frames += p.cut_init_instances as u64;
        g.win_preroll_inst_frames += p.preroll_instances as u64;
        g.win_lod_blend_inst_frames += p.lod_blend_instances as u64;
        g.win_normal_3d_inst_frames += p.normal_3d_instances as u64;
        g.win_non_step_inst_frames += p.non_step_or_other_instances as u64;

        if g.frame_rows.len() < MAX_FRAME_ROWS {
            g.frame_rows.push(HairFrameRow {
                frame,
                t_anc,
                t_settle,
                frame_ms,
                dt_game,
                active_hair_instances: p.active_hair_instances,
                hold_instances_n_steps_0: p.hold_instances_n_steps_0,
                step_instances_n_steps_1: p.step_instances_n_steps_1,
                step_instances_n_steps_2_plus: p.step_instances_n_steps_2_plus,
                n_steps_hist: p.n_steps_hist,
                paused_instances: p.paused_instances,
                cut_init_instances: p.cut_init_instances,
                preroll_instances: p.preroll_instances,
                lod_blend_instances: p.lod_blend_instances,
                normal_3d_instances: p.normal_3d_instances,
                non_step_or_other_instances: p.non_step_or_other_instances,
                smh_task_cnt_global: p.smh_task_cnt_global,
                smh_max_preroll_global: max_preroll,
            });
        } else {
            g.frame_rows_dropped += 1;
        }

        for s in p.instances {
            if s.is_normal_3d {
                let dg = s.dt_game as f64;
                let di = s.dt_inst_raw as f64;
                g.win_sum_dt_f += s.dt_f;
                g.win_sum_dt_game += dg;
                if (s.dt_f - di).abs() < 1e-5 && (di - dg).abs() > 1e-4 {
                    g.win_dt_f_used_inst_cnt += 1;
                } else {
                    g.win_dt_f_used_game_cnt += 1;
                }
            }
            if g.inst_rows.len() < MAX_INSTANCE_ROWS {
                g.inst_rows.push(HairInstanceRow {
                    frame,
                    t_anc,
                    t_settle,
                    s,
                });
            } else {
                g.inst_rows_dropped += 1;
            }
        }
    } else if g.frame_rows.len() < MAX_FRAME_ROWS {
        g.frame_rows.push(HairFrameRow {
            frame,
            t_anc,
            t_settle,
            frame_ms,
            dt_game,
            active_hair_instances: 0,
            hold_instances_n_steps_0: 0,
            step_instances_n_steps_1: 0,
            step_instances_n_steps_2_plus: 0,
            n_steps_hist: BTreeMap::new(),
            paused_instances: 0,
            cut_init_instances: 0,
            preroll_instances: 0,
            lod_blend_instances: 0,
            normal_3d_instances: 0,
            non_step_or_other_instances: 0,
            smh_task_cnt_global: inst_cnt_live,
            smh_max_preroll_global: max_preroll_live,
        });
    } else {
        g.frame_rows_dropped += 1;
    }
}

// =============================================================================
// Section 5: Window Validation & Multi-TSV Cold Dump on Exit
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowEvalStatus {
    Ok,
    FailedKeyMap(String),
    InvalidWatchdogAbort(String),
    InvalidNoSettle,
    InvalidTeleportTimeout,
    InvalidIncompleteWindow { got_sec_x100: u64, req_sec_x100: u64 },
    EmptyData(String),
}

impl WindowEvalStatus {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::FailedKeyMap(_) => "FAILED_KEY_MAP",
            Self::InvalidWatchdogAbort(_) => "INVALID_WATCHDOG_ABORT",
            Self::InvalidNoSettle => "INVALID_NO_SETTLE",
            Self::InvalidTeleportTimeout => "INVALID_TELEPORT_TIMEOUT",
            Self::InvalidIncompleteWindow { .. } => "INVALID_INCOMPLETE_WINDOW",
            Self::EmptyData(_) => "EMPTY_DATA",
        }
    }

    pub fn reason(&self) -> String {
        match self {
            Self::Ok => "none".to_string(),
            Self::FailedKeyMap(e) => e.clone(),
            Self::InvalidWatchdogAbort(r) => r.clone(),
            Self::InvalidNoSettle => "TELEPORT_SETTLED was never reached".to_string(),
            Self::InvalidTeleportTimeout => {
                "TELEPORT_SETTLED reported timeout=true in snap.log".to_string()
            }
            Self::InvalidIncompleteWindow {
                got_sec_x100,
                req_sec_x100,
            } => format!(
                "steady window duration {:.2}s < required {:.2}s",
                *got_sec_x100 as f64 / 100.0,
                *req_sec_x100 as f64 / 100.0
            ),
            Self::EmptyData(msg) => msg.clone(),
        }
    }
}

pub fn evaluate_window_status(
    key_map_err: Option<&str>,
    teleport_settled: bool,
    teleport_timeout: bool,
    win_frames: u64,
    win_duration_sec: f64,
    expected_duration_sec: f64,
    win_shader_rows: usize,
) -> WindowEvalStatus {
    if let Some(e) = key_map_err {
        return WindowEvalStatus::FailedKeyMap(e.to_string());
    }
    if !teleport_settled {
        return WindowEvalStatus::InvalidNoSettle;
    }
    if teleport_timeout {
        return WindowEvalStatus::InvalidTeleportTimeout;
    }
    if win_frames == 0 {
        return WindowEvalStatus::EmptyData("zero frames captured inside steady window".into());
    }
    let min_req = expected_duration_sec * 0.95;
    if win_duration_sec < min_req {
        return WindowEvalStatus::InvalidIncompleteWindow {
            got_sec_x100: (win_duration_sec * 100.0).round() as u64,
            req_sec_x100: (min_req * 100.0).round() as u64,
        };
    }
    if win_shader_rows == 0 {
        return WindowEvalStatus::EmptyData(
            "zero compute shaders matched inside steady window".into(),
        );
    }
    WindowEvalStatus::Ok
}

/// Parses `timeout=true|false` from the latest `[TELEPORT_SETTLED]` line in `gta6pc.log`.
fn detect_teleport_timeout_from_log(build_dir: &Path) -> Option<bool> {
    let p = build_dir.join("snap.log");
    let txt = std::fs::read_to_string(p).ok()?;
    let mut last: Option<bool> = None;
    for ln in txt.lines() {
        if ln.contains("[TELEPORT_SETTLED]") {
            if ln.contains("timeout=true") {
                last = Some(true);
            } else if ln.contains("timeout=false") {
                last = Some(false);
            }
        }
    }
    last
}

fn format_hist_u32(m: &BTreeMap<u8, u32>) -> String {
    if m.is_empty() {
        return "none".to_string();
    }
    m.iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn format_hist_u64(m: &BTreeMap<u8, u64>) -> String {
    if m.is_empty() {
        return "none".to_string();
    }
    m.iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn resolve_dispatch_out_path(build_dir: &Path) -> PathBuf {
    std::env::var("GTA6_DIAG_TIMING_DISPATCH_OUT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| build_dir.join("timing_dispatch_summary.tsv"))
}

#[cold]
pub fn flush_on_watchdog_abort(reason: &str) {
    if !enabled() {
        return;
    }
    let build_dir = std::env::var("GTA6_BUILD_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("build"));
    dump_all_tsv_with_abort(&build_dir, Some(reason));
}

#[cold]
pub fn dump_all_tsv_now(build_dir: &Path) {
    dump_all_tsv_with_abort(build_dir, None);
}

#[cold]
fn dump_all_tsv_with_abort(build_dir: &Path, abort_reason: Option<&str>) {
    if !enabled() {
        return;
    }
    use std::io::Write;

    let dispatch_path = resolve_dispatch_out_path(build_dir);
    let out_dir = dispatch_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| build_dir.to_path_buf());
    let _ = std::fs::create_dir_all(&out_dir);

    let frames_path = out_dir.join("hair_frames.tsv");
    let instances_path = out_dir.join("hair_instances.tsv");
    let stage_path = out_dir.join("hair_stage_summary.tsv");
    let summary_path = out_dir.join("hair_window_summary.tsv");

    let (win_s, win_e, win_rule) = window_settle_bounds();
    let expected_dur = (win_e - win_s).max(0.0);

    let map_res = comp_hash_map();
    let (km_status, km_path, km_wave, km_unique, km_conflict, km_err_str) = match map_res {
        Ok(m) => (
            "OK".to_string(),
            m.source_path.clone(),
            m.wave,
            m.unique_cnt,
            m.conflict_cnt,
            None,
        ),
        Err(e) => (
            "ERROR".to_string(),
            default_comp_names_path(crate::shaders::selected_wave())
                .display()
                .to_string(),
            crate::shaders::selected_wave(),
            0,
            0,
            Some(e.to_string()),
        ),
    };

    let settled_flag = crate::present::secs_since_teleport_settled().is_some();
    let log_timeout = detect_teleport_timeout_from_log(build_dir);
    let teleport_timeout = log_timeout.unwrap_or(false);

    let g = if abort_reason.is_some() {
        let Some(guard) = diag_state().try_lock() else {
            safety::log_line("DIAG_TIMING_DISPATCH: watchdog abort dump skipped (diag_state lock busy)");
            return;
        };
        guard
    } else {
        diag_state().lock()
    };
    let win_dur = if g.win_frames >= 2 {
        (g.win_t_anc_end - g.win_t_anc_start).max(0.0)
    } else {
        0.0
    };
    let avg_frame_ms = if g.win_frames > 0 {
        g.win_sum_frame_ms / (g.win_frames as f64)
    } else {
        0.0
    };
    let actual_avg_fps = if avg_frame_ms > 1e-6 {
        1000.0 / avg_frame_ms
    } else {
        0.0
    };
    let eval = if let Some(r) = abort_reason {
        WindowEvalStatus::InvalidWatchdogAbort(r.to_string())
    } else {
        evaluate_window_status(
            km_err_str.as_deref(),
            settled_flag,
            teleport_timeout,
            g.win_frames,
            win_dur,
            expected_dur,
            g.win_shaders.len(),
        )
    };

    let avg_preroll = if g.win_frames > 0 {
        g.smh_max_preroll_sum as f64 / g.win_frames as f64
    } else {
        0.0
    };
    let min_preroll = if g.smh_max_preroll_min == u8::MAX {
        0
    } else {
        g.smh_max_preroll_min
    };
    let avg_inst = if g.win_frames > 0 {
        g.smh_inst_sum as f64 / g.win_frames as f64
    } else {
        0.0
    };
    let scope_win = format!("win_settle_{win_s:.0}_{win_e:.0}");

    // 1) `timing_dispatch_summary.tsv` (per-shader, with Direct vs Indirect & slot 22 binding)
    if let Ok(mut f) = std::fs::File::create(&dispatch_path) {
        let _ = writeln!(
            f,
            "# status={}\tfailure_reason={}\tkey_map={}\twindow_rule={}\twindow_start_t_anc={:.4}\twindow_end_t_anc={:.4}\twindow_start_t_settle={:.4}\twindow_end_t_settle={:.4}\twin_sec={:.4}\twin_frames={}\tavg_frame_ms={:.3}\tactual_avg_fps={:.3}\tsmh_max_sub_avg={:.3}\tsmh_max_sub_min={}\tsmh_max_sub_max={}\tsmh_inst_avg={:.2}",
            eval.code(),
            eval.reason(),
            km_status,
            win_rule,
            g.win_t_anc_start,
            g.win_t_anc_end,
            g.win_t_settle_start,
            g.win_t_settle_end,
            win_dur,
            g.win_frames,
            avg_frame_ms,
            actual_avg_fps,
            avg_preroll,
            min_preroll,
            g.smh_max_preroll_max,
            avg_inst
        );
        let _ = writeln!(
            f,
            "scope\tshader\tcategory\tdirect_count\tindirect_count\ttotal_count\tper_frame\tper_sec\tavg_gx\titers_avg\titers_min\titers_max\tvel_scale_avg\tdt_sub_avg\tdt_sub_nz_cnt\tslot22_bound_calls\tslot22_null_calls\tslot22_unknown_calls"
        );
        let denom_frames = g.win_frames.max(1) as f64;
        let denom_sec = win_dur.max(1e-6);
        for (scope, map) in [(scope_win.as_str(), &g.win_shaders), ("all_3d", &g.all_shaders)] {
            for (name, st) in map {
                let tot = st.total_count();
                let c = tot.max(1) as f64;
                let it_min = if st.min_iters == u32::MAX { 0 } else { st.min_iters };
                let dt_avg = if st.nonzero_dt_cnt > 0 {
                    st.sum_dt_sub / st.nonzero_dt_cnt as f64
                } else {
                    0.0
                };
                let cat_label = match classify_shader_name(name) {
                    ShaderCategory::SmhSolver(s) => format!("smh_solver:{}", s.as_str()),
                    ShaderCategory::SmhPose => "smh_pose".to_string(),
                    ShaderCategory::HairOther => "hair_other".to_string(),
                    ShaderCategory::OtherSim => "other_sim".to_string(),
                    ShaderCategory::NonSim => "non_sim".to_string(),
                };
                let _ = writeln!(
                    f,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{:.4}\t{:.3}\t{:.2}\t{:.3}\t{}\t{}\t{:.5}\t{:.6}\t{}\t{}\t{}\t{}",
                    scope,
                    name,
                    cat_label,
                    st.direct_count,
                    st.indirect_count,
                    tot,
                    tot as f64 / denom_frames,
                    tot as f64 / denom_sec,
                    st.sum_gx as f64 / c,
                    st.sum_iters as f64 / c,
                    it_min,
                    st.max_iters,
                    st.sum_vel_scale / c,
                    dt_avg,
                    st.nonzero_dt_cnt,
                    st.slot22_bound_calls,
                    st.slot22_null_calls,
                    st.slot22_unknown_calls
                );
            }
        }
    }

    // 2) `hair_stage_summary.tsv` (per-stage x per-phase breakdown + unclassified/conflict/missing)
    let mut direct_smh_total = 0u64;
    let mut indirect_smh_total = 0u64;
    let mut slot22_bound_total = 0u64;
    let mut slot22_null_total = 0u64;
    let mut slot22_unknown_total = 0u64;

    if let Ok(mut f) = std::fs::File::create(&stage_path) {
        let _ = writeln!(
            f,
            "# status={}\twindow_rule={}\tslot22_source={}\tcollision_hit_count=not_available\tconstraint_hit_count=not_available\thit_count_reason={}",
            eval.code(),
            win_rule,
            SLOT22_SOURCE_TAG,
            HIT_COUNT_NOT_AVAILABLE_REASON
        );
        let _ = writeln!(
            f,
            "stage\tphase\tdirect_count\tindirect_count\ttotal_count\tper_frame\tper_sec\tavg_gx\titers_avg\titers_min\titers_max\tdt_sub_avg\tdt_sub_nz_cnt\tslot22_bound_calls\tslot22_null_calls\tslot22_unknown_calls\tcollision_hit_count\tconstraint_hit_count"
        );
        let denom_frames = g.win_frames.max(1) as f64;
        let denom_sec = win_dur.max(1e-6);
        for (&(stage, phase), st) in &g.win_stage_phase {
            let tot = st.total_count();
            direct_smh_total += st.direct_count;
            indirect_smh_total += st.indirect_count;
            slot22_bound_total += st.slot22_bound_calls;
            slot22_null_total += st.slot22_null_calls;
            slot22_unknown_total += st.slot22_unknown_calls;
            let c = tot.max(1) as f64;
            let it_min = if st.min_iters == u32::MAX { 0 } else { st.min_iters };
            let dt_avg = if st.nonzero_dt_cnt > 0 {
                st.sum_dt_sub / st.nonzero_dt_cnt as f64
            } else {
                0.0
            };
            let _ = writeln!(
                f,
                "{}\t{}\t{}\t{}\t{}\t{:.4}\t{:.3}\t{:.2}\t{:.3}\t{}\t{}\t{:.6}\t{}\t{}\t{}\t{}\tnot_available\tnot_available",
                stage.as_str(),
                phase.as_str(),
                st.direct_count,
                st.indirect_count,
                tot,
                tot as f64 / denom_frames,
                tot as f64 / denom_sec,
                st.sum_gx as f64 / c,
                st.sum_iters as f64 / c,
                it_min,
                st.max_iters,
                dt_avg,
                st.nonzero_dt_cnt,
                st.slot22_bound_calls,
                st.slot22_null_calls,
                st.slot22_unknown_calls
            );
        }
        // Emit explicit rows for any unclassified external SMH dispatches, conflict keys, missing keys
        for ((name, is_ind), &cnt) in &g.win_unclassified_smh {
            let (d, i) = if *is_ind { (0, cnt) } else { (cnt, 0) };
            let _ = writeln!(
                f,
                "UNCLASSIFIED_SMH:{name}\tunclassified_external\t{d}\t{i}\t{cnt}\t{:.4}\t{:.3}\t0\t0\t0\t0\t0\t0\t0\t0\t0\tnot_available\tnot_available",
                cnt as f64 / denom_frames,
                cnt as f64 / denom_sec
            );
        }
        for ((h, aliases, is_ind), &cnt) in &g.win_conflict_keys {
            let (d, i) = if *is_ind { (0, cnt) } else { (cnt, 0) };
            let _ = writeln!(
                f,
                "CONFLICT_KEY:{h:016x}:{aliases}\tconflict_key\t{d}\t{i}\t{cnt}\t{:.4}\t{:.3}\t0\t0\t0\t0\t0\t0\t0\t0\t0\tnot_available\tnot_available",
                cnt as f64 / denom_frames,
                cnt as f64 / denom_sec
            );
        }
        for ((h, is_ind), &cnt) in &g.win_missing_keys {
            let (d, i) = if *is_ind { (0, cnt) } else { (cnt, 0) };
            let _ = writeln!(
                f,
                "MISSING_KEY:{h:016x}\tmissing_key\t{d}\t{i}\t{cnt}\t{:.4}\t{:.3}\t0\t0\t0\t0\t0\t0\t0\t0\t0\tnot_available\tnot_available",
                cnt as f64 / denom_frames,
                cnt as f64 / denom_sec
            );
        }
    }

    // 3) `hair_frames.tsv` (exact per-frame telemetry)
    if let Ok(mut f) = std::fs::File::create(&frames_path) {
        let _ = writeln!(
            f,
            "frame\tt_anc\tt_settle\tframe_ms\tdt_game\tactive_hair_instances\thold_instances_n_steps_0\tstep_instances_n_steps_1\tstep_instances_n_steps_2_plus\tn_steps_hist\tpaused_instances\tcut_init_instances\tpreroll_instances\tlod_blend_instances\tnormal_3d_instances\tnon_step_or_other_instances\tsmh_task_cnt_global\tsmh_max_preroll_global"
        );
        for r in &g.frame_rows {
            let _ = writeln!(
                f,
                "{}\t{:.4}\t{:.4}\t{:.3}\t{:.6}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                r.frame,
                r.t_anc,
                r.t_settle,
                r.frame_ms,
                r.dt_game,
                r.active_hair_instances,
                r.hold_instances_n_steps_0,
                r.step_instances_n_steps_1,
                r.step_instances_n_steps_2_plus,
                format_hist_u32(&r.n_steps_hist),
                r.paused_instances,
                r.cut_init_instances,
                r.preroll_instances,
                r.lod_blend_instances,
                r.normal_3d_instances,
                r.non_step_or_other_instances,
                r.smh_task_cnt_global,
                r.smh_max_preroll_global
            );
        }
    }

    // 4) `hair_instances.tsv` (exact per-instance telemetry with anonymized `inst_uid`)
    if let Ok(mut f) = std::fs::File::create(&instances_path) {
        let _ = writeln!(
            f,
            "# inst_uid_rule=monotonic_per_(smh_inst_ptr,auth_base,sim_vert_count)_anonymized;slot_reuse_allocates_new_inst_uid"
        );
        let _ = writeln!(
            f,
            "frame\tt_anc\tt_settle\tinst_uid\tinst_slot\tsim_cur_slot\tsim_vert_count\tactive\tmode\tn_steps\tis_hold\tis_paused\tis_cut_init\tis_preroll\tis_lod_blend\tis_normal_3d\tdt_inst_raw\tdt_game\tdt_f\tdt_step\tdt_stepped_total\tpreroll_iters\tpass_mask_hex\tflags_e8_hex\tstages_run"
        );
        for r in &g.inst_rows {
            let s = &r.s;
            let _ = writeln!(
                f,
                "{}\t{:.4}\t{:.4}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{:.6}\t{}\t0x{:02x}\t0x{:02x}\t{}",
                r.frame,
                r.t_anc,
                r.t_settle,
                s.inst_uid,
                s.inst_slot,
                s.auth_base,
                s.sim_vert_count,
                u8::from(s.active),
                s.mode,
                s.n_steps,
                u8::from(s.is_hold),
                u8::from(s.is_paused),
                u8::from(s.is_cut_init),
                u8::from(s.is_preroll),
                u8::from(s.is_lod_blend),
                u8::from(s.is_normal_3d),
                s.dt_inst_raw,
                s.dt_game,
                s.dt_f,
                s.dt_step,
                s.dt_stepped_total,
                s.preroll_iters,
                s.pass_mask,
                s.flags_e8,
                format_stages_mask(s.stages_mask)
            );
        }
    }

    // 5) `hair_window_summary.tsv` (key-value authoritative window report)
    let n0 = g.win_n_steps_hist.get(&0).copied().unwrap_or(0);
    let n1 = g.win_n_steps_hist.get(&1).copied().unwrap_or(0);
    let n2p: u64 = g
        .win_n_steps_hist
        .iter()
        .filter(|&(&k, _)| k >= 2)
        .map(|(_, &v)| v)
        .sum();
    let norm_tot = g.win_normal_3d_inst_frames;
    let hold_ratio = if norm_tot > 0 {
        n0 as f64 / norm_tot as f64
    } else {
        0.0
    };
    let step1_ratio = if norm_tot > 0 {
        n1 as f64 / norm_tot as f64
    } else {
        0.0
    };
    let unclassified_cnt: u64 = g.win_unclassified_smh.values().sum();
    let conflict_cnt: u64 = g.win_conflict_keys.values().sum();
    let missing_cnt: u64 = g.win_missing_keys.values().sum();
    let truncated = g.frame_rows_dropped > 0 || g.inst_rows_dropped > 0;
    let empty_data = g.win_frames == 0 || g.win_shaders.is_empty();

    if let Ok(mut f) = std::fs::File::create(&summary_path) {
        let mut kv = String::with_capacity(2048);
        let _ = writeln!(kv, "key\tvalue");
        let _ = writeln!(kv, "status\t{}", eval.code());
        let _ = writeln!(kv, "failure_reason\t{}", eval.reason());
        let _ = writeln!(kv, "key_map_status\t{km_status}");
        let _ = writeln!(kv, "key_map_path\t{km_path}");
        let _ = writeln!(kv, "key_map_wave\t{km_wave}");
        let _ = writeln!(kv, "key_map_unique_cnt\t{km_unique}");
        let _ = writeln!(kv, "key_map_conflict_cnt\t{km_conflict}");
        let _ = writeln!(kv, "teleport_settled\t{settled_flag}");
        let _ = writeln!(kv, "teleport_timeout\t{teleport_timeout}");
        let _ = writeln!(kv, "window_rule\t{win_rule}");
        let _ = writeln!(kv, "window_start_t_anc\t{:.4}", g.win_t_anc_start);
        let _ = writeln!(kv, "window_end_t_anc\t{:.4}", g.win_t_anc_end);
        let _ = writeln!(kv, "window_start_t_settle\t{:.4}", g.win_t_settle_start);
        let _ = writeln!(kv, "window_end_t_settle\t{:.4}", g.win_t_settle_end);
        let _ = writeln!(kv, "window_duration_sec\t{win_dur:.4}");
        let _ = writeln!(kv, "warmup_applied\t{}", win_s > 0.0);
        let _ = writeln!(kv, "excluded_pre_settle_frames\t{}", g.excluded_pre_settle_frames);
        let _ = writeln!(kv, "excluded_warmup_frames\t{}", g.excluded_warmup_frames);
        let _ = writeln!(kv, "excluded_post_window_frames\t{}", g.excluded_post_window_frames);
        let _ = writeln!(kv, "window_frames\t{}", g.win_frames);
        let _ = writeln!(kv, "avg_frame_ms\t{avg_frame_ms:.3}");
        let _ = writeln!(kv, "actual_avg_fps\t{actual_avg_fps:.3}");
        let _ = writeln!(kv, "win_unique_shaders_matched\t{}", g.win_shaders.len());
        let _ = writeln!(kv, "normal_3d_inst_frames\t{norm_tot}");
        let _ = writeln!(kv, "n_steps_0_total\t{n0}");
        let _ = writeln!(kv, "n_steps_1_total\t{n1}");
        let _ = writeln!(kv, "n_steps_2_plus_total\t{n2p}");
        let _ = writeln!(kv, "n_steps_exact_hist\t{}", format_hist_u64(&g.win_n_steps_hist));
        let _ = writeln!(kv, "hold_ratio_over_normal_3d\t{hold_ratio:.5}");
        let _ = writeln!(kv, "step1_ratio_over_normal_3d\t{step1_ratio:.5}");
        let _ = writeln!(kv, "paused_inst_frames\t{}", g.win_paused_inst_frames);
        let _ = writeln!(kv, "cut_init_inst_frames\t{}", g.win_cut_init_inst_frames);
        let _ = writeln!(kv, "preroll_inst_frames\t{}", g.win_preroll_inst_frames);
        let _ = writeln!(kv, "lod_blend_inst_frames\t{}", g.win_lod_blend_inst_frames);
        let _ = writeln!(kv, "non_step_or_other_inst_frames\t{}", g.win_non_step_inst_frames);
        let dt_ratio = if g.win_sum_dt_game > 1e-9 {
            g.win_sum_dt_f / g.win_sum_dt_game
        } else {
            0.0
        };
        let _ = writeln!(kv, "dt_f_used_dt_game_cnt\t{}", g.win_dt_f_used_game_cnt);
        let _ = writeln!(kv, "dt_f_used_dt_inst_cnt\t{}", g.win_dt_f_used_inst_cnt);
        let _ = writeln!(kv, "dt_f_over_dt_game_ratio\t{dt_ratio:.5}");
        let _ = writeln!(
            kv,
            "normal_solver_effective_dt_source\tg_inst_buf[+0x3c]=real_f16_dt_step(k=1 across [1/3000,1/15]s, Galilean-synced with M_frame); cb1[0]=0 outside preroll (0x055b5d70/DXIL select)"
        );
        let _ = writeln!(kv, "direct_smh_sim_dispatches\t{direct_smh_total}");
        let _ = writeln!(kv, "indirect_smh_sim_dispatches\t{indirect_smh_total}");
        let _ = writeln!(
            kv,
            "total_smh_sim_dispatches\t{}",
            direct_smh_total + indirect_smh_total
        );
        let _ = writeln!(kv, "unclassified_smh_dispatches\t{unclassified_cnt}");
        let _ = writeln!(kv, "conflict_key_dispatches\t{conflict_cnt}");
        let _ = writeln!(kv, "missing_key_dispatches\t{missing_cnt}");
        let _ = writeln!(kv, "zero_hash_dispatches\t{}", g.win_zero_hash_dispatches);
        let _ = writeln!(kv, "slot22_bound_calls\t{slot22_bound_total}");
        let _ = writeln!(kv, "slot22_null_calls\t{slot22_null_total}");
        let _ = writeln!(kv, "slot22_unknown_calls\t{slot22_unknown_total}");
        let _ = writeln!(kv, "slot22_source\t{SLOT22_SOURCE_TAG}");
        let _ = writeln!(kv, "collision_hit_count\tnot_available");
        let _ = writeln!(kv, "constraint_hit_count\tnot_available");
        let _ = writeln!(kv, "hit_count_reason\t{HIT_COUNT_NOT_AVAILABLE_REASON}");
        let _ = writeln!(kv, "per_frame_tsv_path\t{}", frames_path.display());
        let _ = writeln!(kv, "per_instance_tsv_path\t{}", instances_path.display());
        let _ = writeln!(kv, "stage_summary_tsv_path\t{}", stage_path.display());
        let _ = writeln!(kv, "shader_summary_tsv_path\t{}", dispatch_path.display());
        let _ = writeln!(kv, "frame_rows_written\t{}", g.frame_rows.len());
        let _ = writeln!(kv, "inst_rows_written\t{}", g.inst_rows.len());
        let _ = writeln!(kv, "empty_data\t{empty_data}");
        let _ = writeln!(kv, "truncated\t{truncated}");
        let _ = writeln!(
            kv,
            "row_cap_hit\tframe_cap={}(drop={}),inst_cap={}(drop={})",
            MAX_FRAME_ROWS, g.frame_rows_dropped, MAX_INSTANCE_ROWS, g.inst_rows_dropped
        );
        let _ = writeln!(
            kv,
            "dropped_rows\t{}",
            g.frame_rows_dropped + g.inst_rows_dropped
        );
        let _ = f.write_all(kv.as_bytes());
    }

    safety::log_line(&format!(
        "DIAG_TIMING_DISPATCH: status={} reason={} win_shaders={} win_frames={} avg_fps={:.2} n_steps_hist=[{}] hold_ratio={:.4} smh_sim=(direct={},indirect={}) slot22=(bound={},null={},unk={}) -> {}",
        eval.code(),
        eval.reason(),
        g.win_shaders.len(),
        g.win_frames,
        actual_avg_fps,
        format_hist_u64(&g.win_n_steps_hist),
        hold_ratio,
        direct_smh_total,
        indirect_smh_total,
        slot22_bound_total,
        slot22_null_total,
        slot22_unknown_total,
        dispatch_path.display()
    ));
}

// =============================================================================
// Section 6: Deterministic Offline Unit Tests (R55 §二.3, §三, §四)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_G6CN1_W64: &str = "\
# format=G6CN1\twave=64\trpf_sha256=9f3c230a\tg6pr_comp=10\tunique=9\tconflict=1
comp_prog_hash_hex\tstatus\tshader_name
94bcc347adc979bb\tunique\tsmh_sim_0:CS_CachePrevPosition_de9d2ad2_Wrapped
1ac623e1c7d7c8b7\tunique\tsmh_sim_0:CS_LodBlend_de9d2ad2_Wrapped
4f0b8e228866050d\tunique\tsmh_sim_3:CS_SolvePerVertConstraint_de9d2ad2_Wrapped
4b25e68db49cf08b\tunique\tsmh_sim_3:CS_SolvePerSplineConstraint_a913d34f_Wrapped
9d95dd493ab4b483\tunique\tsmh_sim_3:CS_WavePerSplineConstraint_32_a913d34f_Wrapped
1860e62657c4cb95\tunique\tsmh_pose_1:CS_PreSkinSimNodes_99f493c4_Wrapped
4b668c53eaf76b13\tunique\thair_resolve:CS_ResolveToGBufferTiled_0_4de2e9e0_Wrapped
1111222233334444\tunique\tWindNew:CS_AdvectStep_54e861d9_Wrapped
5555666677778888\tunique\tInstanceCulling:CS_Prop_BatchCull_c47eb2b0_Wrapped
3e0e361c05c5b907\tconflict\tsmh_pose_0:CS_PreSkinSimGuides_99f493c4_Wrapped|smh_pose_1:CS_PreSkinSimGuides_99f493c4_Wrapped
";

    #[test]
    fn resolves_representative_smh_sim_keys_and_classifies_strictly() {
        let map = CompHashMap::parse_tsv(SAMPLE_G6CN1_W64, Some(64), "mem").unwrap();
        assert_eq!(map.unique_cnt, 9);
        assert_eq!(map.conflict_cnt, 1);

        let cases = [
            (0x94bc_c347_adc9_79bbu64, SmhSolverStage::CachePrevPosition),
            (0x1ac6_23e1_c7d7_c8b7u64, SmhSolverStage::LodBlend),
            (0x4f0b_8e22_8866_050du64, SmhSolverStage::SolvePerVertConstraint),
            (0x4b25_e68d_b49c_f08bu64, SmhSolverStage::SolvePerSplineConstraint),
            (0x9d95_dd49_3ab4_b483u64, SmhSolverStage::WavePerSplineConstraint32),
        ];
        for (h, exp_stage) in cases {
            let name = map.resolve(h).expect("representative smh_sim_* must resolve uniquely");
            assert_eq!(classify_shader_name(name), ShaderCategory::SmhSolver(exp_stage));
        }
    }

    #[test]
    fn non_smh_shaders_never_classified_as_hair_solver() {
        let map = CompHashMap::parse_tsv(SAMPLE_G6CN1_W64, Some(64), "mem").unwrap();
        let non_solver = [
            (0x1860_e626_57c4_cb95u64, ShaderCategory::SmhPose),
            (0x4b66_8c53_eaf7_6b13u64, ShaderCategory::HairOther),
            (0x1111_2222_3333_4444u64, ShaderCategory::OtherSim),
            (0x5555_6666_7777_8888u64, ShaderCategory::NonSim),
        ];
        for (h, exp_cat) in non_solver {
            let name = map.resolve(h).unwrap();
            let cat = classify_shader_name(name);
            assert_eq!(cat, exp_cat);
            assert!(
                !matches!(cat, ShaderCategory::SmhSolver(_)),
                "shader '{name}' must never be classified as SmhSolver"
            );
        }
    }

    #[test]
    fn dispatch_and_execute_indirect_key_normalization_and_split_counting_consistent() {
        let map = CompHashMap::parse_tsv(SAMPLE_G6CN1_W64, Some(64), "mem").unwrap();
        let raw_hash = 0x4f0b_8e22_8866_050du64;
        // Both Direct Dispatch and ExecuteIndirect use the exact same normalizer.
        let k_direct = normalize_comp_prog_hash(raw_hash).unwrap();
        let k_indirect = normalize_comp_prog_hash(raw_hash).unwrap();
        assert_eq!(k_direct, k_indirect);
        assert_eq!(map.resolve(k_direct).unwrap(), map.resolve(k_indirect).unwrap());

        let mut stat = DispatchStat::new();
        // Direct call with slot 22 transient bound, iters=3, dt_sub=1/30 (137/4095)
        stat.add(false, 74, true, [137, 1.0f32.to_bits(), 3, 0], SLOT22_TRANSIENT_BOUND);
        // ExecuteIndirect call with slot 22 global bound, iters=5, dt_sub=0
        stat.add(true, 16, true, [0, 1.0f32.to_bits(), 5, 1], SLOT22_GLOBAL_BOUND);
        assert_eq!(stat.direct_count, 1);
        assert_eq!(stat.indirect_count, 1);
        assert_eq!(stat.total_count(), 2);
        assert_eq!(stat.sum_gx, 90);
        assert_eq!(stat.min_iters, 3);
        assert_eq!(stat.max_iters, 5);
        assert_eq!(stat.slot22_bound_calls, 2);
        assert_eq!(stat.slot22_null_calls, 0);
        assert_eq!(stat.nonzero_dt_cnt, 1);
    }

    #[test]
    fn missing_conflict_zero_and_malformed_keys_fail_explicitly() {
        let map = CompHashMap::parse_tsv(SAMPLE_G6CN1_W64, Some(64), "mem").unwrap();

        // 1) Zero hash -> explicit error
        assert_eq!(normalize_comp_prog_hash(0), Err(CompKeyError::InvalidZeroHash));
        assert_eq!(map.resolve(0), Err(CompKeyError::InvalidZeroHash));

        // 2) Missing key -> explicit error (no silent fallback)
        assert_eq!(
            map.resolve(0xdead_beef_cafe_babe),
            Err(CompKeyError::Missing(0xdead_beef_cafe_babe))
        );

        // 3) Conflict key -> explicit Conflict error (never silently classified)
        match map.resolve(0x3e0e_361c_05c5_b907) {
            Err(CompKeyError::Conflict { hash, aliases }) => {
                assert_eq!(hash, 0x3e0e_361c_05c5_b907);
                assert!(aliases.contains("smh_pose_0:CS_PreSkinSimGuides"));
                assert!(aliases.contains("smh_pose_1:CS_PreSkinSimGuides"));
            }
            other => panic!("expected explicit Conflict error, got {other:?}"),
        }

        // 4) Wave mismatch -> explicit error
        assert!(matches!(
            CompHashMap::parse_tsv(SAMPLE_G6CN1_W64, Some(32), "mem"),
            Err(CompKeyError::WaveMismatch { expected: 32, got: 64 })
        ));

        // 5) Malformed key (short/non-hex) -> explicit error
        let bad_hex = "# format=G6CN1\twave=64\ncomp_prog_hash_hex\tstatus\tshader_name\n1234\tunique\tfoo:bar\n";
        assert!(matches!(
            CompHashMap::parse_tsv(bad_hex, Some(64), "mem"),
            Err(CompKeyError::InvalidFormat(_))
        ));

        // 6) Malformed status -> explicit error
        let bad_status = "# format=G6CN1\twave=64\ncomp_prog_hash_hex\tstatus\tshader_name\n1234567890abcdef\tguessed\tfoo:bar\n";
        assert!(matches!(
            CompHashMap::parse_tsv(bad_status, Some(64), "mem"),
            Err(CompKeyError::InvalidFormat(_))
        ));

        // 7) Duplicate hash row in TSV -> explicit DuplicateEntry error
        let dup_row = "# format=G6CN1\twave=64\ncomp_prog_hash_hex\tstatus\tshader_name\n\
            1234567890abcdef\tunique\tfoo:a\n1234567890abcdef\tunique\tfoo:b\n";
        assert!(matches!(
            CompHashMap::parse_tsv(dup_row, Some(64), "mem"),
            Err(CompKeyError::DuplicateEntry { hash: 0x1234_5678_90ab_cdef, .. })
        ));
    }

    #[test]
    fn window_evaluation_fails_explicitly_on_empty_unsettled_timeout_or_short_window() {
        assert_eq!(
            evaluate_window_status(Some("io_err"), true, false, 900, 30.0, 30.0, 12).code(),
            "FAILED_KEY_MAP"
        );
        assert_eq!(
            evaluate_window_status(None, false, false, 0, 0.0, 30.0, 0).code(),
            "INVALID_NO_SETTLE"
        );
        assert_eq!(
            evaluate_window_status(None, true, true, 900, 30.0, 30.0, 12).code(),
            "INVALID_TELEPORT_TIMEOUT"
        );
        assert_eq!(
            evaluate_window_status(None, true, false, 900, 30.0, 30.0, 0).code(),
            "EMPTY_DATA"
        );
        assert_eq!(
            evaluate_window_status(None, true, false, 300, 10.0, 30.0, 12).code(),
            "INVALID_INCOMPLETE_WINDOW"
        );
        assert_eq!(
            evaluate_window_status(None, true, false, 900, 29.9, 30.0, 12).code(),
            "OK"
        );
    }

    #[test]
    fn n_steps_full_histogram_and_stage_phase_labels_are_exact() {
        let mut hist = BTreeMap::new();
        hist.insert(0u8, 12u64);
        hist.insert(1u8, 25u64);
        hist.insert(2u8, 3u64);
        hist.insert(4u8, 1u64);
        assert_eq!(format_hist_u64(&hist), "0:12,1:25,2:3,4:1");
        assert_eq!(format_hist_u64(&BTreeMap::new()), "none");

        let mask = STAGE_BIT_B1_CACHE_PREV | STAGE_BIT_B2_SOLVE_VERT | STAGE_BIT_B3B_WAVE32 | STAGE_BIT_E_LOD_BLEND;
        assert_eq!(format_stages_mask(mask), "B1_CachePrev|B2_SolveVert|B3b_Wave32|E_LodBlend");
        assert_eq!(format_stages_mask(STAGE_BIT_D_HOLD_CACHE_PREV), "D_HoldCachePrev");
        assert_eq!(format_stages_mask(0), "none");

        // All 7 phases have distinct non-empty labels; UnclassifiedExternal never equals Normal3dSolver.
        let labels: std::collections::BTreeSet<&str> =
            SmhDispatchPhase::ALL.iter().map(|p| p.as_str()).collect();
        assert_eq!(labels.len(), 7);
        assert_ne!(
            SmhDispatchPhase::UnclassifiedExternal.as_str(),
            SmhDispatchPhase::Normal3dSolver.as_str()
        );
    }

    #[test]
    fn real_cooked_comp_names_tsv_if_present_validates_all_smh_sim_unique() {
        // When run inside the workspace with generated `assets/shaders.comp_names.w64.tsv`,
        // verifies all real `smh_sim_*` keys resolve uniquely and zero conflicts exist in `smh_sim_*`.
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("shaders.comp_names.w64.tsv");
        if !p.exists() {
            return;
        }
        let map = CompHashMap::load_from_file(&p, Some(64)).expect("real w64 G6CN1 TSV must parse");
        assert!(map.len() >= 2600, "expected >=2600 G6PR comp entries, got {}", map.len());
        let mut smh_sim_unique = 0usize;
        for (&h, e) in &map.entries {
            match e {
                CompMapEntry::Unique(name) => {
                    if matches!(classify_shader_name(name), ShaderCategory::SmhSolver(_)) {
                        smh_sim_unique += 1;
                        assert_eq!(map.resolve(h).unwrap(), name.as_str());
                    }
                }
                CompMapEntry::Conflict(aliases) => {
                    assert!(
                        !aliases.split('|').any(|a| a.starts_with("smh_sim_")),
                        "unexpected conflict involving smh_sim_*: {h:016x} -> {aliases}"
                    );
                }
            }
        }
        assert!(smh_sim_unique >= 25, "expected >=25 unique smh_sim_* CS, got {smh_sim_unique}");
    }

    #[test]
    fn watchdog_abort_status_is_fail_closed_and_distinct() {
        let st = WindowEvalStatus::InvalidWatchdogAbort(
            "gpu_fence_stall:Q_DIRECT_0 stalled=3008ms exit=0xdead6900".into(),
        );
        assert_eq!(st.code(), "INVALID_WATCHDOG_ABORT");
        assert!(st.reason().contains("0xdead6900"));
        assert_ne!(st, WindowEvalStatus::Ok);
    }
}
