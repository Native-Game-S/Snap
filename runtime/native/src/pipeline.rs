//! R2-10 / OI-014: Pure Native PC D3D12 Pipeline State & `G6PR` Root Signature Loader.
//!
//! Zero `NativePso` wrapper, zero `LIVE_PSOS`, zero runtime DXBC digest lookup, zero runtime
//! `shaders.w*.dxil.pak` loading, zero runtime root-signature synthesis, zero runtime `RectList`
//! GS injection, zero lazy compile deferral.
//!
//! - Root signatures (`RTS0`) and 6-byte inline `root_srv_slots` are baked offline into cooked
//!   `assets/shaders.rpf` (`G6PR` v1 EOF section).
//! - `gta6_native_init_prog_rs_gfx` / `gta6_native_init_prog_rs_comp` load/dedup real COM
//!   `ID3D12RootSignature*` straight into `[prog+0x80]` / `[cs+0x118]` and write `root_srv_slots[6]`
//!   into `PcProgram`.
//! - `gta6_native_pc_create_gfx_pso` / `gta6_native_pc_create_comp_pso` synchronously return real
//!   COM `ID3D12PipelineState*` into `[rbp+0x658]` / `[rsi+0x120]`:
//!   - Single authoritative RAM dedup + concurrency table keyed by `(is_comp, disk_key)`
//!     (`pso_stream_key.rs` canonical 128-bit `blake3`, identical to the `ID3D12PipelineLibrary1`
//!     `wname`). Distinct RAGE hashes mapping to the same `disk_key` share one `PsoSlotEntry`
//!     and serialize on its `load_lock`, guaranteeing at most one `Load*`/`Create*`/`StorePipeline`
//!     per `wname` across foreground, engine workers, and background prewarm threads.
//!   - Tier-3 bounded background active-set prewarm pool (`GTA6_PSO_BG_PREWARM`, default ON on
//!     hardware GPU, OFF on WARP): starts immediately after device init using persisted PC stream
//!     blueprints (`pso_hot_descs_w{wave}_v6.bin`) captured directly from rewritten `0x0086f090` /
//!     `0x0247fd30`, verified via `pso_stream_key` content parity, calling real `LoadPipeline` /
//!     `LoadComputePipeline` with non-blocking `try_lock` so foreground always has priority.

#![allow(non_snake_case)]

use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_void};
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Once, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_INPUT_CLASSIFICATION, D3D12_INPUT_ELEMENT_DESC,
    D3D12_PIPELINE_STATE_FLAGS, D3D12_PIPELINE_STATE_STREAM_DESC, D3D12_SHADER_BYTECODE,
    ID3D12Device, ID3D12Device1, ID3D12GraphicsCommandList_Vtbl, ID3D12PipelineLibrary1,
    ID3D12PipelineState, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows_core::{IUnknown, Interface, PCSTR, PCWSTR};

use crate::g6pr::G6prView;
use crate::pso_stream_key;
use crate::{device, safety, shaders};

pub const PC_ROOT_WORDS: usize = 36;

const S_OK: i32 = 0;
const E_FAIL: i32 = 0x8000_4005_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
const G6HD_MAGIC: &[u8; 4] = b"G6HD";
const G6HD_VERSION: u32 = 1;
/// 16-bit magic prefix tagging offline `G6PR` `rts0_idx` stored in unused C++ alignment padding
/// of `GraphicsProgram` (`+0x7c`) and `ComputeProgram` (`+0xe4`) at RootSignature init time.
const RTS0_TAG_MAGIC: u32 = 0xA5A5_0000;

#[inline]
fn encode_rts0_tag(rts0_idx: u32) -> u32 {
    debug_assert!(rts0_idx < 0x10000, "rts0_idx {rts0_idx} exceeds 16-bit tag space");
    RTS0_TAG_MAGIC | (rts0_idx & 0xFFFF)
}

#[inline]
fn decode_rts0_tag(tagged: u32, num_rts0: u32) -> Option<u32> {
    if (tagged & 0xFFFF_0000) != RTS0_TAG_MAGIC {
        return None;
    }
    let idx = tagged & 0xFFFF;
    if idx < num_rts0 { Some(idx) } else { None }
}

unsafe extern "system" {
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    fn RtlCaptureStackBackTrace(
        frames_to_skip: u32,
        frames_to_capture: u32,
        back_trace: *mut usize,
        back_trace_hash: *mut u32,
    ) -> u16;
    fn CreateFileMappingW(
        h_file: *mut c_void,
        attrs: *const c_void,
        fl_protect: u32,
        max_size_high: u32,
        max_size_low: u32,
        name: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        h_file_mapping: *mut c_void,
        dw_desired_access: u32,
        dw_file_offset_high: u32,
        dw_file_offset_low: u32,
        dw_number_of_bytes_to_map: usize,
    ) -> *mut c_void;
}

// =============================================================================
// Stats & Telemetry
// =============================================================================

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct NativePsoStats {
    pub compiled: u64,
    pub created: u64,
    pub compile_ms: u64,
    pub disk_hits: u64,
    pub ram_hits: u64,
    pub vis_vs: u64,
    pub vis_ms: u64,
    pub bounded_root_srv: u32,
    pub _pad: u32,
    pub fg_compile_us_delta: u64,
    pub fg_compile_calls_delta: u64,
}

static PSO_COMPILING: AtomicU64 = AtomicU64::new(0);
static FG_LOADING_PLIB: AtomicU64 = AtomicU64::new(0);
static TOTAL_PSO_COMPILED: AtomicU64 = AtomicU64::new(0);
static TOTAL_PSO_CREATED: AtomicU64 = AtomicU64::new(0);
static TOTAL_PSO_COMPILE_US: AtomicU64 = AtomicU64::new(0);
static TOTAL_PSO_DISK_HITS: AtomicU64 = AtomicU64::new(0);
static TOTAL_PSO_RAM_HITS: AtomicU64 = AtomicU64::new(0);
static TOTAL_UNIQUE_ROOT_SIGS: AtomicU64 = AtomicU64::new(0);
static PSO_DISK_BACKING_RAM_BYTES: AtomicU64 = AtomicU64::new(0);
static VIS_PSO_VS_COUNT: AtomicU64 = AtomicU64::new(0);
static VIS_PSO_MS_COUNT: AtomicU64 = AtomicU64::new(0);
static FG_COMPILE_US_DELTA: AtomicU64 = AtomicU64::new(0);
static FG_COMPILE_CALLS_DELTA: AtomicU64 = AtomicU64::new(0);

static FG_FRESH_GFX_CALLS: AtomicU64 = AtomicU64::new(0);
static FG_FRESH_GFX_US: AtomicU64 = AtomicU64::new(0);
static FG_FRESH_MESH_CALLS: AtomicU64 = AtomicU64::new(0);
static FG_FRESH_MESH_US: AtomicU64 = AtomicU64::new(0);
static FG_FRESH_COMP_CALLS: AtomicU64 = AtomicU64::new(0);
static FG_FRESH_COMP_US: AtomicU64 = AtomicU64::new(0);

static FG_DISK_HIT_CALLS: AtomicU64 = AtomicU64::new(0);
static FG_DISK_HIT_US: AtomicU64 = AtomicU64::new(0);
static FG_DISK_HIT_GFX: AtomicU64 = AtomicU64::new(0);
static FG_DISK_HIT_MESH: AtomicU64 = AtomicU64::new(0);
static FG_DISK_HIT_COMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskHitKind {
    Gfx,
    Mesh,
    Comp,
}

const FG_DISK_HIT_SAMPLE_CAP: usize = 8192;

struct FgDiskHitKindStats {
    calls: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
    hist: [AtomicU64; 10],
    samples: OnceLock<Mutex<Vec<u32>>>,
}

impl FgDiskHitKindStats {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            hist: [const { AtomicU64::new(0) }; 10],
            samples: OnceLock::new(),
        }
    }

    #[inline]
    fn record(&self, us: u64) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        self.hist[lat_hist_bucket(us)].fetch_add(1, Ordering::Relaxed);
        let mtx = self
            .samples
            .get_or_init(|| Mutex::new(Vec::with_capacity(512)));
        let mut v = mtx.lock();
        if v.len() < FG_DISK_HIT_SAMPLE_CAP {
            v.push(us.min(u32::MAX as u64) as u32);
        }
    }

    /// Deadlock-free latency distribution formatter (`try_lock` only — safe inside BlackBox exit dumper).
    fn format_summary(&self, label: &str) -> String {
        let n = self.calls.load(Ordering::Relaxed);
        if n == 0 {
            return format!("{label}=(n=0)");
        }
        let sum_ms = self.sum_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let avg_ms = sum_ms / n as f64;
        let max_ms = self.max_us.load(Ordering::Relaxed) as f64 / 1000.0;
        let ge20 = self.hist[9].load(Ordering::Relaxed);
        let ge20_pct = (ge20 as f64) * 100.0 / (n as f64);
        let pct = match self.samples.get().and_then(|m| m.try_lock()) {
            Some(g) if !g.is_empty() => {
                let mut vals = g.clone();
                drop(g);
                vals.sort_unstable();
                let sn = vals.len();
                let p50 = vals[(sn - 1) * 50 / 100] as f64 / 1000.0;
                let p95 = vals[(sn - 1) * 95 / 100] as f64 / 1000.0;
                let p99 = vals[(sn - 1) * 99 / 100] as f64 / 1000.0;
                format!("p50={p50:.2}ms p95={p95:.2}ms p99={p99:.2}ms ")
            }
            _ => String::new(),
        };
        format!(
            "{label}=(n={n} sum={sum_ms:.1}ms avg={avg_ms:.2}ms {pct}max={max_ms:.2}ms ge20ms={ge20}[{ge20_pct:.1}%] hist={})",
            format_lat_hist(&self.hist)
        )
    }
}

static FG_DISK_HIT_GFX_STATS: FgDiskHitKindStats = FgDiskHitKindStats::new();
static FG_DISK_HIT_MESH_STATS: FgDiskHitKindStats = FgDiskHitKindStats::new();
static FG_DISK_HIT_COMP_STATS: FgDiskHitKindStats = FgDiskHitKindStats::new();

#[inline]
fn record_fg_disk_hit(kind: DiskHitKind, us: u64, is_foreground: bool) {
    TOTAL_PSO_DISK_HITS.fetch_add(1, Ordering::Relaxed);
    TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
    if is_foreground {
        FG_DISK_HIT_CALLS.fetch_add(1, Ordering::Relaxed);
        FG_DISK_HIT_US.fetch_add(us, Ordering::Relaxed);
        match kind {
            DiskHitKind::Gfx => {
                FG_DISK_HIT_GFX.fetch_add(1, Ordering::Relaxed);
                FG_DISK_HIT_GFX_STATS.record(us);
            }
            DiskHitKind::Mesh => {
                FG_DISK_HIT_MESH.fetch_add(1, Ordering::Relaxed);
                FG_DISK_HIT_MESH_STATS.record(us);
            }
            DiskHitKind::Comp => {
                FG_DISK_HIT_COMP.fetch_add(1, Ordering::Relaxed);
                FG_DISK_HIT_COMP_STATS.record(us);
            }
        }
        crate::safety::note_pso_fg_compile(us);
        crate::stutter::note_fg_pso(true, us);
    }
}

#[inline]
pub(crate) fn should_open_runtime_disk_lib(is_prewarm_mode: bool, submission_frozen: bool) -> bool {
    !is_prewarm_mode && !submission_frozen
}

static BG_DISK_HIT_PRE_ANCHOR: AtomicU64 = AtomicU64::new(0);
static BG_DISK_HIT_POST_ANCHOR: AtomicU64 = AtomicU64::new(0);
static BG_DISK_HIT_GFX: AtomicU64 = AtomicU64::new(0);
static BG_DISK_HIT_COMP: AtomicU64 = AtomicU64::new(0);
static BG_DISK_HIT_US: AtomicU64 = AtomicU64::new(0);
static BG_CLAIMED_BY_FG: AtomicU64 = AtomicU64::new(0);
static BG_SKIPPED_ALREADY_LOADED: AtomicU64 = AtomicU64::new(0);
static BG_YIELDED_TO_FG: AtomicU64 = AtomicU64::new(0);
static BG_DISK_MISS_SKIPPED: AtomicU64 = AtomicU64::new(0);
static BG_PARITY_OK: AtomicU64 = AtomicU64::new(0);
static BG_PARITY_FAIL: AtomicU64 = AtomicU64::new(0);

static DISK_KEY_CROSS_RAGE_DEDUP_HITS: AtomicU64 = AtomicU64::new(0);
static GFX_COLD_OK: AtomicU64 = AtomicU64::new(0);
static MESH_COLD_OK: AtomicU64 = AtomicU64::new(0);
static COMP_COLD_OK: AtomicU64 = AtomicU64::new(0);
static GFX_FAIL_TOTAL: AtomicU64 = AtomicU64::new(0);
static COMP_FAIL_TOTAL: AtomicU64 = AtomicU64::new(0);
static GFX_FAIL_BY_HR_IQ: OnceLock<Mutex<BTreeMap<(u32, i32), u64>>> = OnceLock::new();
static COMP_FAIL_BY_HR_IQ: OnceLock<Mutex<BTreeMap<(u32, i32), u64>>> = OnceLock::new();

static DEPTH_BOUNDS_PSOS_UNIQUE: AtomicU64 = AtomicU64::new(0);
static DEPTH_BOUNDS_PSO_CALLS: AtomicU64 = AtomicU64::new(0);

static RS_HANDOFFS_TO_RAGE: AtomicU64 = AtomicU64::new(0);
static RS_HANDOFFS_GFX: AtomicU64 = AtomicU64::new(0);
static RS_HANDOFFS_COMP: AtomicU64 = AtomicU64::new(0);
static PSO_HANDOFFS_TO_RAGE: AtomicU64 = AtomicU64::new(0);

static RTS0_PROP_GFX_OK: AtomicU64 = AtomicU64::new(0);
static RTS0_PROP_GFX_BAD: AtomicU64 = AtomicU64::new(0);
static RTS0_PROP_COMP_OK: AtomicU64 = AtomicU64::new(0);
static RTS0_PROP_COMP_BAD: AtomicU64 = AtomicU64::new(0);

static STORE_PSO_OK: AtomicU64 = AtomicU64::new(0);
static STORE_PSO_DUP: AtomicU64 = AtomicU64::new(0);
static STORE_PSO_ERR: AtomicU64 = AtomicU64::new(0);

static BG_PREWARM_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static PSO_FLUSHER_ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct ActiveCounterGuard(&'static AtomicUsize);
impl ActiveCounterGuard {
    #[inline]
    fn enter(c: &'static AtomicUsize) -> Self {
        c.fetch_add(1, Ordering::AcqRel);
        Self(c)
    }
}
impl Drop for ActiveCounterGuard {
    #[inline]
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

// =============================================================================
// Default-OFF Draw-Time DepthBounds Diagnostic (`GTA6_DIAG_DEPTH_BOUNDS=1`)
// =============================================================================

#[derive(Clone, Copy)]
struct DiagDbPsoMeta {
    disk_key: [u8; 16],
    rage_hash: u64,
    dsv_fmt: u32,
    num_rtvs: u32,
    is_mesh: bool,
}

struct DiagDbProgAgg {
    draws: u64,
    mesh_draws: u64,
    indirect_draws: u64,
    nondefault_draws: u64,
    min_db_min: f32,
    max_db_min: f32,
    min_db_max: f32,
    max_db_max: f32,
    dsv_fmt: u32,
    num_rtvs: u32,
    vp_w: u16,
    vp_h: u16,
    rtv_cnt: u8,
    has_dsv: bool,
    first_frame: u64,
    last_frame: u64,
    first_t_anc: f64,
    last_t_anc: f64,
    first_rt_epoch: u32,
}

static DIAG_DB_PSOS: OnceLock<RwLock<FxHashMap<usize, DiagDbPsoMeta>>> = OnceLock::new();
static DIAG_DB_DRAW_AGG: OnceLock<Mutex<FxHashMap<(u64, [u8; 16]), DiagDbProgAgg>>> = OnceLock::new();
static DIAG_3D_GFX_DRAWS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_MISSING_CTX_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_ANY_NONDEFAULT_BOUNDS_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_PSO_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_PSO_GFX_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_PSO_MESH_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_PSO_INDIRECT_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_PSO_NONDEFAULT_BOUNDS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_SUBMITTED_CLS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_SUBMITTED_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_SUBMITTED_NONDEFAULT_DRAWS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_SAMPLE_LOGS: AtomicU64 = AtomicU64::new(0);
static DIAG_3D_DB_SUB_LOGS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn diag_register_db_pso(
    raw_pso: usize,
    disk_key: [u8; 16],
    rage_hash: u64,
    dsv_fmt: u32,
    num_rtvs: u32,
    is_mesh: bool,
) {
    if raw_pso == 0 {
        return;
    }
    let map = DIAG_DB_PSOS.get_or_init(|| RwLock::new(FxHashMap::default()));
    if map.read().contains_key(&raw_pso) {
        return;
    }
    map.write().insert(
        raw_pso,
        DiagDbPsoMeta {
            disk_key,
            rage_hash,
            dsv_fmt,
            num_rtvs,
            is_mesh,
        },
    );
}

pub fn diag_on_3d_gfx_draw_missing_ctx() {
    DIAG_3D_GFX_DRAWS_TOTAL.fetch_add(1, Ordering::Relaxed);
    DIAG_3D_MISSING_CTX_DRAWS.fetch_add(1, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
pub fn diag_on_3d_gfx_draw(
    cl_raw: usize,
    bound_pso: usize,
    prog_hash: u64,
    is_mesh: bool,
    is_indirect: bool,
    db_min: f32,
    db_max: f32,
    req_min: f32,
    req_max: f32,
    ds_idx: u16,
    vp_w: f32,
    vp_h: f32,
    rtv_cnt: u8,
    has_dsv: bool,
    rt_epoch: u32,
) -> (bool, bool) {
    DIAG_3D_GFX_DRAWS_TOTAL.fetch_add(1, Ordering::Relaxed);
    let nondefault = db_min.is_finite()
        && db_max.is_finite()
        && ((db_min - 0.0).abs() > 1e-6 || (db_max - 1.0).abs() > 1e-6);
    if nondefault {
        DIAG_3D_ANY_NONDEFAULT_BOUNDS_DRAWS.fetch_add(1, Ordering::Relaxed);
    }
    let Some(map) = DIAG_DB_PSOS.get() else {
        return (false, false);
    };
    let meta = { map.read().get(&bound_pso).copied() };
    let Some(meta) = meta else {
        return (false, false);
    };

    DIAG_3D_DB_PSO_DRAWS.fetch_add(1, Ordering::Relaxed);
    if is_indirect {
        DIAG_3D_DB_PSO_INDIRECT_DRAWS.fetch_add(1, Ordering::Relaxed);
    } else if is_mesh {
        DIAG_3D_DB_PSO_MESH_DRAWS.fetch_add(1, Ordering::Relaxed);
    } else {
        DIAG_3D_DB_PSO_GFX_DRAWS.fetch_add(1, Ordering::Relaxed);
    }
    if nondefault {
        DIAG_3D_DB_PSO_NONDEFAULT_BOUNDS.fetch_add(1, Ordering::Relaxed);
    }

    let frame = crate::present::current_frame();
    let t_anc = crate::present::secs_since_world_anchor().unwrap_or(-1.0);
    let agg_mtx = DIAG_DB_DRAW_AGG.get_or_init(|| Mutex::new(FxHashMap::default()));
    let is_first_for_key = {
        let mut guard = agg_mtx.lock();
        let mut first = false;
        let e = guard.entry((prog_hash, meta.disk_key)).or_insert_with(|| {
            first = true;
            DiagDbProgAgg {
                draws: 0,
                mesh_draws: 0,
                indirect_draws: 0,
                nondefault_draws: 0,
                min_db_min: db_min,
                max_db_min: db_min,
                min_db_max: db_max,
                max_db_max: db_max,
                dsv_fmt: meta.dsv_fmt,
                num_rtvs: meta.num_rtvs,
                vp_w: vp_w.clamp(0.0, u16::MAX as f32) as u16,
                vp_h: vp_h.clamp(0.0, u16::MAX as f32) as u16,
                rtv_cnt,
                has_dsv,
                first_frame: frame,
                last_frame: frame,
                first_t_anc: t_anc,
                last_t_anc: t_anc,
                first_rt_epoch: rt_epoch,
            }
        });
        e.draws += 1;
        if is_mesh {
            e.mesh_draws += 1;
        }
        if is_indirect {
            e.indirect_draws += 1;
        }
        if nondefault {
            e.nondefault_draws += 1;
        }
        if db_min < e.min_db_min {
            e.min_db_min = db_min;
        }
        if db_min > e.max_db_min {
            e.max_db_min = db_min;
        }
        if db_max < e.min_db_max {
            e.min_db_max = db_max;
        }
        if db_max > e.max_db_max {
            e.max_db_max = db_max;
        }
        e.last_frame = frame;
        e.last_t_anc = t_anc;
        first
    };

    if is_first_for_key || DIAG_3D_DB_SAMPLE_LOGS.load(Ordering::Relaxed) < 16 {
        let n = DIAG_3D_DB_SAMPLE_LOGS.fetch_add(1, Ordering::Relaxed);
        if n < 32 {
            let draw_kind = if is_indirect {
                "indirect"
            } else if is_mesh {
                "mesh"
            } else {
                "gfx"
            };
            safety::log_line(&format!(
                "DEPTH_BOUNDS_DRAW_HIT (#{}) frame={frame} t_anc={t_anc:.2}s cl={cl_raw:#x} pass=(rt_epoch={rt_epoch} rtvs={rtv_cnt} dsv={} vp={}x{}) draw_kind={draw_kind} pso={bound_pso:#x} pso_mesh={} key={} prog_hash={prog_hash:#018x} rage_hash={:#018x} dsv_fmt={} pso_rtvs={} ds_idx={ds_idx} om_db=({db_min:.6},{db_max:.6}) req_db=({req_min:.6},{req_max:.6}) nondefault={nondefault}",
                n + 1,
                u8::from(has_dsv),
                vp_w as u32,
                vp_h as u32,
                u8::from(meta.is_mesh),
                hex16(&meta.disk_key),
                meta.rage_hash,
                meta.dsv_fmt,
                meta.num_rtvs,
            ));
        }
    }
    (true, nondefault)
}

pub fn diag_on_db_cl_submitted(cl_raw: usize, q_kind: u32, db_draws: u32, db_nondefault: u32) {
    DIAG_3D_DB_SUBMITTED_CLS.fetch_add(1, Ordering::Relaxed);
    DIAG_3D_DB_SUBMITTED_DRAWS.fetch_add(db_draws as u64, Ordering::Relaxed);
    DIAG_3D_DB_SUBMITTED_NONDEFAULT_DRAWS.fetch_add(db_nondefault as u64, Ordering::Relaxed);
    let n = DIAG_3D_DB_SUB_LOGS.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        let frame = crate::present::current_frame();
        let t_anc = crate::present::secs_since_world_anchor().unwrap_or(-1.0);
        safety::log_line(&format!(
            "DEPTH_BOUNDS_CL_SUBMIT (#{}) frame={frame} t_anc={t_anc:.2}s q_kind={q_kind} cl={cl_raw:#x} db_draws={db_draws} db_nondefault={db_nondefault}",
            n + 1,
        ));
    }
}

fn log_depth_bounds_draw_summary(reason: &str) {
    if !safety::diag_depth_bounds_enabled() {
        return;
    }
    let cap = device::gpu().is_some_and(|g| g.caps.depth_bounds_test_supported);
    let db_u = DEPTH_BOUNDS_PSOS_UNIQUE.load(Ordering::Relaxed);
    let db_c = DEPTH_BOUNDS_PSO_CALLS.load(Ordering::Relaxed);
    let reg_cnt = DIAG_DB_PSOS.get().map_or(0, |m| m.read().len());
    let tot_3d = DIAG_3D_GFX_DRAWS_TOTAL.load(Ordering::Relaxed);
    let miss_ctx = DIAG_3D_MISSING_CTX_DRAWS.load(Ordering::Relaxed);
    let any_nd = DIAG_3D_ANY_NONDEFAULT_BOUNDS_DRAWS.load(Ordering::Relaxed);
    let db_tot = DIAG_3D_DB_PSO_DRAWS.load(Ordering::Relaxed);
    let db_gfx = DIAG_3D_DB_PSO_GFX_DRAWS.load(Ordering::Relaxed);
    let db_mesh = DIAG_3D_DB_PSO_MESH_DRAWS.load(Ordering::Relaxed);
    let db_ind = DIAG_3D_DB_PSO_INDIRECT_DRAWS.load(Ordering::Relaxed);
    let db_nd = DIAG_3D_DB_PSO_NONDEFAULT_BOUNDS.load(Ordering::Relaxed);
    let sub_cls = DIAG_3D_DB_SUBMITTED_CLS.load(Ordering::Relaxed);
    let sub_draws = DIAG_3D_DB_SUBMITTED_DRAWS.load(Ordering::Relaxed);
    let sub_nd = DIAG_3D_DB_SUBMITTED_NONDEFAULT_DRAWS.load(Ordering::Relaxed);

    let mut rows: Vec<(u64, [u8; 16], DiagDbProgAgg)> = Vec::new();
    let mut distinct_progs: FxHashSet<u64> = FxHashSet::default();
    let mut distinct_psos: FxHashSet<[u8; 16]> = FxHashSet::default();
    if let Some(mtx) = DIAG_DB_DRAW_AGG.get() {
        let guard = mtx.lock();
        for (&(ph, dk), agg) in guard.iter() {
            distinct_progs.insert(ph);
            distinct_psos.insert(dk);
            rows.push((
                ph,
                dk,
                DiagDbProgAgg {
                    draws: agg.draws,
                    mesh_draws: agg.mesh_draws,
                    indirect_draws: agg.indirect_draws,
                    nondefault_draws: agg.nondefault_draws,
                    min_db_min: agg.min_db_min,
                    max_db_min: agg.max_db_min,
                    min_db_max: agg.min_db_max,
                    max_db_max: agg.max_db_max,
                    dsv_fmt: agg.dsv_fmt,
                    num_rtvs: agg.num_rtvs,
                    vp_w: agg.vp_w,
                    vp_h: agg.vp_h,
                    rtv_cnt: agg.rtv_cnt,
                    has_dsv: agg.has_dsv,
                    first_frame: agg.first_frame,
                    last_frame: agg.last_frame,
                    first_t_anc: agg.first_t_anc,
                    last_t_anc: agg.last_t_anc,
                    first_rt_epoch: agg.first_rt_epoch,
                },
            ));
        }
    }
    rows.sort_by(|a, b| b.2.draws.cmp(&a.2.draws));

    safety::log_line(&format!(
        "DEPTH_BOUNDS_DRAW_SUMMARY[{reason}]: cap_supported={cap} | pso_created=(unique={db_u}, calls={db_c}, diag_registered={reg_cnt}) | 3d_gfx_draws_total={tot_3d} missing_ctx={miss_ctx} | 3d_db_pso_draws=(total={db_tot}, gfx={db_gfx}, mesh={db_mesh}, indirect={db_ind}, nondefault_bounds={db_nd}, distinct_psos={}, distinct_progs={}) | 3d_any_nondefault_bounds_draws={any_nd} | submitted=(cls={sub_cls}, db_draws={sub_draws}, db_nondefault_draws={sub_nd})",
        distinct_psos.len(),
        distinct_progs.len(),
    ));
    for (idx, (ph, dk, a)) in rows.iter().take(24).enumerate() {
        safety::log_line(&format!(
            "DEPTH_BOUNDS_DRAW_PROG[{reason}] (#{}): prog_hash={ph:#018x} key={} draws={} (mesh={} indirect={} nondefault={}) om_db_min=[{:.6}..{:.6}] om_db_max=[{:.6}..{:.6}] pass=(rt_epoch={} rtvs={} dsv={} vp={}x{} dsv_fmt={} pso_rtvs={}) frames=[{}..{}] t_anc=[{:.2}s..{:.2}s]",
            idx + 1,
            hex16(dk),
            a.draws,
            a.mesh_draws,
            a.indirect_draws,
            a.nondefault_draws,
            a.min_db_min,
            a.max_db_min,
            a.min_db_max,
            a.max_db_max,
            a.first_rt_epoch,
            a.rtv_cnt,
            u8::from(a.has_dsv),
            a.vp_w,
            a.vp_h,
            a.dsv_fmt,
            a.num_rtvs,
            a.first_frame,
            a.last_frame,
            a.first_t_anc,
            a.last_t_anc,
        ));
    }
}

// =============================================================================
// Default-OFF Draw-Time Primitive Topology & GS Audit (`GTA6_DIAG_TOPO_AUDIT=1`)
// =============================================================================

#[derive(Clone, Copy)]
struct DiagTopoPsoMeta {
    disk_key: [u8; 16],
    rage_hash: u64,
    is_mesh: bool,
    pso_topo_type: u32,
    has_gs: bool,
    vs_len: u32,
    gs_len: u32,
}

static DIAG_TOPO_PSOS: OnceLock<RwLock<FxHashMap<usize, DiagTopoPsoMeta>>> = OnceLock::new();
static DIAG_TOPO_GS_PSO_DRAWS_BY_PROG: OnceLock<Mutex<FxHashMap<(u64, u32, u8), u64>>> = OnceLock::new();
static DIAG_TOPO_DRAWS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DRAWS_POST_ANCHOR: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DRAWS_NONMESH: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DRAWS_NONMESH_POST: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DRAWS_MESH: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DRAWS_INDIRECT: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_MISSING_CTX: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_MISSING_CTX_POST: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_DESIRED: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_BOUND: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_6: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_17: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_19: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_DESIRED_NE_BOUND: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_PSO_IA_MISMATCH: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_PSO_UNKNOWN: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_GS_DRAWS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_GS_DRAWS_POST: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_GS_DRAWS_IA4: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_GS_DRAWS_NON_IA4: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_NOGS_DRAWS_IA4: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_NOGS_DRAWS_IA5: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_NOGS_DRAWS_OTHER: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_LOGS: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_ILLEGAL_SEEN: OnceLock<Mutex<FxHashSet<(u64, u8, u8, bool)>>> = OnceLock::new();
static DIAG_TOPO_BOUND_HIST: [AtomicU64; 66] = [const { AtomicU64::new(0) }; 66];
static DIAG_TOPO_BOUND_HIST_POST: [AtomicU64; 66] = [const { AtomicU64::new(0) }; 66];
static DIAG_TOPO_PSO_TYPE_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static DIAG_TOPO_PSO_GS_UNIQUE: AtomicU64 = AtomicU64::new(0);
static DIAG_TOPO_PSO_NOGS_UNIQUE: AtomicU64 = AtomicU64::new(0);

#[inline]
fn is_legal_pc_ia_topology(t: u8) -> bool {
    matches!(t, 1..=5 | 10..=13 | 33..=64)
}

#[inline]
fn pso_topo_matches_ia(pso_topo_type: u32, ia_topo: u8) -> bool {
    match pso_topo_type {
        1 => ia_topo == 1,
        2 => matches!(ia_topo, 2 | 3 | 10 | 11),
        3 => matches!(ia_topo, 4 | 5 | 12 | 13),
        4 => matches!(ia_topo, 33..=64),
        _ => false,
    }
}

#[cold]
#[inline(never)]
fn diag_register_topo_pso(raw_pso: usize, disk_key: [u8; 16], rage_hash: u64, stream_bytes: &[u8]) {
    if raw_pso == 0 {
        return;
    }
    let map = DIAG_TOPO_PSOS.get_or_init(|| RwLock::new(FxHashMap::default()));
    if map.read().contains_key(&raw_pso) {
        return;
    }
    let (is_mesh, pso_topo_type, has_gs, vs_len, gs_len) =
        pso_stream_key::stream_topo_and_gs_info(stream_bytes);
    let mut w = map.write();
    if w.contains_key(&raw_pso) {
        return;
    }
    w.insert(
        raw_pso,
        DiagTopoPsoMeta {
            disk_key,
            rage_hash,
            is_mesh,
            pso_topo_type,
            has_gs,
            vs_len,
            gs_len,
        },
    );
    let bucket = if pso_topo_type < 5 {
        pso_topo_type as usize
    } else {
        5
    };
    DIAG_TOPO_PSO_TYPE_COUNTS[bucket].fetch_add(1, Ordering::Relaxed);
    if has_gs {
        DIAG_TOPO_PSO_GS_UNIQUE.fetch_add(1, Ordering::Relaxed);
    } else if !is_mesh {
        DIAG_TOPO_PSO_NOGS_UNIQUE.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn diag_on_gfx_draw_topo_missing_ctx(post_anchor: bool, is_mesh: bool, is_indirect: bool) {
    DIAG_TOPO_DRAWS_TOTAL.fetch_add(1, Ordering::Relaxed);
    if post_anchor {
        DIAG_TOPO_DRAWS_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
        DIAG_TOPO_MISSING_CTX_POST.fetch_add(1, Ordering::Relaxed);
    }
    if is_mesh {
        DIAG_TOPO_DRAWS_MESH.fetch_add(1, Ordering::Relaxed);
    }
    if is_indirect {
        DIAG_TOPO_DRAWS_INDIRECT.fetch_add(1, Ordering::Relaxed);
    }
    DIAG_TOPO_MISSING_CTX.fetch_add(1, Ordering::Relaxed);
}

#[cold]
#[inline(never)]
pub fn diag_on_gfx_draw_topo(
    bound_pso: usize,
    desired_ia: u8,
    bound_ia: u8,
    prog_hash: u64,
    is_mesh: bool,
    is_indirect: bool,
    post_anchor: bool,
) {
    DIAG_TOPO_DRAWS_TOTAL.fetch_add(1, Ordering::Relaxed);
    if post_anchor {
        DIAG_TOPO_DRAWS_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
    }
    if is_indirect {
        DIAG_TOPO_DRAWS_INDIRECT.fetch_add(1, Ordering::Relaxed);
    }
    if is_mesh {
        DIAG_TOPO_DRAWS_MESH.fetch_add(1, Ordering::Relaxed);
        return;
    }
    DIAG_TOPO_DRAWS_NONMESH.fetch_add(1, Ordering::Relaxed);
    if post_anchor {
        DIAG_TOPO_DRAWS_NONMESH_POST.fetch_add(1, Ordering::Relaxed);
    }
    let idx = usize::from(bound_ia).min(65);
    DIAG_TOPO_BOUND_HIST[idx].fetch_add(1, Ordering::Relaxed);
    if post_anchor {
        DIAG_TOPO_BOUND_HIST_POST[idx].fetch_add(1, Ordering::Relaxed);
    }

    let des_ok = is_legal_pc_ia_topology(desired_ia);
    let bnd_ok = is_legal_pc_ia_topology(bound_ia);
    if !des_ok {
        DIAG_TOPO_ILLEGAL_DESIRED.fetch_add(1, Ordering::Relaxed);
    }
    if !bnd_ok {
        DIAG_TOPO_ILLEGAL_BOUND.fetch_add(1, Ordering::Relaxed);
    }
    if desired_ia == 6 || bound_ia == 6 {
        DIAG_TOPO_ILLEGAL_6.fetch_add(1, Ordering::Relaxed);
    }
    if desired_ia == 17 || bound_ia == 17 {
        DIAG_TOPO_ILLEGAL_17.fetch_add(1, Ordering::Relaxed);
    }
    if desired_ia == 19 || bound_ia == 19 {
        DIAG_TOPO_ILLEGAL_19.fetch_add(1, Ordering::Relaxed);
    }
    if desired_ia != bound_ia {
        DIAG_TOPO_DESIRED_NE_BOUND.fetch_add(1, Ordering::Relaxed);
    }

    let meta_opt = DIAG_TOPO_PSOS
        .get()
        .and_then(|m| m.read().get(&bound_pso).copied());
    let mut pso_mismatch = false;
    match meta_opt {
        Some(meta) if !meta.is_mesh => {
            if !pso_topo_matches_ia(meta.pso_topo_type, bound_ia) {
                pso_mismatch = true;
                DIAG_TOPO_PSO_IA_MISMATCH.fetch_add(1, Ordering::Relaxed);
            }
            if meta.has_gs {
                DIAG_TOPO_GS_DRAWS_TOTAL.fetch_add(1, Ordering::Relaxed);
                if post_anchor {
                    DIAG_TOPO_GS_DRAWS_POST.fetch_add(1, Ordering::Relaxed);
                }
                if bound_ia == 4 {
                    DIAG_TOPO_GS_DRAWS_IA4.fetch_add(1, Ordering::Relaxed);
                } else {
                    DIAG_TOPO_GS_DRAWS_NON_IA4.fetch_add(1, Ordering::Relaxed);
                }
                let mtx = DIAG_TOPO_GS_PSO_DRAWS_BY_PROG
                    .get_or_init(|| Mutex::new(FxHashMap::default()));
                *mtx.lock().entry((prog_hash, meta.gs_len, bound_ia)).or_insert(0) += 1;
            } else if bound_ia == 4 {
                DIAG_TOPO_NOGS_DRAWS_IA4.fetch_add(1, Ordering::Relaxed);
            } else if bound_ia == 5 {
                DIAG_TOPO_NOGS_DRAWS_IA5.fetch_add(1, Ordering::Relaxed);
            } else {
                DIAG_TOPO_NOGS_DRAWS_OTHER.fetch_add(1, Ordering::Relaxed);
            }
        }
        Some(_) => {}
        None => {
            DIAG_TOPO_PSO_UNKNOWN.fetch_add(1, Ordering::Relaxed);
        }
    }

    if !des_ok || !bnd_ok || pso_mismatch {
        let sig = (prog_hash, desired_ia, bound_ia, is_indirect);
        let seen_mtx = DIAG_TOPO_ILLEGAL_SEEN.get_or_init(|| Mutex::new(FxHashSet::default()));
        let is_new = seen_mtx.lock().insert(sig);
        if is_new {
            let n = DIAG_TOPO_ILLEGAL_LOGS.fetch_add(1, Ordering::Relaxed);
            if n < 32 {
                let frame = crate::present::current_frame();
                let (pso_t, has_gs, dk, rhash, vlen, glen) = meta_opt.map_or(
                    (u32::MAX, false, [0u8; 16], 0u64, 0u32, 0u32),
                    |m| (m.pso_topo_type, m.has_gs, m.disk_key, m.rage_hash, m.vs_len, m.gs_len),
                );
                let mut stack_buf = [0usize; 16];
                let exe_base = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
                let depth = unsafe {
                    RtlCaptureStackBackTrace(
                        1,
                        stack_buf.len() as u32,
                        stack_buf.as_mut_ptr(),
                        std::ptr::null_mut(),
                    ) as usize
                };
                let mut frames_str = Vec::new();
                for &addr in &stack_buf[..depth] {
                    if exe_base != 0 && addr >= exe_base && (addr - exe_base) < 0x1000_0000 {
                        frames_str.push(format!("exe+{:#x}", addr - exe_base));
                    } else {
                        frames_str.push(format!("{addr:#x}"));
                    }
                }
                safety::log_line(&format!(
                    "TOPO_AUDIT_ILLEGAL (#{}) frame={frame} post_anchor={} indirect={} desired_ia={desired_ia} bound_ia={bound_ia} pso={bound_pso:#x} pso_topo={pso_t} has_gs={} vs_len={vlen} gs_len={glen} key={} prog_hash={prog_hash:#018x} rage_hash={rhash:#018x} stack=[{}]",
                    n + 1,
                    u8::from(post_anchor),
                    u8::from(is_indirect),
                    u8::from(has_gs),
                    hex16(&dk),
                    frames_str.join(", "),
                ));
            }
        }
    }
}

fn format_topo_hist(arr: &[AtomicU64; 66]) -> String {
    let mut parts = Vec::new();
    for (i, slot) in arr.iter().enumerate() {
        let v = slot.load(Ordering::Relaxed);
        if v > 0 {
            if i == 65 {
                parts.push(format!(">=65:{v}"));
            } else {
                parts.push(format!("{i}:{v}"));
            }
        }
    }
    format!("[{}]", parts.join(", "))
}

fn log_topo_audit_summary(reason: &str) {
    if !safety::diag_topo_audit_enabled() {
        return;
    }
    let reg_cnt = DIAG_TOPO_PSOS.get().map_or(0, |m| m.read().len());
    let gs_progs = DIAG_TOPO_GS_PSO_DRAWS_BY_PROG
        .get()
        .map_or(0, |m| m.lock().len());
    safety::log_line(&format!(
        "TOPO_AUDIT_SUMMARY[{reason}]: draws=(total={}, post_anchor={}, nonmesh={}, nonmesh_post={}, mesh={}, indirect={}, missing_ctx={}/post={}) | illegal=(desired={}, bound={}, v6={}, v17={}, v19={}, desired_ne_bound={}, pso_ia_mismatch={}, unknown_pso={}) | bound_ia_hist_all={} | bound_ia_hist_post={} | pso_types=(undef={}, pt={}, line={}, tri={}, patch={}, other={}, gs_unique={}, nogs_unique={}, registered={}) | gs_draws=(total={}, post={}, ia4={}, non_ia4={}, distinct_prog_gs_ia={}) | nogs_draws=(ia4={}, ia5={}, other={})",
        DIAG_TOPO_DRAWS_TOTAL.load(Ordering::Relaxed),
        DIAG_TOPO_DRAWS_POST_ANCHOR.load(Ordering::Relaxed),
        DIAG_TOPO_DRAWS_NONMESH.load(Ordering::Relaxed),
        DIAG_TOPO_DRAWS_NONMESH_POST.load(Ordering::Relaxed),
        DIAG_TOPO_DRAWS_MESH.load(Ordering::Relaxed),
        DIAG_TOPO_DRAWS_INDIRECT.load(Ordering::Relaxed),
        DIAG_TOPO_MISSING_CTX.load(Ordering::Relaxed),
        DIAG_TOPO_MISSING_CTX_POST.load(Ordering::Relaxed),
        DIAG_TOPO_ILLEGAL_DESIRED.load(Ordering::Relaxed),
        DIAG_TOPO_ILLEGAL_BOUND.load(Ordering::Relaxed),
        DIAG_TOPO_ILLEGAL_6.load(Ordering::Relaxed),
        DIAG_TOPO_ILLEGAL_17.load(Ordering::Relaxed),
        DIAG_TOPO_ILLEGAL_19.load(Ordering::Relaxed),
        DIAG_TOPO_DESIRED_NE_BOUND.load(Ordering::Relaxed),
        DIAG_TOPO_PSO_IA_MISMATCH.load(Ordering::Relaxed),
        DIAG_TOPO_PSO_UNKNOWN.load(Ordering::Relaxed),
        format_topo_hist(&DIAG_TOPO_BOUND_HIST),
        format_topo_hist(&DIAG_TOPO_BOUND_HIST_POST),
        DIAG_TOPO_PSO_TYPE_COUNTS[0].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_TYPE_COUNTS[1].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_TYPE_COUNTS[2].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_TYPE_COUNTS[3].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_TYPE_COUNTS[4].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_TYPE_COUNTS[5].load(Ordering::Relaxed),
        DIAG_TOPO_PSO_GS_UNIQUE.load(Ordering::Relaxed),
        DIAG_TOPO_PSO_NOGS_UNIQUE.load(Ordering::Relaxed),
        reg_cnt,
        DIAG_TOPO_GS_DRAWS_TOTAL.load(Ordering::Relaxed),
        DIAG_TOPO_GS_DRAWS_POST.load(Ordering::Relaxed),
        DIAG_TOPO_GS_DRAWS_IA4.load(Ordering::Relaxed),
        DIAG_TOPO_GS_DRAWS_NON_IA4.load(Ordering::Relaxed),
        gs_progs,
        DIAG_TOPO_NOGS_DRAWS_IA4.load(Ordering::Relaxed),
        DIAG_TOPO_NOGS_DRAWS_IA5.load(Ordering::Relaxed),
        DIAG_TOPO_NOGS_DRAWS_OTHER.load(Ordering::Relaxed),
    ));
}

// =============================================================================
// Default-OFF COM Ownership & Retire Release Diagnostic (`GTA6_DIAG_COM_AUDIT=1`)
// =============================================================================

static DIAG_KNOWN_RS_PTRS: OnceLock<RwLock<FxHashSet<usize>>> = OnceLock::new();
static DIAG_KNOWN_PSO_PTRS: OnceLock<RwLock<FxHashSet<usize>>> = OnceLock::new();
static DIAG_RETIRE_RS_MAP: OnceLock<Mutex<FxHashMap<usize, u64>>> = OnceLock::new();
static DIAG_RETIRE_PSO_MAP: OnceLock<Mutex<FxHashMap<usize, u64>>> = OnceLock::new();
static DIAG_RETIRE_RS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DIAG_RETIRE_RS_TO_ZERO: AtomicU64 = AtomicU64::new(0);
static DIAG_RETIRE_PSO_TOTAL: AtomicU64 = AtomicU64::new(0);
static DIAG_RETIRE_PSO_TO_ZERO: AtomicU64 = AtomicU64::new(0);

#[inline]
fn diag_register_known_rs(raw: usize) {
    if raw == 0 || !safety::diag_com_audit_enabled() {
        return;
    }
    let set = DIAG_KNOWN_RS_PTRS.get_or_init(|| RwLock::new(FxHashSet::default()));
    if set.read().contains(&raw) {
        return;
    }
    set.write().insert(raw);
}

#[inline]
fn diag_register_known_pso(raw: usize) {
    if raw == 0 || !safety::diag_com_audit_enabled() {
        return;
    }
    let set = DIAG_KNOWN_PSO_PTRS.get_or_init(|| RwLock::new(FxHashSet::default()));
    if set.read().contains(&raw) {
        return;
    }
    set.write().insert(raw);
}

pub fn diag_on_retire_com_release(raw: usize, left: u32) {
    if raw == 0 {
        return;
    }
    if let Some(rs_set) = DIAG_KNOWN_RS_PTRS.get() {
        if rs_set.read().contains(&raw) {
            DIAG_RETIRE_RS_TOTAL.fetch_add(1, Ordering::Relaxed);
            if left == 0 {
                DIAG_RETIRE_RS_TO_ZERO.fetch_add(1, Ordering::Relaxed);
            }
            let m = DIAG_RETIRE_RS_MAP.get_or_init(|| Mutex::new(FxHashMap::default()));
            *m.lock().entry(raw).or_insert(0) += 1;
            return;
        }
    }
    if let Some(pso_set) = DIAG_KNOWN_PSO_PTRS.get() {
        if pso_set.read().contains(&raw) {
            DIAG_RETIRE_PSO_TOTAL.fetch_add(1, Ordering::Relaxed);
            if left == 0 {
                DIAG_RETIRE_PSO_TO_ZERO.fetch_add(1, Ordering::Relaxed);
            }
            let m = DIAG_RETIRE_PSO_MAP.get_or_init(|| Mutex::new(FxHashMap::default()));
            *m.lock().entry(raw).or_insert(0) += 1;
        }
    }
}

/// Read-only inspection of RAGE's `sga::PipelineCache::m_computeRootSigs` (`[exe+0x075ddb90]+0x278`,
/// populated via `0x00f9fcf0` `AddRef` and released in `0x0248bf00` `~PipelineCache`).
fn read_rage_pipe_cache_rs_refs() -> (u64, FxHashMap<usize, u64>) {
    let mut by_ptr: FxHashMap<usize, u64> = FxHashMap::default();
    let mut total = 0u64;
    if !safety::diag_com_audit_enabled() {
        return (0, by_ptr);
    }
    let base = crate::big0::exe_base();
    if base == 0 {
        return (0, by_ptr);
    }
    unsafe {
        let cache = *((base + 0x075d_db90) as *const usize);
        if cache == 0 || (cache & 7) != 0 {
            return (0, by_ptr);
        }
        let head = *((cache + 0x278) as *const usize);
        if head == 0 || (head & 7) != 0 {
            return (0, by_ptr);
        }
        let mut node = *(head as *const usize);
        let mut steps = 0usize;
        while node != 0 && node != head && (node & 7) == 0 && steps < 65_536 {
            let rs_ptr = *((node + 0x18) as *const usize);
            if rs_ptr != 0 {
                *by_ptr.entry(rs_ptr).or_insert(0) += 1;
                total += 1;
            }
            node = *(node as *const usize);
            steps += 1;
        }
    }
    (total, by_ptr)
}

#[inline]
unsafe fn release_com_raw_and_rc(raw: *mut c_void) -> u32 {
    if raw.is_null() {
        return 0;
    }
    let Some(unk) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
        return 0;
    };
    let vt = unk.vtable();
    unsafe { (vt.Release)(raw) }
}

#[inline]
pub fn pso_compiling_count() -> u64 {
    PSO_COMPILING.load(Ordering::Relaxed)
}

#[inline]
pub fn fg_loading_plib_count() -> u64 {
    FG_LOADING_PLIB.load(Ordering::Relaxed)
}

#[inline]
pub fn hot_prewarm_progress() -> (u64, u64) {
    (
        HOT_PREWARM_DONE.load(Ordering::Relaxed),
        HOT_PREWARM_QUEUED.load(Ordering::Relaxed),
    )
}

struct PsoCompileGuard;
impl PsoCompileGuard {
    #[inline]
    fn enter() -> Self {
        PSO_COMPILING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for PsoCompileGuard {
    #[inline]
    fn drop(&mut self) {
        PSO_COMPILING.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FgPlibLoadGuard;
impl FgPlibLoadGuard {
    #[inline]
    fn enter() -> Self {
        FG_LOADING_PLIB.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for FgPlibLoadGuard {
    #[inline]
    fn drop(&mut self) {
        FG_LOADING_PLIB.fetch_sub(1, Ordering::AcqRel);
    }
}

#[inline]
pub fn log_pso_compile_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_LOG_PSO_COMPILE").is_ok_and(|v| v.trim() == "1"))
}

pub fn cpu_ram_breakdown() -> (u64, u64, u64, u64) {
    (
        PSO_DISK_BACKING_RAM_BYTES.load(Ordering::Relaxed),
        TOTAL_PSO_COMPILED.load(Ordering::Relaxed),
        TOTAL_PSO_CREATED.load(Ordering::Relaxed),
        TOTAL_UNIQUE_ROOT_SIGS.load(Ordering::Relaxed),
    )
}

pub fn fg_fresh_pso_summary() -> String {
    let gc = FG_FRESH_GFX_CALLS.load(Ordering::Relaxed);
    let gms = FG_FRESH_GFX_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let mc = FG_FRESH_MESH_CALLS.load(Ordering::Relaxed);
    let mms = FG_FRESH_MESH_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let cc = FG_FRESH_COMP_CALLS.load(Ordering::Relaxed);
    let cms = FG_FRESH_COMP_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let hc = FG_DISK_HIT_CALLS.load(Ordering::Relaxed);
    let hms = FG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let bg_pre = BG_DISK_HIT_PRE_ANCHOR.load(Ordering::Relaxed);
    let bg_post = BG_DISK_HIT_POST_ANCHOR.load(Ordering::Relaxed);
    let bgc = bg_pre + bg_post;
    let bgms = BG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let claimed = BG_CLAIMED_BY_FG.load(Ordering::Relaxed);
    format!(
        "fg_fresh_pso=(gfx={gc}/{gms:.1}ms mesh={mc}/{mms:.1}ms comp={cc}/{cms:.1}ms fg_disk_hit={hc}/{hms:.1}ms bg_disk_hit={bgc}/{bgms:.1}ms[pre={bg_pre},post={bg_post},fg_claimed={claimed}])"
    )
}

pub fn fill_stats(out: *mut NativePsoStats, swap_deltas: bool) {
    if out.is_null() {
        return;
    }
    let (fg_us, fg_calls) = if swap_deltas {
        (
            FG_COMPILE_US_DELTA.swap(0, Ordering::Relaxed),
            FG_COMPILE_CALLS_DELTA.swap(0, Ordering::Relaxed),
        )
    } else {
        (
            FG_COMPILE_US_DELTA.load(Ordering::Relaxed),
            FG_COMPILE_CALLS_DELTA.load(Ordering::Relaxed),
        )
    };
    unsafe {
        *out = NativePsoStats {
            compiled: TOTAL_PSO_COMPILED.load(Ordering::Relaxed),
            created: TOTAL_PSO_CREATED.load(Ordering::Relaxed),
            compile_ms: TOTAL_PSO_COMPILE_US.load(Ordering::Relaxed) / 1000,
            disk_hits: TOTAL_PSO_DISK_HITS.load(Ordering::Relaxed),
            ram_hits: TOTAL_PSO_RAM_HITS.load(Ordering::Relaxed),
            vis_vs: VIS_PSO_VS_COUNT.load(Ordering::Relaxed),
            vis_ms: VIS_PSO_MS_COUNT.load(Ordering::Relaxed),
            bounded_root_srv: 0,
            _pad: 0,
            fg_compile_us_delta: fg_us,
            fg_compile_calls_delta: fg_calls,
        };
    }
}

static PLIB_OPEN_INPUT_BYTES: AtomicU64 = AtomicU64::new(0);
static PLIB_OPEN_LOADED_BYTES: AtomicU64 = AtomicU64::new(0);
static PLIB_OPEN_READ_US: AtomicU64 = AtomicU64::new(0);
static PLIB_OPEN_US: AtomicU64 = AtomicU64::new(0);
static PLIB_OPEN_HR: AtomicU32 = AtomicU32::new(0);
static PLIB_OPEN_STATE: AtomicU32 = AtomicU32::new(0); // 0=unopened, 1=loaded, 2=empty, 3=invalidated_fallback, 4=failed
static PLIB_LOAD_MISS_GFX: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_MISS_MESH: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_MISS_COMP: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_MISS_BG: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_MISS_US: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_ERR_NON_EINVARG: AtomicU64 = AtomicU64::new(0);
static PLIB_LOAD_FAIL_BY_HR: OnceLock<Mutex<BTreeMap<u32, u64>>> = OnceLock::new();
static PLIB_OPEN_PATH_STR: OnceLock<String> = OnceLock::new();

#[cold]
fn record_plib_load_miss(
    kind: &'static str,
    is_bg: bool,
    has_loaded_cache: bool,
    disk_key: &[u8; 16],
    err: &windows_core::Error,
    elapsed_us: u64,
) {
    let hr = err.code().0 as u32;
    PLIB_LOAD_MISS_US.fetch_add(elapsed_us, Ordering::Relaxed);
    if is_bg {
        PLIB_LOAD_MISS_BG.fetch_add(1, Ordering::Relaxed);
    } else {
        match kind {
            "mesh" => {
                PLIB_LOAD_MISS_MESH.fetch_add(1, Ordering::Relaxed);
            }
            "comp" => {
                PLIB_LOAD_MISS_COMP.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                PLIB_LOAD_MISS_GFX.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let mtx = PLIB_LOAD_FAIL_BY_HR.get_or_init(|| Mutex::new(BTreeMap::new()));
    *mtx.lock().entry(hr).or_insert(0) += 1;

    let is_unexpected = hr != 0x8007_0057;
    if is_unexpected {
        let n = PLIB_LOAD_ERR_NON_EINVARG.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 {
            safety::log_line(&format!(
                "WARN: NativePipeline Load*Pipeline UNEXPECTED ERROR (#{n}) kind={kind} bg={is_bg} key={} hr={hr:#010x} us={elapsed_us} cache_loaded={has_loaded_cache}: {err:?}",
                hex16(disk_key),
            ));
        }
    } else if has_loaded_cache && !is_bg {
        static CACHE_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
        let n = CACHE_MISS_LOGGED.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || (n % 200) == 0 {
            safety::log_line(&format!(
                "PSO_PLIB_LOAD_MISS (#{n}) kind={kind} key={} hr={hr:#010x} us={elapsed_us} cache_loaded=true",
                hex16(disk_key),
            ));
        }
    }
}

fn format_u32_hr_map(cell: &OnceLock<Mutex<BTreeMap<u32, u64>>>) -> String {
    let Some(mtx) = cell.get() else {
        return "[]".to_string();
    };
    let Some(g) = mtx.try_lock() else {
        return "[locked]".to_string();
    };
    let mut parts = Vec::with_capacity(g.len());
    for (&hr, &cnt) in g.iter() {
        parts.push(format!("{hr:#010x}:{cnt}"));
    }
    format!("[{}]", parts.join(", "))
}

static LAST_DRIVER_CACHE_DELTA: OnceLock<Mutex<String>> = OnceLock::new();

fn refresh_driver_cache_delta() -> String {
    let delta = crate::blackbox::sample_driver_cache_delta_since_boot()
        .unwrap_or_else(|| "<unavailable>".to_string());
    let mtx = LAST_DRIVER_CACHE_DELTA.get_or_init(|| Mutex::new(String::new()));
    *mtx.lock() = delta.clone();
    delta
}

fn cached_driver_cache_delta() -> String {
    let Some(mtx) = LAST_DRIVER_CACHE_DELTA.get() else {
        return "<not_sampled>".to_string();
    };
    match mtx.try_lock() {
        Some(g) if !g.is_empty() => g.clone(),
        Some(_) => "<not_sampled>".to_string(),
        None => "[locked]".to_string(),
    }
}

/// Deadlock-free one-line `PSO_CACHE_AUDIT[...]` summary (atomics + `try_lock` only).
pub fn format_pso_cache_audit(reason: &str) -> String {
    let state = match PLIB_OPEN_STATE.load(Ordering::Relaxed) {
        1 => "loaded",
        2 => "empty",
        3 => "invalidated_fallback",
        4 => "failed",
        _ => "unopened",
    };
    let path = PLIB_OPEN_PATH_STR
        .get()
        .map(String::as_str)
        .unwrap_or("<unopened>");
    let in_mb = PLIB_OPEN_INPUT_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let ld_mb = PLIB_OPEN_LOADED_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let read_ms = PLIB_OPEN_READ_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let open_ms = PLIB_OPEN_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let open_hr = PLIB_OPEN_HR.load(Ordering::Relaxed);

    let fg_hit = FG_DISK_HIT_CALLS.load(Ordering::Relaxed);
    let fg_hit_gfx = FG_DISK_HIT_GFX.load(Ordering::Relaxed);
    let fg_hit_mesh = FG_DISK_HIT_MESH.load(Ordering::Relaxed);
    let fg_hit_comp = FG_DISK_HIT_COMP.load(Ordering::Relaxed);
    let fg_hit_ms = FG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let bg_hit =
        BG_DISK_HIT_PRE_ANCHOR.load(Ordering::Relaxed) + BG_DISK_HIT_POST_ANCHOR.load(Ordering::Relaxed);
    let bg_hit_ms = BG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;

    let miss_gfx = PLIB_LOAD_MISS_GFX.load(Ordering::Relaxed);
    let miss_mesh = PLIB_LOAD_MISS_MESH.load(Ordering::Relaxed);
    let miss_comp = PLIB_LOAD_MISS_COMP.load(Ordering::Relaxed);
    let miss_bg = PLIB_LOAD_MISS_BG.load(Ordering::Relaxed);
    let miss_fg_tot = miss_gfx + miss_mesh + miss_comp;
    let miss_ms = PLIB_LOAD_MISS_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let miss_non_einv = PLIB_LOAD_ERR_NON_EINVARG.load(Ordering::Relaxed);

    let cold_gfx = GFX_COLD_OK.load(Ordering::Relaxed);
    let cold_mesh = MESH_COLD_OK.load(Ordering::Relaxed);
    let cold_comp = COMP_COLD_OK.load(Ordering::Relaxed);
    let cold_tot = cold_gfx + cold_mesh + cold_comp;
    let cold_ms = TOTAL_PSO_COMPILE_US.load(Ordering::Relaxed) as f64 / 1000.0;

    let s_ok = STORE_PSO_OK.load(Ordering::Relaxed);
    let s_dup = STORE_PSO_DUP.load(Ordering::Relaxed);
    let s_err = STORE_PSO_ERR.load(Ordering::Relaxed);

    format!(
        "PSO_CACHE_AUDIT[{reason}]: plib=(state={state}, path='{path}', in={in_mb:.2}M, loaded={ld_mb:.2}M, read_ms={read_ms:.1}, open_ms={open_ms:.1}, open_hr={open_hr:#010x}) | load_hit=(fg={fg_hit}[gfx={fg_hit_gfx},mesh={fg_hit_mesh},comp={fg_hit_comp},{fg_hit_ms:.1}ms], bg={bg_hit}[{bg_hit_ms:.1}ms]) | load_miss=(fg={miss_fg_tot}[gfx={miss_gfx},mesh={miss_mesh},comp={miss_comp}], bg={miss_bg}, sum_ms={miss_ms:.1}, non_einvarg={miss_non_einv}, by_hr={}) | cold_compile=(total={cold_tot}[gfx={cold_gfx},mesh={cold_mesh},comp={cold_comp}], sum_ms={cold_ms:.1}) | store_plib=(ok={s_ok},dup={s_dup},err={s_err}) | driver_cache=[{}]",
        format_u32_hr_map(&PLIB_LOAD_FAIL_BY_HR),
        cached_driver_cache_delta(),
    )
}

/// Deadlock-free per-kind (`gfx` / `mesh` / `comp`) `fg_disk_hit` latency distribution including
/// `>=20ms` share, percentiles, and histogram.
pub fn format_pso_fg_disk_hit_dist(reason: &str) -> String {
    let tot_n = FG_DISK_HIT_CALLS.load(Ordering::Relaxed);
    let tot_ms = FG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let tot_ge20 = FG_DISK_HIT_GFX_STATS.hist[9].load(Ordering::Relaxed)
        + FG_DISK_HIT_MESH_STATS.hist[9].load(Ordering::Relaxed)
        + FG_DISK_HIT_COMP_STATS.hist[9].load(Ordering::Relaxed);
    let tot_pct = if tot_n > 0 {
        (tot_ge20 as f64) * 100.0 / (tot_n as f64)
    } else {
        0.0
    };
    format!(
        "PSO_FG_DISK_HIT_DIST[{reason}]: total=(n={tot_n} sum={tot_ms:.1}ms ge20ms={tot_ge20}[{tot_pct:.1}%]) | {} | {} | {}",
        FG_DISK_HIT_GFX_STATS.format_summary("gfx"),
        FG_DISK_HIT_MESH_STATS.format_summary("mesh"),
        FG_DISK_HIT_COMP_STATS.format_summary("comp"),
    )
}

/// Multi-line lock-free `[PsoCacheAudit]` section for `blackbox_exit-*.txt` (ZERO COM calls).
pub fn format_pso_cache_audit_for_blackbox(reason: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(512);
    let pso_busy = pso_compiling_count();
    let (pso_fg_n, pso_fg_us) = safety::pso_fg_since_present_snapshot();
    let _ = writeln!(out, "  {}", format_pso_cache_audit(reason));
    let _ = writeln!(out, "  {}", format_pso_fg_disk_hit_dist(reason));
    let _ = writeln!(
        out,
        "  pso_busy={pso_busy} since_pres_pso_fg={pso_fg_n}/{:.1}ms | {}",
        pso_fg_us as f64 / 1000.0,
        fg_fresh_pso_summary(),
    );
    out
}

pub fn log_pso_cache_audit(reason: &str) {
    safety::log_line(&format_pso_cache_audit(reason));
    safety::log_line(&format_pso_fg_disk_hit_dist(reason));
}

fn record_fail_hr_iq(is_comp: bool, hr: u32, iq_id: i32) {
    let mtx = if is_comp {
        COMP_FAIL_BY_HR_IQ.get_or_init(|| Mutex::new(BTreeMap::new()))
    } else {
        GFX_FAIL_BY_HR_IQ.get_or_init(|| Mutex::new(BTreeMap::new()))
    };
    *mtx.lock().entry((hr, iq_id)).or_insert(0) += 1;
}

fn format_fail_map(cell: &OnceLock<Mutex<BTreeMap<(u32, i32), u64>>>) -> String {
    let Some(mtx) = cell.get() else {
        return "[]".to_string();
    };
    let g = mtx.lock();
    let mut parts = Vec::with_capacity(g.len());
    for (&(hr, iq_id), &cnt) in g.iter() {
        parts.push(format!("(hr={hr:#010x},iq_id={iq_id}):{cnt}"));
    }
    format!("[{}]", parts.join(", "))
}

static DEBUG_CREATE_PSO_LOCK: Mutex<()> = Mutex::new(());

fn inspect_last_iq_id_and_drain(g: &device::NativeGpu) -> i32 {
    if !g.debug_enabled {
        return -1;
    }
    crate::present::poll_debug_messages_and_last_err_id(false)
}

#[inline]
unsafe fn query_com_refcount(raw: *mut c_void) -> u32 {
    if raw.is_null() {
        return 0;
    }
    let Some(unk) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
        return 0;
    };
    let vt = unk.vtable();
    let _ = unsafe { (vt.AddRef)(raw) };
    unsafe { (vt.Release)(raw) }
}

pub fn log_world_anchor_pso_snapshot() {
    let bg_pre = BG_DISK_HIT_PRE_ANCHOR.load(Ordering::Relaxed);
    let bg_post = BG_DISK_HIT_POST_ANCHOR.load(Ordering::Relaxed);
    let bg_ms = BG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let claimed = BG_CLAIMED_BY_FG.load(Ordering::Relaxed);
    let fg_hit = FG_DISK_HIT_CALLS.load(Ordering::Relaxed);
    let fg_ms = FG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let dedup = DISK_KEY_CROSS_RAGE_DEDUP_HITS.load(Ordering::Relaxed);
    let db_u = DEPTH_BOUNDS_PSOS_UNIQUE.load(Ordering::Relaxed);
    let db_c = DEPTH_BOUNDS_PSO_CALLS.load(Ordering::Relaxed);
    safety::log_line(&format!(
        "PSO_ANCHOR_SNAPSHOT: bg_disk_hit=(pre={bg_pre}, post={bg_post}, total={}, {bg_ms:.1}ms, fg_claimed={claimed}, skipped_loaded={}, yielded_fg={}, parity_ok={}, parity_fail={}) | fg_disk_hit=({fg_hit}, {fg_ms:.1}ms: gfx={} mesh={} comp={}) | fg_cold_ok=(gfx={} mesh={} comp={}) | fg_fail=(gfx={} comp={}) | cross_rage_disk_key_dedup={dedup} | depth_bounds_psos=(unique={db_u}, calls={db_c})",
        bg_pre + bg_post,
        BG_SKIPPED_ALREADY_LOADED.load(Ordering::Relaxed),
        BG_YIELDED_TO_FG.load(Ordering::Relaxed),
        BG_PARITY_OK.load(Ordering::Relaxed),
        BG_PARITY_FAIL.load(Ordering::Relaxed),
        FG_DISK_HIT_GFX.load(Ordering::Relaxed),
        FG_DISK_HIT_MESH.load(Ordering::Relaxed),
        FG_DISK_HIT_COMP.load(Ordering::Relaxed),
        GFX_COLD_OK.load(Ordering::Relaxed),
        MESH_COLD_OK.load(Ordering::Relaxed),
        COMP_COLD_OK.load(Ordering::Relaxed),
        GFX_FAIL_TOTAL.load(Ordering::Relaxed),
        COMP_FAIL_TOTAL.load(Ordering::Relaxed),
    ));
    let _ = refresh_driver_cache_delta();
    log_pso_cache_audit("WORLD_ANCHOR");
    log_hot_prewarm_anchor_snapshot();
    log_pso_ondemand_summary("WORLD_ANCHOR");
    log_topo_audit_summary("WORLD_ANCHOR");
    log_com_refcount_audit("WORLD_ANCHOR");
    flush_target_capture_if_dirty();
}

pub fn log_pso_and_com_exit_summary(reason: &str) {
    // Freeze submissions first on clean exit so background workers & RAGE callers stop touching
    // native caches while we audit and cleanly release `gta6_native`'s own COM holdings.
    safety::freeze_submissions_for_clean_exit();

    let bg_pre = BG_DISK_HIT_PRE_ANCHOR.load(Ordering::Relaxed);
    let bg_post = BG_DISK_HIT_POST_ANCHOR.load(Ordering::Relaxed);
    let bg_ms = BG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let claimed = BG_CLAIMED_BY_FG.load(Ordering::Relaxed);
    let fg_hit = FG_DISK_HIT_CALLS.load(Ordering::Relaxed);
    let fg_ms = FG_DISK_HIT_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let dedup = DISK_KEY_CROSS_RAGE_DEDUP_HITS.load(Ordering::Relaxed);
    let db_u = DEPTH_BOUNDS_PSOS_UNIQUE.load(Ordering::Relaxed);
    let db_c = DEPTH_BOUNDS_PSO_CALLS.load(Ordering::Relaxed);
    safety::log_line(&format!(
        "PSO_EXIT_SUMMARY[{reason}]: bg_disk_hit=(pre={bg_pre}, post={bg_post}, total={}, gfx={}, comp={}, {bg_ms:.1}ms, fg_claimed={claimed}, skipped_loaded={}, yielded_fg={}, miss_skipped={}, parity_ok={}, parity_fail={}) | fg_disk_hit=({fg_hit}, {fg_ms:.1}ms: gfx={} mesh={} comp={}) | fg_cold_ok=(gfx={} mesh={} comp={}) | store_plib=(ok={} dup={} err={}) | fg_fail=(gfx={} {}, comp={} {}) | ram_hits={} cross_rage_disk_key_dedup={dedup} | rts0_prop=(gfx_ok={} gfx_bad={} comp_ok={} comp_bad={}) | depth_bounds_psos=(unique={db_u}, calls={db_c})",
        bg_pre + bg_post,
        BG_DISK_HIT_GFX.load(Ordering::Relaxed),
        BG_DISK_HIT_COMP.load(Ordering::Relaxed),
        BG_SKIPPED_ALREADY_LOADED.load(Ordering::Relaxed),
        BG_YIELDED_TO_FG.load(Ordering::Relaxed),
        BG_DISK_MISS_SKIPPED.load(Ordering::Relaxed),
        BG_PARITY_OK.load(Ordering::Relaxed),
        BG_PARITY_FAIL.load(Ordering::Relaxed),
        FG_DISK_HIT_GFX.load(Ordering::Relaxed),
        FG_DISK_HIT_MESH.load(Ordering::Relaxed),
        FG_DISK_HIT_COMP.load(Ordering::Relaxed),
        GFX_COLD_OK.load(Ordering::Relaxed),
        MESH_COLD_OK.load(Ordering::Relaxed),
        COMP_COLD_OK.load(Ordering::Relaxed),
        STORE_PSO_OK.load(Ordering::Relaxed),
        STORE_PSO_DUP.load(Ordering::Relaxed),
        STORE_PSO_ERR.load(Ordering::Relaxed),
        GFX_FAIL_TOTAL.load(Ordering::Relaxed),
        format_fail_map(&GFX_FAIL_BY_HR_IQ),
        COMP_FAIL_TOTAL.load(Ordering::Relaxed),
        format_fail_map(&COMP_FAIL_BY_HR_IQ),
        TOTAL_PSO_RAM_HITS.load(Ordering::Relaxed),
        RTS0_PROP_GFX_OK.load(Ordering::Relaxed),
        RTS0_PROP_GFX_BAD.load(Ordering::Relaxed),
        RTS0_PROP_COMP_OK.load(Ordering::Relaxed),
        RTS0_PROP_COMP_BAD.load(Ordering::Relaxed),
    ));
    let _ = refresh_driver_cache_delta();
    log_pso_cache_audit(reason);
    log_pso_ondemand_summary(reason);
    log_depth_bounds_draw_summary(reason);
    log_topo_audit_summary(reason);
    flush_and_log_target_capture_summary(reason);
    log_com_refcount_audit(&format!("{reason}:PRE_NATIVE_RELEASE"));
    release_native_pipeline_caches_on_exit(reason);
}

fn log_com_refcount_audit(reason: &str) {
    // 1. Audit ID3D12RootSignature deduplicated by actual COM object pointer (`rs.as_raw()`).
    //    `d3d12core.dll::CreateRootSignature` deduplicates identical/equivalent `RTS0` blobs into
    //    the same COM pointer, so multiple `rts0_cache` slots can alias one COM object.
    struct RsPtrAgg {
        cache_slots: u64,
        handoffs_gfx: u64,
        handoffs_comp: u64,
        first_rts0_idx: u32,
        slot_count_for_sample: u32,
    }
    let mut rs_slots_populated = 0u64;
    let mut rs_naive_sum = 0u64;
    let mut rs_by_ptr: FxHashMap<usize, RsPtrAgg> = FxHashMap::default();
    if let Some(store) = G6PR_STORE.get() {
        let cache_guard = store.rts0_cache.read();
        for (idx, cell) in cache_guard.iter().enumerate() {
            if let Some(Some(rs)) = cell.get() {
                let raw = rs.as_raw() as usize;
                rs_slots_populated += 1;
                let rc = unsafe { query_com_refcount(rs.as_raw()) } as u64;
                rs_naive_sum += rc;
                let hg = store.handoffs_gfx[idx].load(Ordering::Relaxed);
                let hc = store.handoffs_comp[idx].load(Ordering::Relaxed);
                let e = rs_by_ptr.entry(raw).or_insert(RsPtrAgg {
                    cache_slots: 0,
                    handoffs_gfx: 0,
                    handoffs_comp: 0,
                    first_rts0_idx: idx as u32,
                    slot_count_for_sample: 0,
                });
                e.cache_slots += 1;
                e.handoffs_gfx += hg;
                e.handoffs_comp += hc;
                e.slot_count_for_sample += 1;
            }
        }
    }
    let (rage_pipe_cache_rs_total, rage_pipe_cache_by_ptr) = read_rage_pipe_cache_rs_refs();
    let retire_rs_by_ptr: FxHashMap<usize, u64> = DIAG_RETIRE_RS_MAP
        .get()
        .map(|m| m.lock().clone())
        .unwrap_or_default();
    let retire_rs_total = DIAG_RETIRE_RS_TOTAL.load(Ordering::Relaxed);
    let retire_rs_to_zero = DIAG_RETIRE_RS_TO_ZERO.load(Ordering::Relaxed);

    let rs_distinct = rs_by_ptr.len() as u64;
    let rs_aliased_slots = rs_slots_populated.saturating_sub(rs_distinct);
    let mut rs_distinct_live_refs = 0u64;
    let mut rs_mismatch_objs = 0u64;
    let mut rs_mismatch_samples: Vec<String> = Vec::new();
    for (&raw, agg) in &rs_by_ptr {
        let actual = unsafe { query_com_refcount(raw as *mut c_void) } as u64;
        rs_distinct_live_refs += actual;
        let rc_pipe = rage_pipe_cache_by_ptr.get(&raw).copied().unwrap_or(0);
        let rc_ret = retire_rs_by_ptr.get(&raw).copied().unwrap_or(0);
        let expected = agg
            .cache_slots
            .saturating_add(agg.handoffs_gfx)
            .saturating_add(agg.handoffs_comp)
            .saturating_add(rc_pipe)
            .saturating_sub(rc_ret);
        if safety::diag_com_audit_enabled() && actual != expected {
            rs_mismatch_objs += 1;
            if rs_mismatch_samples.len() < 8 {
                rs_mismatch_samples.push(format!(
                    "(ptr={raw:#x} rts0_first={} slots={} actual={actual} expected={expected} [cache={} gfx={} comp={} rage_pcache={} retire_rel={}])",
                    agg.first_rts0_idx,
                    agg.slot_count_for_sample,
                    agg.cache_slots,
                    agg.handoffs_gfx,
                    agg.handoffs_comp,
                    rc_pipe,
                    rc_ret,
                ));
            }
        }
    }
    let rs_handoffs_gfx = RS_HANDOFFS_GFX.load(Ordering::Relaxed);
    let rs_handoffs_comp = RS_HANDOFFS_COMP.load(Ordering::Relaxed);
    let rs_handoffs_total = RS_HANDOFFS_TO_RAGE.load(Ordering::Relaxed);
    let rs_expected_total = rs_slots_populated
        .saturating_add(rs_handoffs_gfx)
        .saturating_add(rs_handoffs_comp)
        .saturating_add(rage_pipe_cache_rs_total)
        .saturating_sub(retire_rs_total);
    let rs_unexplained_diff = rs_distinct_live_refs as i64 - rs_expected_total as i64;

    // 2. Audit ID3D12PipelineState deduplicated by actual COM pointer.
    let mut pso_slots_populated = 0u64;
    let mut pso_by_ptr: FxHashMap<usize, (u64, u64)> = FxHashMap::default();
    if let Some(map_mtx) = PSO_SLOTS.get() {
        if let Some(guard) = map_mtx.try_lock_for(Duration::from_millis(250)) {
            for slot in guard.values() {
                if let Some(Some(pso)) = slot.val.get() {
                    pso_slots_populated += 1;
                    let raw = pso.as_raw() as usize;
                    let ho = slot.handoffs_to_rage.load(Ordering::Relaxed);
                    let e = pso_by_ptr.entry(raw).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += ho;
                }
            }
        }
    }
    let retire_pso_by_ptr: FxHashMap<usize, u64> = DIAG_RETIRE_PSO_MAP
        .get()
        .map(|m| m.lock().clone())
        .unwrap_or_default();
    let retire_pso_total = DIAG_RETIRE_PSO_TOTAL.load(Ordering::Relaxed);
    let retire_pso_to_zero = DIAG_RETIRE_PSO_TO_ZERO.load(Ordering::Relaxed);
    let pso_distinct = pso_by_ptr.len() as u64;
    let mut pso_distinct_live_refs = 0u64;
    let mut pso_mismatch_objs = 0u64;
    for (&raw, &(cache_c, ho_c)) in &pso_by_ptr {
        let actual = unsafe { query_com_refcount(raw as *mut c_void) } as u64;
        pso_distinct_live_refs += actual;
        let ret_c = retire_pso_by_ptr.get(&raw).copied().unwrap_or(0);
        let expected = cache_c.saturating_add(ho_c).saturating_sub(ret_c);
        if safety::diag_com_audit_enabled() && actual != expected {
            pso_mismatch_objs += 1;
        }
    }
    let pso_handoffs = PSO_HANDOFFS_TO_RAGE.load(Ordering::Relaxed);
    let pso_expected_total = pso_slots_populated
        .saturating_add(pso_handoffs)
        .saturating_sub(retire_pso_total);
    let pso_unexplained_diff = pso_distinct_live_refs as i64 - pso_expected_total as i64;

    let plib_live_refs = PSO_DISK_LIB
        .get()
        .and_then(|m| m.try_lock_for(Duration::from_millis(100)))
        .and_then(|g| g.as_ref().map(|pl| unsafe { query_com_refcount(pl.lib.as_raw()) } as u64))
        .unwrap_or(0);

    safety::log_line(&format!(
        "COM_REFCOUNT_AUDIT[{reason}]: rs=(slots={rs_slots_populated}, distinct_com={rs_distinct}, d3d12_aliased_slots={rs_aliased_slots}, naive_slot_sum={rs_naive_sum}, handoffs_total={rs_handoffs_total}[gfx={rs_handoffs_gfx},comp={rs_handoffs_comp}], rage_pcache_refs={rage_pipe_cache_rs_total}, retire_rel={retire_rs_total}[to0={retire_rs_to_zero}], distinct_live_refs={rs_distinct_live_refs}, expected={rs_expected_total}, unexplained_diff={rs_unexplained_diff}, mismatch_objs={rs_mismatch_objs}) | pso=(slots={pso_slots_populated}, distinct_com={pso_distinct}, handoffs={pso_handoffs}, retire_rel={retire_pso_total}[to0={retire_pso_to_zero}], distinct_live_refs={pso_distinct_live_refs}, expected={pso_expected_total}, unexplained_diff={pso_unexplained_diff}, mismatch_objs={pso_mismatch_objs}) | plib_live_refs={plib_live_refs}"
    ));
    for s in rs_mismatch_samples {
        safety::log_line(&format!("COM_RS_MISMATCH[{reason}]: {s}"));
    }
}

/// Cleanly releases ALL `gta6_native`-owned `ID3D12PipelineLibrary1`, `ID3D12PipelineState`, and
/// `ID3D12RootSignature` COM references at clean process exit (NEVER touching RAGE-owned refs).
fn release_native_pipeline_caches_on_exit(reason: &str) {
    let t0 = Instant::now();
    // Wait bounded up to 400ms for BG prewarm, flusher & FG plib loads to observe `is_submission_frozen()`.
    let wait_deadline = Instant::now() + Duration::from_millis(400);
    while (BG_PREWARM_ACTIVE.load(Ordering::Acquire) > 0
        || PSO_FLUSHER_ACTIVE.load(Ordering::Acquire) > 0
        || FG_LOADING_PLIB.load(Ordering::Acquire) > 0)
        && Instant::now() < wait_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let bg_rem = BG_PREWARM_ACTIVE.load(Ordering::Acquire);
    let fl_rem = PSO_FLUSHER_ACTIVE.load(Ordering::Acquire);

    // 1. Release all `ID3D12PipelineState` refs owned by `PSO_SLOTS` first (before `ID3D12PipelineLibrary1`).
    let mut pso_native_released = 0u64;
    let mut pso_destroyed_to_0 = 0u64;
    let mut pso_remaining_for_rage = 0u64;
    let mut pso_sum_rc_after = 0u64;
    let mut pso_skipped_in_flight = 0u64;
    if let Some(map_mtx) = PSO_SLOTS.get() {
        let drained = map_mtx
            .try_lock_for(Duration::from_millis(200))
            .map(|mut g| std::mem::take(&mut *g));
        if let Some(map) = drained {
            for (_, slot) in map {
                match Arc::try_unwrap(slot) {
                    Ok(entry) => {
                        if let Some(Some(pso)) = entry.val.into_inner() {
                            let left = unsafe { release_com_raw_and_rc(pso.into_raw()) };
                            pso_native_released += 1;
                            if left == 0 {
                                pso_destroyed_to_0 += 1;
                            } else {
                                pso_remaining_for_rage += 1;
                                pso_sum_rc_after += left as u64;
                            }
                        }
                    }
                    Err(slot) => {
                        pso_skipped_in_flight += 1;
                        drop(slot);
                    }
                }
            }
        }
    }

    // 1b. Release cold resident on-demand LRU `ID3D12PipelineState` objects & clear blueprints.
    //     Keep PSOs bound within the last `PSO_LRU_MIN_AGE_FRAMES` alive until `TerminateProcess`
    //     so still-recording RAGE render threads on `WATCHDOG_MAX_SECONDS` / `SETTLE_AUTO_EXIT`
    //     never observe `LIVE_PSO_RAW == 0` (which would emit spurious D3D12 `id=1045` after freeze).
    let mut od_pso_released = 0u64;
    let mut od_pso_destroyed_to_0 = 0u64;
    let mut od_pso_kept_active = 0u64;
    if let Some(lru_mtx) = PSO_LRU.get() {
        if let Some(mut lru) = lru_mtx.try_lock_for(Duration::from_millis(200)) {
            let cur_f = crate::present::current_frame() as u32;
            let drained = std::mem::take(&mut lru.entries);
            let mut keep = Vec::new();
            for ent in drained {
                let last_f = LIVE_PSO_LAST_FRAME[ent.bp_id as usize].load(Ordering::Acquire);
                if reason != "WM_DESTROY"
                    && reason != "WINDOW_CLOSED"
                    && cur_f.saturating_sub(last_f) < PSO_LRU_MIN_AGE_FRAMES
                {
                    od_pso_kept_active += 1;
                    keep.push(ent);
                    continue;
                }
                LIVE_PSO_RAW[ent.bp_id as usize].store(0, Ordering::Release);
                let left = unsafe { release_com_raw_and_rc(ent.pso.into_raw()) };
                od_pso_released += 1;
                if left == 0 {
                    od_pso_destroyed_to_0 += 1;
                }
            }
            lru.entries = keep;
            OD_LRU_LIVE.store(lru.entries.len() as u64, Ordering::Relaxed);
        }
    }
    if let Some(store_rw) = OD_STORE.get() {
        if let Some(mut st) = store_rw.try_write_for(Duration::from_millis(200)) {
            st.by_key.clear();
            st.bps.clear();
            st.shader_pool.clear();
            st.layout_pool.clear();
        }
    }

    // 1c. Release any unclaimed pre-registration hot-seed preloaded PSOs BEFORE releasing `plib`.
    let mut dyn_pso_released = 0u64;
    let mut dyn_pso_destroyed_to_0 = 0u64;
    if let Some(dyn_mtx) = PRELOADED_DYN_PSOS.get() {
        if let Some(mut map) = dyn_mtx.try_lock_for(Duration::from_millis(200)) {
            let drained = std::mem::take(&mut *map);
            PRELOADED_DYN_LIVE.store(0, Ordering::Release);
            for (_, ent) in drained {
                let left = unsafe { release_com_raw_and_rc(ent.pso.into_raw()) };
                dyn_pso_released += 1;
                if left == 0 {
                    dyn_pso_destroyed_to_0 += 1;
                }
            }
        }
    }

    // 2. Release `ID3D12PipelineLibrary1` owned solely by `gta6_native` AFTER releasing cold PSOs.
    let (plib_released, plib_rc_after, plib_skipped) = if let Some(mtx) = PSO_DISK_LIB.get() {
        let taken = mtx.try_lock_for(Duration::from_millis(150)).and_then(|mut g| g.take());
        match taken {
            Some(arc_pl) => match Arc::try_unwrap(arc_pl) {
                Ok(pl) => {
                    let raw = pl.lib.into_raw();
                    let left = unsafe { release_com_raw_and_rc(raw) };
                    drop(pl._backing);
                    (1u64, left as i64, 0u64)
                }
                Err(arc_pl) => {
                    drop(arc_pl);
                    (0u64, -1i64, 1u64)
                }
            },
            None => (0u64, -1i64, 0u64),
        }
    } else {
        (0u64, -1i64, 0u64)
    };

    // 3. Release all `ID3D12RootSignature` refs owned by `G6PR_STORE.rts0_cache`.
    let mut rs_slots_released = 0u64;
    let mut rs_last_rc_by_ptr: FxHashMap<usize, u32> = FxHashMap::default();
    if let Some(store) = G6PR_STORE.get() {
        let drained = store
            .rts0_cache
            .try_write_for(Duration::from_millis(200))
            .map(|mut g| std::mem::replace(&mut *g, Vec::new().into_boxed_slice()));
        if let Some(cells) = drained {
            for cell in Vec::from(cells) {
                if let Some(Some(rs)) = cell.into_inner() {
                    let raw = rs.into_raw();
                    let left = unsafe { release_com_raw_and_rc(raw) };
                    rs_slots_released += 1;
                    rs_last_rc_by_ptr.insert(raw as usize, left);
                }
            }
        }
    }
    let rs_distinct_objs = rs_last_rc_by_ptr.len() as u64;
    let rs_destroyed_to_0 = rs_last_rc_by_ptr.values().filter(|&&rc| rc == 0).count() as u64;
    let rs_remaining_objs = rs_last_rc_by_ptr.values().filter(|&&rc| rc > 0).count() as u64;
    let rs_remaining_refs_sum: u64 = rs_last_rc_by_ptr.values().map(|&rc| rc as u64).sum();

    safety::log_line(&format!(
        "COM_NATIVE_RELEASE_AUDIT[{reason}]: elapsed_ms={:.1} workers_rem=(bg={bg_rem},flusher={fl_rem}) | plib=(released={plib_released}, rc_after={plib_rc_after}, skipped={plib_skipped}) | pso=(native_released={pso_native_released}, destroyed_to_0={pso_destroyed_to_0}, remaining_for_rage={pso_remaining_for_rage}, sum_rc_after={pso_sum_rc_after}, skipped_in_flight={pso_skipped_in_flight}, od_released={od_pso_released}, od_destroyed_to_0={od_pso_destroyed_to_0}, od_kept_active={od_pso_kept_active}, dyn_released={dyn_pso_released}, dyn_destroyed_to_0={dyn_pso_destroyed_to_0}) | rs=(native_slots_released={rs_slots_released}, distinct_objs={rs_distinct_objs}, destroyed_to_0={rs_destroyed_to_0}, remaining_for_rage_objs={rs_remaining_objs}, remaining_refs_sum={rs_remaining_refs_sum})",
        t0.elapsed().as_secs_f64() * 1000.0,
    ));
    let post_rel_delta = refresh_driver_cache_delta();
    safety::log_line(&format!(
        "PSO_CACHE_AUDIT[{reason}:POST_RELEASE]: driver_cache=[{post_rel_delta}]"
    ));
}

// =============================================================================
// `G6PR` v1 Loader (mmap of cooked `assets/shaders.rpf` EOF section)
// =============================================================================

struct G6prStore {
    _file: File,
    _mapping: *mut c_void,
    rpf_bytes: &'static [u8],
    view: G6prView<'static>,
    rts0_cache: RwLock<Box<[OnceLock<Option<ID3D12RootSignature>>]>>,
    handoffs_gfx: Box<[AtomicU64]>,
    handoffs_comp: Box<[AtomicU64]>,
}
unsafe impl Send for G6prStore {}
unsafe impl Sync for G6prStore {}

impl Drop for G6prStore {
    fn drop(&mut self) {
        if !self._mapping.is_null() {
            unsafe {
                let _ = CloseHandle(self._mapping);
            }
        }
    }
}

static G6PR_STORE: OnceLock<G6prStore> = OnceLock::new();

fn g6pr_store() -> &'static G6prStore {
    G6PR_STORE.get_or_init(|| {
        let path = shaders::assets_dir().join("shaders.rpf");
        let f = File::open(&path)
            .unwrap_or_else(|e| panic!("G6PR: failed to open {}: {e}", path.display()));
        let len = f
            .metadata()
            .unwrap_or_else(|e| panic!("G6PR: metadata failed for {}: {e}", path.display()))
            .len() as usize;
        const PAGE_READONLY: u32 = 0x02;
        const FILE_MAP_READ: u32 = 0x04;
        let mapping = unsafe {
            CreateFileMappingW(
                f.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        assert!(!mapping.is_null(), "G6PR: CreateFileMappingW failed for {}", path.display());
        let p = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        assert!(!p.is_null(), "G6PR: MapViewOfFile failed for {}", path.display());
        let slice: &'static [u8] = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), len) };
        let view = G6prView::parse_from_rpf(slice)
            .unwrap_or_else(|e| panic!("G6PR: invalid cooked {}: {e}", path.display()));
        let want_wave = shaders::selected_wave();
        assert_eq!(
            view.wave, want_wave,
            "G6PR wave mismatch in {}: got wave={}, adapter requires wave={want_wave}",
            path.display(),
            view.wave
        );
        let rts0_cache = (0..view.num_rts0)
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let handoffs_gfx = (0..view.num_rts0)
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let handoffs_comp = (0..view.num_rts0)
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        safety::log_line(&format!(
            "NativePipeline G6PR loaded {} (wave={}, rts0={}, gfx_progs={}, comp_progs={}, t2_ps={}B)",
            path.display(),
            view.wave,
            view.num_rts0,
            view.num_gfx,
            view.num_comp,
            view.t2_ps().map_or(0, |(b, _)| b.len()),
        ));
        G6prStore {
            _file: f,
            _mapping: mapping,
            rpf_bytes: slice,
            view,
            rts0_cache: RwLock::new(rts0_cache),
            handoffs_gfx,
            handoffs_comp,
        }
    })
}

fn get_or_create_rts0_with_device(
    device: &ID3D12Device,
    rts0_idx: u32,
) -> Option<ID3D12RootSignature> {
    if safety::is_submission_frozen() {
        return None;
    }
    let store = g6pr_store();
    let cache_guard = store.rts0_cache.read();
    let slot = cache_guard.get(rts0_idx as usize)?;
    slot.get_or_init(|| {
        let bytes = store.view.rts0_bytes(rts0_idx)?;
        let rs: ID3D12RootSignature = match unsafe { device.CreateRootSignature(0, bytes) } {
            Ok(rs) => rs,
            Err(e) => {
                safety::log_line(&format!(
                    "FATAL: CreateRootSignature(rts0_idx={rts0_idx}, {}B) failed: {e:?}",
                    bytes.len()
                ));
                return None;
            }
        };
        diag_register_known_rs(rs.as_raw() as usize);
        TOTAL_UNIQUE_ROOT_SIGS.fetch_add(1, Ordering::Relaxed);
        Some(rs)
    })
    .clone()
}

fn get_or_create_rts0(rts0_idx: u32) -> Option<ID3D12RootSignature> {
    let g = device::gpu()?;
    get_or_create_rts0_with_device(&g.device, rts0_idx)
}

/// Pre-creates every `G6PR` `RTS0` root signature strictly sequentially in ascending `0..num_rts0`
/// order right after `D3D12CreateDevice` (before any Present/OSD/T2/RAGE root signature).
/// Ensures deterministic static-sampler hardware slot numbering across `--prewarm-pso`,
/// `--prewarm-selfcheck`, and gameplay processes (essential for Windows NVIDIA cached PSOs).
pub(crate) fn precreate_all_rts0_deterministic(device: &ID3D12Device) {
    let rpf_path = shaders::assets_dir().join("shaders.rpf");
    if !rpf_path.is_file() {
        return;
    }
    let t0 = Instant::now();
    let store = g6pr_store();
    let num = store.view.num_rts0;
    let mut created = 0u32;
    for idx in 0..num {
        if get_or_create_rts0_with_device(device, idx).is_some() {
            created += 1;
        }
    }
    safety::log_line(&format!(
        "RTS0_PRECREATE_DETERMINISTIC: created={created}/{num} elapsed_ms={:.1}",
        t0.elapsed().as_secs_f64() * 1000.0
    ));
}

pub fn g6pr_t2_ps() -> Option<(&'static [u8], [u8; 40])> {
    g6pr_store().view.t2_ps()
}

// =============================================================================
// Direct Program RootSignature Initialization Exports
// =============================================================================

/// Replaces `0x02476e20` (`bool GraphicsProgram::InitRootSignature(GraphicsProgram* self)`).
pub extern "C" fn init_prog_rs_gfx(prog: *mut u8) -> u32 {
    if prog.is_null() || safety::is_submission_frozen() {
        return 0;
    }
    let prog_hash = unsafe { prog.add(0x68).cast::<u64>().read() };
    if prog_hash == 4 {
        let all_null = unsafe {
            (0..5).all(|i| prog.add(0x08 + i * 8).cast::<*const c_void>().read().is_null())
        };
        if all_null {
            unsafe {
                prog.add(0x30 + crate::cmdlist::PC_PROG_SRV_SLOTS_OFF)
                    .write_bytes(0xFF, 6);
                prog.add(0x7c).cast::<u32>().write(0);
                prog.add(0x80).cast::<*mut c_void>().write(std::ptr::null_mut());
            }
            return 1;
        }
    }
    let store = g6pr_store();
    let Some(entry) = store.view.lookup_gfx(prog_hash) else {
        safety::log_line(&format!(
            "FATAL: G6PR missing gfx prog_hash={prog_hash:#018x} (prog={prog:p})"
        ));
        return 0;
    };
    let Some(rs) = get_or_create_rts0(entry.rts0_idx) else {
        return 0;
    };
    RS_HANDOFFS_TO_RAGE.fetch_add(1, Ordering::Relaxed);
    RS_HANDOFFS_GFX.fetch_add(1, Ordering::Relaxed);
    store.handoffs_gfx[entry.rts0_idx as usize].fetch_add(1, Ordering::Relaxed);
    unsafe {
        prog.add(0x30 + crate::cmdlist::PC_PROG_SRV_SLOTS_OFF)
            .copy_from_nonoverlapping(entry.root_srv_slots.as_ptr(), 6);
        prog.add(0x7c)
            .cast::<u32>()
            .write(encode_rts0_tag(entry.rts0_idx));
        prog.add(0x80).cast::<*mut c_void>().write(rs.into_raw());
    }
    1
}

/// Replaces `0x00f9f7a0..0x00f9f7bc` and `0x00f9faa2..0x00f9fafb` inside `0x00f9f650`.
pub extern "C" fn init_prog_rs_comp(prog: *mut u8) -> i32 {
    if prog.is_null() || safety::is_submission_frozen() {
        return E_INVALIDARG;
    }
    let cs_hash = unsafe { prog.add(0x18).cast::<u64>().read() };
    let store = g6pr_store();
    let Some(entry) = store.view.lookup_comp(cs_hash) else {
        safety::log_line(&format!(
            "FATAL: G6PR missing comp cs_hash={cs_hash:#018x} (prog={prog:p})"
        ));
        return E_FAIL;
    };
    let Some(rs) = get_or_create_rts0(entry.rts0_idx) else {
        return E_FAIL;
    };
    RS_HANDOFFS_TO_RAGE.fetch_add(1, Ordering::Relaxed);
    RS_HANDOFFS_COMP.fetch_add(1, Ordering::Relaxed);
    store.handoffs_comp[entry.rts0_idx as usize].fetch_add(1, Ordering::Relaxed);
    unsafe {
        prog.add(0xe8 + crate::cmdlist::PC_PROG_SRV_SLOTS_OFF)
            .copy_from_nonoverlapping(entry.root_srv_slots.as_ptr(), 6);
        prog.add(0xe4)
            .cast::<u32>()
            .write(encode_rts0_tag(entry.rts0_idx));
        prog.add(0x118).cast::<*mut c_void>().write(rs.into_raw());
    }
    S_OK
}

/// Returns `1` iff the active adapter supports `OMSetDepthBounds` / `DepthBoundsTestEnable`.
pub extern "C" fn depth_bounds_supported() -> u32 {
    u32::from(device::gpu().is_some_and(|g| g.caps.depth_bounds_test_supported))
}

// =============================================================================
// Disk Pipeline Library (`v6`) + Single Canonical `disk_key` Concurrency Table
// =============================================================================

struct PsoDiskLibrary {
    _backing: Vec<u8>,
    loaded_bytes: u64,
    has_loaded_cache: bool,
    lib: ID3D12PipelineLibrary1,
    /// `read()` for non-Debug `Load*` (concurrent loads of distinct `wname`s are D3D12-safe;
    /// identical `wname`s are strictly serialized by `PsoSlotEntry::load_lock`), `write()` for
    /// Debug `Load*` and all `StorePipeline`/`Serialize` mutations.
    /// Lock order is strictly `PsoSlotEntry::load_lock` -> `PsoDiskLibrary::lock`.
    lock: RwLock<()>,
    path: PathBuf,
    dirty_count: AtomicU64,
    dirty_compile_ms: AtomicU64,
    flush_requested: AtomicBool,
}
unsafe impl Send for PsoDiskLibrary {}
unsafe impl Sync for PsoDiskLibrary {}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct PsoCacheKey {
    is_comp: bool,
    disk_key: [u8; 16],
}

struct PsoSlotEntry {
    val: OnceLock<Option<ID3D12PipelineState>>,
    /// Per-`disk_key` mutual exclusion covering `Load*Pipeline` / `Create*PipelineState` /
    /// `StorePipeline`. Guarantees that distinct RAGE hashes sharing the same `disk_key` (and
    /// background prewarm threads vs foreground) NEVER concurrently load/create/store the same
    /// `wname`.
    load_lock: Mutex<()>,
    first_rage_hash: AtomicU64,
    loaded_by_bg: AtomicBool,
    fg_claimed: AtomicBool,
    db_counted: AtomicBool,
    handoffs_to_rage: AtomicU64,
}

type PsoSlot = Arc<PsoSlotEntry>;

static PSO_DISK_LIB: OnceLock<Mutex<Option<Arc<PsoDiskLibrary>>>> = OnceLock::new();
static PSO_SLOTS: OnceLock<Mutex<FxHashMap<PsoCacheKey, PsoSlot>>> = OnceLock::new();

#[inline]
fn pso_slot(is_comp: bool, disk_key: [u8; 16], rage_hash: u64) -> PsoSlot {
    let map = PSO_SLOTS.get_or_init(|| Mutex::new(FxHashMap::default()));
    let key = PsoCacheKey { is_comp, disk_key };
    let mut guard = map.lock();
    guard
        .entry(key)
        .or_insert_with(|| {
            Arc::new(PsoSlotEntry {
                val: OnceLock::new(),
                load_lock: Mutex::new(()),
                first_rage_hash: AtomicU64::new(rage_hash),
                loaded_by_bg: AtomicBool::new(false),
                fg_claimed: AtomicBool::new(false),
                db_counted: AtomicBool::new(false),
                handoffs_to_rage: AtomicU64::new(0),
            })
        })
        .clone()
}

enum PlibLoadGuard<'a> {
    Read(#[allow(dead_code)] parking_lot::RwLockReadGuard<'a, ()>),
    Write(#[allow(dead_code)] parking_lot::RwLockWriteGuard<'a, ()>),
}

#[inline]
fn lock_plib_for_load<'a>(pl: &'a PsoDiskLibrary, debug_enabled: bool) -> PlibLoadGuard<'a> {
    if debug_enabled {
        PlibLoadGuard::Write(pl.lock.write())
    } else {
        PlibLoadGuard::Read(pl.lock.read())
    }
}

pub(crate) fn pso_cache_path_for(is_warp: bool, wave: u32) -> PathBuf {
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_cache_{kind}w{wave}_v6.bin"))
}

pub(crate) fn pso_cache_path(is_warp: bool) -> PathBuf {
    pso_cache_path_for(is_warp, shaders::selected_wave())
}

fn pso_hot_keys_path(is_warp: bool) -> PathBuf {
    let wave = shaders::selected_wave();
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_keys_{kind}w{wave}_v6.bin"))
}

fn pso_hot_seed_path(is_warp: bool) -> PathBuf {
    let wave = shaders::selected_wave();
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_seed_{kind}w{wave}_v6.bin"))
}

fn pso_hot_seed_descs_path(is_warp: bool) -> PathBuf {
    let wave = shaders::selected_wave();
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_seed_descs_{kind}w{wave}_v6.bin"))
}

fn pso_hot_descs_path(is_warp: bool) -> PathBuf {
    let wave = shaders::selected_wave();
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_descs_{kind}w{wave}_v6.bin"))
}

pub(crate) const HOT_KEYS_V2_MAGIC: &[u8; 8] = b"G6HK0002";
pub(crate) const MAX_PERSISTED_HOT_KEYS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HotKeysLoadStatus {
    Empty,
    LoadedV2,
    LoadedLegacy,
    ResetFingerprintMismatch { old_hash: u64, dropped: usize },
    ResetLegacyBloated { dropped: usize },
}

#[inline]
pub(crate) fn current_g6pr_hash() -> u64 {
    G6PR_STORE.get().map_or(0, |s| s.view.section_hash_lo)
}

/// Parses either a versioned `G6HK0002` hot-key file (`8B magic + 8B g6pr_hash + N*16B keys`)
/// or a legacy unversioned `N*16B` key file.
///
/// - Versioned files with a mismatched `g6pr_hash` (when `expected_g6pr_hash != 0`) are reset so
///   post-upgrade stale keys never crowd out or poison the new shader build.
/// - Legacy unversioned files exceeding `max_keys` (pre-ondemand 4.5k..82k bloated dumps) are
///   reset instead of silently poisoning all future sessions.
pub(crate) fn parse_hot_pso_keys_bytes(
    bytes: &[u8],
    expected_g6pr_hash: u64,
    max_keys: usize,
) -> (Vec<[u8; 16]>, HotKeysLoadStatus) {
    if bytes.len() >= 16 && &bytes[0..8] == HOT_KEYS_V2_MAGIC && (bytes.len() % 16) == 0 {
        let saved_hash = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let payload = &bytes[16..];
        let count = payload.len() / 16;
        if expected_g6pr_hash != 0 && saved_hash != expected_g6pr_hash {
            return (
                Vec::new(),
                HotKeysLoadStatus::ResetFingerprintMismatch {
                    old_hash: saved_hash,
                    dropped: count,
                },
            );
        }
        if count == 0 {
            return (Vec::new(), HotKeysLoadStatus::LoadedV2);
        }
        // Keep newest tail if file exceeds `max_keys`.
        let skip = count.saturating_sub(max_keys);
        let mut seen = FxHashSet::default();
        let mut out = Vec::with_capacity(count.min(max_keys));
        for chunk in payload[skip * 16..].chunks_exact(16) {
            let mut k = [0u8; 16];
            k.copy_from_slice(chunk);
            if seen.insert(k) {
                out.push(k);
            }
        }
        return (out, HotKeysLoadStatus::LoadedV2);
    }

    let count = bytes.len() / 16;
    if count == 0 {
        return (Vec::new(), HotKeysLoadStatus::Empty);
    }
    if count > max_keys {
        return (
            Vec::new(),
            HotKeysLoadStatus::ResetLegacyBloated { dropped: count },
        );
    }
    let mut seen = FxHashSet::default();
    let mut out = Vec::with_capacity(count);
    for chunk in bytes.chunks_exact(16) {
        let mut k = [0u8; 16];
        k.copy_from_slice(chunk);
        if seen.insert(k) {
            out.push(k);
        }
    }
    (out, HotKeysLoadStatus::LoadedLegacy)
}

/// Encodes up to `MAX_PERSISTED_HOT_KEYS` keys (newest tail kept if truncated) into `G6HK0002`.
pub(crate) fn encode_hot_pso_keys_bytes(g6pr_hash: u64, keys: &[[u8; 16]]) -> Vec<u8> {
    let skip = keys.len().saturating_sub(MAX_PERSISTED_HOT_KEYS);
    let slice = &keys[skip..];
    let mut out = Vec::with_capacity(16 + slice.len() * 16);
    out.extend_from_slice(HOT_KEYS_V2_MAGIC);
    out.extend_from_slice(&g6pr_hash.to_le_bytes());
    for k in slice {
        out.extend_from_slice(k);
    }
    out
}

struct HotPsoKeys {
    path: PathBuf,
    g6pr_hash: u64,
    order: std::collections::VecDeque<[u8; 16]>,
    keys: FxHashSet<[u8; 16]>,
    dirty: bool,
    last_flush: Instant,
}

static HOT_PSO_KEYS: OnceLock<RwLock<HotPsoKeys>> = OnceLock::new();

fn hot_pso_keys() -> &'static RwLock<HotPsoKeys> {
    HOT_PSO_KEYS.get_or_init(|| {
        let is_warp = device::gpu().is_some_and(|g| g.caps.is_warp);
        let path = pso_hot_keys_path(is_warp);
        let cur_hash = current_g6pr_hash();
        let mut order = std::collections::VecDeque::new();
        let mut keys = FxHashSet::default();
        let mut dirty = false;
        if let Ok(bytes) = std::fs::read(&path) {
            let (parsed, status) =
                parse_hot_pso_keys_bytes(&bytes, cur_hash, MAX_PERSISTED_HOT_KEYS);
            match status {
                HotKeysLoadStatus::ResetFingerprintMismatch { old_hash, dropped } => {
                    safety::log_line(&format!(
                        "NativePipeline Hot PSO Keys v6 reset: shaders.rpf fingerprint changed ({old_hash:#018x} -> {cur_hash:#018x}), dropped {dropped} stale keys"
                    ));
                    dirty = true;
                }
                HotKeysLoadStatus::ResetLegacyBloated { dropped } => {
                    safety::log_line(&format!(
                        "NativePipeline Hot PSO Keys v6 reset: legacy bloated file ({dropped} > {MAX_PERSISTED_HOT_KEYS} keys) cleared for bounded G6HK0002"
                    ));
                    dirty = true;
                }
                HotKeysLoadStatus::LoadedLegacy => {
                    for k in parsed {
                        if keys.insert(k) {
                            order.push_back(k);
                        }
                    }
                    // Upgrade clean legacy file to versioned G6HK0002 on next flush.
                    dirty = cur_hash != 0;
                }
                HotKeysLoadStatus::LoadedV2 => {
                    for k in parsed {
                        if keys.insert(k) {
                            order.push_back(k);
                        }
                    }
                }
                HotKeysLoadStatus::Empty => {}
            }
        }
        RwLock::new(HotPsoKeys {
            path,
            g6pr_hash: cur_hash,
            order,
            keys,
            dirty,
            last_flush: Instant::now() - Duration::from_secs(10),
        })
    })
}

#[inline]
fn record_hot_pso_key(key: [u8; 16]) {
    if device::gpu().is_none_or(|g| g.caps.is_warp) {
        return;
    }
    let lock = hot_pso_keys();
    if lock.read().keys.contains(&key) {
        return;
    }
    let mut w = lock.write();
    if w.keys.contains(&key) {
        return;
    }
    while w.order.len() >= MAX_PERSISTED_HOT_KEYS {
        if let Some(old) = w.order.pop_front() {
            w.keys.remove(&old);
        }
    }
    if w.keys.insert(key) {
        w.order.push_back(key);
        if w.g6pr_hash == 0 {
            w.g6pr_hash = current_g6pr_hash();
        }
        w.dirty = true;
    }
}

fn flush_hot_pso_keys_if_dirty(force: bool) {
    let Some(lock) = HOT_PSO_KEYS.get() else {
        return;
    };
    let (path, buf, count) = {
        let Some(mut w) = lock.try_write_for(Duration::from_millis(100)) else {
            return;
        };
        if !w.dirty {
            return;
        }
        if !force && w.last_flush.elapsed() < Duration::from_secs(3) {
            return;
        }
        w.dirty = false;
        w.last_flush = Instant::now();
        if w.g6pr_hash == 0 {
            w.g6pr_hash = current_g6pr_hash();
        }
        let ordered: Vec<[u8; 16]> = w.order.iter().copied().collect();
        let out = encode_hot_pso_keys_bytes(w.g6pr_hash, &ordered);
        (w.path.clone(), out, ordered.len())
    };
    let tmp = path.with_extension("bin.tmp");
    if std::fs::write(&tmp, &buf).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        safety::log_line(&format!(
            "NativePipeline Hot PSO Keys v6 flushed: {count} keys ({} bytes, G6HK0002)",
            buf.len()
        ));
    }
}

// =============================================================================
// Active-Set PC Stream Blueprints (`G6HD` v1) & Tier-3 Background Prewarm Pool
// =============================================================================

#[derive(Clone, PartialEq, Eq, Hash)]
struct HotInputElem {
    semantic_name: Vec<u8>,
    semantic_index: u32,
    format: u32,
    input_slot: u32,
    aligned_byte_offset: u32,
    input_slot_class: i32,
    instance_data_step_rate: u32,
}

#[derive(Clone)]
struct HotDescEntry {
    is_comp: bool,
    disk_key: [u8; 16],
    rts0_idx: u32,
    cs_shader_idx: u32,
    rs_ptr_off: u16,
    zeroed_stream: Vec<u8>,
    stage_refs: Vec<(u16, u32)>,
    layout_ptr_off: u16,
    layout_idx: u32,
}

struct HotDescBundle {
    shaders: Vec<([u8; 16], Vec<u8>)>,
    layouts: Vec<Vec<HotInputElem>>,
    descs: Vec<HotDescEntry>,
}

struct HotDescRuntimeLayout {
    _names: Vec<CString>,
    descs: Vec<D3D12_INPUT_ELEMENT_DESC>,
}
unsafe impl Send for HotDescRuntimeLayout {}
unsafe impl Sync for HotDescRuntimeLayout {}

impl HotDescBundle {
    fn encode_compressed(&self) -> Option<Vec<u8>> {
        let mut raw = Vec::with_capacity(1024 * 1024);
        raw.extend_from_slice(G6HD_MAGIC);
        raw.extend_from_slice(&G6HD_VERSION.to_le_bytes());
        raw.extend_from_slice(&(self.shaders.len() as u32).to_le_bytes());
        raw.extend_from_slice(&(self.layouts.len() as u32).to_le_bytes());
        raw.extend_from_slice(&(self.descs.len() as u32).to_le_bytes());
        for (h, bytes) in &self.shaders {
            raw.extend_from_slice(h);
            raw.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            raw.extend_from_slice(bytes);
        }
        for lay in &self.layouts {
            raw.extend_from_slice(&(lay.len() as u32).to_le_bytes());
            for e in lay {
                raw.extend_from_slice(&(e.semantic_name.len() as u16).to_le_bytes());
                raw.extend_from_slice(&e.semantic_name);
                raw.extend_from_slice(&e.semantic_index.to_le_bytes());
                raw.extend_from_slice(&e.format.to_le_bytes());
                raw.extend_from_slice(&e.input_slot.to_le_bytes());
                raw.extend_from_slice(&e.aligned_byte_offset.to_le_bytes());
                raw.extend_from_slice(&e.input_slot_class.to_le_bytes());
                raw.extend_from_slice(&e.instance_data_step_rate.to_le_bytes());
            }
        }
        for d in &self.descs {
            raw.push(u8::from(d.is_comp));
            raw.extend_from_slice(&d.disk_key);
            raw.extend_from_slice(&d.rts0_idx.to_le_bytes());
            if d.is_comp {
                raw.extend_from_slice(&d.cs_shader_idx.to_le_bytes());
            } else {
                raw.extend_from_slice(&d.rs_ptr_off.to_le_bytes());
                raw.extend_from_slice(&(d.zeroed_stream.len() as u16).to_le_bytes());
                raw.extend_from_slice(&d.zeroed_stream);
                raw.push(d.stage_refs.len() as u8);
                for &(off, si) in &d.stage_refs {
                    raw.extend_from_slice(&off.to_le_bytes());
                    raw.extend_from_slice(&si.to_le_bytes());
                }
                raw.extend_from_slice(&d.layout_ptr_off.to_le_bytes());
                raw.extend_from_slice(&d.layout_idx.to_le_bytes());
            }
        }

        let bound = zlib_rs::compress_bound(raw.len());
        let mut out = vec![0u8; 8 + bound];
        out[0..4].copy_from_slice(b"G6HZ");
        out[4..8].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        let cfg = zlib_rs::DeflateConfig {
            window_bits: 15,
            ..zlib_rs::DeflateConfig::new(1)
        };
        let (comp, rc) = zlib_rs::compress_slice(&mut out[8..], &raw, cfg);
        if rc != zlib_rs::ReturnCode::Ok {
            return None;
        }
        let total = 8 + comp.len();
        out.truncate(total);
        Some(out)
    }

    fn decode_compressed(file_bytes: &[u8]) -> Option<Self> {
        if file_bytes.len() < 12 || &file_bytes[0..4] != b"G6HZ" {
            return None;
        }
        let unp_len = u32::from_le_bytes(file_bytes[4..8].try_into().ok()?) as usize;
        if unp_len < 20 || unp_len > 512 * 1024 * 1024 {
            return None;
        }
        let mut raw = vec![0u8; unp_len];
        let cfg = zlib_rs::InflateConfig { window_bits: 15 };
        let (slice, rc) = zlib_rs::decompress_slice(&mut raw, &file_bytes[8..], cfg);
        if rc != zlib_rs::ReturnCode::Ok || slice.len() != unp_len {
            return None;
        }
        let mut p = 0usize;
        let read_u8 = |p: &mut usize| -> Option<u8> {
            let v = *raw.get(*p)?;
            *p += 1;
            Some(v)
        };
        let read_u16 = |p: &mut usize| -> Option<u16> {
            let s = raw.get(*p..*p + 2)?;
            *p += 2;
            Some(u16::from_le_bytes(s.try_into().ok()?))
        };
        let read_u32 = |p: &mut usize| -> Option<u32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(u32::from_le_bytes(s.try_into().ok()?))
        };
        let read_i32 = |p: &mut usize| -> Option<i32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(i32::from_le_bytes(s.try_into().ok()?))
        };

        if raw.get(0..4)? != G6HD_MAGIC {
            return None;
        }
        p = 4;
        if read_u32(&mut p)? != G6HD_VERSION {
            return None;
        }
        let n_sh = read_u32(&mut p)? as usize;
        let n_lay = read_u32(&mut p)? as usize;
        let n_desc = read_u32(&mut p)? as usize;

        let mut shaders = Vec::with_capacity(n_sh);
        for _ in 0..n_sh {
            let h: [u8; 16] = raw.get(p..p + 16)?.try_into().ok()?;
            p += 16;
            let len = read_u32(&mut p)? as usize;
            let b = raw.get(p..p + len)?.to_vec();
            p += len;
            shaders.push((h, b));
        }
        let mut layouts = Vec::with_capacity(n_lay);
        for _ in 0..n_lay {
            let ne = read_u32(&mut p)? as usize;
            let mut elems = Vec::with_capacity(ne);
            for _ in 0..ne {
                let sl = read_u16(&mut p)? as usize;
                let sem = raw.get(p..p + sl)?.to_vec();
                p += sl;
                elems.push(HotInputElem {
                    semantic_name: sem,
                    semantic_index: read_u32(&mut p)?,
                    format: read_u32(&mut p)?,
                    input_slot: read_u32(&mut p)?,
                    aligned_byte_offset: read_u32(&mut p)?,
                    input_slot_class: read_i32(&mut p)?,
                    instance_data_step_rate: read_u32(&mut p)?,
                });
            }
            layouts.push(elems);
        }
        let mut descs = Vec::with_capacity(n_desc);
        for _ in 0..n_desc {
            let is_comp = read_u8(&mut p)? != 0;
            let disk_key: [u8; 16] = raw.get(p..p + 16)?.try_into().ok()?;
            p += 16;
            let rts0_idx = read_u32(&mut p)?;
            if is_comp {
                let cs_shader_idx = read_u32(&mut p)?;
                descs.push(HotDescEntry {
                    is_comp: true,
                    disk_key,
                    rts0_idx,
                    cs_shader_idx,
                    rs_ptr_off: 0,
                    zeroed_stream: Vec::new(),
                    stage_refs: Vec::new(),
                    layout_ptr_off: u16::MAX,
                    layout_idx: u32::MAX,
                });
            } else {
                let rs_ptr_off = read_u16(&mut p)?;
                let slen = read_u16(&mut p)? as usize;
                let z = raw.get(p..p + slen)?.to_vec();
                p += slen;
                let nsr = read_u8(&mut p)? as usize;
                let mut stage_refs = Vec::with_capacity(nsr);
                for _ in 0..nsr {
                    stage_refs.push((read_u16(&mut p)?, read_u32(&mut p)?));
                }
                let layout_ptr_off = read_u16(&mut p)?;
                let layout_idx = read_u32(&mut p)?;
                descs.push(HotDescEntry {
                    is_comp: false,
                    disk_key,
                    rts0_idx,
                    cs_shader_idx: u32::MAX,
                    rs_ptr_off,
                    zeroed_stream: z,
                    stage_refs,
                    layout_ptr_off,
                    layout_idx,
                });
            }
        }
        Some(Self {
            shaders,
            layouts,
            descs,
        })
    }

    fn build_runtime_layouts(&self) -> Vec<HotDescRuntimeLayout> {
        self.layouts
            .iter()
            .map(|lay| {
                let names: Vec<CString> = lay
                    .iter()
                    .map(|e| CString::new(e.semantic_name.as_slice()).unwrap_or_default())
                    .collect();
                let descs: Vec<D3D12_INPUT_ELEMENT_DESC> = lay
                    .iter()
                    .zip(names.iter())
                    .map(|(e, nm)| D3D12_INPUT_ELEMENT_DESC {
                        SemanticName: PCSTR(nm.as_ptr().cast()),
                        SemanticIndex: e.semantic_index,
                        Format: DXGI_FORMAT(e.format as i32),
                        InputSlot: e.input_slot,
                        AlignedByteOffset: e.aligned_byte_offset,
                        InputSlotClass: D3D12_INPUT_CLASSIFICATION(e.input_slot_class),
                        InstanceDataStepRate: e.instance_data_step_rate,
                    })
                    .collect();
                HotDescRuntimeLayout {
                    _names: names,
                    descs,
                }
            })
            .collect()
    }
}

const MAX_HOT_DESC_SHADER_BYTES: usize = 32 * 1024 * 1024;

struct HotDescRecorder {
    path: PathBuf,
    known_keys: FxHashSet<PsoCacheKey>,
    known_shader_hashes: FxHashSet<[u8; 16]>,
    known_shader_bytes: usize,
    pending_shaders: Vec<([u8; 16], Vec<u8>)>,
    pending_shader_map: FxHashMap<[u8; 16], u32>,
    pending_layouts: Vec<Vec<HotInputElem>>,
    pending_layout_map: FxHashMap<Vec<HotInputElem>, u32>,
    pending_descs: Vec<HotDescEntry>,
    last_add: Instant,
}

impl HotDescRecorder {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            known_keys: FxHashSet::default(),
            known_shader_hashes: FxHashSet::default(),
            known_shader_bytes: 0,
            pending_shaders: Vec::new(),
            pending_shader_map: FxHashMap::default(),
            pending_layouts: Vec::new(),
            pending_layout_map: FxHashMap::default(),
            pending_descs: Vec::new(),
            last_add: Instant::now(),
        }
    }

    fn intern_shader(&mut self, dxil: &[u8]) -> u32 {
        let h: [u8; 16] = blake3::hash(dxil).as_bytes()[0..16].try_into().unwrap();
        if let Some(&id) = self.pending_shader_map.get(&h) {
            return id;
        }
        if self.known_shader_hashes.insert(h) {
            self.known_shader_bytes = self.known_shader_bytes.saturating_add(dxil.len());
        }
        let id = self.pending_shaders.len() as u32;
        self.pending_shaders.push((h, dxil.to_vec()));
        self.pending_shader_map.insert(h, id);
        id
    }

    fn intern_layout(&mut self, elems: Vec<HotInputElem>) -> u32 {
        if let Some(&id) = self.pending_layout_map.get(&elems) {
            return id;
        }
        let id = self.pending_layouts.len() as u32;
        self.pending_layout_map.insert(elems.clone(), id);
        self.pending_layouts.push(elems);
        id
    }

    fn take_pending_bundle(&mut self) -> Option<(PathBuf, HotDescBundle)> {
        if self.pending_descs.is_empty() {
            return None;
        }
        let bundle = HotDescBundle {
            shaders: std::mem::take(&mut self.pending_shaders),
            layouts: std::mem::take(&mut self.pending_layouts),
            descs: std::mem::take(&mut self.pending_descs),
        };
        self.pending_shader_map.clear();
        self.pending_layout_map.clear();
        Some((self.path.clone(), bundle))
    }
}

static HOT_DESC_RECORDER: OnceLock<Mutex<HotDescRecorder>> = OnceLock::new();

fn hot_desc_recorder() -> &'static Mutex<HotDescRecorder> {
    HOT_DESC_RECORDER.get_or_init(|| {
        let is_warp = device::gpu().is_some_and(|g| g.caps.is_warp);
        Mutex::new(HotDescRecorder::new(pso_hot_descs_path(is_warp)))
    })
}

fn seed_known_desc_state(bundle: &HotDescBundle) {
    let mut rec = hot_desc_recorder().lock();
    for d in &bundle.descs {
        rec.known_keys.insert(PsoCacheKey {
            is_comp: d.is_comp,
            disk_key: d.disk_key,
        });
    }
    for (h, bytes) in &bundle.shaders {
        if rec.known_shader_hashes.insert(*h) {
            rec.known_shader_bytes = rec.known_shader_bytes.saturating_add(bytes.len());
        }
    }
}

fn capture_gfx_hot_desc(disk_key: [u8; 16], rts0_idx: u32, stream_bytes: &[u8]) {
    if !safety::pso_bg_prewarm_enabled() || device::gpu().is_none_or(|g| g.caps.is_warp) {
        return;
    }
    let key = PsoCacheKey {
        is_comp: false,
        disk_key,
    };
    {
        let rec = hot_desc_recorder().lock();
        if rec.known_keys.contains(&key) {
            return;
        }
    }
    let Some(bp) = pso_stream_key::extract_stream_blueprint(stream_bytes) else {
        return;
    };
    let mut layout_elems: Option<Vec<HotInputElem>> = None;
    if let (Some(_), true) = (bp.input_layout_ptr_off, !bp.input_elems_ptr.is_null() && bp.input_elems_cnt > 0) {
        let cnt = bp.input_elems_cnt as usize;
        let mut elems = Vec::with_capacity(cnt);
        for i in 0..cnt {
            let e = unsafe { std::slice::from_raw_parts(bp.input_elems_ptr.add(i * 32), 32) };
            let name_ptr = u64::from_le_bytes(e[0..8].try_into().unwrap()) as *const i8;
            let sem = if !name_ptr.is_null() {
                unsafe { CStr::from_ptr(name_ptr) }.to_bytes().to_vec()
            } else {
                Vec::new()
            };
            elems.push(HotInputElem {
                semantic_name: sem,
                semantic_index: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                format: u32::from_le_bytes(e[12..16].try_into().unwrap()),
                input_slot: u32::from_le_bytes(e[16..20].try_into().unwrap()),
                aligned_byte_offset: u32::from_le_bytes(e[20..24].try_into().unwrap()),
                input_slot_class: i32::from_le_bytes(e[24..28].try_into().unwrap()),
                instance_data_step_rate: u32::from_le_bytes(e[28..32].try_into().unwrap()),
            });
        }
        layout_elems = Some(elems);
    }

    let mut rec = hot_desc_recorder().lock();
    if rec.known_keys.contains(&key) {
        return;
    }
    // Check bounded shader pool budget so `pso_hot_descs` stays compact (~6-12 MiB on disk).
    let mut extra_sh_bytes = 0usize;
    let mut stage_slices: Vec<(u16, &[u8], [u8; 16])> = Vec::with_capacity(bp.stage_ptrs.len());
    for (off, ptr, len) in bp.stage_ptrs {
        let dxil = unsafe { std::slice::from_raw_parts(ptr, len) };
        let h: [u8; 16] = blake3::hash(dxil).as_bytes()[0..16].try_into().unwrap();
        if !rec.known_shader_hashes.contains(&h) && !stage_slices.iter().any(|x| x.2 == h) {
            extra_sh_bytes = extra_sh_bytes.saturating_add(dxil.len());
        }
        stage_slices.push((off, dxil, h));
    }
    if rec.known_shader_bytes.saturating_add(extra_sh_bytes) > MAX_HOT_DESC_SHADER_BYTES {
        return;
    }
    rec.known_keys.insert(key);
    let mut stage_refs = Vec::with_capacity(stage_slices.len());
    for (off, dxil, _) in stage_slices {
        let sid = rec.intern_shader(dxil);
        stage_refs.push((off, sid));
    }
    let (layout_ptr_off, layout_idx) = match (bp.input_layout_ptr_off, layout_elems) {
        (Some(off), Some(elems)) => (off, rec.intern_layout(elems)),
        _ => (u16::MAX, u32::MAX),
    };
    rec.pending_descs.push(HotDescEntry {
        is_comp: false,
        disk_key,
        rts0_idx,
        cs_shader_idx: u32::MAX,
        rs_ptr_off: bp.root_sig_ptr_off,
        zeroed_stream: bp.zeroed_stream,
        stage_refs,
        layout_ptr_off,
        layout_idx,
    });
    rec.last_add = Instant::now();
}

fn capture_comp_hot_desc(disk_key: [u8; 16], rts0_idx: u32, cs_bytes: &[u8]) {
    if !safety::pso_bg_prewarm_enabled() || device::gpu().is_none_or(|g| g.caps.is_warp) {
        return;
    }
    let key = PsoCacheKey {
        is_comp: true,
        disk_key,
    };
    {
        let rec = hot_desc_recorder().lock();
        if rec.known_keys.contains(&key) {
            return;
        }
    }
    let mut rec = hot_desc_recorder().lock();
    if rec.known_keys.contains(&key) {
        return;
    }
    let ch: [u8; 16] = blake3::hash(cs_bytes).as_bytes()[0..16].try_into().unwrap();
    let extra_sh_bytes = if rec.known_shader_hashes.contains(&ch) {
        0
    } else {
        cs_bytes.len()
    };
    if rec.known_shader_bytes.saturating_add(extra_sh_bytes) > MAX_HOT_DESC_SHADER_BYTES {
        return;
    }
    rec.known_keys.insert(key);
    let cs_shader_idx = rec.intern_shader(cs_bytes);
    rec.pending_descs.push(HotDescEntry {
        is_comp: true,
        disk_key,
        rts0_idx,
        cs_shader_idx,
        rs_ptr_off: 0,
        zeroed_stream: Vec::new(),
        stage_refs: Vec::new(),
        layout_ptr_off: u16::MAX,
        layout_idx: u32::MAX,
    });
    rec.last_add = Instant::now();
}

fn merge_bundles(mut base: HotDescBundle, add: HotDescBundle) -> HotDescBundle {
    let mut sh_map: FxHashMap<[u8; 16], u32> = FxHashMap::default();
    for (i, (h, _)) in base.shaders.iter().enumerate() {
        sh_map.insert(*h, i as u32);
    }
    let mut sh_remap = vec![0u32; add.shaders.len()];
    for (i, (h, bytes)) in add.shaders.into_iter().enumerate() {
        let id = *sh_map.entry(h).or_insert_with(|| {
            let nid = base.shaders.len() as u32;
            base.shaders.push((h, bytes));
            nid
        });
        sh_remap[i] = id;
    }
    let mut lay_map: FxHashMap<Vec<HotInputElem>, u32> = FxHashMap::default();
    for (i, l) in base.layouts.iter().enumerate() {
        lay_map.insert(l.clone(), i as u32);
    }
    let mut lay_remap = vec![0u32; add.layouts.len()];
    for (i, l) in add.layouts.into_iter().enumerate() {
        let id = *lay_map.entry(l.clone()).or_insert_with(|| {
            let nid = base.layouts.len() as u32;
            base.layouts.push(l);
            nid
        });
        lay_remap[i] = id;
    }
    let mut seen: FxHashSet<PsoCacheKey> = base
        .descs
        .iter()
        .map(|d| PsoCacheKey {
            is_comp: d.is_comp,
            disk_key: d.disk_key,
        })
        .collect();
    for mut d in add.descs {
        let k = PsoCacheKey {
            is_comp: d.is_comp,
            disk_key: d.disk_key,
        };
        if !seen.insert(k) {
            continue;
        }
        if d.is_comp {
            d.cs_shader_idx = sh_remap[d.cs_shader_idx as usize];
        } else {
            for (_, si) in &mut d.stage_refs {
                *si = sh_remap[*si as usize];
            }
            if d.layout_idx != u32::MAX {
                d.layout_idx = lay_remap[d.layout_idx as usize];
            }
        }
        base.descs.push(d);
    }
    base
}

fn flush_hot_pso_descs_if_dirty(force: bool) {
    let Some(mtx) = HOT_DESC_RECORDER.get() else {
        return;
    };
    let taken = {
        let Some(mut rec) = mtx.try_lock_for(Duration::from_millis(100)) else {
            return;
        };
        if rec.pending_descs.is_empty() {
            return;
        }
        if !force && rec.pending_descs.len() < 4096 && rec.last_add.elapsed() < Duration::from_secs(3) {
            return;
        }
        rec.take_pending_bundle()
    };
    let Some((path, pending)) = taken else {
        return;
    };
    let merged = if let Ok(existing_bytes) = std::fs::read(&path) {
        if let Some(existing) = HotDescBundle::decode_compressed(&existing_bytes) {
            merge_bundles(existing, pending)
        } else {
            safety::log_line(&format!(
                "WARN: NativePipeline Hot PSO Descs v6: refusing to overwrite undecodable existing {}",
                path.display()
            ));
            return;
        }
    } else {
        pending
    };
    let n_desc = merged.descs.len();
    let n_sh = merged.shaders.len();
    let n_lay = merged.layouts.len();
    if let Some(encoded) = merged.encode_compressed() {
        let tmp = path.with_extension("bin.tmp");
        if std::fs::write(&tmp, &encoded).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            safety::log_line(&format!(
                "NativePipeline Hot PSO Descs v6 flushed: {} ({:.2} MiB, descs={n_desc}, shaders={n_sh}, layouts={n_lay})",
                path.display(),
                encoded.len() as f64 / (1024.0 * 1024.0),
            ));
        }
    }
}

fn rehydrate_gfx_stream_bytes(
    entry: &HotDescEntry,
    rs_raw: usize,
    shaders: &[([u8; 16], Vec<u8>)],
    layouts: &[HotDescRuntimeLayout],
) -> Option<Vec<u8>> {
    let mut buf = entry.zeroed_stream.clone();
    let rs_off = entry.rs_ptr_off as usize;
    if rs_off + 8 > buf.len() {
        return None;
    }
    buf[rs_off..rs_off + 8].copy_from_slice(&(rs_raw as u64).to_le_bytes());
    for &(off, si) in &entry.stage_refs {
        let off = off as usize;
        let (_, dxil) = shaders.get(si as usize)?;
        if off + 16 > buf.len() {
            return None;
        }
        let ptr = dxil.as_ptr() as u64;
        buf[off..off + 8].copy_from_slice(&ptr.to_le_bytes());
    }
    if entry.layout_ptr_off != u16::MAX && entry.layout_idx != u32::MAX {
        let loff = entry.layout_ptr_off as usize;
        let lay = layouts.get(entry.layout_idx as usize)?;
        if loff + 8 > buf.len() {
            return None;
        }
        let ptr = if lay.descs.is_empty() {
            0u64
        } else {
            lay.descs.as_ptr() as u64
        };
        buf[loff..loff + 8].copy_from_slice(&ptr.to_le_bytes());
    }
    Some(buf)
}

fn bg_prewarm_one_entry(
    entry: &HotDescEntry,
    bundle: &HotDescBundle,
    layouts: &[HotDescRuntimeLayout],
    pl: &PsoDiskLibrary,
    debug_enabled: bool,
) {
    let slot = pso_slot(entry.is_comp, entry.disk_key, 0);
    if slot.val.get().is_some() {
        BG_SKIPPED_ALREADY_LOADED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Some(_load_guard) = slot.load_lock.try_lock() else {
        BG_YIELDED_TO_FG.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if slot.val.get().is_some() {
        BG_SKIPPED_ALREADY_LOADED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let Some(rs) = get_or_create_rts0(entry.rts0_idx) else {
        return;
    };
    let wname = pso_stream_key::format_pso_wname(entry.is_comp, &entry.disk_key);
    let t0 = Instant::now();
    let loaded: Option<ID3D12PipelineState> = if entry.is_comp {
        let Some((_, cs_dxil)) = bundle.shaders.get(entry.cs_shader_idx as usize) else {
            return;
        };
        if pso_stream_key::hash_pc_comp_pso(cs_dxil) != entry.disk_key {
            BG_PARITY_FAIL.fetch_add(1, Ordering::Relaxed);
            return;
        }
        BG_PARITY_OK.fetch_add(1, Ordering::Relaxed);
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: cs_dxil.as_ptr().cast(),
                BytecodeLength: cs_dxil.len(),
            },
            ..Default::default()
        };
        let _lg = lock_plib_for_load(pl, debug_enabled);
        let res = unsafe {
            pl.lib
                .LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &desc)
        };
        // Drop our cloned `rs` held inside `ManuallyDrop` before returning.
        let mut md = desc.pRootSignature;
        unsafe { std::mem::ManuallyDrop::drop(&mut md) };
        match res {
            Ok(p) => Some(p),
            Err(e) => {
                record_plib_load_miss(
                    "comp",
                    true,
                    pl.has_loaded_cache,
                    &entry.disk_key,
                    &e,
                    t0.elapsed().as_micros() as u64,
                );
                None
            }
        }
    } else {
        let Some(stream_buf) =
            rehydrate_gfx_stream_bytes(entry, rs.as_raw() as usize, &bundle.shaders, layouts)
        else {
            return;
        };
        if pso_stream_key::hash_pc_pso_stream(&stream_buf) != entry.disk_key {
            BG_PARITY_FAIL.fetch_add(1, Ordering::Relaxed);
            return;
        }
        BG_PARITY_OK.fetch_add(1, Ordering::Relaxed);
        let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: stream_buf.len(),
            pPipelineStateSubobjectStream: stream_buf.as_ptr().cast_mut().cast(),
        };
        let _lg = lock_plib_for_load(pl, debug_enabled);
        match unsafe {
            pl.lib
                .LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &sdesc)
        } {
            Ok(p) => Some(p),
            Err(e) => {
                record_plib_load_miss(
                    "gfx",
                    true,
                    pl.has_loaded_cache,
                    &entry.disk_key,
                    &e,
                    t0.elapsed().as_micros() as u64,
                );
                None
            }
        }
    };

    if let Some(pso) = loaded {
        let us = t0.elapsed().as_micros() as u64;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_pso(&pso);
        }
        diag_register_known_pso(pso.as_raw() as usize);
        if slot.val.set(Some(pso)).is_ok() {
            slot.loaded_by_bg.store(true, Ordering::Release);
            TOTAL_PSO_DISK_HITS.fetch_add(1, Ordering::Relaxed);
            TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
            BG_DISK_HIT_US.fetch_add(us, Ordering::Relaxed);
            if entry.is_comp {
                BG_DISK_HIT_COMP.fetch_add(1, Ordering::Relaxed);
            } else {
                BG_DISK_HIT_GFX.fetch_add(1, Ordering::Relaxed);
            }
            if crate::present::world_anchor_reached() {
                BG_DISK_HIT_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
            } else {
                BG_DISK_HIT_PRE_ANCHOR.fetch_add(1, Ordering::Relaxed);
            }
        }
    } else {
        BG_DISK_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
    }
}

static BG_PREWARM_STARTED: Once = Once::new();
static PLIB_WARM_OPEN_STARTED: Once = Once::new();

/// Starts the Tier-3 bounded background active-set `ID3D12PipelineLibrary1` prewarm pool
/// immediately after device initialization (before `WORLD_ANCHOR`), or warms the disk pipeline
/// library file handle in the background when on-demand PSO mode is active.
pub fn start_bg_prewarm_if_enabled() {
    if crate::blackbox::is_prewarm_mode() {
        return;
    }
    if !safety::pso_bg_prewarm_enabled() {
        if pso_ondemand_enabled() {
            PLIB_WARM_OPEN_STARTED.call_once(|| {
                let _ = std::thread::Builder::new()
                    .name("gta6-pso-plib-init".into())
                    .spawn(|| {
                        let _guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                        if safety::is_submission_frozen() {
                            return;
                        }
                        let _ = g6pr_store();
                        if pso_hot_prewarm_enabled() {
                            // Eagerly arm the hot prewarm pool at ~0.59s (right after device init)
                            // so workers are immediately ready as soon as `pso_disk_lib()` opens.
                            let _ = hot_prewarm_pool();
                        }
                        let _ = pso_disk_lib();
                    });
            });
        }
        return;
    }
    BG_PREWARM_STARTED.call_once(|| {
        let n_threads = safety::pso_bg_prewarm_threads();
        let _ = std::thread::Builder::new()
            .name("gta6-pso-bg-init".into())
            .spawn(move || {
                let _bg_init_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                let Some(g) = device::gpu() else {
                    return;
                };
                let desc_path = pso_hot_descs_path(g.caps.is_warp);
                let Ok(file_bytes) = std::fs::read(&desc_path) else {
                    safety::log_line(&format!(
                        "NativePipeline BG Prewarm: active-set blueprint {} not found yet (will capture on this run)",
                        desc_path.display()
                    ));
                    return;
                };
                let t_load = Instant::now();
                let Some(mut bundle) = HotDescBundle::decode_compressed(&file_bytes) else {
                    safety::log_line(&format!(
                        "WARN: NativePipeline BG Prewarm: failed to decode {}",
                        desc_path.display()
                    ));
                    return;
                };
                seed_known_desc_state(&bundle);

                // Filter to historical `HotPsoKeys` active set if non-empty.
                let hot_keys_snapshot: FxHashSet<[u8; 16]> = hot_pso_keys().read().keys.clone();
                if !hot_keys_snapshot.is_empty() {
                    bundle.descs.retain(|d| hot_keys_snapshot.contains(&d.disk_key));
                }
                if bundle.descs.is_empty() {
                    return;
                }

                // Ensure `G6PR` & `ID3D12PipelineLibrary1` are initialized.
                let _ = g6pr_store();
                let Some(pl) = pso_disk_lib() else {
                    return;
                };
                if !pl.has_loaded_cache {
                    safety::log_line(
                        "NativePipeline BG Prewarm: disk cache empty (cold run) — skipping bg LoadPipeline",
                    );
                    return;
                }

                let total_items = bundle.descs.len();
                let runtime_layouts = Arc::new(bundle.build_runtime_layouts());
                let bundle = Arc::new(bundle);
                let cursor = Arc::new(AtomicUsize::new(0));
                let debug_enabled = g.debug_enabled;

                safety::log_line(&format!(
                    "NativePipeline BG Prewarm started: threads={n_threads} active_set={total_items} shaders={} layouts={} (decoded in {:.1}ms)",
                    bundle.shaders.len(),
                    bundle.layouts.len(),
                    t_load.elapsed().as_secs_f64() * 1000.0
                ));

                let mut handles = Vec::with_capacity(n_threads);
                for wi in 0..n_threads {
                    let b = Arc::clone(&bundle);
                    let lays = Arc::clone(&runtime_layouts);
                    let cur = Arc::clone(&cursor);
                    let pl_w = Arc::clone(&pl);
                    if let Ok(h) = std::thread::Builder::new()
                        .name(format!("gta6-pso-bg-{wi}"))
                        .spawn(move || {
                            let _bg_w_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                            unsafe {
                                let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                                    -1, // THREAD_PRIORITY_BELOW_NORMAL
                                );
                            }
                            loop {
                                if safety::is_submission_frozen() {
                                    break;
                                }
                                // Yield politely whenever foreground is loading/compiling.
                                if FG_LOADING_PLIB.load(Ordering::Relaxed) > 0
                                    || PSO_COMPILING.load(Ordering::Relaxed) > 0
                                {
                                    std::thread::yield_now();
                                }
                                let idx = cur.fetch_add(1, Ordering::Relaxed);
                                if idx >= b.descs.len() {
                                    break;
                                }
                                bg_prewarm_one_entry(&b.descs[idx], &b, &lays, &pl_w, debug_enabled);
                            }
                        })
                    {
                        handles.push(h);
                    }
                }
                drop(pl);
                for h in handles {
                    let _ = h.join();
                }
                // `bundle` and `runtime_layouts` drop here -> 0 MiB steady-state blueprint RAM!
                safety::log_line(&format!(
                    "NativePipeline BG Prewarm finished in {:.2}s: pre_anchor={} post_anchor={} gfx={} comp={} skipped_loaded={} yielded_fg={} miss_skipped={} parity_ok={} parity_fail={}",
                    t_load.elapsed().as_secs_f64(),
                    BG_DISK_HIT_PRE_ANCHOR.load(Ordering::Relaxed),
                    BG_DISK_HIT_POST_ANCHOR.load(Ordering::Relaxed),
                    BG_DISK_HIT_GFX.load(Ordering::Relaxed),
                    BG_DISK_HIT_COMP.load(Ordering::Relaxed),
                    BG_SKIPPED_ALREADY_LOADED.load(Ordering::Relaxed),
                    BG_YIELDED_TO_FG.load(Ordering::Relaxed),
                    BG_DISK_MISS_SKIPPED.load(Ordering::Relaxed),
                    BG_PARITY_OK.load(Ordering::Relaxed),
                    BG_PARITY_FAIL.load(Ordering::Relaxed),
                ));
            });
    });
}

fn pso_disk_lib() -> Option<Arc<PsoDiskLibrary>> {
    if !should_open_runtime_disk_lib(
        crate::blackbox::is_prewarm_mode(),
        safety::is_submission_frozen(),
    ) {
        return None;
    }
    let mtx = PSO_DISK_LIB.get_or_init(|| {
        let built = (|| {
            let g = device::gpu()?;
            let dev1 = g.device.cast::<ID3D12Device1>().ok()?;
            let path = pso_cache_path(g.caps.is_warp);
            let _ = PLIB_OPEN_PATH_STR.set(path.display().to_string());
            let stale_tmp = path.with_extension("bin.tmp");
            if stale_tmp.is_file() {
                let _ = std::fs::remove_file(&stale_tmp);
            }
            let file_exists = path.exists();
            let t_read = Instant::now();
            let mut backing = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    if file_exists {
                        safety::log_line(&format!(
                            "WARN: NativePipeline Disk Cache v6 read failed for '{}': {e}",
                            path.display()
                        ));
                    }
                    Vec::new()
                }
            };
            let read_us = t_read.elapsed().as_micros() as u64;
            backing.shrink_to_fit();
            let input_bytes = backing.len() as u64;
            PLIB_OPEN_INPUT_BYTES.store(input_bytes, Ordering::Relaxed);
            PLIB_OPEN_READ_US.store(read_us, Ordering::Relaxed);

            let t_open = Instant::now();
            let open_state;
            let mut open_hr = 0u32;
            let lib_res: Result<ID3D12PipelineLibrary1, _> = {
                let _bb = crate::blackbox::ScopedThreadOp::enter(
                    crate::blackbox::OP_CREATE_PLIB,
                    "CreatePipelineLibrary",
                    1,
                );
                if !backing.is_empty() {
                    match unsafe { dev1.CreatePipelineLibrary(&backing) } {
                        Ok(l) => {
                            open_state = 1;
                            Ok(l)
                        }
                        Err(e) => {
                            open_hr = e.code().0 as u32;
                            open_state = 3;
                            safety::log_line(&format!(
                                "WARN: NativePipeline Disk Cache v6 CreatePipelineLibrary FAILED hr={open_hr:#010x} path='{}' bytes={input_bytes} ({e:?}) -> falling back to empty library",
                                path.display()
                            ));
                            backing.clear();
                            unsafe { dev1.CreatePipelineLibrary(&[]) }
                        }
                    }
                } else {
                    open_state = 2;
                    unsafe { dev1.CreatePipelineLibrary(&[]) }
                }
            };
            let open_us = t_open.elapsed().as_micros() as u64;
            PLIB_OPEN_US.store(open_us, Ordering::Relaxed);
            let lib = match lib_res {
                Ok(l) => l,
                Err(e) => {
                    let hr = e.code().0 as u32;
                    PLIB_OPEN_HR.store(hr, Ordering::Relaxed);
                    PLIB_OPEN_STATE.store(4, Ordering::Relaxed);
                    safety::log_line(&format!(
                        "ERROR: NativePipeline Disk Cache v6 CreatePipelineLibrary(empty) FAILED hr={hr:#010x} path='{}': {e:?}",
                        path.display()
                    ));
                    return None;
                }
            };
            let has_loaded_cache = !backing.is_empty();
            PLIB_OPEN_LOADED_BYTES.store(backing.len() as u64, Ordering::Relaxed);
            PLIB_OPEN_HR.store(open_hr, Ordering::Relaxed);
            PLIB_OPEN_STATE.store(open_state, Ordering::Relaxed);
            safety::log_line(&format!(
                "NativePipeline Disk Cache v6: {} path='{}' loaded={:.2} MiB ({} B, in={} B, exists={file_exists}) read_ms={:.1} open_ms={:.1} hr={open_hr:#010x}",
                if open_state == 1 {
                    "OPEN_OK"
                } else if open_state == 3 {
                    "INVALIDATED_EMPTY"
                } else {
                    "EMPTY"
                },
                path.display(),
                backing.len() as f64 / (1024.0 * 1024.0),
                backing.len(),
                input_bytes,
                read_us as f64 / 1000.0,
                open_us as f64 / 1000.0,
            ));
            PSO_DISK_BACKING_RAM_BYTES.store(backing.capacity() as u64, Ordering::Relaxed);
            let _ = std::thread::Builder::new()
                .name("gta6-native-pso-flusher".into())
                .spawn(|| {
                    let _fl_guard = ActiveCounterGuard::enter(&PSO_FLUSHER_ACTIVE);
                    loop {
                        for _ in 0..10 {
                            if safety::is_submission_frozen() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        if safety::is_submission_frozen() {
                            return;
                        }
                        if let Some(pl) = pso_disk_lib() {
                            if pl.flush_requested.swap(false, Ordering::AcqRel) {
                                pl.flush_to_disk_tagged(None);
                            }
                        }
                        flush_hot_pso_keys_if_dirty(false);
                        flush_hot_pso_descs_if_dirty(false);
                        flush_heavy_pso_keys_if_dirty(false);
                    }
                });
            let loaded_bytes = backing.len() as u64;
            Some(Arc::new(PsoDiskLibrary {
                _backing: backing,
                loaded_bytes,
                has_loaded_cache,
                lib,
                lock: RwLock::new(()),
                path,
                dirty_count: AtomicU64::new(0),
                dirty_compile_ms: AtomicU64::new(0),
                flush_requested: AtomicBool::new(false),
            }))
        })();
        Mutex::new(built)
    });
    mtx.lock().clone()
}

impl PsoDiskLibrary {
    fn store_and_maybe_flush(&self, name: &[u16], pso: &ID3D12PipelineState, compile_ms: u64) {
        let res = {
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_STORE_PSO,
                "StorePipeline",
                1,
            );
            let _wl = self.lock.write();
            unsafe { self.lib.StorePipeline(PCWSTR(name.as_ptr()), pso) }
        };
        match res {
            Ok(()) => {
                STORE_PSO_OK.fetch_add(1, Ordering::Relaxed);
                let n = self.dirty_count.fetch_add(1, Ordering::Relaxed) + 1;
                self.dirty_compile_ms.fetch_add(compile_ms, Ordering::Relaxed);
                if compile_ms >= 50 || (n % 16) == 0 {
                    self.flush_requested.store(true, Ordering::Release);
                }
            }
            Err(e) if (e.code().0 as u32) != 0x8007_0057 => {
                STORE_PSO_ERR.fetch_add(1, Ordering::Relaxed);
                static STORE_ERR_LOG: AtomicU64 = AtomicU64::new(0);
                if STORE_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 16 {
                    safety::log_line(&format!(
                        "WARN: NativePipeline v6 StorePipeline failed: {e:?}"
                    ));
                }
            }
            Err(_) => {
                STORE_PSO_DUP.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn flush_to_disk_tagged(&self, force_tag: Option<&str>) {
        let bytes = {
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_SERIALIZE_PLIB,
                "SerializePipelineLibrary",
                1,
            );
            let _wl = self.lock.write();
            let sz = unsafe { self.lib.GetSerializedSize() };
            if sz == 0 {
                return;
            }
            let mut buf = vec![0u8; sz];
            if unsafe { self.lib.Serialize(&mut buf) }.is_err() {
                return;
            }
            buf
        };
        let tmp = self.path.with_extension("bin.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
            static LAST_FLUSH_SZ: AtomicU64 = AtomicU64::new(0);
            let prev = LAST_FLUSH_SZ.load(Ordering::Relaxed);
            let cur = bytes.len() as u64;
            if force_tag.is_some() || cur >= prev.saturating_add(4096) || prev == 0 {
                LAST_FLUSH_SZ.store(cur, Ordering::Relaxed);
                safety::log_line(&format!(
                    "NativePipeline Disk Cache v6 flushed: {} ({:.2} MiB){}",
                    self.path.display(),
                    cur as f64 / (1024.0 * 1024.0),
                    force_tag.map_or(String::new(), |t| format!(" [{t}]"))
                ));
            }
        }
    }
}

pub fn flush_disk_cache_bounded(timeout: Duration) -> bool {
    flush_disk_cache_bounded_inner(timeout, false)
}

/// Strictly bounded, low-memory exit flush used by the host RAM breaker:
/// avoids multi-MiB HotDescBundle zlib re-read/re-compression when physical RAM is exhausted,
/// and runs all lock/file I/O on a helper thread bounded by `timeout` so teardown never blocks.
pub fn flush_disk_cache_bounded_ram_safe(timeout: Duration) -> bool {
    flush_disk_cache_bounded_inner(timeout, true)
}

/// Decides whether a bounded pre-exit flush should re-serialize the entire `ID3D12PipelineLibrary1`.
/// When `plib` is already large (`>= 100 MiB`, e.g. NVIDIA's 704 MiB library which takes >5 s to write)
/// and the bounded exit window is short (`<= 3 s`), re-serializing for a handful of cheap cold misses
/// (`< 16` items and `< 500 ms` cumulative compile cost) is guaranteed to time out and leave a 704 MiB
/// truncated `.bin.tmp` behind.
pub(crate) fn should_flush_plib_on_bounded_exit(
    loaded_bytes: u64,
    dirty_count: u64,
    dirty_compile_ms: u64,
    timeout: Duration,
) -> bool {
    if dirty_count == 0 {
        return false;
    }
    const LARGE_PLIB_BYTES: u64 = 100 * 1024 * 1024;
    if loaded_bytes >= LARGE_PLIB_BYTES
        && timeout <= Duration::from_secs(3)
        && dirty_count < 16
        && dirty_compile_ms < 500
    {
        return false;
    }
    true
}

fn flush_disk_cache_bounded_inner(timeout: Duration, skip_heavy_descs: bool) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawn_res = std::thread::Builder::new()
        .name("gta6-pso-exit-flush".into())
        .spawn(move || {
            flush_hot_pso_keys_if_dirty(true);
            if !skip_heavy_descs {
                flush_hot_pso_descs_if_dirty(true);
            }
            flush_heavy_pso_keys_if_dirty(true);
            flush_target_capture_if_dirty();
            maybe_dump_bound_psos_diag("exit_flush");
            let pl_opt = PSO_DISK_LIB
                .get()
                .and_then(|m| m.try_lock_for(Duration::from_millis(100)))
                .and_then(|g| g.clone());
            if let Some(pl) = pl_opt {
                let dirty = pl.dirty_count.load(Ordering::Relaxed);
                let dirty_ms = pl.dirty_compile_ms.load(Ordering::Relaxed);
                if should_flush_plib_on_bounded_exit(pl.loaded_bytes, dirty, dirty_ms, timeout) {
                    pl.flush_requested.store(false, Ordering::Release);
                    pl.flush_to_disk_tagged(Some("pre_exit"));
                } else if dirty > 0 {
                    safety::log_line(&format!(
                        "NativePipeline Disk Cache v6 exit flush skipped (plib={:.2} MiB >= 100 MiB, dirty={dirty}, compile_ms={dirty_ms}ms, timeout={}ms — avoids truncating .bin.tmp)",
                        pl.loaded_bytes as f64 / (1024.0 * 1024.0),
                        timeout.as_millis(),
                    ));
                }
            }
            let _ = tx.send(());
        });
    if spawn_res.is_err() {
        return false;
    }
    rx.recv_timeout(timeout).is_ok()
}

// =============================================================================
// Thin Native PC PSO Creation Exports (Return Real COM `ID3D12PipelineState*`)
// =============================================================================

#[inline]
fn hex16(k: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for &b in k {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[inline]
fn stream_has_mesh(stream_bytes: &[u8]) -> bool {
    let mut cur = 0usize;
    while cur + 4 <= stream_bytes.len() {
        cur = (cur + 7) & !7;
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            25 => return true,
            0 => cur += 16,
            1 | 2 | 3 | 4 | 5 | 12 | 19 | 24 => cur += 24,
            8 => cur += 336,
            10 => cur += 48,
            11 => cur += 56,
            21 => cur += 64,
            15 => cur += 40,
            17 => cur += 16,
            9 | 13 | 14 | 16 | 18 | 20 => cur += 8,
            _ => break,
        }
    }
    false
}

#[inline]
fn note_ram_hit_and_return(
    slot: &PsoSlotEntry,
    key_u64: u64,
    cached: &Option<ID3D12PipelineState>,
    out_pso: *mut *mut c_void,
) -> i32 {
    TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
    if slot.loaded_by_bg.load(Ordering::Acquire) && !slot.fg_claimed.swap(true, Ordering::AcqRel) {
        BG_CLAIMED_BY_FG.fetch_add(1, Ordering::Relaxed);
    } else {
        let first = slot.first_rage_hash.load(Ordering::Relaxed);
        if first != 0 && key_u64 != 0 && first != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        }
    }
    match cached {
        Some(pso) => {
            PSO_HANDOFFS_TO_RAGE.fetch_add(1, Ordering::Relaxed);
            slot.handoffs_to_rage.fetch_add(1, Ordering::Relaxed);
            unsafe { *out_pso = pso.clone().into_raw() };
            S_OK
        }
        None => E_FAIL,
    }
}

// =============================================================================
// Default-OFF Target-Key Full PC PSO State Capture (`GTA6_PSO_CAPTURE_KEYS`)
// =============================================================================
// Captures complete relocatable PC PSO state (`G6TC` v1: zeroed stream + stage DXIL blobs +
// input elements + `rts0_idx` + `rage_hash` + hit source) for an explicit set of target 16B
// `disk_key`s. Hooks RAM hits, `ID3D12PipelineLibrary1::LoadPipeline` disk hits, and cold
// `CreatePipelineState` compiles — bounded, deduplicated, zero work when OFF, zero per-draw work.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetCaptureOutcome {
    NotTargeted,
    Captured,
    Dropped(&'static str),
}

struct TargetCaptureConfig {
    target_set: FxHashSet<[u8; 16]>,
    target_order: Vec<[u8; 16]>,
    capture_cold: bool,
}

struct TargetKeyCapturer {
    out_path: PathBuf,
    wave: u32,
    max_records: usize,
    max_bytes: usize,
    captured: FxHashMap<[u8; 16], pso_stream_key::TargetCaptureRecord>,
    extra_order: Vec<[u8; 16]>,
    extra_dropped_keys: FxHashSet<[u8; 16]>,
    total_bytes: usize,
    dropped_dup: u64,
    dropped_rec_cap: u64,
    dropped_byte_cap: u64,
    dropped_bad_stream: u64,
    dropped_create_fail: u64,
    dropped_io_err: u64,
    first_drop_reason: FxHashMap<[u8; 16], &'static str>,
    hit_counts: FxHashMap<[u8; 16], [u64; 3]>,
    dirty: bool,
    since_persist: usize,
    last_persist: Instant,
}

fn parse_target_key_token(tok: &str) -> Option<[u8; 16]> {
    let t = tok.trim();
    let hex_s = t
        .strip_prefix('G')
        .or_else(|| t.strip_prefix('g'))
        .unwrap_or(t);
    if hex_s.len() != 32 || !hex_s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex_s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_target_keys_text(text: &str) -> TargetCaptureConfig {
    let mut target_set = FxHashSet::default();
    let mut target_order = Vec::new();
    let mut key_col: Option<usize> = None;
    for (line_idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if line_idx == 0 && cols.len() > 1 {
            if let Some(kc) = cols.iter().position(|&c| c.eq_ignore_ascii_case("key")) {
                key_col = Some(kc);
                continue;
            }
        }
        if let Some(kc) = key_col {
            if let Some(tok) = cols.get(kc) {
                if let Some(k) = parse_target_key_token(tok) {
                    if target_set.insert(k) {
                        target_order.push(k);
                    }
                }
            }
        } else {
            for tok in line.split(|c: char| c == ',' || c == ';' || c.is_ascii_whitespace()) {
                if let Some(k) = parse_target_key_token(tok) {
                    if target_set.insert(k) {
                        target_order.push(k);
                    }
                }
            }
        }
    }
    TargetCaptureConfig {
        target_set,
        target_order,
        capture_cold: false,
    }
}

fn load_target_capture_config(spec_opt: Option<&str>, capture_cold: bool) -> TargetCaptureConfig {
    let mut cfg = match spec_opt {
        Some(spec) => {
            let p = std::path::Path::new(spec);
            if p.is_file() {
                if let Ok(text) = std::fs::read_to_string(p) {
                    parse_target_keys_text(&text)
                } else {
                    parse_target_keys_text(spec)
                }
            } else {
                parse_target_keys_text(spec)
            }
        }
        None => TargetCaptureConfig {
            target_set: FxHashSet::default(),
            target_order: Vec::new(),
            capture_cold: false,
        },
    };
    cfg.capture_cold = capture_cold;
    cfg
}

impl TargetKeyCapturer {
    fn new(out_path: PathBuf, wave: u32, max_records: usize, max_bytes: usize) -> Self {
        Self {
            out_path,
            wave,
            max_records,
            max_bytes,
            captured: FxHashMap::default(),
            extra_order: Vec::new(),
            extra_dropped_keys: FxHashSet::default(),
            total_bytes: 0,
            dropped_dup: 0,
            dropped_rec_cap: 0,
            dropped_byte_cap: 0,
            dropped_bad_stream: 0,
            dropped_create_fail: 0,
            dropped_io_err: 0,
            first_drop_reason: FxHashMap::default(),
            hit_counts: FxHashMap::default(),
            dirty: false,
            since_persist: 0,
            last_persist: Instant::now(),
        }
    }

    fn record_hit(
        &mut self,
        cfg: &TargetCaptureConfig,
        disk_key: [u8; 16],
        rage_hash: u64,
        rts0_idx: u32,
        stream_bytes: &[u8],
        hit_source: pso_stream_key::CaptureHitSource,
    ) -> TargetCaptureOutcome {
        let is_target = cfg.target_set.contains(&disk_key);
        let is_cold_extra = !is_target
            && cfg.capture_cold
            && hit_source == pso_stream_key::CaptureHitSource::ColdMiss;
        if !is_target && !is_cold_extra {
            return TargetCaptureOutcome::NotTargeted;
        }
        let hc = self.hit_counts.entry(disk_key).or_insert([0; 3]);
        hc[hit_source as usize] = hc[hit_source as usize].saturating_add(1);

        if self.captured.contains_key(&disk_key) {
            self.dropped_dup += 1;
            return TargetCaptureOutcome::Dropped("duplicate");
        }
        if self.captured.len() >= self.max_records {
            self.dropped_rec_cap += 1;
            if is_cold_extra {
                self.extra_dropped_keys.insert(disk_key);
            }
            self.first_drop_reason.entry(disk_key).or_insert("record_cap");
            return TargetCaptureOutcome::Dropped("record_cap");
        }
        let Some(rec) = pso_stream_key::extract_target_capture_record(
            disk_key,
            rage_hash,
            rts0_idx,
            hit_source,
            stream_bytes,
        ) else {
            self.dropped_bad_stream += 1;
            if is_cold_extra {
                self.extra_dropped_keys.insert(disk_key);
            }
            self.first_drop_reason
                .entry(disk_key)
                .or_insert("invalid_stream");
            return TargetCaptureOutcome::Dropped("invalid_stream");
        };
        let need = rec.approx_payload_bytes();
        if self.total_bytes.saturating_add(need) > self.max_bytes {
            self.dropped_byte_cap += 1;
            if is_cold_extra {
                self.extra_dropped_keys.insert(disk_key);
            }
            self.first_drop_reason.entry(disk_key).or_insert("byte_cap");
            return TargetCaptureOutcome::Dropped("byte_cap");
        }
        self.total_bytes = self.total_bytes.saturating_add(need);
        self.first_drop_reason.remove(&disk_key);
        if is_cold_extra {
            self.extra_dropped_keys.remove(&disk_key);
            self.extra_order.push(disk_key);
        }
        self.captured.insert(disk_key, rec);
        self.dirty = true;
        self.since_persist = self.since_persist.saturating_add(1);
        TargetCaptureOutcome::Captured
    }

    fn record_create_failed(&mut self, cfg: &TargetCaptureConfig, disk_key: [u8; 16]) {
        let is_target = cfg.target_set.contains(&disk_key);
        if (!is_target && !cfg.capture_cold) || self.captured.contains_key(&disk_key) {
            return;
        }
        self.dropped_create_fail += 1;
        if !is_target {
            self.extra_dropped_keys.insert(disk_key);
        }
        self.first_drop_reason
            .entry(disk_key)
            .or_insert("create_failed");
    }

    fn build_ordered_bundle(&self, cfg: &TargetCaptureConfig) -> pso_stream_key::TargetCaptureBundle {
        let mut records = Vec::with_capacity(self.captured.len());
        for k in &cfg.target_order {
            if let Some(r) = self.captured.get(k) {
                records.push(r.clone());
            }
        }
        for k in &self.extra_order {
            if let Some(r) = self.captured.get(k) {
                records.push(r.clone());
            }
        }
        pso_stream_key::TargetCaptureBundle {
            wave: self.wave,
            records,
        }
    }

    fn should_persist_now(&self) -> bool {
        self.dirty
            && (self.captured.len() <= 8
                || self.since_persist >= 32
                || self.last_persist.elapsed() >= Duration::from_secs(2))
    }

    fn persist_atomic(&mut self, cfg: &TargetCaptureConfig) -> bool {
        if !self.dirty || self.captured.is_empty() {
            return true;
        }
        let bundle = self.build_ordered_bundle(cfg);
        let bytes = bundle.encode();
        if let Some(parent) = self.out_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let tmp = self.out_path.with_extension("g6tc.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &self.out_path).is_ok() {
            self.dirty = false;
            self.since_persist = 0;
            self.last_persist = Instant::now();
            true
        } else {
            self.dropped_io_err += 1;
            false
        }
    }
}

static TARGET_CAPTURE_CFG: OnceLock<TargetCaptureConfig> = OnceLock::new();
static TARGET_CAPTURE_STATE: OnceLock<Mutex<TargetKeyCapturer>> = OnceLock::new();

fn target_capture_cfg() -> Option<&'static TargetCaptureConfig> {
    if !safety::pso_target_capture_enabled() {
        return None;
    }
    Some(TARGET_CAPTURE_CFG.get_or_init(|| {
        let spec_opt = safety::pso_target_capture_keys_spec();
        let capture_cold = safety::pso_capture_cold_enabled();
        let cfg = load_target_capture_config(spec_opt, capture_cold);
        safety::log_line(&format!(
            "PSO_TARGET_CAPTURE armed: targets={} capture_cold={} max_records={} max_bytes={} spec='{}'",
            cfg.target_order.len(),
            cfg.capture_cold,
            safety::pso_target_capture_max_records(),
            safety::pso_target_capture_max_bytes(),
            spec_opt.unwrap_or("<cold_only>"),
        ));
        cfg
    }))
}

fn target_capture_state() -> &'static Mutex<TargetKeyCapturer> {
    TARGET_CAPTURE_STATE.get_or_init(|| {
        let wave = device::gpu().map_or(64, |g| if g.caps.is_warp { 32 } else { 64 });
        let out_path = safety::pso_target_capture_out_path(wave);
        Mutex::new(TargetKeyCapturer::new(
            out_path,
            wave,
            safety::pso_target_capture_max_records(),
            safety::pso_target_capture_max_bytes(),
        ))
    })
}

#[inline]
fn maybe_capture_target_pso(
    disk_key: [u8; 16],
    rage_hash: u64,
    rts0_idx_tagged: u32,
    stream_bytes: &[u8],
    hit_source: pso_stream_key::CaptureHitSource,
) {
    if !safety::pso_target_capture_enabled() {
        return;
    }
    let Some(cfg) = target_capture_cfg() else {
        return;
    };
    let is_target = cfg.target_set.contains(&disk_key);
    let is_cold_extra = !is_target
        && cfg.capture_cold
        && hit_source == pso_stream_key::CaptureHitSource::ColdMiss;
    if !is_target && !is_cold_extra {
        return;
    }
    let rts0_idx = decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0).unwrap_or(u32::MAX);
    let mut st = target_capture_state().lock();
    let outcome = st.record_hit(cfg, disk_key, rage_hash, rts0_idx, stream_bytes, hit_source);
    if outcome == TargetCaptureOutcome::Captured {
        let rec = &st.captured[&disk_key];
        let kind = if rec.is_mesh { "mesh" } else { "gfx" };
        let slen = rec.zeroed_stream.len();
        let n_st = rec.stages.len();
        let cap_n = st.captured.len();
        let extra_n = st.extra_order.len();
        let target_cap_n = cap_n.saturating_sub(extra_n);
        let tot_n = cfg.target_order.len();
        let persisted = if st.should_persist_now() {
            st.persist_atomic(cfg)
        } else {
            false
        };
        let out_disp = st.out_path.display().to_string();
        drop(st);
        let bucket = if is_target { "target" } else { "cold_extra" };
        let bucket_n = if is_target { target_cap_n } else { extra_n };
        if bucket_n <= 64 || bucket_n % 50 == 0 {
            safety::log_line(&format!(
                "PSO_TARGET_CAPTURE_HIT bucket={bucket} key={} kind={kind} source={} rage_hash={rage_hash:#018x} size={slen} stages={n_st} rts0={rts0_idx} captured={cap_n}(target={target_cap_n}/{tot_n},cold_extra={extra_n}) persisted={persisted} out={out_disp}",
                hex16(&disk_key),
                hit_source.as_str(),
            ));
        }
    }
}

#[inline]
fn maybe_record_target_create_fail(disk_key: [u8; 16]) {
    if !safety::pso_target_capture_enabled() {
        return;
    }
    let Some(cfg) = target_capture_cfg() else {
        return;
    };
    if !cfg.target_set.contains(&disk_key) && !cfg.capture_cold {
        return;
    }
    target_capture_state().lock().record_create_failed(cfg, disk_key);
}

fn flush_target_capture_if_dirty() {
    if !safety::pso_target_capture_enabled() {
        return;
    }
    let Some(cfg) = TARGET_CAPTURE_CFG.get() else {
        return;
    };
    if let Some(mtx) = TARGET_CAPTURE_STATE.get() {
        if let Some(mut st) = mtx.try_lock_for(Duration::from_millis(100)) {
            let _ = st.persist_atomic(cfg);
        }
    }
}

fn flush_and_log_target_capture_summary(reason: &str) {
    if !safety::pso_target_capture_enabled() {
        return;
    }
    let Some(cfg) = target_capture_cfg() else {
        return;
    };
    let mut st = target_capture_state().lock();
    let _ = st.persist_atomic(cfg);
    let mut cap_ram = 0usize;
    let mut cap_disk = 0usize;
    let mut cap_cold = 0usize;
    let mut unseen = 0usize;
    let mut dropped_target_keys = 0usize;
    let mut details: Vec<String> = Vec::with_capacity(cfg.target_order.len().min(64) + st.extra_order.len().min(64));
    for (idx, k) in cfg.target_order.iter().enumerate() {
        let kh = hex16(k);
        if let Some(rec) = st.captured.get(k) {
            match rec.hit_source {
                pso_stream_key::CaptureHitSource::RamHit => cap_ram += 1,
                pso_stream_key::CaptureHitSource::DiskHit => cap_disk += 1,
                pso_stream_key::CaptureHitSource::ColdMiss => cap_cold += 1,
            }
            if details.len() < 64 {
                let hc = st.hit_counts.get(k).copied().unwrap_or([0; 3]);
                details.push(format!(
                    "  #{:02} {kh} CAPTURED(first={} hits=[ram={},disk={},cold={}] kind={} size={} stages={} rts0={})",
                    idx + 1,
                    rec.hit_source.as_str(),
                    hc[0],
                    hc[1],
                    hc[2],
                    if rec.is_mesh { "mesh" } else { "gfx" },
                    rec.zeroed_stream.len(),
                    rec.stages.len(),
                    rec.rts0_idx,
                ));
            }
        } else if let Some(&dr) = st.first_drop_reason.get(k) {
            dropped_target_keys += 1;
            if details.len() < 64 {
                details.push(format!("  #{:02} {kh} DROPPED(reason={dr})", idx + 1));
            }
        } else {
            unseen += 1;
            if details.len() < 64 {
                details.push(format!("  #{:02} {kh} UNSEEN", idx + 1));
            }
        }
    }
    let cold_extra_cap = st.extra_order.len();
    let dropped_cold_extra = st.extra_dropped_keys.len();
    for (idx, k) in st.extra_order.iter().take(64).enumerate() {
        if let Some(rec) = st.captured.get(k) {
            let kh = hex16(k);
            let hc = st.hit_counts.get(k).copied().unwrap_or([0; 3]);
            details.push(format!(
                "  +C{:02} {kh} COLD_EXTRA(hits=[ram={},disk={},cold={}] kind={} size={} stages={} rts0={})",
                idx + 1,
                hc[0],
                hc[1],
                hc[2],
                if rec.is_mesh { "mesh" } else { "gfx" },
                rec.zeroed_stream.len(),
                rec.stages.len(),
                rec.rts0_idx,
            ));
        }
    }
    let target_cap = cap_ram + cap_disk + cap_cold;
    let summary = format!(
        "PSO_TARGET_CAPTURE_SUMMARY[{reason}]: targets={} capture_cold={} captured={}(ram={cap_ram},disk={cap_disk},cold={},target={target_cap},cold_extra={cold_extra_cap}) unseen={unseen} dropped_keys={dropped_target_keys}(cold_extra={dropped_cold_extra}) drop_events=(dup={} rec_cap={} byte_cap={} bad_stream={} create_fail={} io_err={}) payload_bytes={} out={}",
        cfg.target_order.len(),
        cfg.capture_cold,
        st.captured.len(),
        cap_cold + cold_extra_cap,
        st.dropped_dup,
        st.dropped_rec_cap,
        st.dropped_byte_cap,
        st.dropped_bad_stream,
        st.dropped_create_fail,
        st.dropped_io_err,
        st.total_bytes,
        st.out_path.display(),
    );
    drop(st);
    safety::log_line(&summary);
    for d in details {
        safety::log_line(&d);
    }
}

// =============================================================================
// Phase 2 (V1/R1/R2): Native On-Demand PC PSO Blueprint Store + Resident LRU
// =============================================================================
// Decouples startup PSO registration (~74,210 permutations) from D3D12 COM
// `ID3D12PipelineState` object creation via deduplicated PC blueprints (~70 MiB
// total RAM) and a bounded resident LRU (default 4,096 PSOs) backed by the
// existing native `ID3D12PipelineLibrary1` (`pso_cache_w*_v6.bin`).
// Zero Xbox->PC translation, zero COM wrapper, lock-free ~3 ns bind fast path.

const PSO_HANDLE_TAG_MASK: usize = 0xFFFF_0000_0000_0000;
const PSO_HANDLE_TAG_PREFIX: usize = 0xB500_0000_0000_0000;
const MAX_ON_DEMAND_BPS: usize = 131_072;
const DEFAULT_PSO_LRU_CAP: usize = 4096;
const PSO_LRU_MIN_AGE_FRAMES: u32 = 8;
const PSO_LRU_MAX_EVICTS_PER_CALL: usize = 32;
const OD_LAT_SAMPLE_CAP: usize = 65_536;

const _: () = {
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, SetPipelineState) == 0xc8);
};

#[inline(always)]
pub fn is_tagged_pso_handle(raw: usize) -> bool {
    (raw & PSO_HANDLE_TAG_MASK) == PSO_HANDLE_TAG_PREFIX
}

#[inline(always)]
fn encode_pso_handle(bp_id: u32) -> usize {
    debug_assert!(bp_id >= 1 && (bp_id as usize) < MAX_ON_DEMAND_BPS);
    PSO_HANDLE_TAG_PREFIX | ((bp_id as usize) << 4)
}

#[inline(always)]
fn decode_pso_handle(raw: usize) -> Option<u32> {
    if !is_tagged_pso_handle(raw) || (raw & 0xF) != 0 {
        return None;
    }
    let id = ((raw & !PSO_HANDLE_TAG_MASK) >> 4) as u32;
    if id >= 1 && (id as usize) < MAX_ON_DEMAND_BPS {
        Some(id)
    } else {
        None
    }
}

/// `GTA6_PSO_ONDEMAND` (default ON = `true`). Set `GTA6_PSO_ONDEMAND=0` to revert to eager creation.
#[inline]
pub fn pso_ondemand_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| match std::env::var("GTA6_PSO_ONDEMAND") {
        Ok(s) => !matches!(s.trim(), "0" | "false" | "FALSE" | "off" | "OFF"),
        Err(_) => true,
    })
}

/// `GTA6_PSO_LRU_CAP` (default `4096`; `0` = unbounded; otherwise clamped `256..=131072`).
#[inline]
pub fn pso_lru_cap() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_LRU_CAP")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map_or(DEFAULT_PSO_LRU_CAP, |n| {
                if n == 0 {
                    MAX_ON_DEMAND_BPS
                } else {
                    n.clamp(256, MAX_ON_DEMAND_BPS)
                }
            })
    })
}

#[inline]
fn pso_lru_user_overridden() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_LRU_CAP")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .is_some()
    })
}

#[inline]
pub fn effective_pso_lru_cap() -> usize {
    crate::mem_pressure::pso_lru_effective_cap(pso_lru_cap(), pso_lru_user_overridden())
}

#[inline]
pub fn od_pso_lru_live() -> u64 {
    OD_LRU_LIVE.load(Ordering::Relaxed)
}

// Flat lock-free hot-path arrays (1.5 MiB BSS total; 0 locks and 0 allocs per bind).
static LIVE_PSO_RAW: [AtomicUsize; MAX_ON_DEMAND_BPS] =
    [const { AtomicUsize::new(0) }; MAX_ON_DEMAND_BPS];
static LIVE_PSO_LAST_FRAME: [AtomicU32; MAX_ON_DEMAND_BPS] =
    [const { AtomicU32::new(0) }; MAX_ON_DEMAND_BPS];

static OD_REGISTERED_UNIQUE: AtomicU64 = AtomicU64::new(0);
static OD_REGISTERED_CALLS: AtomicU64 = AtomicU64::new(0);
static OD_REGISTERED_DEDUP_HITS: AtomicU64 = AtomicU64::new(0);
static OD_REGISTERED_GFX: AtomicU64 = AtomicU64::new(0);
static OD_REGISTERED_MESH: AtomicU64 = AtomicU64::new(0);
static OD_REGISTERED_COMP: AtomicU64 = AtomicU64::new(0);
static OD_EAGER_FALLBACKS: AtomicU64 = AtomicU64::new(0);

static OD_SET_PSO_CALLS_LEDGER: AtomicU64 = AtomicU64::new(0);
static OD_SET_PSO_RAW_PASSTHRU: AtomicU64 = AtomicU64::new(0);
static OD_UNIQUE_BOUND: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_TOTAL: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_FIRST: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_REBIND: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_DISK_HIT: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_COLD_MISS: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_FAIL: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_POST_ANCHOR: AtomicU64 = AtomicU64::new(0);
static OD_MATERIALIZE_REBIND_POST_ANCHOR: AtomicU64 = AtomicU64::new(0);
static OD_LRU_LIVE: AtomicU64 = AtomicU64::new(0);
static OD_LRU_PEAK_LIVE: AtomicU64 = AtomicU64::new(0);
static OD_LRU_EVICTS: AtomicU64 = AtomicU64::new(0);
static OD_LRU_EVICT_DEFERRED_HOT: AtomicU64 = AtomicU64::new(0);

/// `GTA6_PSO_HEAVY_US` (default `5000` us = 5.0 ms): latency threshold for recording and
/// selectively background-prewarming heavy PC PSOs from the empirical data table.
#[inline]
pub fn pso_heavy_threshold_us() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_HEAVY_US")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map_or(5_000, |n| n.clamp(500, 1_000_000))
    })
}

/// `GTA6_PSO_HEAVY_MAX` (default `256`; `0` disables heavy-PSO background prewarm).
#[inline]
pub fn pso_heavy_prewarm_max() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_HEAVY_MAX")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map_or(256, |n| n.min(512))
    })
}

static OD_PREWARM_N: AtomicU64 = AtomicU64::new(0);
static OD_PREWARM_US: AtomicU64 = AtomicU64::new(0);
static OD_PREWARM_BYTES: AtomicU64 = AtomicU64::new(0);
static OD_PREWARM_SKIPPED_LIVE: AtomicU64 = AtomicU64::new(0);
static OD_PREWARM_MISS_SKIPPED: AtomicU64 = AtomicU64::new(0);

// Bind-time materialization latency histogram (microseconds):
// [0]=<50us, [1]=50..100, [2]=100..250, [3]=250..500, [4]=500..1000,
// [5]=1..2ms, [6]=2..5ms, [7]=5..10ms, [8]=10..20ms, [9]=>=20ms
static OD_MAT_LAT_HIST: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static OD_MAT_LAT_POST_HIST: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static OD_MAT_LAT_REBIND_HIST: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static OD_MAT_LAT_SUM_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_MAX_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_POST_SUM_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_POST_MAX_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_REBIND_SUM_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_REBIND_MAX_US: AtomicU64 = AtomicU64::new(0);
static OD_MAT_LAT_SAMPLES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static OD_MAT_LAT_POST_SAMPLES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static OD_MAT_LAT_REBIND_SAMPLES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();

#[inline]
fn lat_hist_bucket(us: u64) -> usize {
    match us {
        0..=49 => 0,
        50..=99 => 1,
        100..=249 => 2,
        250..=499 => 3,
        500..=999 => 4,
        1_000..=1_999 => 5,
        2_000..=4_999 => 6,
        5_000..=9_999 => 7,
        10_000..=19_999 => 8,
        _ => 9,
    }
}

fn record_ondemand_mat_latency(us: u64, post_anchor: bool, is_rebind: bool) {
    let b = lat_hist_bucket(us);
    OD_MAT_LAT_HIST[b].fetch_add(1, Ordering::Relaxed);
    OD_MAT_LAT_SUM_US.fetch_add(us, Ordering::Relaxed);
    OD_MAT_LAT_MAX_US.fetch_max(us, Ordering::Relaxed);
    let capped = us.min(u32::MAX as u64) as u32;
    {
        let mtx = OD_MAT_LAT_SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(4096)));
        let mut v = mtx.lock();
        if v.len() < OD_LAT_SAMPLE_CAP {
            v.push(capped);
        }
    }
    if post_anchor {
        OD_MAT_LAT_POST_HIST[b].fetch_add(1, Ordering::Relaxed);
        OD_MAT_LAT_POST_SUM_US.fetch_add(us, Ordering::Relaxed);
        OD_MAT_LAT_POST_MAX_US.fetch_max(us, Ordering::Relaxed);
        let mtx = OD_MAT_LAT_POST_SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(2048)));
        let mut v = mtx.lock();
        if v.len() < OD_LAT_SAMPLE_CAP {
            v.push(capped);
        }
    }
    if is_rebind {
        OD_MAT_LAT_REBIND_HIST[b].fetch_add(1, Ordering::Relaxed);
        OD_MAT_LAT_REBIND_SUM_US.fetch_add(us, Ordering::Relaxed);
        OD_MAT_LAT_REBIND_MAX_US.fetch_max(us, Ordering::Relaxed);
        let mtx = OD_MAT_LAT_REBIND_SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(1024)));
        let mut v = mtx.lock();
        if v.len() < OD_LAT_SAMPLE_CAP {
            v.push(capped);
        }
    }
}

#[derive(Clone)]
struct HeavyPsoRecord {
    is_comp: bool,
    is_mesh: bool,
    disk_key: [u8; 16],
    max_us: u64,
    rage_hash: u64,
    post_anchor: bool,
    payload_bytes: u64,
}

fn pso_heavy_keys_path(is_warp: bool) -> PathBuf {
    let wave = shaders::selected_wave();
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_heavy_keys_{kind}w{wave}_v6.tsv"))
}

fn parse_heavy_keys_tsv(text: &str) -> Vec<HeavyPsoRecord> {
    let mut out = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') || s.starts_with("kind\t") {
            continue;
        }
        let cols: Vec<&str> = s.split('\t').collect();
        if cols.len() < 3 {
            continue;
        }
        let (is_comp, is_mesh) = match cols[0].trim() {
            "comp" => (true, false),
            "mesh" => (false, true),
            "gfx" => (false, false),
            _ => continue,
        };
        let key_hex = cols[1].trim();
        if key_hex.len() != 32 || !key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let mut disk_key = [0u8; 16];
        let mut ok = true;
        for i in 0..16 {
            if let Ok(v) = u8::from_str_radix(&key_hex[i * 2..i * 2 + 2], 16) {
                disk_key[i] = v;
            } else {
                ok = false;
                break;
            }
        }
        if !ok {
            continue;
        }
        let Ok(max_us) = cols[2].trim().parse::<u64>() else {
            continue;
        };
        let rage_hash = cols
            .get(3)
            .and_then(|v| {
                let t = v.trim();
                let t = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
                u64::from_str_radix(t, 16).ok()
            })
            .unwrap_or(0);
        let post_anchor = cols.get(4).is_some_and(|v| v.trim() == "1");
        let payload_bytes = cols
            .get(5)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        out.push(HeavyPsoRecord {
            is_comp,
            is_mesh,
            disk_key,
            max_us,
            rage_hash,
            post_anchor,
            payload_bytes,
        });
    }
    out
}

fn parse_heavy_keys_g6pr_hash(text: &str) -> Option<u64> {
    for line in text.lines().take(4) {
        let s = line.trim();
        if let Some(rest) = s.strip_prefix("# g6pr_hash=") {
            let t = rest
                .trim()
                .strip_prefix("0x")
                .or_else(|| rest.trim().strip_prefix("0X"))
                .unwrap_or(rest.trim());
            if let Ok(v) = u64::from_str_radix(t, 16) {
                return Some(v);
            }
        }
    }
    None
}

#[allow(dead_code)]
fn format_heavy_keys_tsv(records: &[HeavyPsoRecord]) -> String {
    format_heavy_keys_tsv_versioned(0, records)
}

fn format_heavy_keys_tsv_versioned(g6pr_hash: u64, records: &[HeavyPsoRecord]) -> String {
    let mut out = String::new();
    if g6pr_hash != 0 {
        use std::fmt::Write as _;
        let _ = writeln!(out, "# g6pr_hash={g6pr_hash:#018x}");
    }
    out.push_str("kind\tdisk_key\tlat_us\trage_hash\tpost_anchor\tpayload_bytes\n");
    for r in records {
        let kind = if r.is_comp {
            "comp"
        } else if r.is_mesh {
            "mesh"
        } else {
            "gfx"
        };
        use std::fmt::Write as _;
        let _ = writeln!(
            out,
            "{kind}\t{}\t{}\t{:#018x}\t{}\t{}",
            hex16(&r.disk_key),
            r.max_us,
            r.rage_hash,
            u8::from(r.post_anchor),
            r.payload_bytes,
        );
    }
    out
}

fn build_heavy_prewarm_target_set(
    seed: &[(bool, [u8; 16], u32)],
    disk_records: &[HeavyPsoRecord],
    threshold_us: u64,
    max_keys: usize,
) -> FxHashSet<PsoCacheKey> {
    if max_keys == 0 {
        return FxHashSet::default();
    }
    let mut best: FxHashMap<PsoCacheKey, u64> = FxHashMap::default();
    for &(is_comp, disk_key, us) in seed {
        let u = us as u64;
        if u >= threshold_us {
            let k = PsoCacheKey { is_comp, disk_key };
            best.entry(k).and_modify(|v| *v = (*v).max(u)).or_insert(u);
        }
    }
    for r in disk_records {
        if r.max_us >= threshold_us {
            let k = PsoCacheKey {
                is_comp: r.is_comp,
                disk_key: r.disk_key,
            };
            best.entry(k)
                .and_modify(|v| *v = (*v).max(r.max_us))
                .or_insert(r.max_us);
        }
    }
    let mut ranked: Vec<(PsoCacheKey, u64)> = best.into_iter().collect();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.disk_key.cmp(&b.0.disk_key)));
    ranked.truncate(max_keys);
    ranked.into_iter().map(|(k, _)| k).collect()
}

struct HeavyPsoRecorder {
    path: PathBuf,
    g6pr_hash: u64,
    entries: FxHashMap<PsoCacheKey, HeavyPsoRecord>,
    dirty: bool,
    last_flush: Instant,
}

static HEAVY_PSO_RECORDER: OnceLock<Mutex<HeavyPsoRecorder>> = OnceLock::new();
static HEAVY_PREWARM_TARGETS: OnceLock<FxHashSet<PsoCacheKey>> = OnceLock::new();
static HEAVY_PREWARM_TX: OnceLock<std::sync::mpsc::Sender<u32>> = OnceLock::new();

fn heavy_pso_recorder() -> &'static Mutex<HeavyPsoRecorder> {
    HEAVY_PSO_RECORDER.get_or_init(|| {
        let is_warp = device::gpu().is_some_and(|g| g.caps.is_warp);
        let path = pso_heavy_keys_path(is_warp);
        let cur_hash = current_g6pr_hash();
        let mut entries = FxHashMap::default();
        let mut dirty = false;
        if let Ok(text) = std::fs::read_to_string(&path) {
            let file_hash = parse_heavy_keys_g6pr_hash(&text);
            let parsed = parse_heavy_keys_tsv(&text);
            if cur_hash != 0 && file_hash != Some(cur_hash) {
                if !parsed.is_empty() {
                    safety::log_line(&format!(
                        "NativePipeline Heavy PSO Keys v6 reset: shaders.rpf fingerprint mismatch (file={file_hash:?} -> cur={cur_hash:#018x}), dropped {} stale entries",
                        parsed.len()
                    ));
                    dirty = true;
                }
            } else {
                for r in parsed {
                    let k = PsoCacheKey {
                        is_comp: r.is_comp,
                        disk_key: r.disk_key,
                    };
                    entries
                        .entry(k)
                        .and_modify(|e: &mut HeavyPsoRecord| {
                            if r.max_us > e.max_us {
                                e.max_us = r.max_us;
                            }
                            e.post_anchor |= r.post_anchor;
                        })
                        .or_insert(r);
                }
            }
        }
        Mutex::new(HeavyPsoRecorder {
            path,
            g6pr_hash: cur_hash,
            entries,
            dirty,
            last_flush: Instant::now() - Duration::from_secs(10),
        })
    })
}

fn heavy_prewarm_targets() -> &'static FxHashSet<PsoCacheKey> {
    HEAVY_PREWARM_TARGETS.get_or_init(|| {
        let max_keys = pso_heavy_prewarm_max();
        if max_keys == 0 {
            return FxHashSet::default();
        }
        let threshold_us = pso_heavy_threshold_us();
        let is_warp = device::gpu().is_some_and(|g| g.caps.is_warp);
        let wave = shaders::selected_wave();
        let seed: &[(bool, [u8; 16], u32)] = if !is_warp && wave == 64 {
            crate::pso_heavy_keys::HEAVY_PSO_SEED_KEYS_W64
        } else {
            &[]
        };
        let disk_recs: Vec<HeavyPsoRecord> = {
            let rec = heavy_pso_recorder().lock();
            rec.entries.values().cloned().collect()
        };
        let set = build_heavy_prewarm_target_set(seed, &disk_recs, threshold_us, max_keys);
        if !set.is_empty() {
            safety::log_line(&format!(
                "NativePipeline Heavy PSO Prewarm armed: targets={} (seed={}, disk={}, threshold_us={threshold_us}, max={max_keys})",
                set.len(),
                seed.len(),
                disk_recs.len(),
            ));
        }
        set
    })
}

fn diag_log_all_fg_mat_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_DIAG_LOG_ALL_FG_MAT").is_ok_and(|v| v.trim() == "1")
    })
}

fn log_fg_mat_diag(bp: &PsoBlueprint, us: u64, post_anchor: bool, was_cold: bool) {
    if !diag_log_all_fg_mat_enabled() {
        return;
    }
    static CNT: AtomicU64 = AtomicU64::new(0);
    let n = CNT.fetch_add(1, Ordering::Relaxed);
    if n >= 512 {
        return;
    }
    let (is_comp, kind_str) = match &bp.kind {
        PsoBlueprintKind::Compute { .. } => (true, "comp"),
        PsoBlueprintKind::Graphics { is_mesh: true, .. } => (false, "mesh"),
        PsoBlueprintKind::Graphics { is_mesh: false, .. } => (false, "gfx"),
    };
    let sets = in_process_hot_sets();
    let ck = PsoCacheKey {
        is_comp,
        disk_key: bp.disk_key,
    };
    let in_seed = u8::from(sets.seed_keys.contains(&bp.disk_key));
    let in_local = u8::from(sets.local_keys.contains(&bp.disk_key));
    let in_heavy = u8::from(heavy_prewarm_targets().contains(&ck));
    let in_rage = u8::from(crate::pso_heavy_keys::is_hot_rage_hash(bp.first_rage_hash));
    let rts0 = decode_rts0_tag(bp.rts0_idx_tagged, g6pr_store().view.num_rts0)
        .map_or(-1i64, |v| v as i64);
    safety::log_line(&format!(
        "PSO_FG_MAT_DIAG (#{}): kind={kind_str} key={} bp_id={} reg_post={} bind_post={} cold={} us={us} rage_hash={:#018x} rts0={rts0} in_seed={in_seed} in_local={in_local} in_heavy={in_heavy} in_rage={in_rage} payload_bytes={}",
        n + 1,
        hex16(&bp.disk_key),
        bp.bp_id,
        u8::from(bp.reg_post_anchor),
        u8::from(post_anchor),
        u8::from(was_cold),
        bp.first_rage_hash,
        bp.payload_bytes(),
    ));
}

fn record_heavy_pso_mat(bp: &PsoBlueprint, us: u64, post_anchor: bool) {
    let threshold_us = pso_heavy_threshold_us();
    if us < threshold_us {
        return;
    }
    let (is_comp, is_mesh, kind_str) = match &bp.kind {
        PsoBlueprintKind::Compute { .. } => (true, false, "comp"),
        PsoBlueprintKind::Graphics { is_mesh: true, .. } => (false, true, "mesh"),
        PsoBlueprintKind::Graphics { is_mesh: false, .. } => (false, false, "gfx"),
    };
    let payload_bytes = bp.payload_bytes();
    static HEAVY_LOG_CNT: AtomicU64 = AtomicU64::new(0);
    static HEAVY_OUTLIER_LOG_CNT: AtomicU64 = AtomicU64::new(0);
    let n = HEAVY_LOG_CNT.fetch_add(1, Ordering::Relaxed);
    if n < 64 {
        safety::log_line(&format!(
            "PSO_ONDEMAND_HEAVY_MAT (#{}): kind={kind_str} key={} bp_id={} us={us} post_anchor={} rage_hash={:#018x} payload_bytes={payload_bytes}",
            n + 1,
            hex16(&bp.disk_key),
            bp.bp_id,
            u8::from(post_anchor),
            bp.first_rage_hash,
        ));
    } else if us >= 20_000 {
        // Never drop >=20ms long-tail outliers after the first 64 >=5ms logs are consumed.
        let o = HEAVY_OUTLIER_LOG_CNT.fetch_add(1, Ordering::Relaxed);
        if o < 32 {
            safety::log_line(&format!(
                "PSO_ONDEMAND_HEAVY_MAT (#{} [>=20ms #{}]): kind={kind_str} key={} bp_id={} us={us} post_anchor={} rage_hash={:#018x} payload_bytes={payload_bytes}",
                n + 1,
                o + 1,
                hex16(&bp.disk_key),
                bp.bp_id,
                u8::from(post_anchor),
                bp.first_rage_hash,
            ));
        }
    }
    let k = PsoCacheKey {
        is_comp,
        disk_key: bp.disk_key,
    };
    let mut rec = heavy_pso_recorder().lock();
    let changed = match rec.entries.get_mut(&k) {
        Some(e) => {
            let mut ch = false;
            if us > e.max_us {
                e.max_us = us;
                ch = true;
            }
            if post_anchor && !e.post_anchor {
                e.post_anchor = true;
                ch = true;
            }
            if payload_bytes > e.payload_bytes {
                e.payload_bytes = payload_bytes;
                ch = true;
            }
            ch
        }
        None => {
            rec.entries.insert(
                k,
                HeavyPsoRecord {
                    is_comp,
                    is_mesh,
                    disk_key: bp.disk_key,
                    max_us: us,
                    rage_hash: bp.first_rage_hash,
                    post_anchor,
                    payload_bytes,
                },
            );
            true
        }
    };
    if changed {
        rec.dirty = true;
    }
}

fn flush_heavy_pso_keys_if_dirty(force: bool) {
    let Some(mtx) = HEAVY_PSO_RECORDER.get() else {
        return;
    };
    let (path, g6pr_hash, records) = {
        let Some(mut rec) = mtx.try_lock_for(Duration::from_millis(100)) else {
            return;
        };
        if !rec.dirty {
            return;
        }
        if !force && rec.last_flush.elapsed() < Duration::from_secs(3) {
            return;
        }
        rec.dirty = false;
        rec.last_flush = Instant::now();
        if rec.g6pr_hash == 0 {
            rec.g6pr_hash = current_g6pr_hash();
        }
        let mut rows: Vec<HeavyPsoRecord> = rec.entries.values().cloned().collect();
        rows.sort_unstable_by(|a, b| {
            b.max_us
                .cmp(&a.max_us)
                .then_with(|| a.disk_key.cmp(&b.disk_key))
        });
        rows.truncate(256);
        (rec.path.clone(), rec.g6pr_hash, rows)
    };
    let content = format_heavy_keys_tsv_versioned(g6pr_hash, &records);
    let tmp = path.with_extension("tsv.tmp");
    if std::fs::write(&tmp, content.as_bytes()).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        safety::log_line(&format!(
            "NativePipeline Heavy PSO Keys v6 flushed: {} ({} entries)",
            path.display(),
            records.len()
        ));
    }
}

// =============================================================================
// P0-3: In-Process Parallel Boot/3D Hot-Set Prewarm Pool (RAM & Pressure Bounded)
// =============================================================================
// Uses the game process's OWN `ID3D12Device` + `ID3D12PipelineLibrary1` to materialize the
// boot + 3D hot-set PSOs (~2,000-2,560 items) in parallel during startup/loading screen,
// before the first 3D frame:
// - Eliminates 60s single-threaded first-3D stall on NVIDIA even when cross-process Step 8
//   driver cache does not carry over (and populates the game process's D3DSCache so future
//   launches hit warm immediately).
// - Strictly RAM-adaptive worker count (0..=4), pauses under low RAM (<1.5 GiB) or High
//   memory pressure, yields to foreground, and winds down extra workers once `WORLD_ANCHOR`
//   is reached so 3D steady-state FPS & 1% low have zero contention.

static HOT_PREWARM_QUEUED: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_QUEUED_T1: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_QUEUED_T2: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_DROPPED_CAP: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_DONE: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_PRE_ANCHOR_DONE: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_POST_ANCHOR_DONE: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_INFLIGHT: AtomicU32 = AtomicU32::new(0);
static HOT_PREWARM_YIELDED_FG: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_PAUSED_RAM: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_WORKERS_STARTED: AtomicU32 = AtomicU32::new(0);
static HOT_PREWARM_WORKERS_ACTIVE: AtomicU32 = AtomicU32::new(0);
static HOT_PREWARM_ARM_INSTANT: OnceLock<Instant> = OnceLock::new();
static HOT_PREWARM_FIRST_DONE_US: AtomicU64 = AtomicU64::new(0);
static HOT_PREWARM_LAST_DONE_US: AtomicU64 = AtomicU64::new(0);

// Pre-Registration Hot-Seed Preload (`G6SD0001`): asynchronously preloads hot Graphics/Mesh PSOs
// whose RAGE `CreatePipelineState` registration is deferred until 3D (`bp_id >= 74,198`), using
// `OD_STORE.shader_pool` + `G6PR` + native `ID3D12PipelineLibrary1::LoadPipeline`, and hands them
// off in O(1) (`0.000 ms`) when `register_gfx_blueprint` runs in 3D.
const MAX_PRELOADED_DYN_PSOS: usize = 256;

struct PreloadedDynPso {
    rts0_idx: u32,
    pso: ID3D12PipelineState,
}
unsafe impl Send for PreloadedDynPso {}

static PRELOADED_DYN_PSOS: OnceLock<Mutex<FxHashMap<[u8; 16], PreloadedDynPso>>> = OnceLock::new();
static PRELOADED_DYN_LIVE: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_LOADED: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_CLAIMED: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_US: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_SKIP_SH: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_MISS: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RACE_ATTACH: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RTS0_MISMATCH: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_FILE_BYTES: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_DECODE_US: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RPF_BORROW_PSOS: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RPF_BORROW_STAGES: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RPF_BORROW_BYTES: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RPF_BORROW_US: AtomicU64 = AtomicU64::new(0);
static OD_PRELOAD_DYN_RPF_FAIL: AtomicU64 = AtomicU64::new(0);

#[inline]
fn preloaded_dyn_psos() -> &'static Mutex<FxHashMap<[u8; 16], PreloadedDynPso>> {
    PRELOADED_DYN_PSOS.get_or_init(|| Mutex::new(FxHashMap::default()))
}

#[inline]
pub fn pso_dyn_preload_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        if !pso_hot_prewarm_enabled() {
            return false;
        }
        match std::env::var("GTA6_PSO_DYN_PRELOAD") {
            Ok(s) => !matches!(s.trim(), "0" | "false" | "FALSE" | "off" | "OFF"),
            Err(_) => true,
        }
    })
}

#[inline]
fn take_preloaded_dyn_pso(
    disk_key: [u8; 16],
    expected_rts0: Option<u32>,
) -> Option<ID3D12PipelineState> {
    if PRELOADED_DYN_LIVE.load(Ordering::Acquire) == 0 {
        return None;
    }
    let mtx = PRELOADED_DYN_PSOS.get()?;
    let removed = {
        let mut map = mtx.lock();
        let r = map.remove(&disk_key);
        if r.is_some() {
            PRELOADED_DYN_LIVE.store(map.len() as u64, Ordering::Release);
        }
        r
    }?;
    if expected_rts0 != Some(removed.rts0_idx) {
        OD_PRELOAD_DYN_RTS0_MISMATCH.fetch_add(1, Ordering::Relaxed);
        drop(removed.pso);
        return None;
    }
    OD_PRELOAD_DYN_CLAIMED.fetch_add(1, Ordering::Relaxed);
    Some(removed.pso)
}

fn attach_preloaded_pso_to_bp(bp: &PsoBlueprint, pso: ID3D12PipelineState) -> bool {
    let mut victims: Vec<ID3D12PipelineState> = Vec::new();
    let attached = {
        let _load_guard = bp.load_lock.lock();
        if LIVE_PSO_RAW[bp.bp_id as usize].load(Ordering::Acquire) != 0 {
            drop(pso);
            false
        } else {
            let cur_f = crate::present::current_frame() as u32;
            let cap = pso_lru_cap();
            let mut lru = pso_lru().lock();
            lru.insert_and_evict(
                bp.bp_id,
                pso,
                cur_f,
                cap,
                PSO_LRU_MIN_AGE_FRAMES,
                PSO_LRU_MAX_EVICTS_PER_CALL,
                &mut victims,
            );
            bp.hot_enqueued.store(true, Ordering::Release);
            true
        }
    };
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
    attached
}

fn build_runtime_layout_from_captured(
    lay: &[pso_stream_key::CapturedInputElem],
) -> HotDescRuntimeLayout {
    let names: Vec<CString> = lay
        .iter()
        .map(|e| CString::new(e.semantic_name.as_slice()).unwrap_or_default())
        .collect();
    let descs: Vec<D3D12_INPUT_ELEMENT_DESC> = lay
        .iter()
        .zip(names.iter())
        .map(|(e, nm)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(nm.as_ptr().cast()),
            SemanticIndex: e.semantic_index,
            Format: DXGI_FORMAT(e.format as i32),
            InputSlot: e.input_slot,
            AlignedByteOffset: e.aligned_byte_offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(e.input_slot_class),
            InstanceDataStepRate: e.instance_data_step_rate,
        })
        .collect();
    HotDescRuntimeLayout {
        _names: names,
        descs,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DynPreloadStepMode {
    Wait,
    /// Pre-decode `G6SD0002` (~5 ms, zero `LoadPipeline` calls) during the early loading pause
    /// so the bundle is already resident in RAM when startup registration finishes.
    DecodeOnly,
    /// Full startup Gfx+Mesh registration has settled and all 4 `HotPrewarmPool` workers are
    /// idle: sweep only the ~15-25 deferred dynamic blueprints not already in `OD_STORE.by_key`,
    /// preferring `OD_STORE.shader_pool` and borrowing only missing Category B stages from
    /// read-only mmapped `assets/shaders.rpf` via `G6SD0002`.
    Preload,
}

pub(crate) fn decide_dyn_preload_step(
    reg_unique: u64,
    reg_mesh: u64,
    idle_ticks: u32,
    hot_inflight: u32,
    init_attempted: bool,
    preload_pass_done: bool,
    yielded_early: bool,
    sh_cnt: usize,
    last_shader_cnt: usize,
) -> DynPreloadStepMode {
    // Stage 1: once early Gfx registration (>=50k) pauses for >=1.0s (5 * 200ms) or full
    // startup registration is already done, decode G6SD0002 into RAM (~5 ms, zero LoadPipeline).
    if !init_attempted {
        let ready_to_decode = (reg_unique >= 74_100 && reg_mesh >= 15_900)
            || (reg_unique >= 50_000 && idle_ticks >= 5);
        return if ready_to_decode {
            DynPreloadStepMode::DecodeOnly
        } else {
            DynPreloadStepMode::Wait
        };
    }
    // Wait for all sibling `HotPrewarmPool` workers to finish in-flight loads so worker 0 sees
    // every startup-registered blueprint in `OD_STORE.by_key` and never steals bulk Mesh PSOs.
    if hot_inflight > 0 {
        return DynPreloadStepMode::Wait;
    }
    if !preload_pass_done {
        // RAGE registers ~55.6k Gfx + ~9k Mesh early (~1-7s), then pauses during save/world load
        // before registering the final ~7k Mesh (~47-49s -> ~74,195 unique, ~16,023 mesh).
        // Run immediately with zero extra sleep once >=74.1k unique & >=15.9k mesh are registered
        // (finishes ~400ms before WORLD_ANCHOR), or after 36s idle fallback on smaller builds.
        let startup_settled = (reg_unique >= 74_100 && reg_mesh >= 15_900)
            || (reg_unique >= 50_000 && idle_ticks >= 180);
        return if yielded_early || startup_settled {
            DynPreloadStepMode::Preload
        } else {
            DynPreloadStepMode::Wait
        };
    }
    // After the preload pass completes, only EXE-embedded (`rpf_payload_len == 0`) or failed-borrow
    // fallback entries remain pending; retry only when new shaders enter `shader_pool`.
    if yielded_early || sh_cnt > last_shader_cnt {
        DynPreloadStepMode::Preload
    } else {
        DynPreloadStepMode::Wait
    }
}

struct DynPreloadRunner {
    init_attempted: bool,
    preload_pass_done: bool,
    bundle: Option<pso_stream_key::HotSeedDescBundle>,
    runtime_layouts: Vec<HotDescRuntimeLayout>,
    pending: Vec<usize>,
    last_shader_cnt: usize,
    yielded_early: bool,
    rpf_borrow_fail_logged: u32,
    logged_finish: bool,
}

enum DynStageSource {
    Pool(u16, Arc<CompressedDxil>, u32),
    RpfBorrow {
        ptr_off: u16,
        dxil_blake3: [u8; 16],
        dxil_len: u32,
        rpf_payload_off: u64,
        rpf_payload_len: u32,
    },
}

impl DynPreloadRunner {
    fn new() -> Self {
        Self {
            init_attempted: false,
            preload_pass_done: false,
            bundle: None,
            runtime_layouts: Vec::new(),
            pending: Vec::new(),
            last_shader_cnt: 0,
            yielded_early: false,
            rpf_borrow_fail_logged: 0,
            logged_finish: false,
        }
    }

    fn log_finish_once(&mut self) {
        if self.logged_finish || OD_PRELOAD_DYN_FILE_BYTES.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.logged_finish = true;
        safety::log_line(&format!(
            "PSO_DYN_PRELOAD_DONE: loaded={} claimed={} race_attach={} live_unclaimed={} skip_sh={} miss={} rts0_mismatch={} load_ms={:.1} reg=({}/{}) descs=(bytes={},decode_ms={:.2}) rpf_borrow=(psos={},stages={},fail={},kb={:.1},ms={:.2})",
            OD_PRELOAD_DYN_LOADED.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_CLAIMED.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_RACE_ATTACH.load(Ordering::Relaxed),
            PRELOADED_DYN_LIVE.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_SKIP_SH.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_MISS.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_RTS0_MISMATCH.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_US.load(Ordering::Relaxed) as f64 / 1000.0,
            OD_REGISTERED_UNIQUE.load(Ordering::Relaxed),
            OD_REGISTERED_MESH.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_FILE_BYTES.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_DECODE_US.load(Ordering::Relaxed) as f64 / 1000.0,
            OD_PRELOAD_DYN_RPF_BORROW_PSOS.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_RPF_BORROW_STAGES.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_RPF_FAIL.load(Ordering::Relaxed),
            OD_PRELOAD_DYN_RPF_BORROW_BYTES.load(Ordering::Relaxed) as f64 / 1024.0,
            OD_PRELOAD_DYN_RPF_BORROW_US.load(Ordering::Relaxed) as f64 / 1000.0,
        ));
    }

    fn release_memory(&mut self) {
        self.bundle = None;
        self.runtime_layouts.clear();
        self.pending.clear();
        self.yielded_early = false;
    }

    fn finish_on_anchor(&mut self) {
        self.release_memory();
        self.log_finish_once();
    }

    fn step_mode(&self, idle_ticks: u32) -> DynPreloadStepMode {
        if !pso_dyn_preload_enabled()
            || safety::is_submission_frozen()
            || crate::present::world_anchor_reached()
        {
            return DynPreloadStepMode::Wait;
        }
        if self.init_attempted && self.pending.is_empty() {
            return DynPreloadStepMode::Wait;
        }
        if PRELOADED_DYN_LIVE.load(Ordering::Relaxed) as usize >= MAX_PRELOADED_DYN_PSOS {
            return DynPreloadStepMode::Wait;
        }
        let reg = OD_REGISTERED_UNIQUE.load(Ordering::Relaxed);
        let reg_mesh = OD_REGISTERED_MESH.load(Ordering::Relaxed);
        let hot_inflight = HOT_PREWARM_INFLIGHT.load(Ordering::Acquire);
        let sh_cnt = if self.preload_pass_done {
            OD_STORE
                .get()
                .map_or(0, |rw| rw.read().shader_pool.len())
        } else {
            0
        };
        decide_dyn_preload_step(
            reg,
            reg_mesh,
            idle_ticks,
            hot_inflight,
            self.init_attempted,
            self.preload_pass_done,
            self.yielded_early,
            sh_cnt,
            self.last_shader_cnt,
        )
    }

    fn step(&mut self, pool: &HotPrewarmPool, enqueued_cap: usize, mode: DynPreloadStepMode) {
        if !self.init_attempted {
            self.init_attempted = true;
            let path = pso_hot_seed_descs_path(false);
            let t_dec = Instant::now();
            let Ok(bytes) = std::fs::read(&path) else {
                return;
            };
            let file_bytes = bytes.len() as u64;
            match pso_stream_key::HotSeedDescBundle::decode_compressed(&bytes, current_g6pr_hash()) {
                Ok(bundle) => {
                    let rt_lays: Vec<HotDescRuntimeLayout> = bundle
                        .layouts
                        .iter()
                        .map(|l| build_runtime_layout_from_captured(l))
                        .collect();
                    let dec_us = t_dec.elapsed().as_micros() as u64;
                    OD_PRELOAD_DYN_FILE_BYTES.store(file_bytes, Ordering::Relaxed);
                    OD_PRELOAD_DYN_DECODE_US.store(dec_us, Ordering::Relaxed);
                    let n = bundle.entries.len();
                    let n_lays = bundle.layouts.len();
                    let ver = bundle.format_version;
                    let (rpf_st, tot_st) = bundle.rpf_stage_coverage();
                    safety::log_line(&format!(
                        "PSO_DYN_PRELOAD_LOADED: fmt=G6SD000{ver} path='{}' entries={n} layouts={n_lays} rpf_stages={rpf_st}/{tot_st} bytes={file_bytes} decode_ms={:.2}",
                        path.display(),
                        dec_us as f64 / 1000.0,
                    ));
                    self.pending = (0..n).collect();
                    self.runtime_layouts = rt_lays;
                    self.bundle = Some(bundle);
                }
                Err(reason) => {
                    safety::log_line(&format!(
                        "PSO_DYN_PRELOAD: skipped '{}' reason={reason}",
                        path.display()
                    ));
                    return;
                }
            }
        }
        if mode == DynPreloadStepMode::DecodeOnly {
            return;
        }
        let allow_rpf_borrow = mode == DynPreloadStepMode::Preload;
        let Some(bundle) = self.bundle.as_ref() else {
            return;
        };
        let Some(g) = device::try_gpu() else {
            return;
        };
        let Some(pl) = pso_disk_lib() else {
            return;
        };
        if !pl.has_loaded_cache {
            self.release_memory();
            return;
        }
        let Some(store_rw) = OD_STORE.get() else {
            return;
        };
        self.last_shader_cnt = store_rw.read().shader_pool.len();
        self.yielded_early = false;

        let rpf_bytes = g6pr_store().rpf_bytes;
        let work = std::mem::take(&mut self.pending);
        let mut still_waiting: Vec<usize> = Vec::new();
        let mut rpf_stage_cache: FxHashMap<[u8; 16], Vec<u8>> = FxHashMap::default();
        let mut stack_buf = [0u8; 1024];
        let mut heap_buf: Vec<u8> = Vec::new();
        let mut step_processed = 0u32;
        let mut skip_sh_this_pass = 0u64;

        for (wi_pos, &ei) in work.iter().enumerate() {
            if safety::is_submission_frozen() || crate::present::world_anchor_reached() {
                still_waiting.clear();
                break;
            }
            // Yield back immediately if registered Tier-1/Tier-2 work arrived.
            if let Ok(q) = pool.mtx.try_lock() {
                if !q.high_prio.is_empty() || !q.normal_prio.is_empty() {
                    self.yielded_early = true;
                    still_waiting.extend_from_slice(&work[wi_pos..]);
                    break;
                }
            }
            let live_dyn = PRELOADED_DYN_LIVE.load(Ordering::Relaxed) as usize;
            let tot_used = (HOT_PREWARM_QUEUED.load(Ordering::Relaxed) as usize)
                .saturating_add(OD_PRELOAD_DYN_LOADED.load(Ordering::Relaxed) as usize);
            if tot_used >= enqueued_cap {
                still_waiting.clear();
                break;
            }
            if live_dyn >= MAX_PRELOADED_DYN_PSOS {
                self.yielded_early = true;
                still_waiting.extend_from_slice(&work[wi_pos..]);
                break;
            }

            let ent = &bundle.entries[ei];
            let ck = PsoCacheKey {
                is_comp: false,
                disk_key: ent.disk_key,
            };
            // Resolve stages under one brief read lock: prefer `OD_STORE.shader_pool` in RAM;
            // if a stage is not registered until 3D, borrow from read-only mmapped `shaders.rpf`
            // via `G6SD0002` `(rpf_payload_off, rpf_payload_len)`.
            let stage_srcs_opt: Option<Vec<DynStageSource>> = {
                let r = store_rw.read();
                if r.by_key.contains_key(&ck) {
                    continue;
                }
                let mut v = Vec::with_capacity(ent.stages.len());
                let mut all_ok = true;
                for st in &ent.stages {
                    if let Some(arc) = r.shader_pool.get(&st.dxil_blake3) {
                        if arc.uncomp_len == st.dxil_len {
                            v.push(DynStageSource::Pool(
                                st.ptr_off,
                                Arc::clone(arc),
                                st.dxil_len,
                            ));
                            continue;
                        }
                    }
                    if allow_rpf_borrow && st.rpf_payload_len > 0 {
                        v.push(DynStageSource::RpfBorrow {
                            ptr_off: st.ptr_off,
                            dxil_blake3: st.dxil_blake3,
                            dxil_len: st.dxil_len,
                            rpf_payload_off: st.rpf_payload_off,
                            rpf_payload_len: st.rpf_payload_len,
                        });
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok { Some(v) } else { None }
            };
            let Some(stage_srcs) = stage_srcs_opt else {
                skip_sh_this_pass += 1;
                still_waiting.push(ei);
                continue;
            };

            // RAM & memory-pressure guard every 16 preloaded items.
            if (step_processed & 0xF) == 0 {
                let av = query_avail_phys_bytes();
                let low_ram = av > 0 && av < 1536 * 1024 * 1024;
                let high_p =
                    crate::mem_pressure::level() >= crate::mem_pressure::PressureLevel::High;
                if low_ram || high_p {
                    HOT_PREWARM_PAUSED_RAM.fetch_add(1, Ordering::Relaxed);
                    still_waiting.clear();
                    break;
                }
            }
            // Yield to foreground plib loads/compiles.
            let mut yield_ms = 0u32;
            while (FG_LOADING_PLIB.load(Ordering::Acquire) > 0
                || PSO_COMPILING.load(Ordering::Acquire) > 0)
                && yield_ms < 200
            {
                if safety::is_submission_frozen() || crate::present::world_anchor_reached() {
                    break;
                }
                if yield_ms == 0 {
                    HOT_PREWARM_YIELDED_FG.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(2));
                yield_ms = yield_ms.saturating_add(2);
            }
            if safety::is_submission_frozen() || crate::present::world_anchor_reached() {
                still_waiting.clear();
                break;
            }

            let mut decoded_stages: Vec<(u16, Vec<u8>)> = Vec::with_capacity(stage_srcs.len());
            let mut dec_ok = true;
            let mut borrow_failed = false;
            let mut used_rpf_borrow = false;
            for src in stage_srcs {
                match src {
                    DynStageSource::Pool(off, comp, want_len) => match comp.decode() {
                        Some(b) if b.len() == want_len as usize => decoded_stages.push((off, b)),
                        _ => {
                            dec_ok = false;
                            break;
                        }
                    },
                    DynStageSource::RpfBorrow {
                        ptr_off,
                        dxil_blake3,
                        dxil_len,
                        rpf_payload_off,
                        rpf_payload_len,
                    } => {
                        used_rpf_borrow = true;
                        if let Some(cached) = rpf_stage_cache.get(&dxil_blake3) {
                            decoded_stages.push((ptr_off, cached.clone()));
                        } else {
                            let t_br = Instant::now();
                            match pso_stream_key::borrow_dxil_from_rpf(
                                rpf_bytes,
                                rpf_payload_off,
                                rpf_payload_len,
                                dxil_len,
                                &dxil_blake3,
                            ) {
                                Ok(dxil) => {
                                    let bus = t_br.elapsed().as_micros() as u64;
                                    OD_PRELOAD_DYN_RPF_BORROW_STAGES.fetch_add(1, Ordering::Relaxed);
                                    OD_PRELOAD_DYN_RPF_BORROW_BYTES
                                        .fetch_add(rpf_payload_len as u64, Ordering::Relaxed);
                                    OD_PRELOAD_DYN_RPF_BORROW_US.fetch_add(bus, Ordering::Relaxed);
                                    rpf_stage_cache.insert(dxil_blake3, dxil.clone());
                                    decoded_stages.push((ptr_off, dxil));
                                }
                                Err(reason) => {
                                    OD_PRELOAD_DYN_RPF_FAIL.fetch_add(1, Ordering::Relaxed);
                                    if self.rpf_borrow_fail_logged < 8 {
                                        self.rpf_borrow_fail_logged += 1;
                                        safety::log_line(&format!(
                                            "WARN: PSO_DYN_PRELOAD_RPF_BORROW_FAIL (#{}) key={} off={rpf_payload_off:#x} len={rpf_payload_len} reason={reason} -> fallback to shader_pool",
                                            self.rpf_borrow_fail_logged,
                                            hex16(&ent.disk_key),
                                        ));
                                    }
                                    borrow_failed = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if borrow_failed {
                skip_sh_this_pass += 1;
                still_waiting.push(ei);
                continue;
            }
            if !dec_ok {
                OD_PRELOAD_DYN_MISS.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let Some(rs) = get_or_create_rts0(ent.rts0_idx) else {
                OD_PRELOAD_DYN_MISS.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let lay_opt = if ent.layout_ptr_off != u16::MAX && ent.layout_idx != u32::MAX {
                self.runtime_layouts.get(ent.layout_idx as usize)
            } else {
                None
            };
            let slen = ent.zeroed_stream.len();
            let stream_buf: &mut [u8] = if slen <= stack_buf.len() {
                &mut stack_buf[..slen]
            } else {
                heap_buf.resize(slen, 0);
                &mut heap_buf[..slen]
            };
            if !rehydrate_bp_gfx_stream_into(
                stream_buf,
                &ent.zeroed_stream,
                ent.rs_ptr_off,
                rs.as_raw() as usize,
                &decoded_stages,
                ent.layout_ptr_off,
                lay_opt,
            ) {
                OD_PRELOAD_DYN_MISS.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if pso_stream_key::hash_pc_pso_stream(stream_buf) != ent.disk_key {
                OD_PRELOAD_DYN_MISS.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let wname = pso_stream_key::format_pso_wname(false, &ent.disk_key);
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: slen,
                pPipelineStateSubobjectStream: stream_buf.as_mut_ptr().cast(),
            };
            let _bg_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
            let t0 = Instant::now();
            let res = {
                let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                let _bb = crate::blackbox::ScopedThreadOp::enter(
                    if ent.is_mesh {
                        crate::blackbox::OP_LOAD_MESH
                    } else {
                        crate::blackbox::OP_LOAD_GFX
                    },
                    "LoadPipeline(DynPreload)",
                    1,
                );
                unsafe {
                    pl.lib
                        .LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &sdesc)
                }
            };
            let us = t0.elapsed().as_micros() as u64;
            step_processed = step_processed.saturating_add(1);
            match res {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    OD_PRELOAD_DYN_US.fetch_add(us, Ordering::Relaxed);
                    OD_PRELOAD_DYN_LOADED.fetch_add(1, Ordering::Relaxed);
                    if used_rpf_borrow {
                        OD_PRELOAD_DYN_RPF_BORROW_PSOS.fetch_add(1, Ordering::Relaxed);
                    }
                    {
                        let mut map = preloaded_dyn_psos().lock();
                        map.entry(ent.disk_key).or_insert(PreloadedDynPso {
                            rts0_idx: ent.rts0_idx,
                            pso,
                        });
                        PRELOADED_DYN_LIVE.store(map.len() as u64, Ordering::Release);
                    }
                    // Dekker race-closure check: if RAGE concurrently registered `disk_key` while
                    // `LoadPipeline` ran, claim and attach immediately so nothing is orphaned.
                    let race_bp = {
                        let r = store_rw.read();
                        r.by_key
                            .get(&ck)
                            .copied()
                            .and_then(|id| r.bps.get(id as usize).and_then(|o| o.as_ref()).cloned())
                    };
                    if let Some(bp) = race_bp {
                        let exp_rts0 =
                            decode_rts0_tag(bp.rts0_idx_tagged, g6pr_store().view.num_rts0);
                        if let Some(taken) = take_preloaded_dyn_pso(ent.disk_key, exp_rts0) {
                            if attach_preloaded_pso_to_bp(&bp, taken) {
                                OD_PRELOAD_DYN_RACE_ATTACH.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Err(_) => {
                    OD_PRELOAD_DYN_MISS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        self.pending = still_waiting;
        if !self.yielded_early {
            self.preload_pass_done = true;
        }
        OD_PRELOAD_DYN_SKIP_SH.store(skip_sh_this_pass, Ordering::Relaxed);
        if self.pending.is_empty() || crate::present::world_anchor_reached() {
            self.release_memory();
            self.log_finish_once();
        }
    }
}

#[inline]
pub fn pso_hot_prewarm_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        if safety::adapter_is_warp() || crate::blackbox::is_prewarm_mode() {
            return false;
        }
        match std::env::var("GTA6_PSO_HOT_PREWARM") {
            Ok(s) => !matches!(s.trim(), "0" | "false" | "FALSE" | "off" | "OFF"),
            Err(_) => true,
        }
    })
}

/// `GTA6_PSO_HOT_LARGE_CS_BYTES` (default `100_000` B; `0` disables): automatically classifies
/// large compute PSOs (>= 100 KB DXIL, primarily `CS_RaytracingResolve` variants) into Tier-2
/// boot prewarm even before a Step 8 seed refresh.
#[inline]
fn hot_prewarm_large_cs_bytes() -> usize {
    static V: OnceLock<usize> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GTA6_PSO_HOT_LARGE_CS_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(100_000)
    })
}

/// Computes RAM- and LRU-bounded hot-prewarm enqueue cap so 32 GiB / Normal-pressure systems
/// hold the full active working set (~2,700-3,500 PSOs) without truncating tail Mesh shaders
/// while leaving >= 512 free LRU slots for dynamic gameplay binds.
pub(crate) fn resolve_hot_prewarm_cap(eff_lru_cap: usize, avail_phys_bytes: u64) -> usize {
    if let Ok(s) = std::env::var("GTA6_PSO_HOT_PREWARM_CAP") {
        if let Ok(n) = s.trim().parse::<usize>() {
            return n.clamp(256, eff_lru_cap.max(256));
        }
    }
    const GIB: u64 = 1024 * 1024 * 1024;
    if eff_lru_cap >= 4096 && (avail_phys_bytes == 0 || avail_phys_bytes >= 8 * GIB) {
        (eff_lru_cap * 7 / 8).clamp(256, 3584)
    } else {
        (eff_lru_cap * 3 / 4).clamp(256, 2560)
    }
}

/// Computes Tier-2 (seed/rage/large-CS) cap within total `cap`, reserving exact headroom for
/// the Tier-1 union (`local_hot_keys` ∪ `heavy`, immutable after startup) without wasting empty
/// slots on clean Session 1 (`tier1_expected == 0`) where the full built-in seed (~3,200 PSOs)
/// must enqueue without dropping late-registered tail Mesh shaders.
pub(crate) fn resolve_hot_prewarm_tier2_cap(cap: usize, tier1_expected: usize) -> usize {
    let max_reserve = cap.saturating_sub(256);
    let reserve = tier1_expected.min(max_reserve);
    cap.saturating_sub(reserve)
}

/// Computes RAM- and CPU-bounded parallel worker count for in-process hot-set prewarming (0..=4).
/// Caps 6-core/12-thread CPUs to <= 2 workers so loading/cutscene audio & render threads never starve.
pub(crate) fn resolve_in_process_hot_threads(cpus: usize, avail_phys_bytes: u64) -> usize {
    if let Ok(s) = std::env::var("GTA6_PSO_HOT_PREWARM_THREADS") {
        if let Ok(n) = s.trim().parse::<usize>() {
            return n.min(6);
        }
    }
    const GIB: u64 = 1024 * 1024 * 1024;
    if avail_phys_bytes > 0 && avail_phys_bytes < 4 * GIB {
        0
    } else if avail_phys_bytes > 0 && avail_phys_bytes < 6 * GIB {
        1
    } else if cpus <= 8 {
        1
    } else if cpus <= 12 || (avail_phys_bytes > 0 && avail_phys_bytes < 10 * GIB) {
        2
    } else {
        (cpus / 4).clamp(2, 4)
    }
}

fn query_avail_phys_bytes() -> u64 {
    let mut ms: windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX =
        unsafe { std::mem::zeroed() };
    ms.dwLength =
        std::mem::size_of::<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX>() as u32;
    if unsafe { windows_sys::Win32::System::SystemInformation::GlobalMemoryStatusEx(&mut ms) } != 0
    {
        ms.ullAvailPhys
    } else {
        0
    }
}

struct InProcessHotSets {
    /// Tier 1: locally observed bound PSOs from previous sessions (`pso_hot_keys_w*_v6.bin`).
    local_keys: FxHashSet<[u8; 16]>,
    /// Tier 2: wave-matched offline Step-8 hot seed (`pso_hot_seed_w*_v6.bin`).
    seed_keys: FxHashSet<[u8; 16]>,
}

fn in_process_hot_sets() -> &'static InProcessHotSets {
    static SETS: OnceLock<InProcessHotSets> = OnceLock::new();
    SETS.get_or_init(|| {
        let mut local_keys = FxHashSet::default();
        let mut seed_keys = FxHashSet::default();
        if let Some(g) = device::try_gpu() {
            if !g.caps.is_warp {
                // Read Tier-1 local keys through `hot_pso_keys()` so legacy bloated files and
                // mismatched-fingerprint files are reset & rewritten cleanly in a single place.
                {
                    let r = hot_pso_keys().read();
                    for &k in &r.keys {
                        local_keys.insert(k);
                    }
                }
                if let Ok(bytes) = std::fs::read(pso_hot_seed_path(false)) {
                    let cur_hash = current_g6pr_hash();
                    let (parsed, _status) = parse_hot_pso_keys_bytes(&bytes, cur_hash, 8192);
                    for k in parsed {
                        seed_keys.insert(k);
                    }
                }
            }
        }
        InProcessHotSets {
            local_keys,
            seed_keys,
        }
    })
}

struct HotPrewarmQueue {
    high_prio: std::collections::VecDeque<u32>,
    normal_prio: std::collections::VecDeque<u32>,
    enqueued_cap: usize,
    tier2_cap: usize,
}

struct HotPrewarmPool {
    mtx: std::sync::Mutex<HotPrewarmQueue>,
    cv: std::sync::Condvar,
}

static HOT_PREWARM_POOL: OnceLock<Option<Arc<HotPrewarmPool>>> = OnceLock::new();

fn log_hot_prewarm_anchor_snapshot() {
    if !pso_hot_prewarm_enabled() || HOT_PREWARM_WORKERS_STARTED.load(Ordering::Relaxed) == 0 {
        return;
    }
    let queued = HOT_PREWARM_QUEUED.load(Ordering::Relaxed);
    let q_t1 = HOT_PREWARM_QUEUED_T1.load(Ordering::Relaxed);
    let q_t2 = HOT_PREWARM_QUEUED_T2.load(Ordering::Relaxed);
    let drop_cap = HOT_PREWARM_DROPPED_CAP.load(Ordering::Relaxed);
    let done = HOT_PREWARM_DONE.load(Ordering::Relaxed);
    let pre_done = HOT_PREWARM_PRE_ANCHOR_DONE.load(Ordering::Relaxed);
    let post_done = HOT_PREWARM_POST_ANCHOR_DONE.load(Ordering::Relaxed);
    let inflight = HOT_PREWARM_INFLIGHT.load(Ordering::Acquire);
    let pending = queued.saturating_sub(done);
    let first_us = HOT_PREWARM_FIRST_DONE_US.load(Ordering::Relaxed);
    let last_us = HOT_PREWARM_LAST_DONE_US.load(Ordering::Relaxed);
    let active_span_ms = last_us.saturating_sub(first_us) as f64 / 1000.0;
    let last_done_s = last_us as f64 / 1_000_000.0;
    let drained = pending == 0 && inflight == 0;
    safety::log_line(&format!(
        "PSO_HOT_PREWARM_ANCHOR: queued={queued}(t1={q_t1},t2={q_t2},drop_cap={drop_cap}) done={done}(pre={pre_done},post={post_done}) inflight={inflight} pending={pending} prewarm_n={} prewarm_ms={:.1} skip_live={} miss_skip={} yielded_fg={} active_span_ms={active_span_ms:.1} last_done_s={last_done_s:.2} drained={drained} dyn_preload=(loaded={},claimed={},live={},ms={:.1},skip_sh={},miss={},rpf_psos={},rpf_st={},rpf_fail={},rpf_ms={:.2})",
        OD_PREWARM_N.load(Ordering::Relaxed),
        OD_PREWARM_US.load(Ordering::Relaxed) as f64 / 1000.0,
        OD_PREWARM_SKIPPED_LIVE.load(Ordering::Relaxed),
        OD_PREWARM_MISS_SKIPPED.load(Ordering::Relaxed),
        HOT_PREWARM_YIELDED_FG.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_LOADED.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_CLAIMED.load(Ordering::Relaxed),
        PRELOADED_DYN_LIVE.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_US.load(Ordering::Relaxed) as f64 / 1000.0,
        OD_PRELOAD_DYN_SKIP_SH.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_MISS.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_RPF_BORROW_PSOS.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_RPF_BORROW_STAGES.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_RPF_FAIL.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_RPF_BORROW_US.load(Ordering::Relaxed) as f64 / 1000.0,
    ));
}

fn hot_prewarm_pool() -> Option<&'static Arc<HotPrewarmPool>> {
    HOT_PREWARM_POOL
        .get_or_init(|| {
            if !pso_hot_prewarm_enabled() {
                return None;
            }
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let avail_phys = query_avail_phys_bytes();
            let n_workers = resolve_in_process_hot_threads(cpus, avail_phys);
            if n_workers == 0 {
                safety::log_line(&format!(
                    "PSO_HOT_PREWARM: skipped (low AvailPhys={:.2} GiB < 4.0 GiB)",
                    avail_phys as f64 / (1024.0 * 1024.0 * 1024.0)
                ));
                return None;
            }
            let cap = resolve_hot_prewarm_cap(effective_pso_lru_cap(), avail_phys);
            let sets = in_process_hot_sets();
            let heavy_targets = heavy_prewarm_targets();
            let heavy_n = heavy_targets.len();
            let heavy_extra = heavy_targets
                .iter()
                .filter(|k| !sets.local_keys.contains(&k.disk_key))
                .count();
            let tier1_expected = sets.local_keys.len().saturating_add(heavy_extra);
            let tier2_cap = resolve_hot_prewarm_tier2_cap(cap, tier1_expected);
            let _ = HOT_PREWARM_ARM_INSTANT.set(Instant::now());
            let pool = Arc::new(HotPrewarmPool {
                mtx: std::sync::Mutex::new(HotPrewarmQueue {
                    high_prio: std::collections::VecDeque::with_capacity(
                        tier1_expected.min(cap).max(64),
                    ),
                    normal_prio: std::collections::VecDeque::with_capacity(cap.min(3584)),
                    enqueued_cap: cap,
                    tier2_cap,
                }),
                cv: std::sync::Condvar::new(),
            });
            HOT_PREWARM_WORKERS_STARTED.store(n_workers as u32, Ordering::Release);
            safety::log_line(&format!(
                "PSO_HOT_PREWARM armed: workers={n_workers} cap={cap} tier2_cap={tier2_cap} avail_phys={:.2}GiB seed_rage={} local_hot={} seed_hot={} heavy={} large_cs_min={}B",
                avail_phys as f64 / (1024.0 * 1024.0 * 1024.0),
                crate::pso_heavy_keys::HOT_PSO_RAGE_HASHES.len(),
                sets.local_keys.len(),
                sets.seed_keys.len(),
                heavy_n,
                hot_prewarm_large_cs_bytes(),
            ));
            for wi in 0..n_workers {
                let p = Arc::clone(&pool);
                let _ = std::thread::Builder::new()
                    .name(format!("gta6-pso-hot-{wi}"))
                    .spawn(move || {
                        HOT_PREWARM_WORKERS_ACTIVE.fetch_add(1, Ordering::AcqRel);
                        // Pre-anchor on >12-thread CPUs use BELOW_NORMAL (-1) so loading-screen
                        // prewarm drains ahead of WORLD_ANCHOR; keep LOWEST (-2) on <=12T CPUs
                        // and always drop to LOWEST (-2) once 3D world is active.
                        let mut cur_prio: i32 = if cpus > 12 { -1 } else { -2 };
                        unsafe {
                            let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                                windows_sys::Win32::System::Threading::GetCurrentThread(),
                                cur_prio,
                            );
                        }
                        let t_worker_start = Instant::now();
                        let deadline = Instant::now() + Duration::from_secs(15);
                        while device::try_gpu().is_none() && Instant::now() < deadline {
                            if safety::is_submission_frozen() {
                                HOT_PREWARM_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        if safety::is_submission_frozen() || device::try_gpu().is_none() {
                            HOT_PREWARM_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                            return;
                        }
                        {
                            let _init_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                            let _ = g6pr_store();
                            if pso_disk_lib().is_none_or(|pl| !pl.has_loaded_cache) {
                                HOT_PREWARM_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                                return;
                            }
                        }
                        let mut processed = 0u64;
                        let mut idle_ticks = 0u32;
                        let mut dyn_runner = (wi == 0).then(DynPreloadRunner::new);
                        loop {
                            if safety::is_submission_frozen() {
                                break;
                            }
                            // Once in 3D (`WORLD_ANCHOR`), retire extra workers immediately and
                            // drop worker 0 priority to LOWEST so 3D has zero CPU/driver contention.
                            let in_world = crate::present::world_anchor_reached();
                            if in_world && wi > 0 {
                                break;
                            }
                            if in_world {
                                if let Some(ref mut dr) = dyn_runner {
                                    dr.finish_on_anchor();
                                }
                            }
                            if in_world && cur_prio > -2 {
                                cur_prio = -2;
                                unsafe {
                                    let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                                        windows_sys::Win32::System::Threading::GetCurrentThread(),
                                        -2,
                                    );
                                }
                            }
                            // Fast check for pre-registration hot-seed preload on worker 0 BEFORE
                            // blocking on the 200ms condvar timeout so dynamic hot blueprints
                            // (`bp_id >= 74,198`) finish preloading ahead of `WORLD_ANCHOR`.
                            let mut run_dyn_mode = DynPreloadStepMode::Wait;
                            let bp_opt = {
                                let mut g = p.mtx.lock().unwrap_or_else(|e| e.into_inner());
                                if g.high_prio.is_empty() && g.normal_prio.is_empty() {
                                    let mode = if !in_world {
                                        dyn_runner
                                            .as_ref()
                                            .map_or(DynPreloadStepMode::Wait, |dr| {
                                                dr.step_mode(idle_ticks)
                                            })
                                    } else {
                                        DynPreloadStepMode::Wait
                                    };
                                    if mode != DynPreloadStepMode::Wait {
                                        run_dyn_mode = mode;
                                        None
                                    } else {
                                        let (g2, _) = p
                                            .cv
                                            .wait_timeout(g, Duration::from_millis(200))
                                            .unwrap_or_else(|e| e.into_inner());
                                        g = g2;
                                        g.high_prio
                                            .pop_front()
                                            .or_else(|| g.normal_prio.pop_front())
                                    }
                                } else {
                                    g.high_prio
                                        .pop_front()
                                        .or_else(|| g.normal_prio.pop_front())
                                }
                            };
                            if run_dyn_mode != DynPreloadStepMode::Wait {
                                if let Some(ref mut dr) = dyn_runner {
                                    dr.step(&p, cap, run_dyn_mode);
                                }
                                idle_ticks = 0;
                                continue;
                            }
                            let Some(bp_id) = bp_opt else {
                                idle_ticks = idle_ticks.saturating_add(1);
                                // Retire worker 0 cleanly after 3.0s idle post-anchor (15 * 200ms).
                                if in_world && idle_ticks >= 15 {
                                    break;
                                }
                                continue;
                            };
                            idle_ticks = 0;

                            // RAM & memory-pressure guard every 16 items.
                            if (processed & 0xF) == 0 {
                                let av = query_avail_phys_bytes();
                                let low_ram = av > 0 && av < 1536 * 1024 * 1024;
                                let high_p = crate::mem_pressure::level()
                                    >= crate::mem_pressure::PressureLevel::High;
                                if low_ram || high_p {
                                    HOT_PREWARM_PAUSED_RAM.fetch_add(1, Ordering::Relaxed);
                                    if in_world {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(250));
                                    continue;
                                }
                            }
                            // True foreground yield: never storm the driver's internal PipelineLibrary
                            // mutex while a foreground render thread is loading or compiling a PSO.
                            let mut yield_waited_ms = 0u32;
                            let step_ms = if in_world { 8u32 } else { 2u32 };
                            while (FG_LOADING_PLIB.load(Ordering::Acquire) > 0
                                || PSO_COMPILING.load(Ordering::Acquire) > 0)
                                && yield_waited_ms < 250
                            {
                                if safety::is_submission_frozen()
                                    || (wi > 0 && crate::present::world_anchor_reached())
                                {
                                    break;
                                }
                                if yield_waited_ms == 0 {
                                    HOT_PREWARM_YIELDED_FG.fetch_add(1, Ordering::Relaxed);
                                }
                                std::thread::sleep(Duration::from_millis(step_ms as u64));
                                yield_waited_ms = yield_waited_ms.saturating_add(step_ms);
                            }
                            if safety::is_submission_frozen()
                                || (wi > 0 && crate::present::world_anchor_reached())
                            {
                                break;
                            }

                            let _mat_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                            HOT_PREWARM_INFLIGHT.fetch_add(1, Ordering::AcqRel);
                            let _ = materialize_bp_pso_inner(bp_id, true);
                            HOT_PREWARM_INFLIGHT.fetch_sub(1, Ordering::AcqRel);
                            processed = processed.saturating_add(1);
                            HOT_PREWARM_DONE.fetch_add(1, Ordering::Relaxed);
                            if crate::present::world_anchor_reached() {
                                HOT_PREWARM_POST_ANCHOR_DONE.fetch_add(1, Ordering::Relaxed);
                            } else {
                                HOT_PREWARM_PRE_ANCHOR_DONE.fetch_add(1, Ordering::Relaxed);
                            }
                            if let Some(arm_t) = HOT_PREWARM_ARM_INSTANT.get() {
                                let now_us = arm_t.elapsed().as_micros() as u64;
                                let _ = HOT_PREWARM_FIRST_DONE_US.compare_exchange(
                                    0,
                                    now_us,
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                );
                                HOT_PREWARM_LAST_DONE_US.fetch_max(now_us, Ordering::Relaxed);
                            }
                            // Pace post-anchor prewarm on <= 12-thread CPUs so 3D startup & audio
                            // suffer negligible background CPU/driver contention.
                            if in_world && cpus <= 12 {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        let left = HOT_PREWARM_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel) - 1;
                        if left == 0 {
                            let first_us = HOT_PREWARM_FIRST_DONE_US.load(Ordering::Relaxed);
                            let last_us = HOT_PREWARM_LAST_DONE_US.load(Ordering::Relaxed);
                            let active_span_ms = last_us.saturating_sub(first_us) as f64 / 1000.0;
                            let last_done_s = last_us as f64 / 1_000_000.0;
                            safety::log_line(&format!(
                                "PSO_HOT_PREWARM_SUMMARY: queued={}(t1={},t2={},drop_cap={}) done={}(pre={},post={}) prewarm_n={} prewarm_ms={:.1} skip_live={} miss_skip={} yielded_fg={} ram_pauses={} active_span_ms={active_span_ms:.1} last_done_s={last_done_s:.2} thread_wall={:.2}s dyn_preload=(loaded={},claimed={},race={},live={},ms={:.1},skip_sh={},miss={},rts0_mm={},rpf_psos={},rpf_st={},rpf_fail={},rpf_kb={:.1},rpf_ms={:.2},descs_b={},descs_ms={:.2})",
                                HOT_PREWARM_QUEUED.load(Ordering::Relaxed),
                                HOT_PREWARM_QUEUED_T1.load(Ordering::Relaxed),
                                HOT_PREWARM_QUEUED_T2.load(Ordering::Relaxed),
                                HOT_PREWARM_DROPPED_CAP.load(Ordering::Relaxed),
                                HOT_PREWARM_DONE.load(Ordering::Relaxed),
                                HOT_PREWARM_PRE_ANCHOR_DONE.load(Ordering::Relaxed),
                                HOT_PREWARM_POST_ANCHOR_DONE.load(Ordering::Relaxed),
                                OD_PREWARM_N.load(Ordering::Relaxed),
                                OD_PREWARM_US.load(Ordering::Relaxed) as f64 / 1000.0,
                                OD_PREWARM_SKIPPED_LIVE.load(Ordering::Relaxed),
                                OD_PREWARM_MISS_SKIPPED.load(Ordering::Relaxed),
                                HOT_PREWARM_YIELDED_FG.load(Ordering::Relaxed),
                                HOT_PREWARM_PAUSED_RAM.load(Ordering::Relaxed),
                                t_worker_start.elapsed().as_secs_f64(),
                                OD_PRELOAD_DYN_LOADED.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_CLAIMED.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RACE_ATTACH.load(Ordering::Relaxed),
                                PRELOADED_DYN_LIVE.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_US.load(Ordering::Relaxed) as f64 / 1000.0,
                                OD_PRELOAD_DYN_SKIP_SH.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_MISS.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RTS0_MISMATCH.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RPF_BORROW_PSOS.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RPF_BORROW_STAGES.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RPF_FAIL.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_RPF_BORROW_BYTES.load(Ordering::Relaxed) as f64 / 1024.0,
                                OD_PRELOAD_DYN_RPF_BORROW_US.load(Ordering::Relaxed) as f64 / 1000.0,
                                OD_PRELOAD_DYN_FILE_BYTES.load(Ordering::Relaxed),
                                OD_PRELOAD_DYN_DECODE_US.load(Ordering::Relaxed) as f64 / 1000.0,
                            ));
                        }
                    });
            }
            Some(pool)
        })
        .as_ref()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotPrewarmTier {
    None,
    /// Locally observed bound PSO or empirically heavy PSO: highest queue priority and reserved cap.
    Tier1LocalOrHeavy,
    /// Offline seed, wave-agnostic RAGE hash, or large compute DXIL payload (>= 100 KB).
    Tier2SeedOrLargeCs,
}

#[inline]
fn classify_hot_prewarm_tier(
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
) -> HotPrewarmTier {
    let sets = in_process_hot_sets();
    if heavy_prewarm_targets().contains(&cache_key) || sets.local_keys.contains(&cache_key.disk_key)
    {
        return HotPrewarmTier::Tier1LocalOrHeavy;
    }
    let min_cs = hot_prewarm_large_cs_bytes();
    let is_large_cs = cache_key.is_comp && min_cs > 0 && cs_payload_bytes >= min_cs;
    if sets.seed_keys.contains(&cache_key.disk_key)
        || crate::pso_heavy_keys::is_hot_rage_hash(rage_hash)
        || is_large_cs
    {
        return HotPrewarmTier::Tier2SeedOrLargeCs;
    }
    HotPrewarmTier::None
}

#[inline]
fn maybe_enqueue_in_process_hot_prewarm(
    bp: &PsoBlueprint,
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
) {
    if !pso_hot_prewarm_enabled() {
        if !bp.hot_enqueued.swap(true, Ordering::AcqRel) {
            maybe_enqueue_heavy_prewarm(cache_key, bp.bp_id);
        }
        return;
    }
    let tier = classify_hot_prewarm_tier(cache_key, rage_hash, cs_payload_bytes);
    if tier == HotPrewarmTier::None {
        return;
    }
    if bp.hot_enqueued.load(Ordering::Acquire) {
        return;
    }
    let Some(pool) = hot_prewarm_pool() else {
        return;
    };
    let mut g = pool.mtx.lock().unwrap_or_else(|e| e.into_inner());
    let q_now = HOT_PREWARM_QUEUED.load(Ordering::Relaxed) as usize;
    if q_now >= g.enqueued_cap {
        HOT_PREWARM_DROPPED_CAP.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if tier == HotPrewarmTier::Tier2SeedOrLargeCs {
        let t2_now = HOT_PREWARM_QUEUED_T2.load(Ordering::Relaxed) as usize;
        if t2_now >= g.tier2_cap {
            HOT_PREWARM_DROPPED_CAP.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    if bp.hot_enqueued.swap(true, Ordering::AcqRel) {
        return;
    }
    match tier {
        HotPrewarmTier::Tier1LocalOrHeavy => {
            g.high_prio.push_back(bp.bp_id);
            HOT_PREWARM_QUEUED_T1.fetch_add(1, Ordering::Relaxed);
        }
        HotPrewarmTier::Tier2SeedOrLargeCs => {
            g.normal_prio.push_back(bp.bp_id);
            HOT_PREWARM_QUEUED_T2.fetch_add(1, Ordering::Relaxed);
        }
        HotPrewarmTier::None => unreachable!(),
    }
    HOT_PREWARM_QUEUED.fetch_add(1, Ordering::Relaxed);
    pool.cv.notify_one();
}

/// Default-OFF diagnostic (`GTA6_DIAG_DUMP_BOUND_PSOS=<path>`): dumps every unique PSO blueprint
/// that was actually bound during the session (`kind\trage_hash\tdisk_key`) so wave-agnostic
/// boot+3D hot-set seeds can be generated empirically without hardcoding.
fn maybe_dump_bound_psos_diag(reason: &str) {
    let Ok(out_path) = std::env::var("GTA6_DIAG_DUMP_BOUND_PSOS") else {
        return;
    };
    let trimmed = out_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(rw) = OD_STORE.get() else {
        return;
    };
    let Some(r) = rw.try_read_for(Duration::from_millis(150)) else {
        return;
    };
    let mut out = String::from("kind\trage_hash\tdisk_key\n");
    let mut cnt = 0usize;
    for bp_opt in &r.bps {
        let Some(bp) = bp_opt.as_ref() else {
            continue;
        };
        if !bp.ever_bound.load(Ordering::Relaxed) {
            continue;
        }
        let kind = match &bp.kind {
            PsoBlueprintKind::Compute { .. } => "comp",
            PsoBlueprintKind::Graphics { is_mesh: true, .. } => "mesh",
            PsoBlueprintKind::Graphics { is_mesh: false, .. } => "gfx",
        };
        use std::fmt::Write as _;
        let _ = writeln!(out, "{kind}\t{:#018x}\t{}", bp.first_rage_hash, hex16(&bp.disk_key));
        cnt += 1;
    }
    if std::fs::write(trimmed, out.as_bytes()).is_ok() {
        safety::log_line(&format!(
            "DIAG_DUMP_BOUND_PSOS[{reason}]: wrote {cnt} bound PSOs -> {trimmed}"
        ));
    }
}

fn heavy_prewarm_tx() -> &'static std::sync::mpsc::Sender<u32> {
    HEAVY_PREWARM_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<u32>();
        let _ = std::thread::Builder::new()
            .name("gta6-pso-heavy-prewarm".into())
            .spawn(move || {
                unsafe {
                    let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                        windows_sys::Win32::System::Threading::GetCurrentThread(),
                        -1, // THREAD_PRIORITY_BELOW_NORMAL
                    );
                }
                // Wait briefly for NativeGpu & disk library if startup queued early.
                let deadline = Instant::now() + Duration::from_secs(10);
                while device::try_gpu().is_none() && Instant::now() < deadline {
                    if safety::is_submission_frozen() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if safety::is_submission_frozen() || device::try_gpu().is_none() {
                    return;
                }
                {
                    let _init_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                    let _ = g6pr_store();
                    if pso_disk_lib().is_none_or(|pl| !pl.has_loaded_cache) {
                        // Cold cache (no disk library) -> never cold-compile in background.
                        return;
                    }
                }
                loop {
                    if safety::is_submission_frozen() {
                        break;
                    }
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(bp_id) => {
                            if safety::is_submission_frozen() {
                                break;
                            }
                            if FG_LOADING_PLIB.load(Ordering::Relaxed) > 0
                                || PSO_COMPILING.load(Ordering::Relaxed) > 0
                            {
                                std::thread::yield_now();
                            }
                            let _mat_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                            let _ = materialize_bp_pso_inner(bp_id, true);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        tx
    })
}

#[inline]
fn maybe_enqueue_heavy_prewarm(cache_key: PsoCacheKey, bp_id: u32) {
    if heavy_prewarm_targets().contains(&cache_key) {
        let _ = heavy_prewarm_tx().send(bp_id);
    }
}

fn compute_percentiles_us(cell: &OnceLock<Mutex<Vec<u32>>>) -> (usize, u32, u32, u32, u32) {
    let Some(mtx) = cell.get() else {
        return (0, 0, 0, 0, 0);
    };
    let mut vals = mtx.lock().clone();
    if vals.is_empty() {
        return (0, 0, 0, 0, 0);
    }
    vals.sort_unstable();
    let n = vals.len();
    let p50 = vals[(n - 1) * 50 / 100];
    let p95 = vals[(n - 1) * 95 / 100];
    let p99 = vals[(n - 1) * 99 / 100];
    let max = vals[n - 1];
    (n, p50, p95, p99, max)
}

fn format_lat_hist(arr: &[AtomicU64; 10]) -> String {
    const LABELS: [&str; 10] = [
        "<50u", "50-100u", "100-250u", "250-500u", "0.5-1m", "1-2m", "2-5m", "5-10m", "10-20m",
        ">=20m",
    ];
    let mut parts = Vec::with_capacity(10);
    for (lbl, slot) in LABELS.iter().zip(arr.iter()) {
        let v = slot.load(Ordering::Relaxed);
        if v > 0 {
            parts.push(format!("{lbl}:{v}"));
        }
    }
    format!("[{}]", parts.join(","))
}

enum BpRootSig {
    Rts0(u32),
    Owned(ID3D12RootSignature),
}
unsafe impl Send for BpRootSig {}
unsafe impl Sync for BpRootSig {}

impl BpRootSig {
    fn resolve(&self) -> Option<ID3D12RootSignature> {
        match self {
            Self::Rts0(idx) => get_or_create_rts0(*idx),
            Self::Owned(rs) => Some(rs.clone()),
        }
    }
}

struct CompressedDxil {
    uncomp_len: u32,
    is_compressed: bool,
    data: Box<[u8]>,
}

impl CompressedDxil {
    fn encode(dxil: &[u8]) -> Self {
        if dxil.len() >= 256 {
            let bound = zlib_rs::compress_bound(dxil.len());
            let mut out = vec![0u8; bound];
            let cfg = zlib_rs::DeflateConfig {
                window_bits: 15,
                ..zlib_rs::DeflateConfig::new(1)
            };
            let (comp, rc) = zlib_rs::compress_slice(&mut out, dxil, cfg);
            if rc == zlib_rs::ReturnCode::Ok && comp.len() + 32 < dxil.len() {
                let clen = comp.len();
                out.truncate(clen);
                return Self {
                    uncomp_len: dxil.len() as u32,
                    is_compressed: true,
                    data: out.into_boxed_slice(),
                };
            }
        }
        Self {
            uncomp_len: dxil.len() as u32,
            is_compressed: false,
            data: dxil.to_vec().into_boxed_slice(),
        }
    }

    fn stored_bytes(&self) -> usize {
        self.data.len()
    }

    fn decode(&self) -> Option<Vec<u8>> {
        if !self.is_compressed {
            return Some(self.data.to_vec());
        }
        let target_len = self.uncomp_len as usize;
        let mut out = vec![0u8; target_len];
        let cfg = zlib_rs::InflateConfig { window_bits: 15 };
        let (slice, rc) = zlib_rs::decompress_slice(&mut out, &self.data, cfg);
        if rc == zlib_rs::ReturnCode::Ok && slice.len() == target_len {
            Some(out)
        } else {
            None
        }
    }
}

enum PsoBlueprintKind {
    Graphics {
        is_mesh: bool,
        db_en: bool,
        root_sig: BpRootSig,
        rs_ptr_off: u16,
        zeroed_stream: Box<[u8]>,
        stages: Box<[(u16, Arc<CompressedDxil>)]>,
        layout_ptr_off: u16,
        layout: Option<Arc<HotDescRuntimeLayout>>,
    },
    Compute {
        root_sig: BpRootSig,
        cs_dxil: Arc<CompressedDxil>,
        node_mask: u32,
        flags: i32,
    },
}

struct PsoBlueprint {
    bp_id: u32,
    disk_key: [u8; 16],
    first_rage_hash: u64,
    rts0_idx_tagged: u32,
    reg_post_anchor: bool,
    kind: PsoBlueprintKind,
    load_lock: Mutex<()>,
    ever_bound: AtomicBool,
    failed: AtomicBool,
    db_counted: AtomicBool,
    hot_enqueued: AtomicBool,
}
unsafe impl Send for PsoBlueprint {}
unsafe impl Sync for PsoBlueprint {}

impl PsoBlueprint {
    fn payload_bytes(&self) -> u64 {
        match &self.kind {
            PsoBlueprintKind::Graphics {
                zeroed_stream,
                stages,
                ..
            } => {
                let sh: u64 = stages.iter().map(|(_, c)| c.uncomp_len as u64).sum();
                sh.saturating_add(zeroed_stream.len() as u64)
            }
            PsoBlueprintKind::Compute { cs_dxil, .. } => cs_dxil.uncomp_len as u64,
        }
    }
}

struct OnDemandStore {
    by_key: FxHashMap<PsoCacheKey, u32>,
    bps: Vec<Option<Arc<PsoBlueprint>>>,
    shader_pool: FxHashMap<[u8; 16], Arc<CompressedDxil>>,
    layout_pool: FxHashMap<Vec<HotInputElem>, Arc<HotDescRuntimeLayout>>,
    shader_bytes: usize,
    shader_raw_bytes: usize,
    stream_bytes: usize,
    layout_bytes: usize,
}

impl OnDemandStore {
    fn new() -> Self {
        let mut bps = Vec::with_capacity(4096);
        bps.push(None); // ID 0 reserved (invalid)
        Self {
            by_key: FxHashMap::default(),
            bps,
            shader_pool: FxHashMap::default(),
            layout_pool: FxHashMap::default(),
            shader_bytes: 0,
            shader_raw_bytes: 0,
            stream_bytes: 0,
            layout_bytes: 0,
        }
    }

    fn intern_shader_encoded(
        &mut self,
        hash: [u8; 16],
        pre_encoded: Option<Arc<CompressedDxil>>,
        dxil: &[u8],
    ) -> Arc<CompressedDxil> {
        if let Some(existing) = self.shader_pool.get(&hash) {
            return Arc::clone(existing);
        }
        let arc = pre_encoded.unwrap_or_else(|| Arc::new(CompressedDxil::encode(dxil)));
        self.shader_bytes = self.shader_bytes.saturating_add(arc.stored_bytes());
        self.shader_raw_bytes = self.shader_raw_bytes.saturating_add(arc.uncomp_len as usize);
        self.shader_pool.insert(hash, Arc::clone(&arc));
        arc
    }

    fn intern_layout(&mut self, elems: Vec<HotInputElem>) -> Arc<HotDescRuntimeLayout> {
        if let Some(existing) = self.layout_pool.get(&elems) {
            return Arc::clone(existing);
        }
        let approx = elems.len() * 64 + elems.iter().map(|e| e.semantic_name.len() + 1).sum::<usize>();
        let rt = Arc::new(build_runtime_layout_from_elems(&elems));
        self.layout_bytes = self.layout_bytes.saturating_add(approx);
        self.layout_pool.insert(elems, Arc::clone(&rt));
        rt
    }

    fn approx_ram_bytes(&self) -> usize {
        self.shader_bytes
            .saturating_add(self.stream_bytes)
            .saturating_add(self.layout_bytes)
            .saturating_add(self.bps.len() * std::mem::size_of::<PsoBlueprint>())
            .saturating_add(self.by_key.len() * 48)
    }
}

fn build_runtime_layout_from_elems(lay: &[HotInputElem]) -> HotDescRuntimeLayout {
    let names: Vec<CString> = lay
        .iter()
        .map(|e| CString::new(e.semantic_name.as_slice()).unwrap_or_default())
        .collect();
    let descs: Vec<D3D12_INPUT_ELEMENT_DESC> = lay
        .iter()
        .zip(names.iter())
        .map(|(e, nm)| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(nm.as_ptr().cast()),
            SemanticIndex: e.semantic_index,
            Format: DXGI_FORMAT(e.format as i32),
            InputSlot: e.input_slot,
            AlignedByteOffset: e.aligned_byte_offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(e.input_slot_class),
            InstanceDataStepRate: e.instance_data_step_rate,
        })
        .collect();
    HotDescRuntimeLayout {
        _names: names,
        descs,
    }
}

static OD_STORE: OnceLock<RwLock<OnDemandStore>> = OnceLock::new();

#[inline]
fn od_store() -> &'static RwLock<OnDemandStore> {
    OD_STORE.get_or_init(|| RwLock::new(OnDemandStore::new()))
}

struct PsoLruEntry {
    bp_id: u32,
    pso: ID3D12PipelineState,
}
unsafe impl Send for PsoLruEntry {}

struct PsoLruCache {
    entries: Vec<PsoLruEntry>,
    hand: usize,
}

impl PsoLruCache {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap.min(8192)),
            hand: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_and_evict(
        &mut self,
        bp_id: u32,
        pso: ID3D12PipelineState,
        cur_frame: u32,
        cap: usize,
        min_age: u32,
        max_evicts: usize,
        victims: &mut Vec<ID3D12PipelineState>,
    ) {
        let raw = pso.as_raw() as usize;
        LIVE_PSO_LAST_FRAME[bp_id as usize].store(cur_frame, Ordering::Release);
        self.entries.push(PsoLruEntry { bp_id, pso });
        LIVE_PSO_RAW[bp_id as usize].store(raw, Ordering::Release);
        self.sweep_over_cap(Some(bp_id), cur_frame, cap, min_age, max_evicts, victims);
        let live = self.entries.len() as u64;
        OD_LRU_LIVE.store(live, Ordering::Relaxed);
        OD_LRU_PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
    }

    fn sweep_over_cap(
        &mut self,
        protect_bp_id: Option<u32>,
        cur_frame: u32,
        cap: usize,
        min_age: u32,
        max_evicts: usize,
        victims: &mut Vec<ID3D12PipelineState>,
    ) {
        if self.entries.len() <= cap || max_evicts == 0 {
            return;
        }
        let mut scanned = 0usize;
        let limit = self.entries.len();
        let mut evicted = 0usize;
        while self.entries.len() > cap && scanned < limit && evicted < max_evicts {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            let cand_id = self.entries[self.hand].bp_id;
            let last_f = LIVE_PSO_LAST_FRAME[cand_id as usize].load(Ordering::Acquire);
            let is_cold =
                protect_bp_id != Some(cand_id) && cur_frame.saturating_sub(last_f) >= min_age;
            scanned += 1;
            if is_cold {
                LIVE_PSO_RAW[cand_id as usize].store(0, Ordering::Release);
                let removed = self.entries.swap_remove(self.hand);
                victims.push(removed.pso);
                evicted += 1;
                OD_LRU_EVICTS.fetch_add(1, Ordering::Relaxed);
            } else {
                self.hand += 1;
            }
        }
        if self.entries.len() > cap && evicted == 0 {
            OD_LRU_EVICT_DEFERRED_HOT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

static PSO_LRU: OnceLock<Mutex<PsoLruCache>> = OnceLock::new();

#[inline]
fn pso_lru() -> &'static Mutex<PsoLruCache> {
    PSO_LRU.get_or_init(|| Mutex::new(PsoLruCache::new(pso_lru_cap())))
}

/// Periodic non-blocking LRU trim invoked from `Present` when live resident PSO count
/// exceeds the pressure-adjusted `effective_pso_lru_cap()` (preserving the 8-frame hot guard).
pub fn trim_pso_lru_periodic() {
    let cap = effective_pso_lru_cap();
    if OD_LRU_LIVE.load(Ordering::Relaxed) <= cap as u64 {
        return;
    }
    let Some(mtx) = PSO_LRU.get() else {
        return;
    };
    let cur_f = crate::present::current_frame() as u32;
    let mut victims = Vec::new();
    if let Some(mut lru) = mtx.try_lock() {
        lru.sweep_over_cap(None, cur_f, cap, PSO_LRU_MIN_AGE_FRAMES, 64, &mut victims);
        OD_LRU_LIVE.store(lru.entries.len() as u64, Ordering::Relaxed);
    }
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
}

fn extract_input_elems(ptr: *const u8, cnt: u32) -> Vec<HotInputElem> {
    let n = cnt as usize;
    let mut elems = Vec::with_capacity(n);
    for i in 0..n {
        let e = unsafe { std::slice::from_raw_parts(ptr.add(i * 32), 32) };
        let name_ptr = u64::from_le_bytes(e[0..8].try_into().unwrap()) as *const i8;
        let sem = if !name_ptr.is_null() {
            unsafe { CStr::from_ptr(name_ptr) }.to_bytes().to_vec()
        } else {
            Vec::new()
        };
        elems.push(HotInputElem {
            semantic_name: sem,
            semantic_index: u32::from_le_bytes(e[8..12].try_into().unwrap()),
            format: u32::from_le_bytes(e[12..16].try_into().unwrap()),
            input_slot: u32::from_le_bytes(e[16..20].try_into().unwrap()),
            aligned_byte_offset: u32::from_le_bytes(e[20..24].try_into().unwrap()),
            input_slot_class: i32::from_le_bytes(e[24..28].try_into().unwrap()),
            instance_data_step_rate: u32::from_le_bytes(e[28..32].try_into().unwrap()),
        });
    }
    elems
}

fn register_gfx_blueprint(
    disk_key: [u8; 16],
    key_u64: u64,
    rts0_idx_tagged: u32,
    bytes: &[u8],
    db_en: bool,
    dsv_fmt: u32,
    num_rtvs: u32,
) -> Option<usize> {
    let cache_key = PsoCacheKey {
        is_comp: false,
        disk_key,
    };
    let store_rw = od_store();
    if let Some((bp_id, bp)) = {
        let r = store_rw.read();
        r.by_key
            .get(&cache_key)
            .copied()
            .and_then(|id| r.bps.get(id as usize).and_then(|o| o.as_ref()).map(|b| (id, Arc::clone(b))))
    } {
        OD_REGISTERED_CALLS.fetch_add(1, Ordering::Relaxed);
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if !bp.hot_enqueued.load(Ordering::Acquire) {
                maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, 0);
            }
        }
        let handle = encode_pso_handle(bp_id);
        if db_en && safety::diag_depth_bounds_enabled() {
            diag_register_db_pso(handle, disk_key, key_u64, dsv_fmt, num_rtvs, stream_has_mesh(bytes));
        }
        if safety::diag_topo_audit_enabled() {
            diag_register_topo_pso(handle, disk_key, key_u64, bytes);
        }
        return Some(handle);
    }

    let extracted = pso_stream_key::extract_stream_blueprint(bytes)?;
    let is_mesh = stream_has_mesh(bytes);
    let root_sig = match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
        Some(rts0_idx) => {
            RTS0_PROP_GFX_OK.fetch_add(1, Ordering::Relaxed);
            BpRootSig::Rts0(rts0_idx)
        }
        None => {
            RTS0_PROP_GFX_BAD.fetch_add(1, Ordering::Relaxed);
            let rs_off = extracted.root_sig_ptr_off as usize;
            let rs_raw = u64::from_le_bytes(bytes.get(rs_off..rs_off + 8)?.try_into().ok()?) as *mut c_void;
            let rs = unsafe { ID3D12RootSignature::from_raw_borrowed(&rs_raw) }?.clone();
            BpRootSig::Owned(rs)
        }
    };

    let mut stage_inputs: Vec<(u16, [u8; 16], &[u8], Option<Arc<CompressedDxil>>)> =
        Vec::with_capacity(extracted.stage_ptrs.len());
    for (off, ptr, len) in extracted.stage_ptrs {
        let dxil = unsafe { std::slice::from_raw_parts(ptr, len) };
        let h: [u8; 16] = blake3::hash(dxil).as_bytes()[0..16].try_into().unwrap();
        let existing = store_rw.read().shader_pool.get(&h).cloned();
        let pre = if existing.is_some() {
            existing
        } else {
            // Compress outside write lock so startup worker threads scale across cores.
            Some(Arc::new(CompressedDxil::encode(dxil)))
        };
        stage_inputs.push((off, h, dxil, pre));
    }
    let layout_elems = match (extracted.input_layout_ptr_off, extracted.input_elems_cnt) {
        (Some(_), cnt) if !extracted.input_elems_ptr.is_null() && cnt > 0 => {
            Some(extract_input_elems(extracted.input_elems_ptr, cnt))
        }
        _ => None,
    };

    let (bp_id, bp, inserted_new) = {
        let mut w = store_rw.write();
        if let Some(&existing_id) = w.by_key.get(&cache_key) {
            let existing_bp = Arc::clone(w.bps[existing_id as usize].as_ref().unwrap());
            (existing_id, existing_bp, false)
        } else {
            if w.bps.len() >= MAX_ON_DEMAND_BPS {
                return None;
            }
            let stages: Box<[(u16, Arc<CompressedDxil>)]> = stage_inputs
                .into_iter()
                .map(|(off, h, dxil, pre)| (off, w.intern_shader_encoded(h, pre, dxil)))
                .collect::<Vec<_>>()
                .into_boxed_slice();
            let (layout_ptr_off, layout) = match (extracted.input_layout_ptr_off, layout_elems) {
                (Some(off), Some(elems)) => (off, Some(w.intern_layout(elems))),
                _ => (u16::MAX, None),
            };
            let zeroed_stream = extracted.zeroed_stream.into_boxed_slice();
            w.stream_bytes = w.stream_bytes.saturating_add(zeroed_stream.len());
            let bp_id = w.bps.len() as u32;
            let bp = Arc::new(PsoBlueprint {
                bp_id,
                disk_key,
                first_rage_hash: key_u64,
                rts0_idx_tagged,
                reg_post_anchor: crate::present::world_anchor_reached(),
                kind: PsoBlueprintKind::Graphics {
                    is_mesh,
                    db_en,
                    root_sig,
                    rs_ptr_off: extracted.root_sig_ptr_off,
                    zeroed_stream,
                    stages,
                    layout_ptr_off,
                    layout,
                },
                load_lock: Mutex::new(()),
                ever_bound: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                db_counted: AtomicBool::new(false),
                hot_enqueued: AtomicBool::new(false),
            });
            w.bps.push(Some(Arc::clone(&bp)));
            w.by_key.insert(cache_key, bp_id);
            (bp_id, bp, true)
        }
    };

    OD_REGISTERED_CALLS.fetch_add(1, Ordering::Relaxed);
    if inserted_new {
        OD_REGISTERED_UNIQUE.fetch_add(1, Ordering::Relaxed);
        if is_mesh {
            OD_REGISTERED_MESH.fetch_add(1, Ordering::Relaxed);
            VIS_PSO_MS_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            OD_REGISTERED_GFX.fetch_add(1, Ordering::Relaxed);
            VIS_PSO_VS_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        let expected_rts0 = decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0);
        if let Some(pre_pso) = take_preloaded_dyn_pso(disk_key, expected_rts0) {
            let _ = attach_preloaded_pso_to_bp(&bp, pre_pso);
        } else {
            maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, 0);
        }
    } else {
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if !bp.hot_enqueued.load(Ordering::Acquire) {
                maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, 0);
            }
        }
    }

    if db_en && !bp.db_counted.swap(true, Ordering::Relaxed) {
        let n = DEPTH_BOUNDS_PSOS_UNIQUE.fetch_add(1, Ordering::Relaxed);
        if n < 16 {
            safety::log_line(&format!(
                "DEPTH_BOUNDS_PSO (#{}) kind={} key={} rage_hash={key_u64:#018x} dsv_fmt={dsv_fmt} num_rtvs={num_rtvs} size={}",
                n + 1,
                if is_mesh { "mesh" } else { "gfx" },
                hex16(&disk_key),
                bytes.len(),
            ));
        }
    }

    let handle = encode_pso_handle(bp_id);
    if db_en && safety::diag_depth_bounds_enabled() {
        diag_register_db_pso(handle, disk_key, key_u64, dsv_fmt, num_rtvs, is_mesh);
    }
    if safety::diag_topo_audit_enabled() {
        diag_register_topo_pso(handle, disk_key, key_u64, bytes);
    }
    Some(handle)
}

fn register_comp_blueprint(
    disk_key: [u8; 16],
    key_u64: u64,
    rts0_idx_tagged: u32,
    d: &D3D12_COMPUTE_PIPELINE_STATE_DESC,
    cs_bytes: &[u8],
) -> Option<usize> {
    let cache_key = PsoCacheKey {
        is_comp: true,
        disk_key,
    };
    let store_rw = od_store();
    if let Some((bp_id, bp)) = {
        let r = store_rw.read();
        r.by_key
            .get(&cache_key)
            .copied()
            .and_then(|id| r.bps.get(id as usize).and_then(|o| o.as_ref()).map(|b| (id, Arc::clone(b))))
    } {
        OD_REGISTERED_CALLS.fetch_add(1, Ordering::Relaxed);
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if !bp.hot_enqueued.load(Ordering::Acquire) {
                maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, cs_bytes.len());
            }
        }
        return Some(encode_pso_handle(bp_id));
    }

    let root_sig = match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
        Some(rts0_idx) => {
            RTS0_PROP_COMP_OK.fetch_add(1, Ordering::Relaxed);
            BpRootSig::Rts0(rts0_idx)
        }
        None => {
            RTS0_PROP_COMP_BAD.fetch_add(1, Ordering::Relaxed);
            let rs = d.pRootSignature.as_ref()?.clone();
            BpRootSig::Owned(rs)
        }
    };
    let cs_hash: [u8; 16] = blake3::hash(cs_bytes).as_bytes()[0..16].try_into().unwrap();
    let pre_cs = store_rw
        .read()
        .shader_pool
        .get(&cs_hash)
        .cloned()
        .or_else(|| Some(Arc::new(CompressedDxil::encode(cs_bytes))));
    let node_mask = d.NodeMask;
    let flags = d.Flags.0;

    let (bp_id, bp, inserted_new) = {
        let mut w = store_rw.write();
        if let Some(&existing_id) = w.by_key.get(&cache_key) {
            let existing_bp = Arc::clone(w.bps[existing_id as usize].as_ref().unwrap());
            (existing_id, existing_bp, false)
        } else {
            if w.bps.len() >= MAX_ON_DEMAND_BPS {
                return None;
            }
            let cs_dxil = w.intern_shader_encoded(cs_hash, pre_cs, cs_bytes);
            let bp_id = w.bps.len() as u32;
            let bp = Arc::new(PsoBlueprint {
                bp_id,
                disk_key,
                first_rage_hash: key_u64,
                rts0_idx_tagged,
                reg_post_anchor: crate::present::world_anchor_reached(),
                kind: PsoBlueprintKind::Compute {
                    root_sig,
                    cs_dxil,
                    node_mask,
                    flags,
                },
                load_lock: Mutex::new(()),
                ever_bound: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                db_counted: AtomicBool::new(false),
                hot_enqueued: AtomicBool::new(false),
            });
            w.bps.push(Some(Arc::clone(&bp)));
            w.by_key.insert(cache_key, bp_id);
            (bp_id, bp, true)
        }
    };

    OD_REGISTERED_CALLS.fetch_add(1, Ordering::Relaxed);
    if inserted_new {
        OD_REGISTERED_UNIQUE.fetch_add(1, Ordering::Relaxed);
        OD_REGISTERED_COMP.fetch_add(1, Ordering::Relaxed);
        maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, cs_bytes.len());
    } else {
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if !bp.hot_enqueued.load(Ordering::Acquire) {
                maybe_enqueue_in_process_hot_prewarm(&bp, cache_key, key_u64, cs_bytes.len());
            }
        }
    }
    Some(encode_pso_handle(bp_id))
}

fn rehydrate_bp_gfx_stream_into(
    buf: &mut [u8],
    zeroed_stream: &[u8],
    rs_ptr_off: u16,
    rs_raw: usize,
    stages: &[(u16, Vec<u8>)],
    layout_ptr_off: u16,
    layout: Option<&HotDescRuntimeLayout>,
) -> bool {
    if buf.len() < zeroed_stream.len() {
        return false;
    }
    let dst = &mut buf[..zeroed_stream.len()];
    dst.copy_from_slice(zeroed_stream);
    let rs_off = rs_ptr_off as usize;
    if rs_off + 8 > dst.len() {
        return false;
    }
    dst[rs_off..rs_off + 8].copy_from_slice(&(rs_raw as u64).to_le_bytes());
    for (off, dxil) in stages {
        let o = *off as usize;
        if o + 16 > dst.len() {
            return false;
        }
        dst[o..o + 8].copy_from_slice(&(dxil.as_ptr() as u64).to_le_bytes());
    }
    if layout_ptr_off != u16::MAX {
        let lo = layout_ptr_off as usize;
        if lo + 8 > dst.len() {
            return false;
        }
        let ptr = layout.map_or(0u64, |l| {
            if l.descs.is_empty() {
                0u64
            } else {
                l.descs.as_ptr() as u64
            }
        });
        dst[lo..lo + 8].copy_from_slice(&ptr.to_le_bytes());
    }
    true
}

fn load_or_create_bp_pso(bp: &PsoBlueprint, allow_cold_compile: bool) -> (Option<ID3D12PipelineState>, u64, bool) {
    let Some(g) = device::gpu() else {
        return (None, 0, false);
    };
    match &bp.kind {
        PsoBlueprintKind::Graphics {
            is_mesh,
            db_en,
            root_sig,
            rs_ptr_off,
            zeroed_stream,
            stages,
            layout_ptr_off,
            layout,
        } => {
            let Some(dev2) = g.device2.as_ref() else {
                return (None, 0, false);
            };
            let Some(rs) = root_sig.resolve() else {
                return (None, 0, false);
            };
            let mut decoded_stages: Vec<(u16, Vec<u8>)> = Vec::with_capacity(stages.len());
            for (off, comp) in stages.iter() {
                let Some(dec) = comp.decode() else {
                    return (None, 0, false);
                };
                decoded_stages.push((*off, dec));
            }
            let slen = zeroed_stream.len();
            let mut stack_buf = [0u8; 1024];
            let mut heap_buf = Vec::new();
            let stream_buf: &mut [u8] = if slen <= stack_buf.len() {
                &mut stack_buf[..slen]
            } else {
                heap_buf.resize(slen, 0);
                &mut heap_buf[..slen]
            };
            if !rehydrate_bp_gfx_stream_into(
                stream_buf,
                zeroed_stream,
                *rs_ptr_off,
                rs.as_raw() as usize,
                &decoded_stages,
                *layout_ptr_off,
                layout.as_deref(),
            ) {
                return (None, 0, false);
            }
            debug_assert_eq!(pso_stream_key::hash_pc_pso_stream(stream_buf), bp.disk_key);

            if allow_cold_compile {
                record_hot_pso_key(bp.disk_key);
            }
            let wname = pso_stream_key::format_pso_wname(false, &bp.disk_key);
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: slen,
                pPipelineStateSubobjectStream: stream_buf.as_mut_ptr().cast(),
            };
            let is_fg = allow_cold_compile;
            // Acquire `pso_disk_lib()` BEFORE starting `t0` so one-time `OnceLock` library-open
            // wait (1.1-1.8s on 704 MiB NVIDIA plibs) is never misattributed to the first Gfx PSO.
            let pl_opt = pso_disk_lib();
            let t0 = Instant::now();
            if let Some(pl) = pl_opt {
                let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                let _cg = is_fg.then(PsoCompileGuard::enter);
                let _bb = crate::blackbox::ScopedThreadOp::enter(
                    if *is_mesh {
                        crate::blackbox::OP_LOAD_MESH
                    } else {
                        crate::blackbox::OP_LOAD_GFX
                    },
                    "LoadPipeline(OnDemand)",
                    1,
                );
                match unsafe {
                    pl.lib
                        .LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &sdesc)
                } {
                    Ok(pso) => {
                        let us = t0.elapsed().as_micros() as u64;
                        if crate::vram_ledger::enabled() {
                            crate::vram_ledger::track_pso(&pso);
                        }
                        OD_MATERIALIZE_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                        record_fg_disk_hit(
                            if *is_mesh {
                                DiskHitKind::Mesh
                            } else {
                                DiskHitKind::Gfx
                            },
                            us,
                            is_fg,
                        );
                        maybe_capture_target_pso(
                            bp.disk_key,
                            bp.first_rage_hash,
                            bp.rts0_idx_tagged,
                            stream_buf,
                            pso_stream_key::CaptureHitSource::DiskHit,
                        );
                        return (Some(pso), us, false);
                    }
                    Err(e) => {
                        record_plib_load_miss(
                            if *is_mesh { "mesh" } else { "gfx" },
                            !is_fg,
                            pl.has_loaded_cache,
                            &bp.disk_key,
                            &e,
                            t0.elapsed().as_micros() as u64,
                        );
                    }
                }
            }
            if !allow_cold_compile {
                return (None, t0.elapsed().as_micros() as u64, false);
            }

            let _cg = PsoCompileGuard::enter();
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                if *is_mesh {
                    crate::blackbox::OP_CREATE_MESH
                } else {
                    crate::blackbox::OP_CREATE_GFX
                },
                if *is_mesh {
                    "CreatePipelineState(MS,OnDemand)"
                } else {
                    "CreatePipelineState(VS,OnDemand)"
                },
                1,
            );
            let t_compile = Instant::now();
            let (res, err_iq_id): (Result<ID3D12PipelineState, _>, i32) = if g.debug_enabled {
                let _dbg_create_guard = DEBUG_CREATE_PSO_LOCK.lock();
                let r: Result<ID3D12PipelineState, _> = unsafe { dev2.CreatePipelineState(&sdesc) };
                let iq_id = if r.is_err() {
                    inspect_last_iq_id_and_drain(g)
                } else {
                    -1
                };
                (r, iq_id)
            } else {
                (unsafe { dev2.CreatePipelineState(&sdesc) }, -1)
            };
            let us = t_compile.elapsed().as_micros() as u64;
            let ms = us / 1000;
            TOTAL_PSO_COMPILE_US.fetch_add(us, Ordering::Relaxed);
            FG_COMPILE_US_DELTA.fetch_add(us, Ordering::Relaxed);
            FG_COMPILE_CALLS_DELTA.fetch_add(1, Ordering::Relaxed);
            crate::profile::note_fg_pso_fresh_compile(false, *is_mesh, us);
            crate::safety::note_pso_fg_compile(us);
            crate::stutter::note_fg_pso(false, us);
            if *is_mesh {
                FG_FRESH_MESH_CALLS.fetch_add(1, Ordering::Relaxed);
                FG_FRESH_MESH_US.fetch_add(us, Ordering::Relaxed);
            } else {
                FG_FRESH_GFX_CALLS.fetch_add(1, Ordering::Relaxed);
                FG_FRESH_GFX_US.fetch_add(us, Ordering::Relaxed);
            }
            match res {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                    OD_MATERIALIZE_COLD_MISS.fetch_add(1, Ordering::Relaxed);
                    if *is_mesh {
                        MESH_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    } else {
                        GFX_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    }
                    static OD_GFX_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = OD_GFX_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 32 || (n + 1) % 1000 == 0 {
                        safety::log_line(&format!(
                            "PSO_ONDEMAND_COLD_MISS kind={} key={} rage_hash={:#018x} size={slen} db={} compile_ms={ms} (#{})",
                            if *is_mesh { "mesh" } else { "gfx" },
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                            u8::from(*db_en),
                            n + 1,
                        ));
                    }
                    if let Some(pl) = pso_disk_lib() {
                        pl.store_and_maybe_flush(&wname, &pso, ms);
                    }
                    maybe_capture_target_pso(
                        bp.disk_key,
                        bp.first_rage_hash,
                        bp.rts0_idx_tagged,
                        stream_buf,
                        pso_stream_key::CaptureHitSource::ColdMiss,
                    );
                    (Some(pso), us, true)
                }
                Err(e) => {
                    maybe_record_target_create_fail(bp.disk_key);
                    let hr = e.code().0 as u32;
                    GFX_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                    record_fail_hr_iq(false, hr, err_iq_id);
                    static OD_GFX_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = OD_GFX_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 16 {
                        safety::log_line(&format!(
                            "ERROR: OnDemand CreatePipelineState FAILED (#{}) kind={} key={} rage_hash={:#018x} size={slen} hr={hr:#010x} iq_id={err_iq_id}: {e:?}",
                            n + 1,
                            if *is_mesh { "mesh" } else { "gfx" },
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                        ));
                    }
                    (None, us, true)
                }
            }
        }
        PsoBlueprintKind::Compute {
            root_sig,
            cs_dxil,
            node_mask,
            flags,
        } => {
            let Some(rs) = root_sig.resolve() else {
                return (None, 0, false);
            };
            let Some(cs_decoded) = cs_dxil.decode() else {
                return (None, 0, false);
            };
            if allow_cold_compile {
                record_hot_pso_key(bp.disk_key);
            }
            let wname = pso_stream_key::format_pso_wname(true, &bp.disk_key);
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs_decoded.as_ptr().cast(),
                    BytecodeLength: cs_decoded.len(),
                },
                NodeMask: *node_mask,
                Flags: D3D12_PIPELINE_STATE_FLAGS(*flags),
                ..Default::default()
            };
            let is_fg = allow_cold_compile;
            // Acquire `pso_disk_lib()` BEFORE starting `t0` so one-time `OnceLock` library-open
            // wait is never misattributed to the first Compute PSO.
            let pl_opt = pso_disk_lib();
            let t0 = Instant::now();
            let loaded = if let Some(pl) = pl_opt {
                let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                let _cg = is_fg.then(PsoCompileGuard::enter);
                let _bb = crate::blackbox::ScopedThreadOp::enter(
                    crate::blackbox::OP_LOAD_CS,
                    "LoadComputePipeline(OnDemand)",
                    1,
                );
                match unsafe {
                    pl.lib
                        .LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &desc)
                } {
                    Ok(p) => Some(p),
                    Err(e) => {
                        record_plib_load_miss(
                            "comp",
                            !is_fg,
                            pl.has_loaded_cache,
                            &bp.disk_key,
                            &e,
                            t0.elapsed().as_micros() as u64,
                        );
                        None
                    }
                }
            } else {
                None
            };
            if let Some(pso) = loaded {
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                let us = t0.elapsed().as_micros() as u64;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_pso(&pso);
                }
                OD_MATERIALIZE_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                record_fg_disk_hit(DiskHitKind::Comp, us, is_fg);
                return (Some(pso), us, false);
            }
            if !allow_cold_compile {
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                return (None, t0.elapsed().as_micros() as u64, false);
            }

            let _cg = PsoCompileGuard::enter();
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_CREATE_CS,
                "CreateComputePipelineState(OnDemand)",
                1,
            );
            let t_compile = Instant::now();
            let (res, err_iq_id): (Result<ID3D12PipelineState, _>, i32) = if g.debug_enabled {
                let _dbg_create_guard = DEBUG_CREATE_PSO_LOCK.lock();
                let r: Result<ID3D12PipelineState, _> =
                    unsafe { g.device.CreateComputePipelineState(&desc) };
                let iq_id = if r.is_err() {
                    inspect_last_iq_id_and_drain(g)
                } else {
                    -1
                };
                (r, iq_id)
            } else {
                (unsafe { g.device.CreateComputePipelineState(&desc) }, -1)
            };
            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
            let us = t_compile.elapsed().as_micros() as u64;
            let ms = us / 1000;
            TOTAL_PSO_COMPILE_US.fetch_add(us, Ordering::Relaxed);
            FG_COMPILE_US_DELTA.fetch_add(us, Ordering::Relaxed);
            FG_COMPILE_CALLS_DELTA.fetch_add(1, Ordering::Relaxed);
            crate::profile::note_fg_pso_fresh_compile(true, false, us);
            crate::safety::note_pso_fg_compile(us);
            crate::stutter::note_fg_pso(false, us);
            FG_FRESH_COMP_CALLS.fetch_add(1, Ordering::Relaxed);
            FG_FRESH_COMP_US.fetch_add(us, Ordering::Relaxed);
            match res {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                    COMP_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    OD_MATERIALIZE_COLD_MISS.fetch_add(1, Ordering::Relaxed);
                    static OD_COMP_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = OD_COMP_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 32 || (n + 1) % 1000 == 0 {
                        safety::log_line(&format!(
                            "PSO_ONDEMAND_COLD_MISS kind=comp key={} rage_hash={:#018x} cs_bytes={} compile_ms={ms} (#{})",
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                            cs_decoded.len(),
                            n + 1,
                        ));
                    }
                    if let Some(pl) = pso_disk_lib() {
                        pl.store_and_maybe_flush(&wname, &pso, ms);
                    }
                    (Some(pso), us, true)
                }
                Err(e) => {
                    let hr = e.code().0 as u32;
                    COMP_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                    record_fail_hr_iq(true, hr, err_iq_id);
                    static OD_COMP_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = OD_COMP_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 8 {
                        safety::log_line(&format!(
                            "ERROR: OnDemand CreateComputePipelineState FAILED (#{}) key={} rage_hash={:#018x} cs_bytes={} hr={hr:#010x} iq_id={err_iq_id}: {e:?}",
                            n + 1,
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                            cs_decoded.len(),
                        ));
                    }
                    (None, us, true)
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
fn materialize_bp_pso_inner(bp_id: u32, is_prewarm: bool) -> usize {
    let bp = {
        let Some(rw) = OD_STORE.get() else {
            return 0;
        };
        let r = rw.read();
        match r.bps.get(bp_id as usize).and_then(|o| o.as_ref()) {
            Some(b) => Arc::clone(b),
            None => return 0,
        }
    };
    if bp.failed.load(Ordering::Acquire) || safety::is_submission_frozen() {
        return 0;
    }

    let _fg_guard = if is_prewarm {
        None
    } else {
        Some(FgPlibLoadGuard::enter())
    };
    let mut victims: Vec<ID3D12PipelineState> = Vec::new();
    let result_raw = {
        let _load_guard = bp.load_lock.lock();
        let existing = LIVE_PSO_RAW[bp_id as usize].load(Ordering::Acquire);
        if existing != 0 {
            if is_prewarm {
                OD_PREWARM_SKIPPED_LIVE.fetch_add(1, Ordering::Relaxed);
            }
            return existing;
        }
        if bp.failed.load(Ordering::Acquire) || safety::is_submission_frozen() {
            return 0;
        }
        let (pso_opt, us, was_cold) = load_or_create_bp_pso(&bp, !is_prewarm);
        let Some(pso) = pso_opt else {
            if is_prewarm {
                OD_PREWARM_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            } else {
                bp.failed.store(true, Ordering::Release);
                OD_MATERIALIZE_FAIL.fetch_add(1, Ordering::Relaxed);
            }
            return 0;
        };
        if is_prewarm {
            OD_PREWARM_N.fetch_add(1, Ordering::Relaxed);
            OD_PREWARM_US.fetch_add(us, Ordering::Relaxed);
            OD_PREWARM_BYTES.fetch_add(bp.payload_bytes(), Ordering::Relaxed);
        } else {
            let post_anchor = crate::present::world_anchor_reached();
            let was_bound = bp.ever_bound.swap(true, Ordering::AcqRel);
            record_ondemand_mat_latency(us, post_anchor, was_bound);
            log_fg_mat_diag(&bp, us, post_anchor, was_cold);
            record_heavy_pso_mat(&bp, us, post_anchor);
            OD_MATERIALIZE_TOTAL.fetch_add(1, Ordering::Relaxed);
            if post_anchor {
                OD_MATERIALIZE_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
            }
            if was_bound {
                OD_MATERIALIZE_REBIND.fetch_add(1, Ordering::Relaxed);
                if post_anchor {
                    OD_MATERIALIZE_REBIND_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                OD_UNIQUE_BOUND.fetch_add(1, Ordering::Relaxed);
                OD_MATERIALIZE_FIRST.fetch_add(1, Ordering::Relaxed);
            }
        }
        let raw = pso.as_raw() as usize;
        let cur_f = crate::present::current_frame() as u32;
        let cap = pso_lru_cap();
        {
            let mut lru = pso_lru().lock();
            lru.insert_and_evict(
                bp.bp_id,
                pso,
                cur_f,
                cap,
                PSO_LRU_MIN_AGE_FRAMES,
                PSO_LRU_MAX_EVICTS_PER_CALL,
                &mut victims,
            );
        }
        raw
    };
    // Retire evicted PSOs strictly outside `bp.load_lock` and `PSO_LRU`.
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
    result_raw
}

#[inline(never)]
fn materialize_bp_pso(bp_id: u32) -> usize {
    materialize_bp_pso_inner(bp_id, false)
}

#[inline(always)]
unsafe fn invoke_cl_set_pso(cl_raw: *mut c_void, pso_raw: *mut c_void) {
    unsafe {
        let vtbl = *(cl_raw as *const *const ID3D12GraphicsCommandList_Vtbl);
        ((*vtbl).SetPipelineState)(cl_raw, pso_raw);
    }
}

/// Replaces RAGE's 3 `ID3D12GraphicsCommandList::SetPipelineState` call sites (`0x000327b6`,
/// `0x0248c33b`, `0x0248c72e`) with a lock-free resident lookup + on-demand PC PSO materializer.
pub extern "C" fn cl_set_pso(cl_raw: *mut c_void, pso_raw: *mut c_void) {
    if cl_raw.is_null() || pso_raw.is_null() {
        return;
    }
    let raw = pso_raw as usize;
    if !is_tagged_pso_handle(raw) {
        OD_SET_PSO_RAW_PASSTHRU.fetch_add(1, Ordering::Relaxed);
        unsafe { invoke_cl_set_pso(cl_raw, pso_raw) };
        return;
    }
    if crate::vram_ledger::enabled() {
        OD_SET_PSO_CALLS_LEDGER.fetch_add(1, Ordering::Relaxed);
    }
    let Some(bp_id) = decode_pso_handle(raw) else {
        return;
    };
    let idx = bp_id as usize;
    let cur_f = crate::present::current_frame() as u32;
    if LIVE_PSO_LAST_FRAME[idx].load(Ordering::Relaxed) != cur_f {
        LIVE_PSO_LAST_FRAME[idx].store(cur_f, Ordering::Release);
    }
    let live = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
    let target = if live != 0 {
        live
    } else {
        if safety::is_submission_frozen() {
            return;
        }
        let m = materialize_bp_pso(bp_id);
        if m == 0 {
            return;
        }
        m
    };
    unsafe { invoke_cl_set_pso(cl_raw, target as *mut c_void) };
}

fn log_pso_ondemand_summary(reason: &str) {
    if !pso_ondemand_enabled() {
        return;
    }
    maybe_dump_bound_psos_diag(reason);
    let (bp_ram_mb, sh_mb, sh_raw_mb, st_mb, lay_mb, sh_cnt, lay_cnt) = OD_STORE
        .get()
        .map(|rw| {
            let r = rw.read();
            (
                r.approx_ram_bytes() as f64 / (1024.0 * 1024.0),
                r.shader_bytes as f64 / (1024.0 * 1024.0),
                r.shader_raw_bytes as f64 / (1024.0 * 1024.0),
                r.stream_bytes as f64 / (1024.0 * 1024.0),
                r.layout_bytes as f64 / (1024.0 * 1024.0),
                r.shader_pool.len(),
                r.layout_pool.len(),
            )
        })
        .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0, 0, 0));
    let (all_n, all_p50, all_p95, all_p99, all_max) = compute_percentiles_us(&OD_MAT_LAT_SAMPLES);
    let (post_n, post_p50, post_p95, post_p99, post_max) =
        compute_percentiles_us(&OD_MAT_LAT_POST_SAMPLES);
    let (reb_n, reb_p50, reb_p95, reb_p99, reb_max) =
        compute_percentiles_us(&OD_MAT_LAT_REBIND_SAMPLES);
    let mat_tot = OD_MATERIALIZE_TOTAL.load(Ordering::Relaxed);
    let mat_sum_ms = OD_MAT_LAT_SUM_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let post_tot = OD_MATERIALIZE_POST_ANCHOR.load(Ordering::Relaxed);
    let post_sum_ms = OD_MAT_LAT_POST_SUM_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let prewarm_n = OD_PREWARM_N.load(Ordering::Relaxed);
    let prewarm_ms = OD_PREWARM_US.load(Ordering::Relaxed) as f64 / 1000.0;
    let prewarm_bytes = OD_PREWARM_BYTES.load(Ordering::Relaxed);
    safety::log_line(&format!(
        "PSO_ONDEMAND_SUMMARY[{reason}]: enabled=1 cap={} | reg=(unique={}, calls={}, dedup={}, gfx={}, mesh={}, comp={}, eager_fallback={}) | bp_ram={bp_ram_mb:.2}MiB(sh={sh_mb:.2}M[raw={sh_raw_mb:.2}M]/{sh_cnt}, stream={st_mb:.2}M, lay={lay_mb:.2}M/{lay_cnt}) | prewarm_n={prewarm_n} prewarm_ms={prewarm_ms:.1} prewarm_bytes={prewarm_bytes}(skip_live={},miss_skip={}) dyn_preload=(loaded={},claimed={},live={}) | bound=(unique={}, set_calls_ledger={}, raw_passthru={}) | lru=(live={}, peak={}, evicts={}, deferred_hot={}) | mat=(total={mat_tot}, first={}, rebind={}, disk_hit={}, cold_miss={}, fail={}, sum={mat_sum_ms:.1}ms, post_anchor={post_tot}[rebind={},sum={post_sum_ms:.1}ms]) | lat_all_us=(n={all_n},p50={all_p50},p95={all_p95},p99={all_p99},max={},sample_max={all_max},hist={}) | lat_post_us=(n={post_n},p50={post_p50},p95={post_p95},p99={post_p99},max={},sample_max={post_max},hist={}) | lat_rebind_us=(n={reb_n},p50={reb_p50},p95={reb_p95},p99={reb_p99},max={},sample_max={reb_max},hist={})",
        pso_lru_cap(),
        OD_REGISTERED_UNIQUE.load(Ordering::Relaxed),
        OD_REGISTERED_CALLS.load(Ordering::Relaxed),
        OD_REGISTERED_DEDUP_HITS.load(Ordering::Relaxed),
        OD_REGISTERED_GFX.load(Ordering::Relaxed),
        OD_REGISTERED_MESH.load(Ordering::Relaxed),
        OD_REGISTERED_COMP.load(Ordering::Relaxed),
        OD_EAGER_FALLBACKS.load(Ordering::Relaxed),
        OD_PREWARM_SKIPPED_LIVE.load(Ordering::Relaxed),
        OD_PREWARM_MISS_SKIPPED.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_LOADED.load(Ordering::Relaxed),
        OD_PRELOAD_DYN_CLAIMED.load(Ordering::Relaxed),
        PRELOADED_DYN_LIVE.load(Ordering::Relaxed),
        OD_UNIQUE_BOUND.load(Ordering::Relaxed),
        OD_SET_PSO_CALLS_LEDGER.load(Ordering::Relaxed),
        OD_SET_PSO_RAW_PASSTHRU.load(Ordering::Relaxed),
        OD_LRU_LIVE.load(Ordering::Relaxed),
        OD_LRU_PEAK_LIVE.load(Ordering::Relaxed),
        OD_LRU_EVICTS.load(Ordering::Relaxed),
        OD_LRU_EVICT_DEFERRED_HOT.load(Ordering::Relaxed),
        OD_MATERIALIZE_FIRST.load(Ordering::Relaxed),
        OD_MATERIALIZE_REBIND.load(Ordering::Relaxed),
        OD_MATERIALIZE_DISK_HIT.load(Ordering::Relaxed),
        OD_MATERIALIZE_COLD_MISS.load(Ordering::Relaxed),
        OD_MATERIALIZE_FAIL.load(Ordering::Relaxed),
        OD_MATERIALIZE_REBIND_POST_ANCHOR.load(Ordering::Relaxed),
        OD_MAT_LAT_MAX_US.load(Ordering::Relaxed),
        format_lat_hist(&OD_MAT_LAT_HIST),
        OD_MAT_LAT_POST_MAX_US.load(Ordering::Relaxed),
        format_lat_hist(&OD_MAT_LAT_POST_HIST),
        OD_MAT_LAT_REBIND_MAX_US.load(Ordering::Relaxed),
        format_lat_hist(&OD_MAT_LAT_REBIND_HIST),
    ));
}

/// Replaces `0x02479a59` (`CreatePipelineState(stream_desc, IID_ID3D12PipelineState, out_pso)`).
pub extern "C" fn pc_create_gfx_pso(
    stream: *const u8,
    size: usize,
    key_u64: u64,
    out_pso: *mut *mut c_void,
    rts0_idx_tagged: u32,
) -> i32 {
    if stream.is_null() || size == 0 || out_pso.is_null() || safety::is_submission_frozen() {
        return E_INVALIDARG;
    }
    TOTAL_PSO_CREATED.fetch_add(1, Ordering::Relaxed);
    let bytes = unsafe { std::slice::from_raw_parts(stream, size) };
    let (db_en, dsv_fmt, num_rtvs) = pso_stream_key::stream_depth_bounds_info(bytes);
    if db_en {
        DEPTH_BOUNDS_PSO_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    let disk_key = pso_stream_key::hash_pc_pso_stream(bytes);
    if pso_ondemand_enabled() {
        if let Some(handle) =
            register_gfx_blueprint(disk_key, key_u64, rts0_idx_tagged, bytes, db_en, dsv_fmt, num_rtvs)
        {
            unsafe { *out_pso = handle as *mut c_void };
            return S_OK;
        }
        OD_EAGER_FALLBACKS.fetch_add(1, Ordering::Relaxed);
    }
    let slot = pso_slot(false, disk_key, key_u64);
    if db_en && !slot.db_counted.swap(true, Ordering::Relaxed) {
        let is_mesh = stream_has_mesh(bytes);
        let n = DEPTH_BOUNDS_PSOS_UNIQUE.fetch_add(1, Ordering::Relaxed);
        if n < 16 {
            safety::log_line(&format!(
                "DEPTH_BOUNDS_PSO (#{}) kind={} key={} rage_hash={key_u64:#018x} dsv_fmt={dsv_fmt} num_rtvs={num_rtvs} size={size}",
                n + 1,
                if is_mesh { "mesh" } else { "gfx" },
                hex16(&disk_key),
            ));
        }
    }
    if let Some(cached) = slot.val.get() {
        if cached.is_some() {
            maybe_capture_target_pso(
                disk_key,
                key_u64,
                rts0_idx_tagged,
                bytes,
                pso_stream_key::CaptureHitSource::RamHit,
            );
        }
        if db_en && safety::diag_depth_bounds_enabled() {
            if let Some(pso) = cached {
                diag_register_db_pso(
                    pso.as_raw() as usize,
                    disk_key,
                    key_u64,
                    dsv_fmt,
                    num_rtvs,
                    stream_has_mesh(bytes),
                );
            }
        }
        if safety::diag_topo_audit_enabled() {
            if let Some(pso) = cached {
                diag_register_topo_pso(pso.as_raw() as usize, disk_key, key_u64, bytes);
            }
        }
        return note_ram_hit_and_return(&slot, key_u64, cached, out_pso);
    }

    let _fg_guard = FgPlibLoadGuard::enter();
    let _load_guard = slot.load_lock.lock();
    if let Some(cached) = slot.val.get() {
        if cached.is_some() {
            maybe_capture_target_pso(
                disk_key,
                key_u64,
                rts0_idx_tagged,
                bytes,
                pso_stream_key::CaptureHitSource::RamHit,
            );
        }
        if db_en && safety::diag_depth_bounds_enabled() {
            if let Some(pso) = cached {
                diag_register_db_pso(
                    pso.as_raw() as usize,
                    disk_key,
                    key_u64,
                    dsv_fmt,
                    num_rtvs,
                    stream_has_mesh(bytes),
                );
            }
        }
        if safety::diag_topo_audit_enabled() {
            if let Some(pso) = cached {
                diag_register_topo_pso(pso.as_raw() as usize, disk_key, key_u64, bytes);
            }
        }
        return note_ram_hit_and_return(&slot, key_u64, cached, out_pso);
    }

    let _ = slot
        .first_rage_hash
        .compare_exchange(0, key_u64, Ordering::Relaxed, Ordering::Relaxed);

    let built = slot.val.get_or_init(|| {
        let g = device::gpu()?;
        let dev2 = g.device2.as_ref()?;
        let is_mesh = stream_has_mesh(bytes);
        if is_mesh {
            VIS_PSO_MS_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            VIS_PSO_VS_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        record_hot_pso_key(disk_key);
        match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
            Some(rts0_idx) => {
                RTS0_PROP_GFX_OK.fetch_add(1, Ordering::Relaxed);
                capture_gfx_hot_desc(disk_key, rts0_idx, bytes);
            }
            None => {
                RTS0_PROP_GFX_BAD.fetch_add(1, Ordering::Relaxed);
            }
        }
        let wname = pso_stream_key::format_pso_wname(false, &disk_key);
        let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: size,
            pPipelineStateSubobjectStream: stream.cast_mut().cast(),
        };
        let t0 = Instant::now();
        if let Some(pl) = pso_disk_lib() {
            let _lg = lock_plib_for_load(&pl, g.debug_enabled);
            let _cg = PsoCompileGuard::enter();
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                if is_mesh {
                    crate::blackbox::OP_LOAD_MESH
                } else {
                    crate::blackbox::OP_LOAD_GFX
                },
                "LoadPipeline",
                1,
            );
            match unsafe {
                pl.lib
                    .LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &sdesc)
            } {
                Ok(pso) => {
                    let us = t0.elapsed().as_micros() as u64;
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    record_fg_disk_hit(
                        if is_mesh {
                            DiskHitKind::Mesh
                        } else {
                            DiskHitKind::Gfx
                        },
                        us,
                        true,
                    );
                    diag_register_known_pso(pso.as_raw() as usize);
                    maybe_capture_target_pso(
                        disk_key,
                        key_u64,
                        rts0_idx_tagged,
                        bytes,
                        pso_stream_key::CaptureHitSource::DiskHit,
                    );
                    return Some(pso);
                }
                Err(e) => {
                    record_plib_load_miss(
                        if is_mesh { "mesh" } else { "gfx" },
                        false,
                        pl.has_loaded_cache,
                        &disk_key,
                        &e,
                        t0.elapsed().as_micros() as u64,
                    );
                }
            }
        }

        static GFX_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
        if log_pso_compile_enabled() && GFX_MISS_LOGGED.load(Ordering::Relaxed) < 32 {
            safety::log_line(&format!(
                "PSO_PRE kind={} key={} rage_hash={key_u64:#018x} size={size} db={}",
                if is_mesh { "mesh" } else { "gfx" },
                hex16(&disk_key),
                u8::from(db_en),
            ));
        }
        let _cg = PsoCompileGuard::enter();
        let _bb = crate::blackbox::ScopedThreadOp::enter(
            if is_mesh {
                crate::blackbox::OP_CREATE_MESH
            } else {
                crate::blackbox::OP_CREATE_GFX
            },
            if is_mesh {
                "CreatePipelineState(MS)"
            } else {
                "CreatePipelineState(VS)"
            },
            1,
        );
        let t_compile = Instant::now();
        let (res, err_iq_id): (Result<ID3D12PipelineState, _>, i32) = if g.debug_enabled {
            let _dbg_create_guard = DEBUG_CREATE_PSO_LOCK.lock();
            let r: Result<ID3D12PipelineState, _> = unsafe { dev2.CreatePipelineState(&sdesc) };
            let iq_id = if r.is_err() {
                inspect_last_iq_id_and_drain(g)
            } else {
                -1
            };
            (r, iq_id)
        } else {
            (unsafe { dev2.CreatePipelineState(&sdesc) }, -1)
        };
        let us = t_compile.elapsed().as_micros() as u64;
        let ms = us / 1000;
        TOTAL_PSO_COMPILE_US.fetch_add(us, Ordering::Relaxed);
        FG_COMPILE_US_DELTA.fetch_add(us, Ordering::Relaxed);
        FG_COMPILE_CALLS_DELTA.fetch_add(1, Ordering::Relaxed);
        crate::profile::note_fg_pso_fresh_compile(false, is_mesh, us);
        crate::safety::note_pso_fg_compile(us);
        crate::stutter::note_fg_pso(false, us);
        if is_mesh {
            FG_FRESH_MESH_CALLS.fetch_add(1, Ordering::Relaxed);
            FG_FRESH_MESH_US.fetch_add(us, Ordering::Relaxed);
        } else {
            FG_FRESH_GFX_CALLS.fetch_add(1, Ordering::Relaxed);
            FG_FRESH_GFX_US.fetch_add(us, Ordering::Relaxed);
        }
        match res {
            Ok(pso) => {
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_pso(&pso);
                }
                TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                if is_mesh {
                    MESH_COLD_OK.fetch_add(1, Ordering::Relaxed);
                } else {
                    GFX_COLD_OK.fetch_add(1, Ordering::Relaxed);
                }
                let n = GFX_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                if n < 32 || (n + 1) % 10_000 == 0 {
                    safety::log_line(&format!(
                        "PSO_COLD_MISS kind={} key={} rage_hash={key_u64:#018x} size={size} db={} compile_ms={ms} (#{})",
                        if is_mesh { "mesh" } else { "gfx" },
                        hex16(&disk_key),
                        u8::from(db_en),
                        n + 1,
                    ));
                }
                if let Some(pl) = pso_disk_lib() {
                    pl.store_and_maybe_flush(&wname, &pso, ms);
                }
                diag_register_known_pso(pso.as_raw() as usize);
                maybe_capture_target_pso(
                    disk_key,
                    key_u64,
                    rts0_idx_tagged,
                    bytes,
                    pso_stream_key::CaptureHitSource::ColdMiss,
                );
                Some(pso)
            }
            Err(e) => {
                maybe_record_target_create_fail(disk_key);
                let hr = e.code().0 as u32;
                let iq_id = err_iq_id;
                GFX_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                record_fail_hr_iq(false, hr, iq_id);
                static GFX_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                let n = GFX_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                if n < 16 {
                    safety::log_line(&format!(
                        "ERROR: CreatePipelineState FAILED (#{}) kind={} key={} rage_hash={key_u64:#018x} size={size} hr={hr:#010x} iq_id={iq_id}: {e:?}",
                        n + 1,
                        if is_mesh { "mesh" } else { "gfx" },
                        hex16(&disk_key),
                    ));
                }
                None
            }
        }
    });

    match built {
        Some(pso) => {
            if db_en && safety::diag_depth_bounds_enabled() {
                diag_register_db_pso(
                    pso.as_raw() as usize,
                    disk_key,
                    key_u64,
                    dsv_fmt,
                    num_rtvs,
                    stream_has_mesh(bytes),
                );
            }
            if safety::diag_topo_audit_enabled() {
                diag_register_topo_pso(pso.as_raw() as usize, disk_key, key_u64, bytes);
            }
            PSO_HANDOFFS_TO_RAGE.fetch_add(1, Ordering::Relaxed);
            slot.handoffs_to_rage.fetch_add(1, Ordering::Relaxed);
            unsafe { *out_pso = pso.clone().into_raw() };
            S_OK
        }
        None => E_FAIL,
    }
}

/// Replaces `0x0247fe39` (`CreateComputePipelineState(desc, IID_ID3D12PipelineState, out_pso)`).
pub extern "C" fn pc_create_comp_pso(
    desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
    key_u64: u64,
    out_pso: *mut *mut c_void,
    rts0_idx_tagged: u32,
) -> i32 {
    if safety::is_submission_frozen() {
        return E_FAIL;
    }
    let Some(d) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if out_pso.is_null() || d.CS.pShaderBytecode.is_null() || d.CS.BytecodeLength == 0 {
        return E_INVALIDARG;
    }
    TOTAL_PSO_CREATED.fetch_add(1, Ordering::Relaxed);
    let cs_bytes = unsafe {
        std::slice::from_raw_parts(d.CS.pShaderBytecode.cast::<u8>(), d.CS.BytecodeLength)
    };
    let disk_key = pso_stream_key::hash_pc_comp_pso(cs_bytes);
    if pso_ondemand_enabled() {
        if let Some(handle) =
            register_comp_blueprint(disk_key, key_u64, rts0_idx_tagged, d, cs_bytes)
        {
            unsafe { *out_pso = handle as *mut c_void };
            return S_OK;
        }
        OD_EAGER_FALLBACKS.fetch_add(1, Ordering::Relaxed);
    }
    let slot = pso_slot(true, disk_key, key_u64);
    if let Some(cached) = slot.val.get() {
        return note_ram_hit_and_return(&slot, key_u64, cached, out_pso);
    }

    let _fg_guard = FgPlibLoadGuard::enter();
    let _load_guard = slot.load_lock.lock();
    if let Some(cached) = slot.val.get() {
        return note_ram_hit_and_return(&slot, key_u64, cached, out_pso);
    }

    let _ = slot
        .first_rage_hash
        .compare_exchange(0, key_u64, Ordering::Relaxed, Ordering::Relaxed);

    let built = slot.val.get_or_init(|| {
        let g = device::gpu()?;
        let rs_raw = d.pRootSignature.as_ref().map_or(0usize, |p| p.as_raw() as usize);
        record_hot_pso_key(disk_key);
        match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
            Some(rts0_idx) => {
                RTS0_PROP_COMP_OK.fetch_add(1, Ordering::Relaxed);
                capture_comp_hot_desc(disk_key, rts0_idx, cs_bytes);
            }
            None => {
                RTS0_PROP_COMP_BAD.fetch_add(1, Ordering::Relaxed);
            }
        }
        let wname = pso_stream_key::format_pso_wname(true, &disk_key);
        let t0 = Instant::now();
        if let Some(pl) = pso_disk_lib() {
            let _lg = lock_plib_for_load(&pl, g.debug_enabled);
            let _cg = PsoCompileGuard::enter();
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_LOAD_CS,
                "LoadComputePipeline",
                1,
            );
            match unsafe {
                pl.lib
                    .LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), d)
            } {
                Ok(pso) => {
                    let us = t0.elapsed().as_micros() as u64;
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    record_fg_disk_hit(DiskHitKind::Comp, us, true);
                    diag_register_known_pso(pso.as_raw() as usize);
                    return Some(pso);
                }
                Err(e) => {
                    record_plib_load_miss(
                        "comp",
                        false,
                        pl.has_loaded_cache,
                        &disk_key,
                        &e,
                        t0.elapsed().as_micros() as u64,
                    );
                }
            }
        }

        static COMP_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
        static COMP_PRE_LOGGED: AtomicU64 = AtomicU64::new(0);
        if log_pso_compile_enabled() && COMP_PRE_LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
            safety::log_line(&format!(
                "PSO_PRE kind=comp key={} rage_hash={key_u64:#018x} cs_bytes={}",
                hex16(&disk_key),
                d.CS.BytecodeLength
            ));
        }
        let _cg = PsoCompileGuard::enter();
        let _bb = crate::blackbox::ScopedThreadOp::enter(
            crate::blackbox::OP_CREATE_CS,
            "CreateComputePipelineState",
            1,
        );
        let t_compile = Instant::now();
        let (res, err_iq_id): (Result<ID3D12PipelineState, _>, i32) = if g.debug_enabled {
            let _dbg_create_guard = DEBUG_CREATE_PSO_LOCK.lock();
            let r: Result<ID3D12PipelineState, _> = unsafe { g.device.CreateComputePipelineState(d) };
            let iq_id = if r.is_err() {
                inspect_last_iq_id_and_drain(g)
            } else {
                -1
            };
            (r, iq_id)
        } else {
            (unsafe { g.device.CreateComputePipelineState(d) }, -1)
        };
        let us = t_compile.elapsed().as_micros() as u64;
        let ms = us / 1000;
        TOTAL_PSO_COMPILE_US.fetch_add(us, Ordering::Relaxed);
        FG_COMPILE_US_DELTA.fetch_add(us, Ordering::Relaxed);
        FG_COMPILE_CALLS_DELTA.fetch_add(1, Ordering::Relaxed);
        crate::profile::note_fg_pso_fresh_compile(true, false, us);
        crate::safety::note_pso_fg_compile(us);
        crate::stutter::note_fg_pso(false, us);
        FG_FRESH_COMP_CALLS.fetch_add(1, Ordering::Relaxed);
        FG_FRESH_COMP_US.fetch_add(us, Ordering::Relaxed);
        match res {
            Ok(pso) => {
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_pso(&pso);
                }
                TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                COMP_COLD_OK.fetch_add(1, Ordering::Relaxed);
                let n = COMP_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                if n < 32 || (n + 1) % 1000 == 0 {
                    safety::log_line(&format!(
                        "PSO_COLD_MISS kind=comp key={} rage_hash={key_u64:#018x} cs_bytes={} compile_ms={ms} (#{})",
                        hex16(&disk_key),
                        d.CS.BytecodeLength,
                        n + 1,
                    ));
                }
                if let Some(pl) = pso_disk_lib() {
                    pl.store_and_maybe_flush(&wname, &pso, ms);
                }
                diag_register_known_pso(pso.as_raw() as usize);
                Some(pso)
            }
            Err(e) => {
                let hr = e.code().0 as u32;
                let iq_id = err_iq_id;
                COMP_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                record_fail_hr_iq(true, hr, iq_id);
                static COMP_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                let n = COMP_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                if n < 8 {
                    safety::log_line(&format!(
                        "ERROR: CreateComputePipelineState FAILED (#{}) key={} rage_hash={key_u64:#018x} rs={rs_raw:#x} cs_bytes={} node_mask={} flags={:#x} hr={hr:#010x} iq_id={iq_id}: {e:?}",
                        n + 1,
                        hex16(&disk_key),
                        d.CS.BytecodeLength,
                        d.NodeMask,
                        d.Flags.0,
                    ));
                }
                None
            }
        }
    });

    match built {
        Some(pso) => {
            PSO_HANDOFFS_TO_RAGE.fetch_add(1, Ordering::Relaxed);
            slot.handoffs_to_rage.fetch_add(1, Ordering::Relaxed);
            unsafe { *out_pso = pso.clone().into_raw() };
            S_OK
        }
        None => E_FAIL,
    }
}

// =============================================================================
// Unit & Real-D3D12-Debug-Device Verification Tests (WARP + ReportLiveDeviceObjects)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_MESSAGE, D3D12_RLDO_DETAIL, D3D12_RLDO_IGNORE_INTERNAL, D3D12_RLDO_SUMMARY,
        D3D12_ROOT_SIGNATURE_DESC, D3D12_ROOT_SIGNATURE_FLAG_NONE, D3D12CreateDevice,
        D3D12GetDebugInterface, D3D12SerializeRootSignature, D3D_ROOT_SIGNATURE_VERSION_1_0,
        ID3D12Debug, ID3D12DebugDevice, ID3D12Device, ID3D12InfoQueue,
    };
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};

    // Valid signed SM 6.0 empty compute shader: `[numthreads(1,1,1)] void main() {}`
    const TEST_CS_DXIL: &[u8] = &[
        0x44, 0x58, 0x42, 0x43, 0x17, 0xcf, 0x7e, 0x71, 0x30, 0xe7, 0x43, 0x28, 0xa3, 0xf5, 0xe9, 0xb7,
        0xdd, 0x44, 0xc6, 0x8c, 0x01, 0x00, 0x00, 0x00, 0x58, 0x04, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
        0x38, 0x00, 0x00, 0x00, 0x48, 0x00, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x68, 0x00, 0x00, 0x00,
        0xbc, 0x00, 0x00, 0x00, 0xd8, 0x00, 0x00, 0x00, 0x53, 0x46, 0x49, 0x30, 0x08, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x49, 0x53, 0x47, 0x31, 0x08, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x4f, 0x53, 0x47, 0x31, 0x08, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x50, 0x53, 0x56, 0x30, 0x4c, 0x00, 0x00, 0x00,
        0x34, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x05, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
        0x00, 0x6d, 0x61, 0x69, 0x6e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x48, 0x41, 0x53, 0x48,
        0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x1f, 0xd0, 0xcb, 0x19, 0xee, 0x5b, 0x30,
        0x29, 0x33, 0x8f, 0x50, 0xdd, 0x2e, 0x7a, 0x50, 0x44, 0x58, 0x49, 0x4c, 0x78, 0x03, 0x00, 0x00,
        0x60, 0x00, 0x05, 0x00, 0xde, 0x00, 0x00, 0x00, 0x44, 0x58, 0x49, 0x4c, 0x00, 0x01, 0x00, 0x00,
        0x10, 0x00, 0x00, 0x00, 0x60, 0x03, 0x00, 0x00, 0x42, 0x43, 0xc0, 0xde, 0x21, 0x0c, 0x00, 0x00,
        0xd5, 0x00, 0x00, 0x00, 0x0b, 0x82, 0x20, 0x00, 0x02, 0x00, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00,
        0x07, 0x81, 0x23, 0x91, 0x41, 0xc8, 0x04, 0x49, 0x06, 0x10, 0x32, 0x39, 0x92, 0x01, 0x84, 0x0c,
        0x25, 0x05, 0x08, 0x19, 0x1e, 0x04, 0x8b, 0x62, 0x80, 0x0c, 0x45, 0x02, 0x42, 0x92, 0x0b, 0x42,
        0x64, 0x10, 0x32, 0x14, 0x38, 0x08, 0x18, 0x4b, 0x0a, 0x32, 0x32, 0x88, 0x48, 0x90, 0x14, 0x20,
        0x43, 0x46, 0x88, 0xa5, 0x00, 0x19, 0x32, 0x42, 0xe4, 0x48, 0x0e, 0x90, 0x91, 0x21, 0xc4, 0x50,
        0x41, 0x51, 0x81, 0x8c, 0xe1, 0x83, 0xe5, 0x8a, 0x04, 0x19, 0x46, 0x06, 0x89, 0x20, 0x00, 0x00,
        0x0b, 0x00, 0x00, 0x00, 0x32, 0x22, 0xc8, 0x08, 0x20, 0x64, 0x85, 0x04, 0x93, 0x21, 0xa4, 0x84,
        0x04, 0x93, 0x21, 0xe3, 0x84, 0xa1, 0x90, 0x14, 0x12, 0x4c, 0x86, 0x8c, 0x0b, 0x84, 0x64, 0x4c,
        0x10, 0x14, 0x23, 0x00, 0x25, 0x00, 0x65, 0x20, 0x60, 0x8e, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00,
        0x13, 0x14, 0x72, 0xc0, 0x87, 0x74, 0x60, 0x87, 0x36, 0x68, 0x87, 0x79, 0x68, 0x03, 0x72, 0xc0,
        0x87, 0x0d, 0xaf, 0x50, 0x0e, 0x6d, 0xd0, 0x0e, 0x7a, 0x50, 0x0e, 0x6d, 0x00, 0x0f, 0x7a, 0x30,
        0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90, 0x0e, 0x71, 0xa0, 0x07, 0x73, 0x20, 0x07,
        0x6d, 0x90, 0x0e, 0x78, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90, 0x0e, 0x71, 0x60, 0x07, 0x7a,
        0x30, 0x07, 0x72, 0xd0, 0x06, 0xe9, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x73, 0x20, 0x07, 0x6d, 0x90,
        0x0e, 0x76, 0x40, 0x07, 0x7a, 0x60, 0x07, 0x74, 0xd0, 0x06, 0xe6, 0x10, 0x07, 0x76, 0xa0, 0x07,
        0x73, 0x20, 0x07, 0x6d, 0x60, 0x0e, 0x73, 0x20, 0x07, 0x7a, 0x30, 0x07, 0x72, 0xd0, 0x06, 0xe6,
        0x60, 0x07, 0x74, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x6d, 0xe0, 0x0e, 0x78, 0xa0, 0x07, 0x71, 0x60,
        0x07, 0x7a, 0x30, 0x07, 0x72, 0xa0, 0x07, 0x76, 0x40, 0x07, 0x43, 0x9e, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb2, 0x40, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
        0x32, 0x1e, 0x98, 0x0c, 0x19, 0x11, 0x4c, 0x90, 0x8c, 0x09, 0x26, 0x47, 0xc6, 0x04, 0x43, 0x62,
        0x09, 0x8c, 0x00, 0x14, 0x44, 0x31, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x79, 0x18, 0x00, 0x00,
        0x2b, 0x00, 0x00, 0x00, 0x1a, 0x03, 0x4c, 0x90, 0x46, 0x02, 0x13, 0x44, 0x8f, 0x0c, 0x6f, 0xec,
        0xed, 0x4d, 0x0c, 0x24, 0xc6, 0x05, 0xc7, 0x45, 0xa6, 0x06, 0x46, 0xc6, 0x25, 0x26, 0x06, 0x04,
        0x45, 0x66, 0x26, 0x27, 0x47, 0x26, 0xa6, 0x46, 0x46, 0x26, 0x65, 0x43, 0x10, 0x4c, 0x10, 0x88,
        0x60, 0x82, 0x40, 0x08, 0x1b, 0x84, 0x81, 0x98, 0x20, 0x10, 0xc3, 0x06, 0x61, 0x30, 0x28, 0x8c,
        0xcd, 0x4d, 0x10, 0x08, 0x62, 0xc3, 0x80, 0x24, 0xc4, 0x04, 0x41, 0x00, 0x48, 0xb4, 0x85, 0xa5,
        0xb9, 0x4d, 0x10, 0x88, 0x62, 0xc3, 0x30, 0x0c, 0xc3, 0x06, 0xa1, 0x71, 0x36, 0x14, 0x0b, 0x03,
        0x00, 0x4f, 0x15, 0x36, 0x36, 0xbb, 0x36, 0x97, 0x34, 0xb2, 0x32, 0x37, 0xba, 0x29, 0x41, 0x50,
        0x85, 0x0c, 0xcf, 0xc5, 0xae, 0x4c, 0x6e, 0x2e, 0xed, 0xcd, 0x6d, 0x4a, 0x40, 0x34, 0x21, 0xc3,
        0x73, 0xb1, 0x0b, 0x63, 0xb3, 0x2b, 0x93, 0x9b, 0x12, 0x18, 0x75, 0xc8, 0xf0, 0x5c, 0xe6, 0xd0,
        0xc2, 0xc8, 0xca, 0xe4, 0x9a, 0xde, 0xc8, 0xca, 0xd8, 0xa6, 0x04, 0x49, 0x1d, 0x32, 0x3c, 0x97,
        0x32, 0x37, 0x3a, 0xb9, 0x3c, 0xa8, 0xb7, 0x34, 0x37, 0xba, 0xb9, 0x29, 0xc1, 0x03, 0x00, 0x00,
        0x79, 0x18, 0x00, 0x00, 0x4c, 0x00, 0x00, 0x00, 0x33, 0x08, 0x80, 0x1c, 0xc4, 0xe1, 0x1c, 0x66,
        0x14, 0x01, 0x3d, 0x88, 0x43, 0x38, 0x84, 0xc3, 0x8c, 0x42, 0x80, 0x07, 0x79, 0x78, 0x07, 0x73,
        0x98, 0x71, 0x0c, 0xe6, 0x00, 0x0f, 0xed, 0x10, 0x0e, 0xf4, 0x80, 0x0e, 0x33, 0x0c, 0x42, 0x1e,
        0xc2, 0xc1, 0x1d, 0xce, 0xa1, 0x1c, 0x66, 0x30, 0x05, 0x3d, 0x88, 0x43, 0x38, 0x84, 0x83, 0x1b,
        0xcc, 0x03, 0x3d, 0xc8, 0x43, 0x3d, 0x8c, 0x03, 0x3d, 0xcc, 0x78, 0x8c, 0x74, 0x70, 0x07, 0x7b,
        0x08, 0x07, 0x79, 0x48, 0x87, 0x70, 0x70, 0x07, 0x7a, 0x70, 0x03, 0x76, 0x78, 0x87, 0x70, 0x20,
        0x87, 0x19, 0xcc, 0x11, 0x0e, 0xec, 0x90, 0x0e, 0xe1, 0x30, 0x0f, 0x6e, 0x30, 0x0f, 0xe3, 0xf0,
        0x0e, 0xf0, 0x50, 0x0e, 0x33, 0x10, 0xc4, 0x1d, 0xde, 0x21, 0x1c, 0xd8, 0x21, 0x1d, 0xc2, 0x61,
        0x1e, 0x66, 0x30, 0x89, 0x3b, 0xbc, 0x83, 0x3b, 0xd0, 0x43, 0x39, 0xb4, 0x03, 0x3c, 0xbc, 0x83,
        0x3c, 0x84, 0x03, 0x3b, 0xcc, 0xf0, 0x14, 0x76, 0x60, 0x07, 0x7b, 0x68, 0x07, 0x37, 0x68, 0x87,
        0x72, 0x68, 0x07, 0x37, 0x80, 0x87, 0x70, 0x90, 0x87, 0x70, 0x60, 0x07, 0x76, 0x28, 0x07, 0x76,
        0xf8, 0x05, 0x76, 0x78, 0x87, 0x77, 0x80, 0x87, 0x5f, 0x08, 0x87, 0x71, 0x18, 0x87, 0x72, 0x98,
        0x87, 0x79, 0x98, 0x81, 0x2c, 0xee, 0xf0, 0x0e, 0xee, 0xe0, 0x0e, 0xf5, 0xc0, 0x0e, 0xec, 0x30,
        0x03, 0x62, 0xc8, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xcc, 0xa1, 0x1c, 0xe4, 0xa1, 0x1c, 0xdc, 0x61,
        0x1c, 0xca, 0x21, 0x1c, 0xc4, 0x81, 0x1d, 0xca, 0x61, 0x06, 0xd6, 0x90, 0x43, 0x39, 0xc8, 0x43,
        0x39, 0x98, 0x43, 0x39, 0xc8, 0x43, 0x39, 0xb8, 0xc3, 0x38, 0x94, 0x43, 0x38, 0x88, 0x03, 0x3b,
        0x94, 0xc3, 0x2f, 0xbc, 0x83, 0x3c, 0xfc, 0x82, 0x3b, 0xd4, 0x03, 0x3b, 0xb0, 0xc3, 0x8c, 0xc8,
        0x21, 0x07, 0x7c, 0x70, 0x03, 0x72, 0x10, 0x87, 0x73, 0x70, 0x03, 0x7b, 0x08, 0x07, 0x79, 0x60,
        0x87, 0x70, 0xc8, 0x87, 0x77, 0xa8, 0x07, 0x7a, 0x98, 0x81, 0x3c, 0xe4, 0x80, 0x0f, 0x6e, 0x40,
        0x0f, 0xe5, 0xd0, 0x0e, 0xf0, 0x00, 0x00, 0x00, 0x71, 0x20, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        0x06, 0x40, 0x30, 0x00, 0xd2, 0x00, 0x00, 0x00, 0x61, 0x20, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x13, 0x04, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00,
    ];

    fn make_warp_debug_device() -> (ID3D12Device, ID3D12Device1, ID3D12DebugDevice, ID3D12InfoQueue) {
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
            let dev1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
            let dbg_dev: ID3D12DebugDevice = dev.cast().expect("ID3D12DebugDevice");
            let iq: ID3D12InfoQueue = dev.cast().expect("ID3D12InfoQueue");
            iq.ClearStoredMessages();
            (dev, dev1, dbg_dev, iq)
        }
    }

    fn count_rldo_live_pipeline_objects(
        dbg_dev: &ID3D12DebugDevice,
        iq: &ID3D12InfoQueue,
    ) -> (usize, usize, usize, Vec<String>) {
        unsafe {
            iq.ClearStoredMessages();
            let _ = dbg_dev.ReportLiveDeviceObjects(
                D3D12_RLDO_SUMMARY | D3D12_RLDO_DETAIL | D3D12_RLDO_IGNORE_INTERNAL,
            );
            let n = iq.GetNumStoredMessages();
            let mut live_pso = 0usize;
            let mut live_rs = 0usize;
            let mut live_plib = 0usize;
            let mut msgs = Vec::new();
            let mut buf = Vec::new();
            for i in 0..n {
                let mut len = 0usize;
                if iq.GetMessage(i, None, &mut len).is_ok() && len > 0 {
                    buf.resize(len, 0);
                    let mp = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    if iq.GetMessage(i, Some(mp), &mut len).is_ok() {
                        let m = &*mp;
                        let txt = String::from_utf8_lossy(std::slice::from_raw_parts(
                            m.pDescription,
                            m.DescriptionByteLength.saturating_sub(1),
                        ))
                        .into_owned();
                        if txt.contains("Live ID3D12PipelineState") {
                            live_pso += 1;
                        }
                        if txt.contains("Live ID3D12RootSignature") {
                            live_rs += 1;
                        }
                        if txt.contains("Live ID3D12PipelineLibrary") {
                            live_plib += 1;
                        }
                        msgs.push(txt);
                    }
                }
            }
            (live_pso, live_rs, live_plib, msgs)
        }
    }

    static WARP_RLDO_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_disk_key_concurrency_dedup_and_com_zero_leak_on_warp_debug() {
        let _rldo_guard = WARP_RLDO_TEST_LOCK.lock();
        let (dev, dev1, dbg_dev, iq) = make_warp_debug_device();
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            ..Default::default()
        };
        let mut blob = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize empty RS");
        }
        let blob = blob.expect("RS blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");
        let lib: ID3D12PipelineLibrary1 =
            unsafe { dev1.CreatePipelineLibrary(&[]) }.expect("CreatePipelineLibrary");

        struct LocalState {
            dev: ID3D12Device,
            rs: ID3D12RootSignature,
            lib: ID3D12PipelineLibrary1,
            plib_lock: RwLock<()>,
            slots: Mutex<FxHashMap<PsoCacheKey, PsoSlot>>,
            create_calls: AtomicU64,
            store_calls: AtomicU64,
            cross_rage_dedup: AtomicU64,
        }
        unsafe impl Send for LocalState {}
        unsafe impl Sync for LocalState {}

        let st = Arc::new(LocalState {
            dev,
            rs,
            lib,
            plib_lock: RwLock::new(()),
            slots: Mutex::new(FxHashMap::default()),
            create_calls: AtomicU64::new(0),
            store_calls: AtomicU64::new(0),
            cross_rage_dedup: AtomicU64::new(0),
        });

        let disk_key = pso_stream_key::hash_pc_comp_pso(TEST_CS_DXIL);
        let wname = pso_stream_key::format_pso_wname(true, &disk_key);
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for tid in 0..8u64 {
            let st = Arc::clone(&st);
            let bar = Arc::clone(&barrier);
            let rage_hash = 0x6759_a6de_ab4f_8877u64.wrapping_add(tid * 0x1111_2222);
            handles.push(std::thread::spawn(move || {
                bar.wait();
                let key = PsoCacheKey {
                    is_comp: true,
                    disk_key,
                };
                let slot = {
                    let mut m = st.slots.lock();
                    m.entry(key)
                        .or_insert_with(|| {
                            Arc::new(PsoSlotEntry {
                                val: OnceLock::new(),
                                load_lock: Mutex::new(()),
                                first_rage_hash: AtomicU64::new(rage_hash),
                                loaded_by_bg: AtomicBool::new(false),
                                fg_claimed: AtomicBool::new(false),
                                db_counted: AtomicBool::new(false),
                                handoffs_to_rage: AtomicU64::new(0),
                            })
                        })
                        .clone()
                };
                let _lg = slot.load_lock.lock();
                if let Some(Some(pso)) = slot.val.get() {
                    if slot.first_rage_hash.load(Ordering::Relaxed) != rage_hash {
                        st.cross_rage_dedup.fetch_add(1, Ordering::Relaxed);
                    }
                    return pso.clone().into_raw() as usize;
                }
                let pso = slot
                    .val
                    .get_or_init(|| {
                        st.create_calls.fetch_add(1, Ordering::Relaxed);
                        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                            pRootSignature: std::mem::ManuallyDrop::new(Some(st.rs.clone())),
                            CS: D3D12_SHADER_BYTECODE {
                                pShaderBytecode: TEST_CS_DXIL.as_ptr().cast(),
                                BytecodeLength: TEST_CS_DXIL.len(),
                            },
                            ..Default::default()
                        };
                        let created: ID3D12PipelineState =
                            unsafe { st.dev.CreateComputePipelineState(&desc) }
                                .expect("CreateComputePipelineState");
                        let mut md = desc.pRootSignature;
                        unsafe { std::mem::ManuallyDrop::drop(&mut md) };
                        {
                            let _wl = st.plib_lock.write();
                            unsafe { st.lib.StorePipeline(PCWSTR(wname.as_ptr()), &created) }
                                .expect("StorePipeline");
                            st.store_calls.fetch_add(1, Ordering::Relaxed);
                        }
                        Some(created)
                    })
                    .as_ref()
                    .unwrap()
                    .clone();
                pso.into_raw() as usize
            }));
        }

        let raw_ptrs: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(raw_ptrs.iter().all(|&p| p != 0 && p == raw_ptrs[0]));
        assert_eq!(st.create_calls.load(Ordering::Relaxed), 1);
        assert_eq!(st.store_calls.load(Ordering::Relaxed), 1);
        assert_eq!(st.cross_rage_dedup.load(Ordering::Relaxed), 7);

        // Verify live COM refcount == 1 (cache) + 8 (handed out to 8 callers) = 9, and RS refcount == 1.
        let rc_before = unsafe { query_com_refcount(raw_ptrs[0] as *mut c_void) };
        let rs_rc_with_pso = unsafe { query_com_refcount(st.rs.as_raw()) };
        println!("TEST_COM_REFS: pso_rc={rc_before} rs_rc_with_pso={rs_rc_with_pso}");
        assert_eq!(rc_before, 9, "expected 1 cache + 8 caller refs");
        assert_eq!(rs_rc_with_pso, 1, "PSO/Plib must not leak external RS refs");

        // Test G6HD blueprint round-trip + real LoadComputePipeline from serialized cache.
        let serialized_plib = {
            let _wl = st.plib_lock.write();
            let sz = unsafe { st.lib.GetSerializedSize() };
            let mut b = vec![0u8; sz];
            unsafe { st.lib.Serialize(&mut b) }.expect("Serialize");
            b
        };
        let mut rec = HotDescRecorder::new(PathBuf::from("unused"));
        let sid = rec.intern_shader(TEST_CS_DXIL);
        rec.pending_descs.push(HotDescEntry {
            is_comp: true,
            disk_key,
            rts0_idx: 0,
            cs_shader_idx: sid,
            rs_ptr_off: 0,
            zeroed_stream: Vec::new(),
            stage_refs: Vec::new(),
            layout_ptr_off: u16::MAX,
            layout_idx: u32::MAX,
        });
        let (_, b0) = rec.take_pending_bundle().unwrap();
        let enc = b0.encode_compressed().expect("G6HD encode");
        let dec = HotDescBundle::decode_compressed(&enc).expect("G6HD decode");
        assert_eq!(dec.descs.len(), 1);
        assert_eq!(
            pso_stream_key::hash_pc_comp_pso(&dec.shaders[dec.descs[0].cs_shader_idx as usize].1),
            disk_key
        );

        let lib2: ID3D12PipelineLibrary1 =
            unsafe { dev1.CreatePipelineLibrary(&serialized_plib) }.expect("reload plib");
        {
            let cs_slice = &dec.shaders[dec.descs[0].cs_shader_idx as usize].1;
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(st.rs.clone())),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs_slice.as_ptr().cast(),
                    BytecodeLength: cs_slice.len(),
                },
                ..Default::default()
            };
            let loaded_pso: ID3D12PipelineState = unsafe {
                lib2.LoadComputePipeline(PCWSTR(wname.as_ptr()), &desc)
            }
            .expect("LoadComputePipeline hit");
            let mut md = desc.pRootSignature;
            unsafe { std::mem::ManuallyDrop::drop(&mut md) };
            drop(loaded_pso);
        }
        drop(lib2);

        // Simulate RAGE releasing all 8 handed-out COM PSO pointers, then drop cache + RS + Plib.
        for ptr in raw_ptrs {
            let pso = unsafe { ID3D12PipelineState::from_raw(ptr as *mut c_void) };
            drop(pso);
        }
        let rc_after_rage_release = unsafe {
            let guard = st.slots.lock();
            let p = guard.values().next().unwrap().val.get().unwrap().as_ref().unwrap();
            query_com_refcount(p.as_raw())
        };
        assert_eq!(rc_after_rage_release, 1, "only cache ref should remain");

        drop(st);
        drop(dev1);

        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        println!(
            "TEST_COM_RLDO: live_pso={live_pso} live_rs={live_rs} live_plib={live_plib} total_rldo_msgs={}",
            msgs.len()
        );
        assert_eq!(live_pso, 0, "leaked ID3D12PipelineState: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked ID3D12RootSignature: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked ID3D12PipelineLibrary: {msgs:?}");

        // Verify direct `rts0_idx` tag encoding/decoding (zero RS reverse lookup).
        assert_eq!(decode_rts0_tag(encode_rts0_tag(0), 557), Some(0));
        assert_eq!(decode_rts0_tag(encode_rts0_tag(556), 557), Some(556));
        assert_eq!(decode_rts0_tag(encode_rts0_tag(557), 557), None);
        assert_eq!(decode_rts0_tag(0, 557), None);
        assert_eq!(decode_rts0_tag(0xDEAD_BEEF, 557), None);
    }

    #[test]
    fn test_target_key_capture_hit_miss_bounds_and_replay() {
        use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream, MeshPsoBuildArgs, MeshPsoStream};
        use crate::pso_stream_key::{CaptureHitSource, TargetCaptureBundle};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC, D3D12_RASTERIZER_DESC,
            D3D12_SHADER_BYTECODE,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN,
        };
        use windows_core::PCSTR;

        let ms_a = vec![0x44u8, 0x58, 0x42, 0x43, 0xA1, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B];
        let ps_b = vec![0x44u8, 0x58, 0x42, 0x43, 0xB2, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D];
        let vs_c = vec![0x44u8, 0x58, 0x42, 0x43, 0xC3, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B];
        let big_ms = vec![0x5Au8; 4096];

        // 1) 568 B MS-only stream (matches hand-play size=568)
        let m568 = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw: 0x1111_0000 as *mut c_void,
            as_bc: D3D12_SHADER_BYTECODE::default(),
            ms_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: ms_a.as_ptr().cast(), BytecodeLength: ms_a.len() },
            ps_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            topology_type: 3,
            rtv_formats: [DXGI_FORMAT_UNKNOWN; 8],
            num_rtvs: 0,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let mut buf568 = [0u8; 616];
        let sz568 = m568.write_compact(&mut buf568);
        assert_eq!(sz568, 568);
        let k568 = pso_stream_key::hash_pc_pso_stream(&buf568[..sz568]);

        // 2) 592 B MS+PS stream (matches hand-play size=592)
        let m592 = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw: 0x2222_0000 as *mut c_void,
            as_bc: D3D12_SHADER_BYTECODE::default(),
            ms_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: ms_a.as_ptr().cast(), BytecodeLength: ms_a.len() },
            ps_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: ps_b.as_ptr().cast(), BytecodeLength: ps_b.len() },
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            topology_type: 3,
            rtv_formats: [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let mut buf592 = [0u8; 616];
        let sz592 = m592.write_compact(&mut buf592);
        assert_eq!(sz592, 592);
        let k592 = pso_stream_key::hash_pc_pso_stream(&buf592[..sz592]);

        // 3) 688 B Gfx stream with InputLayout (tests RAM-hit capture & semantic string round-trip)
        let sem = CString::new("POSITION").unwrap();
        let elems = [D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(sem.as_ptr().cast()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];
        let g688 = GfxPsoStream::new(GfxPsoBuildArgs {
            root_sig_raw: 0x3333_0000 as *mut c_void,
            vs_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: vs_c.as_ptr().cast(), BytecodeLength: vs_c.len() },
            ps_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: ps_b.as_ptr().cast(), BytecodeLength: ps_b.len() },
            ds_bc: D3D12_SHADER_BYTECODE::default(),
            hs_bc: D3D12_SHADER_BYTECODE::default(),
            gs_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            input_layout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elems.as_ptr(), NumElements: 1 },
            topology_type: 3,
            rtv_formats: [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let k688 = pso_stream_key::hash_pc_pso_stream(g688.as_bytes());

        // 4) Large MS stream to trigger byte_cap, plus unseen & record_cap keys
        let m_big = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw: 0x4444_0000 as *mut c_void,
            as_bc: D3D12_SHADER_BYTECODE::default(),
            ms_bc: D3D12_SHADER_BYTECODE { pShaderBytecode: big_ms.as_ptr().cast(), BytecodeLength: big_ms.len() },
            ps_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            topology_type: 3,
            rtv_formats: [DXGI_FORMAT_UNKNOWN; 8],
            num_rtvs: 0,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let mut buf_big = [0u8; 616];
        let sz_big = m_big.write_compact(&mut buf_big);
        let k_big = pso_stream_key::hash_pc_pso_stream(&buf_big[..sz_big]);
        let k_unseen = [0xEEu8; 16];
        let k_rec_cap = [0xDDu8; 16];
        let k_fail = [0xCCu8; 16];
        let k_not_targeted = [0x11u8; 16];

        let tsv = format!(
            "seq\tlog_line\ttime_s\tkind\tkey\trage_hash\tsize\tdb\tcompile_ms\n\
             1\t10\t1.0\tmesh\t{}\t0x1\t568\t0\t0\n\
             2\t11\t1.1\tmesh\t{}\t0x2\t592\t0\t0\n\
             3\t12\t1.2\tgfx\tG{}\t0x3\t688\t0\t0\n\
             4\t13\t1.3\tmesh\t{}\t0x4\t568\t0\t0\n\
             5\t14\t1.4\tmesh\t{}\t0x5\t568\t0\t0\n\
             6\t15\t1.5\tmesh\t{}\t0x6\t568\t0\t0\n\
             7\t16\t1.6\tmesh\t{}\t0x7\t568\t0\t0\n",
            hex16(&k568), hex16(&k592), hex16(&k688), hex16(&k_big),
            hex16(&k_unseen), hex16(&k_rec_cap), hex16(&k_fail)
        );
        let cfg = parse_target_keys_text(&tsv);
        assert_eq!(cfg.target_order.len(), 7);

        let out_path = std::env::temp_dir().join(format!(
            "gta6_test_target_cap_{}.g6tc",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&out_path);
        let mut cap = TargetKeyCapturer::new(out_path.clone(), 64, 3, 3500);

        assert_eq!(
            cap.record_hit(&cfg, k_not_targeted, 0x99, 1, &buf568[..sz568], CaptureHitSource::DiskHit),
            TargetCaptureOutcome::NotTargeted
        );
        assert_eq!(
            cap.record_hit(&cfg, k568, 0x101, 42, &buf568[..sz568], CaptureHitSource::DiskHit),
            TargetCaptureOutcome::Captured
        );
        assert_eq!(
            cap.record_hit(&cfg, k568, 0x101, 42, &buf568[..sz568], CaptureHitSource::RamHit),
            TargetCaptureOutcome::Dropped("duplicate")
        );
        assert_eq!(
            cap.record_hit(&cfg, k592, 0x102, 43, &buf592[..sz592], CaptureHitSource::ColdMiss),
            TargetCaptureOutcome::Captured
        );
        assert_eq!(
            cap.record_hit(&cfg, k_big, 0x104, 44, &buf_big[..sz_big], CaptureHitSource::DiskHit),
            TargetCaptureOutcome::Dropped("byte_cap")
        );
        assert_eq!(
            cap.record_hit(&cfg, k688, 0x103, 45, g688.as_bytes(), CaptureHitSource::RamHit),
            TargetCaptureOutcome::Captured
        );
        assert_eq!(
            cap.record_hit(&cfg, k_rec_cap, 0x106, 46, &buf568[..sz568], CaptureHitSource::ColdMiss),
            TargetCaptureOutcome::Dropped("record_cap")
        );
        cap.record_create_failed(&cfg, k_fail);

        assert_eq!(cap.captured.len(), 3);
        assert_eq!(cap.dropped_dup, 1);
        assert_eq!(cap.dropped_byte_cap, 1);
        assert_eq!(cap.dropped_rec_cap, 1);
        assert_eq!(cap.dropped_create_fail, 1);
        assert_eq!(cap.first_drop_reason.get(&k_big), Some(&"byte_cap"));
        assert_eq!(cap.first_drop_reason.get(&k_rec_cap), Some(&"record_cap"));
        assert_eq!(cap.first_drop_reason.get(&k_fail), Some(&"create_failed"));
        assert!(!cap.captured.contains_key(&k_unseen) && !cap.first_drop_reason.contains_key(&k_unseen));
        assert!(cap.persist_atomic(&cfg));

        let disk_bytes = std::fs::read(&out_path).expect("read persisted g6tc");
        let _ = std::fs::remove_file(&out_path);
        let bundle = TargetCaptureBundle::decode(&disk_bytes).expect("decode g6tc");
        assert_eq!(bundle.wave, 64);
        assert_eq!(bundle.records.len(), 3);
        assert_eq!(bundle.records[0].hit_source, CaptureHitSource::DiskHit);
        assert_eq!(bundle.records[1].hit_source, CaptureHitSource::ColdMiss);
        assert_eq!(bundle.records[2].hit_source, CaptureHitSource::RamHit);
        for rec in &bundle.records {
            let matched = rec
                .with_reconstructed_stream(0xDEAD_BEEF_1234, |_, recomputed| recomputed == rec.disk_key)
                .expect("reconstruct stream");
            assert!(matched, "reconstructed disk_key mismatch for {}", hex16(&rec.disk_key));
        }
        assert!(pso_stream_key::extract_stream_blueprint(&buf568[..sz568]).is_some());
        assert!(pso_stream_key::extract_stream_blueprint(&buf592[..sz592]).is_some());
    }

    #[test]
    fn test_capture_cold_extra_combined_and_cold_only_roundtrip() {
        use crate::mesh_pso_stream::{MeshPsoBuildArgs, MeshPsoStream};
        use crate::pso_stream_key::{CaptureHitSource, TargetCaptureBundle};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_RASTERIZER_DESC,
            D3D12_SHADER_BYTECODE,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;

        let ms_target = vec![0x44u8, 0x58, 0x42, 0x43, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let ms_extra = vec![0x44u8, 0x58, 0x42, 0x43, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01];
        let mk_mesh = |bc: &[u8]| {
            let m = MeshPsoStream::new(MeshPsoBuildArgs {
                root_sig_raw: 0x5555_0000 as *mut c_void,
                as_bc: D3D12_SHADER_BYTECODE::default(),
                ms_bc: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bc.as_ptr().cast(),
                    BytecodeLength: bc.len(),
                },
                ps_bc: D3D12_SHADER_BYTECODE::default(),
                blend: D3D12_BLEND_DESC::default(),
                sample_mask: u32::MAX,
                rasterizer: D3D12_RASTERIZER_DESC::default(),
                depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
                topology_type: 3,
                rtv_formats: [DXGI_FORMAT_UNKNOWN; 8],
                num_rtvs: 0,
                dsv_format: DXGI_FORMAT_UNKNOWN,
                sample_count: 1,
                sample_quality: 0,
            });
            let mut buf = [0u8; 616];
            let sz = m.write_compact(&mut buf);
            let k = pso_stream_key::hash_pc_pso_stream(&buf[..sz]);
            (buf[..sz].to_vec(), k)
        };
        let (s_tgt, k_tgt) = mk_mesh(&ms_target);
        let (s_ext, k_ext) = mk_mesh(&ms_extra);
        assert_ne!(k_tgt, k_ext);

        // 1) Combined mode: target_keys + capture_cold=true
        let spec = hex16(&k_tgt);
        let cfg = load_target_capture_config(Some(&spec), true);
        assert_eq!(cfg.target_order.len(), 1);
        assert!(cfg.capture_cold);

        let out_path = std::env::temp_dir().join(format!(
            "gta6_test_cold_cap_{}.g6tc",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&out_path);
        let mut cap = TargetKeyCapturer::new(out_path.clone(), 64, 16, 1024 * 1024);

        // Non-target DiskHit & RamHit MUST stay ignored even when capture_cold=true!
        assert_eq!(
            cap.record_hit(&cfg, k_ext, 0x10, 1, &s_ext, CaptureHitSource::DiskHit),
            TargetCaptureOutcome::NotTargeted
        );
        assert_eq!(
            cap.record_hit(&cfg, k_ext, 0x10, 1, &s_ext, CaptureHitSource::RamHit),
            TargetCaptureOutcome::NotTargeted
        );
        // Target DiskHit IS captured!
        assert_eq!(
            cap.record_hit(&cfg, k_tgt, 0x11, 2, &s_tgt, CaptureHitSource::DiskHit),
            TargetCaptureOutcome::Captured
        );
        // Non-target ColdMiss IS captured as cold_extra!
        assert_eq!(
            cap.record_hit(&cfg, k_ext, 0x12, 3, &s_ext, CaptureHitSource::ColdMiss),
            TargetCaptureOutcome::Captured
        );
        // Duplicate ColdMiss is deduplicated!
        assert_eq!(
            cap.record_hit(&cfg, k_ext, 0x12, 3, &s_ext, CaptureHitSource::ColdMiss),
            TargetCaptureOutcome::Dropped("duplicate")
        );
        assert_eq!(cap.captured.len(), 2);
        assert_eq!(cap.extra_order, vec![k_ext]);
        assert!(cap.persist_atomic(&cfg));

        let raw = std::fs::read(&out_path).expect("read combined g6tc");
        let _ = std::fs::remove_file(&out_path);
        let bundle = TargetCaptureBundle::decode(&raw).expect("decode combined g6tc");
        assert_eq!(bundle.records.len(), 2);
        assert_eq!(bundle.records[0].disk_key, k_tgt);
        assert_eq!(bundle.records[0].hit_source, CaptureHitSource::DiskHit);
        assert_eq!(bundle.records[1].disk_key, k_ext);
        assert_eq!(bundle.records[1].hit_source, CaptureHitSource::ColdMiss);
        for rec in &bundle.records {
            assert!(rec
                .with_reconstructed_stream(0x1234_5678, |_, k| k == rec.disk_key)
                .unwrap());
        }

        // 2) Cold-only mode (no target list): still captures ColdMiss, ignores DiskHit
        let cfg_cold_only = load_target_capture_config(None, true);
        assert!(cfg_cold_only.target_order.is_empty());
        assert!(cfg_cold_only.capture_cold);
        let mut cap2 = TargetKeyCapturer::new(out_path.clone(), 64, 16, 1024 * 1024);
        assert_eq!(
            cap2.record_hit(&cfg_cold_only, k_ext, 0x20, 4, &s_ext, CaptureHitSource::DiskHit),
            TargetCaptureOutcome::NotTargeted
        );
        assert_eq!(
            cap2.record_hit(&cfg_cold_only, k_ext, 0x21, 5, &s_ext, CaptureHitSource::ColdMiss),
            TargetCaptureOutcome::Captured
        );
        let b2 = cap2.build_ordered_bundle(&cfg_cold_only);
        assert_eq!(b2.records.len(), 1);
        assert_eq!(b2.records[0].disk_key, k_ext);
    }

    #[test]
    fn test_ondemand_handle_tag_and_blueprint_rehydrate_parity() {
        use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC, D3D12_RASTERIZER_DESC,
            D3D12_SHADER_BYTECODE,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN,
        };

        // 1) Handle tag encoding / decoding invariants
        assert!(!is_tagged_pso_handle(0));
        assert!(!is_tagged_pso_handle(0x0000_01e2_abcd_0000)); // normal user-mode pointer
        assert_eq!(decode_pso_handle(0), None);
        assert_eq!(decode_pso_handle(PSO_HANDLE_TAG_PREFIX), None); // id == 0 rejected
        assert_eq!(decode_pso_handle(PSO_HANDLE_TAG_PREFIX | 0x11), None); // misaligned rejected
        for id in [1u32, 42, 4096, 74_210, (MAX_ON_DEMAND_BPS - 1) as u32] {
            let h = encode_pso_handle(id);
            assert!(is_tagged_pso_handle(h));
            assert_eq!(h & 0xF, 0);
            assert_eq!(decode_pso_handle(h), Some(id));
        }
        assert_eq!(
            decode_pso_handle(PSO_HANDLE_TAG_PREFIX | (MAX_ON_DEMAND_BPS << 4)),
            None
        );

        // 2) Blueprint deduplication + stream rehydration disk_key parity
        let vs_blob = vec![0x44u8, 0x58, 0x42, 0x43, 0x10, 0x20, 0x30, 0x40, 0x55, 0x66, 0x77, 0x88];
        let ps_blob = vec![0x44u8, 0x58, 0x42, 0x43, 0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44];
        let sem = CString::new("POSITION").unwrap();
        let elems = [D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(sem.as_ptr().cast()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];
        let g = GfxPsoStream::new(GfxPsoBuildArgs {
            root_sig_raw: 0x0000_1234_5678_0000 as *mut c_void,
            vs_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs_blob.as_ptr().cast(),
                BytecodeLength: vs_blob.len(),
            },
            ps_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps_blob.as_ptr().cast(),
                BytecodeLength: ps_blob.len(),
            },
            ds_bc: D3D12_SHADER_BYTECODE::default(),
            hs_bc: D3D12_SHADER_BYTECODE::default(),
            gs_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            input_layout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: elems.as_ptr(),
                NumElements: 1,
            },
            topology_type: 3,
            rtv_formats: [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
            ],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let orig_key = pso_stream_key::hash_pc_pso_stream(g.as_bytes());
        let extracted = pso_stream_key::extract_stream_blueprint(g.as_bytes()).unwrap();
        let mut store = OnDemandStore::new();
        let stages: Box<[(u16, Arc<CompressedDxil>)]> = extracted
            .stage_ptrs
            .iter()
            .map(|&(off, ptr, len)| {
                let s = unsafe { std::slice::from_raw_parts(ptr, len) };
                let h: [u8; 16] = blake3::hash(s).as_bytes()[0..16].try_into().unwrap();
                (off, store.intern_shader_encoded(h, None, s))
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        // Re-interning identical shaders MUST deduplicate (0 extra shader_bytes).
        let bytes_after_first = store.shader_bytes;
        let h_vs: [u8; 16] = blake3::hash(&vs_blob).as_bytes()[0..16].try_into().unwrap();
        let vs_arc2 = store.intern_shader_encoded(h_vs, None, &vs_blob);
        assert_eq!(store.shader_bytes, bytes_after_first);
        assert!(Arc::ptr_eq(&vs_arc2, &stages[0].1));

        // Verify zlib compression round-trip on realistic >=256B DXIL blob (TEST_CS_DXIL).
        let comp_cs = CompressedDxil::encode(TEST_CS_DXIL);
        assert!(comp_cs.is_compressed, "TEST_CS_DXIL should compress with zlib level 1");
        assert!(comp_cs.stored_bytes() < TEST_CS_DXIL.len());
        assert_eq!(comp_cs.decode().as_deref(), Some(TEST_CS_DXIL));

        let lay_elems = extract_input_elems(extracted.input_elems_ptr, extracted.input_elems_cnt);
        let lay_arc = store.intern_layout(lay_elems.clone());
        let lay_bytes = store.layout_bytes;
        let lay_arc2 = store.intern_layout(lay_elems);
        assert_eq!(store.layout_bytes, lay_bytes);
        assert!(Arc::ptr_eq(&lay_arc, &lay_arc2));

        // Rehydrate into a fresh buffer with a different root signature pointer and verify key parity.
        let decoded_stages: Vec<(u16, Vec<u8>)> = stages
            .iter()
            .map(|(off, c)| (*off, c.decode().unwrap()))
            .collect();
        let mut rehyd = vec![0u8; extracted.zeroed_stream.len()];
        assert!(rehydrate_bp_gfx_stream_into(
            &mut rehyd,
            &extracted.zeroed_stream,
            extracted.root_sig_ptr_off,
            0x0000_9999_8888_0000,
            &decoded_stages,
            extracted.input_layout_ptr_off.unwrap(),
            Some(&lay_arc),
        ));
        assert_eq!(pso_stream_key::hash_pc_pso_stream(&rehyd), orig_key);
    }

    #[test]
    fn test_ondemand_lru_clock_eviction_and_warp_zero_leak() {
        let _rldo_guard = WARP_RLDO_TEST_LOCK.lock();
        let (dev, dev1, dbg_dev, iq) = make_warp_debug_device();
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            ..Default::default()
        };
        let mut blob = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize RS");
        }
        let blob = blob.expect("RS blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");

        let make_pso = || -> ID3D12PipelineState {
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: TEST_CS_DXIL.as_ptr().cast(),
                    BytecodeLength: TEST_CS_DXIL.len(),
                },
                ..Default::default()
            };
            let pso = unsafe { dev.CreateComputePipelineState(&desc) }.expect("CreateComputePSO");
            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
            pso
        };

        // Use high bp_id slots near the top of the table so tests never collide with low IDs.
        let base_id = (MAX_ON_DEMAND_BPS - 16) as u32;
        for i in 0..6u32 {
            LIVE_PSO_RAW[(base_id + i) as usize].store(0, Ordering::Release);
            LIVE_PSO_LAST_FRAME[(base_id + i) as usize].store(0, Ordering::Release);
        }

        let mut lru = PsoLruCache::new(3);
        let mut victims = Vec::new();
        // Insert 3 PSOs on frame 10 -> no eviction (at cap=3)
        for i in 0..3u32 {
            lru.insert_and_evict(base_id + i, make_pso(), 10, 3, 8, 32, &mut victims);
        }
        assert_eq!(lru.entries.len(), 3);
        assert!(victims.is_empty());

        // Insert 4th PSO on frame 15 (age of existing = 5 < 8) -> protected by recency guard!
        lru.insert_and_evict(base_id + 3, make_pso(), 15, 3, 8, 32, &mut victims);
        assert_eq!(lru.entries.len(), 4);
        assert!(victims.is_empty());

        // Touch bp 0 and bp 1 on frame 20 so only bp 2 is cold (age = 10 >= 8)
        LIVE_PSO_LAST_FRAME[base_id as usize].store(20, Ordering::Release);
        LIVE_PSO_LAST_FRAME[(base_id + 1) as usize].store(20, Ordering::Release);
        LIVE_PSO_LAST_FRAME[(base_id + 3) as usize].store(20, Ordering::Release);
        lru.insert_and_evict(base_id + 4, make_pso(), 20, 3, 8, 32, &mut victims);
        assert_eq!(victims.len(), 1, "only cold bp 2 should be evicted");
        assert_eq!(LIVE_PSO_RAW[(base_id + 2) as usize].load(Ordering::Acquire), 0);
        assert_ne!(LIVE_PSO_RAW[base_id as usize].load(Ordering::Acquire), 0);
        assert_ne!(LIVE_PSO_RAW[(base_id + 4) as usize].load(Ordering::Acquire), 0);

        // Advance to frame 30 so all remaining old entries are >= 8 frames old -> sweep trims to cap=3
        lru.sweep_over_cap(None, 30, 3, 8, 32, &mut victims);
        assert_eq!(lru.entries.len(), 3);
        assert_eq!(victims.len(), 2);

        // Drop all live + victim PSOs and verify 0 COM leaks via D3D12 RLDO!
        for e in lru.entries.drain(..) {
            LIVE_PSO_RAW[e.bp_id as usize].store(0, Ordering::Release);
            drop(e.pso);
        }
        victims.clear();
        drop(rs);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    #[test]
    fn test_heavy_pso_tsv_threshold_and_cap() {
        let k1 = [0x11u8; 16];
        let k2 = [0x22u8; 16];
        let k3 = [0x33u8; 16];
        let k4 = [0x44u8; 16];
        let recs = vec![
            HeavyPsoRecord {
                is_comp: false,
                is_mesh: false,
                disk_key: k1,
                max_us: 28_500,
                rage_hash: 0x1001,
                post_anchor: true,
                payload_bytes: 120_000,
            },
            HeavyPsoRecord {
                is_comp: false,
                is_mesh: true,
                disk_key: k2,
                max_us: 6_200,
                rage_hash: 0x1002,
                post_anchor: true,
                payload_bytes: 80_000,
            },
            HeavyPsoRecord {
                is_comp: true,
                is_mesh: false,
                disk_key: k3,
                max_us: 4_100, // below 5,000 us threshold
                rage_hash: 0x1003,
                post_anchor: false,
                payload_bytes: 16_000,
            },
        ];
        let tsv = format_heavy_keys_tsv(&recs);
        let parsed = parse_heavy_keys_tsv(&tsv);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].disk_key, k1);
        assert_eq!(parsed[0].max_us, 28_500);
        assert!(parsed[1].is_mesh);
        assert!(parsed[2].is_comp);

        let seed = [(true, k4, 9_500u32), (false, k1, 15_000u32)];
        // Threshold 5000 us -> k1 (28500), k4 (9500), k2 (6200); k3 excluded (<5000).
        let set_all = build_heavy_prewarm_target_set(&seed, &parsed, 5_000, 64);
        assert_eq!(set_all.len(), 3);
        assert!(set_all.contains(&PsoCacheKey { is_comp: false, disk_key: k1 }));
        assert!(set_all.contains(&PsoCacheKey { is_comp: false, disk_key: k2 }));
        assert!(set_all.contains(&PsoCacheKey { is_comp: true, disk_key: k4 }));
        assert!(!set_all.contains(&PsoCacheKey { is_comp: true, disk_key: k3 }));

        // Cap = 2 -> keeps strictly top 2 by latency: k1 (28500) and k4 (9500).
        let set_cap2 = build_heavy_prewarm_target_set(&seed, &parsed, 5_000, 2);
        assert_eq!(set_cap2.len(), 2);
        assert!(set_cap2.contains(&PsoCacheKey { is_comp: false, disk_key: k1 }));
        assert!(set_cap2.contains(&PsoCacheKey { is_comp: true, disk_key: k4 }));
        assert!(!set_cap2.contains(&PsoCacheKey { is_comp: false, disk_key: k2 }));
    }

    #[test]
    fn test_heavy_prewarm_concurrent_with_fg_no_double_create_and_zero_leak() {
        let _rldo_guard = WARP_RLDO_TEST_LOCK.lock();
        let (dev, dev1, dbg_dev, iq) = make_warp_debug_device();
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            ..Default::default()
        };
        let mut blob = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize RS");
        }
        let blob = blob.expect("RS blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");

        struct RaceState {
            dev: ID3D12Device,
            rs: ID3D12RootSignature,
            load_lock: Mutex<()>,
            lru: Mutex<PsoLruCache>,
            create_calls: AtomicU64,
            prewarm_skips: AtomicU64,
            bp_id: u32,
        }
        unsafe impl Send for RaceState {}
        unsafe impl Sync for RaceState {}

        let bp_id = (MAX_ON_DEMAND_BPS - 32) as u32;
        LIVE_PSO_RAW[bp_id as usize].store(0, Ordering::Release);
        LIVE_PSO_LAST_FRAME[bp_id as usize].store(0, Ordering::Release);

        let st = Arc::new(RaceState {
            dev,
            rs,
            load_lock: Mutex::new(()),
            lru: Mutex::new(PsoLruCache::new(64)),
            create_calls: AtomicU64::new(0),
            prewarm_skips: AtomicU64::new(0),
            bp_id,
        });

        // 1 simulated background heavy-prewarm thread + 5 foreground threads racing on the exact same bp_id.
        let barrier = Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for tid in 0..6usize {
            let st = Arc::clone(&st);
            let bar = Arc::clone(&barrier);
            let is_prewarm = tid == 0;
            handles.push(std::thread::spawn(move || {
                bar.wait();
                let _lg = st.load_lock.lock();
                let existing = LIVE_PSO_RAW[st.bp_id as usize].load(Ordering::Acquire);
                if existing != 0 {
                    if is_prewarm {
                        st.prewarm_skips.fetch_add(1, Ordering::Relaxed);
                    }
                    return existing;
                }
                st.create_calls.fetch_add(1, Ordering::Relaxed);
                let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(st.rs.clone())),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: TEST_CS_DXIL.as_ptr().cast(),
                        BytecodeLength: TEST_CS_DXIL.len(),
                    },
                    ..Default::default()
                };
                let pso: ID3D12PipelineState =
                    unsafe { st.dev.CreateComputePipelineState(&desc) }.expect("CreateComputePSO");
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                let raw = pso.as_raw() as usize;
                let mut victims = Vec::new();
                st.lru
                    .lock()
                    .insert_and_evict(st.bp_id, pso, 10, 64, 8, 32, &mut victims);
                assert!(victims.is_empty());
                raw
            }));
        }

        let ptrs: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(ptrs.iter().all(|&p| p != 0 && p == ptrs[0]));
        assert_eq!(st.create_calls.load(Ordering::Relaxed), 1, "must materialize strictly once");
        assert_eq!(st.lru.lock().entries.len(), 1, "must insert strictly one LRU entry");

        // Drain LRU and assert 0 COM leaks via RLDO.
        for e in st.lru.lock().entries.drain(..) {
            LIVE_PSO_RAW[e.bp_id as usize].store(0, Ordering::Release);
            drop(e.pso);
        }
        drop(st);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    #[test]
    fn prewarm_mode_blocks_runtime_disk_lib_open() {
        assert!(!should_open_runtime_disk_lib(true, false));
        assert!(!should_open_runtime_disk_lib(true, true));
        assert!(!should_open_runtime_disk_lib(false, true));
        assert!(should_open_runtime_disk_lib(false, false));
    }

    #[test]
    fn fg_disk_hit_stats_and_attribution_track_ge20ms_and_guards() {
        // 1. PsoCompileGuard increments and restores `pso_compiling_count()`.
        let busy0 = pso_compiling_count();
        {
            let _g = PsoCompileGuard::enter();
            assert!(pso_compiling_count() >= busy0 + 1);
        }
        assert_eq!(pso_compiling_count(), busy0);

        // 2. Per-kind stats compute exact sum/max/ge20ms%/percentiles cleanly.
        let stats = FgDiskHitKindStats::new();
        assert_eq!(stats.format_summary("mesh"), "mesh=(n=0)");
        stats.record(500);
        stats.record(5_000);
        stats.record(25_000);
        stats.record(100_000);
        let s = stats.format_summary("mesh");
        assert!(s.contains("n=4"), "got: {s}");
        assert!(s.contains("sum=130.5ms"), "got: {s}");
        assert!(s.contains("max=100.00ms"), "got: {s}");
        assert!(s.contains("ge20ms=2[50.0%]"), "got: {s}");
        assert!(s.contains("p50="), "got: {s}");

        // 3. Foreground disk hit updates `safety::pso_fg_since_present_snapshot()`, while
        //    background (`is_foreground=false`) does not attribute to foreground watchdog counters.
        let (sc0, su0) = safety::pso_fg_since_present_snapshot();
        record_fg_disk_hit(DiskHitKind::Mesh, 35_000, true);
        let (sc1, su1) = safety::pso_fg_since_present_snapshot();
        assert!(sc1 >= sc0 + 1);
        assert!(su1 >= su0 + 35_000);

        let (sc2, su2) = safety::pso_fg_since_present_snapshot();
        record_fg_disk_hit(DiskHitKind::Comp, 40_000, false);
        let (sc3, su3) = safety::pso_fg_since_present_snapshot();
        assert_eq!(sc3, sc2, "background disk hit must not increment foreground watchdog count");
        assert_eq!(su3, su2, "background disk hit must not increment foreground watchdog us");

        // 4. BlackBox audit formatter includes both PSO_CACHE_AUDIT and PSO_FG_DISK_HIT_DIST.
        let bb = format_pso_cache_audit_for_blackbox("TEST_AUDIT");
        assert!(bb.contains("PSO_CACHE_AUDIT[TEST_AUDIT]:"), "got: {bb}");
        assert!(bb.contains("PSO_FG_DISK_HIT_DIST[TEST_AUDIT]:"), "got: {bb}");
        assert!(bb.contains("pso_busy="), "got: {bb}");
        assert!(bb.contains("since_pres_pso_fg="), "got: {bb}");
    }

    #[test]
    fn bounded_exit_plib_flush_skips_large_cheap_dirty_and_flushes_small_or_heavy() {
        let mib = 1024u64 * 1024;
        // 704 MiB NVIDIA plib with 2 cheap (0.2ms) db=1 misses in a 2s exit window -> skip!
        assert!(!should_flush_plib_on_bounded_exit(
            704 * mib,
            2,
            1,
            Duration::from_secs(2)
        ));
        // 704 MiB plib with 0 dirty -> skip.
        assert!(!should_flush_plib_on_bounded_exit(
            704 * mib,
            0,
            0,
            Duration::from_secs(2)
        ));
        // 704 MiB plib with >= 16 dirty or >= 500ms compile cost -> still flush.
        assert!(should_flush_plib_on_bounded_exit(
            704 * mib,
            16,
            20,
            Duration::from_secs(2)
        ));
        assert!(should_flush_plib_on_bounded_exit(
            704 * mib,
            2,
            600,
            Duration::from_secs(2)
        ));
        // Small AMD plib (14 MiB) with 2 dirty -> always flush (writes in ~15ms).
        assert!(should_flush_plib_on_bounded_exit(
            14 * mib,
            2,
            1,
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn in_process_hot_threads_respects_available_ram() {
        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(resolve_in_process_hot_threads(12, 3 * gib), 0);
        assert_eq!(resolve_in_process_hot_threads(12, 5 * gib), 1);
        assert_eq!(resolve_in_process_hot_threads(8, 16 * gib), 1);
        assert_eq!(resolve_in_process_hot_threads(12, 8 * gib), 2);
        assert_eq!(resolve_in_process_hot_threads(12, 16 * gib), 2);
        assert_eq!(resolve_in_process_hot_threads(16, 16 * gib), 4);
        assert_eq!(resolve_in_process_hot_threads(24, 16 * gib), 4);
    }

    #[test]
    fn hot_pso_keys_v2_roundtrip_version_reset_and_legacy_bloat_reset() {
        let k1 = [0x11u8; 16];
        let k2 = [0x22u8; 16];
        let k3 = [0x33u8; 16];
        let fp_a = 0x1122_3344_5566_7788u64;
        let fp_b = 0x99aa_bbcc_ddee_ff00u64;

        // 1. G6HK0002 roundtrip with matching fingerprint.
        let encoded = encode_hot_pso_keys_bytes(fp_a, &[k1, k2, k3]);
        assert_eq!(&encoded[0..8], HOT_KEYS_V2_MAGIC);
        assert_eq!(encoded.len(), 16 + 3 * 16);
        let (parsed, st) = parse_hot_pso_keys_bytes(&encoded, fp_a, MAX_PERSISTED_HOT_KEYS);
        assert_eq!(st, HotKeysLoadStatus::LoadedV2);
        assert_eq!(parsed, vec![k1, k2, k3]);

        // 2. G6HK0002 with mismatched shaders.rpf fingerprint resets cleanly.
        let (parsed_m, st_m) = parse_hot_pso_keys_bytes(&encoded, fp_b, MAX_PERSISTED_HOT_KEYS);
        assert!(parsed_m.is_empty());
        assert_eq!(
            st_m,
            HotKeysLoadStatus::ResetFingerprintMismatch {
                old_hash: fp_a,
                dropped: 3
            }
        );

        // 3. G6HK0002 with expected_hash=0 accepts regardless of fingerprint (seed/tool reader).
        let (parsed_any, st_any) = parse_hot_pso_keys_bytes(&encoded, 0, MAX_PERSISTED_HOT_KEYS);
        assert_eq!(st_any, HotKeysLoadStatus::LoadedV2);
        assert_eq!(parsed_any.len(), 3);

        // 4. Legacy unversioned file <= cap loads cleanly; > cap (e.g. 4,518 upgrade bloat) resets.
        let mut legacy_ok = Vec::new();
        legacy_ok.extend_from_slice(&k1);
        legacy_ok.extend_from_slice(&k2);
        let (p_leg, st_leg) = parse_hot_pso_keys_bytes(&legacy_ok, fp_a, 4);
        assert_eq!(st_leg, HotKeysLoadStatus::LoadedLegacy);
        assert_eq!(p_leg, vec![k1, k2]);

        let mut legacy_bloat = Vec::with_capacity(5 * 16);
        for i in 0u8..5 {
            legacy_bloat.extend_from_slice(&[i; 16]);
        }
        let (p_bl, st_bl) = parse_hot_pso_keys_bytes(&legacy_bloat, fp_a, 4);
        assert!(p_bl.is_empty());
        assert_eq!(st_bl, HotKeysLoadStatus::ResetLegacyBloated { dropped: 5 });

        // 5. Encoding truncates oldest head, preserving newest tail up to MAX_PERSISTED_HOT_KEYS.
        let mut many = Vec::with_capacity(MAX_PERSISTED_HOT_KEYS + 5);
        for i in 0u32..(MAX_PERSISTED_HOT_KEYS as u32 + 5) {
            let mut k = [0u8; 16];
            k[0..4].copy_from_slice(&i.to_le_bytes());
            many.push(k);
        }
        let enc_many = encode_hot_pso_keys_bytes(fp_a, &many);
        let (p_many, st_many) = parse_hot_pso_keys_bytes(&enc_many, fp_a, MAX_PERSISTED_HOT_KEYS);
        assert_eq!(st_many, HotKeysLoadStatus::LoadedV2);
        assert_eq!(p_many.len(), MAX_PERSISTED_HOT_KEYS);
        assert_eq!(p_many[0], many[5]);
        assert_eq!(*p_many.last().unwrap(), *many.last().unwrap());
    }

    #[test]
    fn heavy_keys_tsv_version_header_and_hot_prewarm_caps() {
        let rec = HeavyPsoRecord {
            is_comp: true,
            is_mesh: false,
            disk_key: [0xABu8; 16],
            max_us: 65_472,
            rage_hash: 0x3f0c_23e4_4651_c5f1,
            post_anchor: true,
            payload_bytes: 211_628,
        };
        let tsv = format_heavy_keys_tsv_versioned(0xdead_beef_cafe_babe, &[rec]);
        assert_eq!(parse_heavy_keys_g6pr_hash(&tsv), Some(0xdead_beef_cafe_babe));
        let parsed = parse_heavy_keys_tsv(&tsv);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].max_us, 65_472);
        assert_eq!(parsed[0].payload_bytes, 211_628);

        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(resolve_hot_prewarm_cap(4096, 20 * gib), 3584);
        assert_eq!(resolve_hot_prewarm_cap(4096, 6 * gib), 2560);
        assert_eq!(resolve_hot_prewarm_cap(2048, 20 * gib), 1536);
        // Tier-2 cap reserves exact headroom for Tier-1 local+heavy keys without wasting empty
        // slots on clean Session 1 (tier1_expected == 0 / 23).
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 0), 3584);
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 23), 3561);
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 50), 3534);
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 500), 3084);
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 3000), 584);
        assert_eq!(resolve_hot_prewarm_tier2_cap(3584, 4000), 256);

        // PSO_CACHE_AUDIT includes driver_cache field.
        let audit = format_pso_cache_audit("UNIT_TEST");
        assert!(audit.contains("driver_cache=["), "got: {audit}");
    }

    #[test]
    fn hot_seed_descs_g6sd0001_roundtrip_hash_check_and_rehydrate_parity() {
        use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream, MeshPsoBuildArgs, MeshPsoStream};
        use crate::pso_stream_key::{CapturedInputElem, HotSeedDescBundle};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC, D3D12_RASTERIZER_DESC,
            D3D12_SHADER_BYTECODE,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN,
        };

        let ms_dxil = vec![0x44u8, 0x58, 0x42, 0x43, 0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0xCC, 0xDD];
        let ps_dxil = vec![0x44u8, 0x58, 0x42, 0x43, 0x55, 0x66, 0x77, 0x88, 0xEE, 0xFF, 0x01, 0x02, 0x03];
        let vs_dxil = vec![0x44u8, 0x58, 0x42, 0x43, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22];

        let mstream = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw: 0x1000_0000 as *mut c_void,
            as_bc: D3D12_SHADER_BYTECODE::default(),
            ms_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ms_dxil.as_ptr().cast(),
                BytecodeLength: ms_dxil.len(),
            },
            ps_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps_dxil.as_ptr().cast(),
                BytecodeLength: ps_dxil.len(),
            },
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            topology_type: 3,
            rtv_formats: [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
            ],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let mut mbuf = [0u8; 616];
        let msz = mstream.write_compact(&mut mbuf);
        assert_eq!(msz, 592);
        let mk = pso_stream_key::hash_pc_pso_stream(&mbuf[..msz]);

        let sem = CString::new("POSITION").unwrap();
        let elems = [D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(sem.as_ptr().cast()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];
        let gstream = GfxPsoStream::new(GfxPsoBuildArgs {
            root_sig_raw: 0x2000_0000 as *mut c_void,
            vs_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs_dxil.as_ptr().cast(),
                BytecodeLength: vs_dxil.len(),
            },
            ps_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps_dxil.as_ptr().cast(),
                BytecodeLength: ps_dxil.len(),
            },
            ds_bc: D3D12_SHADER_BYTECODE::default(),
            hs_bc: D3D12_SHADER_BYTECODE::default(),
            gs_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            input_layout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: elems.as_ptr(),
                NumElements: 1,
            },
            topology_type: 3,
            rtv_formats: [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
            ],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let gk = pso_stream_key::hash_pc_pso_stream(gstream.as_bytes());

        let fp = 0xfeed_face_cafe_beefu64;
        let mut bundle = HotSeedDescBundle::new(fp);
        let mut lmap: FxHashMap<Vec<CapturedInputElem>, u32> = FxHashMap::default();
        assert!(bundle.push_from_stream(&mut lmap, mk, true, 529, &mbuf[..msz]));
        assert!(bundle.push_from_stream(&mut lmap, gk, false, 0, gstream.as_bytes()));
        assert!(bundle.push_from_stream(&mut lmap, gk, false, 0, gstream.as_bytes()));
        assert_eq!(bundle.layouts.len(), 1, "identical input layouts must deduplicate");
        assert_eq!(bundle.entries.len(), 3);

        let comp = bundle.encode_compressed().expect("encode G6SD0001");
        assert_eq!(&comp[0..4], pso_stream_key::G6SD_OUTER_MAGIC);

        // Wrong g6pr_hash MUST be rejected cleanly.
        assert_eq!(
            HotSeedDescBundle::decode_compressed(&comp, 0x1111_2222_3333_4444),
            Err("g6pr_hash_mismatch")
        );
        // Matching g6pr_hash decodes identically.
        let dec = HotSeedDescBundle::decode_compressed(&comp, fp).expect("decode G6SD0001");
        assert_eq!(dec, bundle);

        // Rehydrate both Mesh & Gfx entries from simulated `shader_pool` and assert exact disk_key parity.
        let mut sh_pool: FxHashMap<[u8; 16], Vec<u8>> = FxHashMap::default();
        for blob in [&ms_dxil, &ps_dxil, &vs_dxil] {
            let h: [u8; 16] = blake3::hash(blob).as_bytes()[0..16].try_into().unwrap();
            sh_pool.insert(h, blob.clone());
        }
        let rt_lays: Vec<HotDescRuntimeLayout> = dec
            .layouts
            .iter()
            .map(|l| build_runtime_layout_from_captured(l))
            .collect();
        for ent in &dec.entries[..2] {
            let decoded_stages: Vec<(u16, Vec<u8>)> = ent
                .stages
                .iter()
                .map(|s| {
                    let b = sh_pool.get(&s.dxil_blake3).expect("shader in pool").clone();
                    assert_eq!(b.len(), s.dxil_len as usize);
                    (s.ptr_off, b)
                })
                .collect();
            let lay = (ent.layout_idx != u32::MAX).then(|| &rt_lays[ent.layout_idx as usize]);
            let mut out = vec![0u8; ent.zeroed_stream.len()];
            assert!(rehydrate_bp_gfx_stream_into(
                &mut out,
                &ent.zeroed_stream,
                ent.rs_ptr_off,
                0x0000_7777_6666_0000,
                &decoded_stages,
                ent.layout_ptr_off,
                lay,
            ));
            assert_eq!(pso_stream_key::hash_pc_pso_stream(&out), ent.disk_key);
        }
    }

    #[test]
    fn preloaded_dyn_pso_claim_rts0_guard_and_warp_zero_leak() {
        let _rldo_guard = WARP_RLDO_TEST_LOCK.lock();
        let (dev, dev1, dbg_dev, iq) = make_warp_debug_device();
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            ..Default::default()
        };
        let mut blob = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize RS");
        }
        let blob = blob.expect("RS blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");

        let make_pso = || -> ID3D12PipelineState {
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: TEST_CS_DXIL.as_ptr().cast(),
                    BytecodeLength: TEST_CS_DXIL.len(),
                },
                ..Default::default()
            };
            let pso = unsafe { dev.CreateComputePipelineState(&desc) }.expect("CreateComputePSO");
            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
            pso
        };

        let k_claim = [0xA1u8; 16];
        let k_mismatch = [0xA2u8; 16];
        let k_unclaimed = [0xA3u8; 16];
        {
            let mut map = preloaded_dyn_psos().lock();
            map.insert(k_claim, PreloadedDynPso { rts0_idx: 445, pso: make_pso() });
            map.insert(k_mismatch, PreloadedDynPso { rts0_idx: 529, pso: make_pso() });
            map.insert(k_unclaimed, PreloadedDynPso { rts0_idx: 258, pso: make_pso() });
            PRELOADED_DYN_LIVE.store(map.len() as u64, Ordering::Release);
        }

        // Exact (disk_key, rts0_idx) match claims the PSO; second claim returns None.
        let claimed = take_preloaded_dyn_pso(k_claim, Some(445));
        assert!(claimed.is_some(), "matching rts0_idx must claim preloaded PSO");
        assert!(take_preloaded_dyn_pso(k_claim, Some(445)).is_none());
        drop(claimed);

        // Mismatched rts0_idx MUST reject and drop cleanly without returning wrong PSO.
        assert!(take_preloaded_dyn_pso(k_mismatch, Some(999)).is_none());

        // Simulate exit drain of remaining unclaimed preloaded PSOs before dropping RS/device.
        {
            let mut map = preloaded_dyn_psos().lock();
            let drained = std::mem::take(&mut *map);
            PRELOADED_DYN_LIVE.store(0, Ordering::Release);
            assert_eq!(drained.len(), 1);
            for (_, ent) in drained {
                let left = unsafe { release_com_raw_and_rc(ent.pso.into_raw()) };
                assert_eq!(left, 0, "unclaimed preloaded PSO must reach refcount 0");
            }
        }
        drop(rs);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    #[test]
    fn hot_seed_descs_g6sd0002_v1_compat_and_rpf_borrow_fail_closed() {
        use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream};
        use crate::pso_stream_key::{
            CapturedInputElem, HotSeedDescBundle, SGD5_PAYLOAD_MARKER, borrow_dxil_from_rpf,
        };
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_INPUT_LAYOUT_DESC,
            D3D12_RASTERIZER_DESC, D3D12_SHADER_BYTECODE,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN,
        };

        let mut vs_dxil = vec![0x44u8, 0x58, 0x42, 0x43];
        vs_dxil.extend_from_slice(&[0x1Au8; 128]);
        let mut ps_dxil = vec![0x44u8, 0x58, 0x42, 0x43];
        ps_dxil.extend_from_slice(&[0x2Bu8; 160]);
        let vs_b3: [u8; 16] = blake3::hash(&vs_dxil).as_bytes()[0..16].try_into().unwrap();
        let ps_b3: [u8; 16] = blake3::hash(&ps_dxil).as_bytes()[0..16].try_into().unwrap();

        // Build synthetic read-only RPF buffer with:
        //   - VS packed with SGD5 raw deflate (`0x000DDCE7`)
        //   - PS stored as raw uncompressed `DXBC`
        let mut fake_rpf = vec![0u8; 64];
        let vs_rpf_off = fake_rpf.len() as u64;
        let bound = zlib_rs::compress_bound(vs_dxil.len());
        let mut defl = vec![0u8; bound];
        let cfg = zlib_rs::DeflateConfig {
            window_bits: -15,
            ..zlib_rs::DeflateConfig::new(6)
        };
        let (comp, rc) = zlib_rs::compress_slice(&mut defl, &vs_dxil, cfg);
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let vs_payload_len = (12 + comp.len()) as u32;
        fake_rpf.extend_from_slice(&SGD5_PAYLOAD_MARKER.to_le_bytes());
        fake_rpf.extend_from_slice(&vs_payload_len.to_le_bytes());
        fake_rpf.extend_from_slice(&(vs_dxil.len() as u32).to_le_bytes());
        fake_rpf.extend_from_slice(comp);
        fake_rpf.extend_from_slice(&[0u8; 16]);
        let ps_rpf_off = fake_rpf.len() as u64;
        let ps_payload_len = ps_dxil.len() as u32;
        fake_rpf.extend_from_slice(&ps_dxil);

        let gstream = GfxPsoStream::new(GfxPsoBuildArgs {
            root_sig_raw: 0x3000_0000 as *mut c_void,
            vs_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs_dxil.as_ptr().cast(),
                BytecodeLength: vs_dxil.len(),
            },
            ps_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps_dxil.as_ptr().cast(),
                BytecodeLength: ps_dxil.len(),
            },
            ds_bc: D3D12_SHADER_BYTECODE::default(),
            hs_bc: D3D12_SHADER_BYTECODE::default(),
            gs_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC::default(),
            depth_stencil: D3D12_DEPTH_STENCIL_DESC1::default(),
            input_layout: D3D12_INPUT_LAYOUT_DESC::default(),
            topology_type: 3,
            rtv_formats: [
                DXGI_FORMAT_R8G8B8A8_UNORM,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
                DXGI_FORMAT_UNKNOWN,
            ],
            num_rtvs: 1,
            dsv_format: DXGI_FORMAT_UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
        });
        let gk = pso_stream_key::hash_pc_pso_stream(gstream.as_bytes());
        let fp = 0x1234_5678_9abc_def0u64;
        let mut bundle = HotSeedDescBundle::new(fp);
        let mut lmap: FxHashMap<Vec<CapturedInputElem>, u32> = FxHashMap::default();
        assert!(bundle.push_from_stream_with_rpf(
            &mut lmap,
            gk,
            false,
            0,
            gstream.as_bytes(),
            |ptr, _, _| {
                if ptr == vs_dxil.as_ptr() {
                    Some((vs_rpf_off, vs_payload_len))
                } else if ptr == ps_dxil.as_ptr() {
                    Some((ps_rpf_off, ps_payload_len))
                } else {
                    None
                }
            },
        ));
        assert_eq!(bundle.rpf_stage_coverage(), (2, 2));

        // G6SD0002 roundtrip preserves rpf offsets and lengths.
        let v2_bytes = bundle.encode_compressed().expect("encode G6SD0002");
        let dec_v2 = HotSeedDescBundle::decode_compressed(&v2_bytes, fp).expect("decode G6SD0002");
        assert_eq!(dec_v2.format_version, 2);
        assert_eq!(dec_v2, bundle);

        // Legacy G6SD0001 decodes cleanly with zeroed rpf locations (safe fallback).
        let v1_bytes = bundle.encode_v1_compressed().expect("encode G6SD0001");
        let dec_v1 = HotSeedDescBundle::decode_compressed(&v1_bytes, fp).expect("decode G6SD0001");
        assert_eq!(dec_v1.format_version, 1);
        assert_eq!(dec_v1.rpf_stage_coverage(), (0, 2));

        // Borrow both stages from fake_rpf and verify exact disk_key parity after rehydration.
        let ent = &dec_v2.entries[0];
        let mut borrowed = Vec::new();
        for st in &ent.stages {
            let b = borrow_dxil_from_rpf(
                &fake_rpf,
                st.rpf_payload_off,
                st.rpf_payload_len,
                st.dxil_len,
                &st.dxil_blake3,
            )
            .expect("borrow stage from fake_rpf");
            borrowed.push((st.ptr_off, b));
        }
        let mut out = vec![0u8; ent.zeroed_stream.len()];
        assert!(rehydrate_bp_gfx_stream_into(
            &mut out,
            &ent.zeroed_stream,
            ent.rs_ptr_off,
            0x0000_5555_4444_0000,
            &borrowed,
            ent.layout_ptr_off,
            None,
        ));
        assert_eq!(pso_stream_key::hash_pc_pso_stream(&out), gk);

        // Fail-closed checks: no loc, OOB, bad magic, length mismatch, blake3 mismatch, bad deflate.
        assert_eq!(
            borrow_dxil_from_rpf(&fake_rpf, vs_rpf_off, 0, vs_dxil.len() as u32, &vs_b3),
            Err("no_rpf_loc")
        );
        assert_eq!(
            borrow_dxil_from_rpf(&fake_rpf, fake_rpf.len() as u64, 16, vs_dxil.len() as u32, &vs_b3),
            Err("rpf_oob")
        );
        assert_eq!(
            borrow_dxil_from_rpf(&fake_rpf, 0, 32, vs_dxil.len() as u32, &vs_b3),
            Err("bad_payload_magic")
        );
        assert_eq!(
            borrow_dxil_from_rpf(&fake_rpf, vs_rpf_off, vs_payload_len, (vs_dxil.len() + 4) as u32, &vs_b3),
            Err("sgd5_unp_mismatch")
        );
        assert_eq!(
            borrow_dxil_from_rpf(&fake_rpf, ps_rpf_off, ps_payload_len, ps_dxil.len() as u32, &vs_b3),
            Err("blake3_mismatch")
        );
        let mut corrupt_rpf = fake_rpf.clone();
        corrupt_rpf[vs_rpf_off as usize + 12] ^= 0xFF;
        assert_eq!(
            borrow_dxil_from_rpf(&corrupt_rpf, vs_rpf_off, vs_payload_len, vs_dxil.len() as u32, &vs_b3),
            Err("inflate_failed")
        );
        let _ = ps_b3;
    }

    #[test]
    fn dyn_preload_rpf_borrow_load_pipeline_warp_zero_leak() {
        use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream};
        use crate::pso_stream_key::{
            CapturedInputElem, HotSeedDescBundle, SGD5_PAYLOAD_MARKER, borrow_dxil_from_rpf,
        };
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BLEND_DESC, D3D12_COMPARISON_FUNC_ALWAYS, D3D12_CULL_MODE_NONE,
            D3D12_DEPTH_STENCIL_DESC1, D3D12_DEPTH_STENCILOP_DESC, D3D12_DEPTH_WRITE_MASK_ZERO,
            D3D12_FILL_MODE_SOLID, D3D12_INPUT_LAYOUT_DESC, D3D12_PIPELINE_STATE_STREAM_DESC,
            D3D12_RASTERIZER_DESC, D3D12_SHADER_BYTECODE, D3D12_STENCIL_OP_KEEP, ID3D12Device2,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_UNKNOWN,
        };

        let _rldo_guard = WARP_RLDO_TEST_LOCK.lock();
        let (dev, dev1, dbg_dev, iq) = make_warp_debug_device();
        let dev2: ID3D12Device2 = dev.cast().expect("cast ID3D12Device2");
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            ..Default::default()
        };
        let mut blob = None;
        unsafe {
            D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None)
                .expect("serialize RS");
        }
        let blob = blob.expect("RS blob");
        let rs_bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, rs_bytes) }.expect("CreateRootSignature");

        let vs_dxil = crate::internal_shaders::VS_DEPTH_BLIT;
        let rast = D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: windows::Win32::Foundation::TRUE,
            ..Default::default()
        };
        let sop = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        let ds1 = D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: windows::Win32::Foundation::FALSE,
            DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
            DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            StencilEnable: windows::Win32::Foundation::FALSE,
            StencilReadMask: 0xFF,
            StencilWriteMask: 0xFF,
            FrontFace: sop,
            BackFace: sop,
            DepthBoundsTestEnable: windows::Win32::Foundation::FALSE,
        };
        let gstream = GfxPsoStream::new(GfxPsoBuildArgs {
            root_sig_raw: rs.as_raw(),
            vs_bc: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs_dxil.as_ptr().cast(),
                BytecodeLength: vs_dxil.len(),
            },
            ps_bc: D3D12_SHADER_BYTECODE::default(),
            ds_bc: D3D12_SHADER_BYTECODE::default(),
            hs_bc: D3D12_SHADER_BYTECODE::default(),
            gs_bc: D3D12_SHADER_BYTECODE::default(),
            blend: D3D12_BLEND_DESC::default(),
            sample_mask: u32::MAX,
            rasterizer: rast,
            depth_stencil: ds1,
            input_layout: D3D12_INPUT_LAYOUT_DESC::default(),
            topology_type: 3,
            rtv_formats: [DXGI_FORMAT_UNKNOWN; 8],
            num_rtvs: 0,
            dsv_format: DXGI_FORMAT_D32_FLOAT,
            sample_count: 1,
            sample_quality: 0,
        });
        let dk = pso_stream_key::hash_pc_pso_stream(gstream.as_bytes());
        let wname = pso_stream_key::format_pso_wname(false, &dk);

        // Compile & store into an in-memory PipelineLibrary, then serialize & reopen.
        let lib_w: ID3D12PipelineLibrary1 =
            unsafe { dev1.CreatePipelineLibrary(&[]) }.expect("CreatePipelineLibrary");
        let sdesc_init = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: gstream.as_bytes().len(),
            pPipelineStateSubobjectStream: gstream.as_bytes().as_ptr().cast_mut().cast(),
        };
        let pso_init: ID3D12PipelineState =
            unsafe { dev2.CreatePipelineState(&sdesc_init) }.expect("CreatePipelineState(VS)");
        unsafe { lib_w.StorePipeline(PCWSTR(wname.as_ptr()), &pso_init) }.expect("StorePipeline");
        let ser_sz = unsafe { lib_w.GetSerializedSize() };
        let mut ser = vec![0u8; ser_sz];
        unsafe { lib_w.Serialize(&mut ser) }.expect("Serialize");
        drop(pso_init);
        drop(lib_w);

        // Pack VS_DEPTH_BLIT into a synthetic SGD5 RPF buffer and encode G6SD0002.
        let mut fake_rpf = vec![0u8; 32];
        let vs_off = fake_rpf.len() as u64;
        let mut defl = vec![0u8; zlib_rs::compress_bound(vs_dxil.len())];
        let (comp, rc) = zlib_rs::compress_slice(
            &mut defl,
            vs_dxil,
            zlib_rs::DeflateConfig {
                window_bits: -15,
                ..zlib_rs::DeflateConfig::new(6)
            },
        );
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        let vs_pay_len = (12 + comp.len()) as u32;
        fake_rpf.extend_from_slice(&SGD5_PAYLOAD_MARKER.to_le_bytes());
        fake_rpf.extend_from_slice(&vs_pay_len.to_le_bytes());
        fake_rpf.extend_from_slice(&(vs_dxil.len() as u32).to_le_bytes());
        fake_rpf.extend_from_slice(comp);

        let fp = 0x5555_AAAA_1111_2222u64;
        let mut bundle = HotSeedDescBundle::new(fp);
        let mut lmap: FxHashMap<Vec<CapturedInputElem>, u32> = FxHashMap::default();
        assert!(bundle.push_from_stream_with_rpf(
            &mut lmap,
            dk,
            false,
            0,
            gstream.as_bytes(),
            |_, _, _| Some((vs_off, vs_pay_len)),
        ));
        let enc = bundle.encode_compressed().expect("encode G6SD0002");
        let dec = HotSeedDescBundle::decode_compressed(&enc, fp).expect("decode G6SD0002");

        // Reopen PipelineLibrary and preload strictly via RPF borrow (zero shader_pool).
        let lib_r: ID3D12PipelineLibrary1 =
            unsafe { dev1.CreatePipelineLibrary(&ser) }.expect("CreatePipelineLibrary(ser)");
        let ent = &dec.entries[0];
        let borrowed: Vec<(u16, Vec<u8>)> = ent
            .stages
            .iter()
            .map(|st| {
                let b = borrow_dxil_from_rpf(
                    &fake_rpf,
                    st.rpf_payload_off,
                    st.rpf_payload_len,
                    st.dxil_len,
                    &st.dxil_blake3,
                )
                .expect("borrow VS from fake_rpf");
                (st.ptr_off, b)
            })
            .collect();
        let mut rehyd = vec![0u8; ent.zeroed_stream.len()];
        assert!(rehydrate_bp_gfx_stream_into(
            &mut rehyd,
            &ent.zeroed_stream,
            ent.rs_ptr_off,
            rs.as_raw() as usize,
            &borrowed,
            ent.layout_ptr_off,
            None,
        ));
        assert_eq!(pso_stream_key::hash_pc_pso_stream(&rehyd), dk);
        let sdesc_load = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: rehyd.len(),
            pPipelineStateSubobjectStream: rehyd.as_mut_ptr().cast(),
        };
        let loaded_pso: ID3D12PipelineState = unsafe {
            lib_r.LoadPipeline(PCWSTR(wname.as_ptr()), &sdesc_load)
        }
        .expect("LoadPipeline via RPF-borrowed DXIL must succeed");
        drop(borrowed);

        // Hand through PRELOADED_DYN_PSOS -> take_preloaded_dyn_pso -> drop before lib_r -> 0 leak.
        {
            let mut map = preloaded_dyn_psos().lock();
            map.insert(dk, PreloadedDynPso { rts0_idx: 0, pso: loaded_pso });
            PRELOADED_DYN_LIVE.store(map.len() as u64, Ordering::Release);
        }
        let claimed = take_preloaded_dyn_pso(dk, Some(0)).expect("claim RPF-borrowed PSO");
        drop(claimed);
        drop(lib_r);
        drop(rs);
        drop(dev2);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    #[test]
    fn dyn_preload_two_pass_gate_decision_and_rpf_borrow_timing() {
        // Early boot before 50k or <1s idle -> Wait.
        assert_eq!(
            decide_dyn_preload_step(55_607, 0, 2, 0, false, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        // After >=1.0s idle (>=50k) -> pre-decode G6SD0002 only (zero LoadPipeline calls).
        assert_eq!(
            decide_dyn_preload_step(55_607, 0, 5, 0, false, false, false, 0, 0),
            DynPreloadStepMode::DecodeOnly
        );
        // During loading-screen pause (~67k unique, ~9k mesh, 3-30s idle) -> Wait so worker 0
        // NEVER steals the remaining ~7k Mesh PSOs from 4-worker parallel HotPrewarmPool.
        assert_eq!(
            decide_dyn_preload_step(67_000, 9_000, 15, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        assert_eq!(
            decide_dyn_preload_step(67_000, 9_000, 150, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        // Even at 74.1k, wait while sibling HotPrewarmPool workers still have in-flight loads.
        assert_eq!(
            decide_dyn_preload_step(74_195, 16_023, 0, 2, true, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        // Once full startup Gfx+Mesh (>=74.1k, mesh>=15.9k) settled & hot_inflight==0 -> Preload
        // immediately with zero extra sleep (finishes ~400ms before WORLD_ANCHOR).
        assert_eq!(
            decide_dyn_preload_step(74_195, 16_023, 0, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Preload
        );
        // Smaller-build fallback: >=50k + 36s idle (180 ticks) & hot_inflight==0 -> Preload.
        assert_eq!(
            decide_dyn_preload_step(55_607, 0, 180, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Preload
        );
        // Mid-pass yield resumes Preload as soon as sibling workers are idle.
        assert_eq!(
            decide_dyn_preload_step(74_195, 16_023, 0, 0, true, false, true, 12_520, 12_520),
            DynPreloadStepMode::Preload
        );
        // After preload pass finishes, stay idle while shader_pool is unchanged (no spin on
        // EXE-embedded skip_sh=1 entries) and wake only when new shaders enter `shader_pool`.
        assert_eq!(
            decide_dyn_preload_step(74_195, 16_023, 10, 0, true, true, false, 12_520, 12_520),
            DynPreloadStepMode::Wait
        );
        assert_eq!(
            decide_dyn_preload_step(74_195, 16_023, 0, 0, true, true, false, 12_523, 12_520),
            DynPreloadStepMode::Preload
        );
    }
}
