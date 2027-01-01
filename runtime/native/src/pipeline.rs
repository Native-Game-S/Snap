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
//!   - Create-time decoupled instantiation (`CreateBgScheduler`, `GTA6_PSO_EAGER=1` default ON):
//!     dedicated `urgent_worker` isolates render-thread binds (`rt_pso_compile == 0`), bounded
//!     `bg_workers` drain pre-anchor `P2-Tier1`/`P2-Tier2` and post-anchor `P1`, and worker 0 runs
//!     unified `G6SD0002` + read-only `assets/shaders.rpf` borrowing into `PreMatCache`.

#![allow(non_snake_case)]

use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_void};
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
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
/// 12-bit magic prefix tagging offline `G6PR` `(slot6: u8, rts0_idx: u12)` stored in unused C++
/// alignment padding of `GraphicsProgram` (`+0x7c`) and `ComputeProgram` (`+0xe4`) at RootSignature
/// init time: `[31:20] = 0xA5A`, `[19:12] = root_srv_slots[6]` (`0xFF` when absent), `[11:0] = rts0_idx`.
const RTS0_TAG_MAGIC_MASK: u32 = 0xFFF0_0000;
const RTS0_TAG_MAGIC: u32 = 0xA5A0_0000;

#[inline]
fn encode_rts0_tag(rts0_idx: u32, slot6: u8) -> u32 {
    debug_assert!(rts0_idx < 0x1000, "rts0_idx {rts0_idx} exceeds 12-bit tag space");
    RTS0_TAG_MAGIC | (u32::from(slot6) << 12) | (rts0_idx & 0x0FFF)
}

#[inline]
fn decode_rts0_tag(tagged: u32, num_rts0: u32) -> Option<u32> {
    if (tagged & RTS0_TAG_MAGIC_MASK) != RTS0_TAG_MAGIC {
        return None;
    }
    let idx = tagged & 0x0FFF;
    if idx < num_rts0 { Some(idx) } else { None }
}

#[inline]
pub(crate) fn decode_rts0_slot6(tagged: u32) -> u8 {
    if (tagged & RTS0_TAG_MAGIC_MASK) == RTS0_TAG_MAGIC {
        ((tagged >> 12) & 0xFF) as u8
    } else {
        0xFF
    }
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
pub(crate) fn parse_pso_eager_env(val: Option<&str>, is_prewarm: bool) -> bool {
    if is_prewarm {
        return false;
    }
    match val {
        Some(s) => !matches!(s.trim(), "0" | "false" | "FALSE" | "off" | "OFF"),
        None => true,
    }
}

/// Create-time decoupled PSO scheduler (`GTA6_PSO_EAGER`, default ON = `true` since Step 3).
/// Explicit `GTA6_PSO_EAGER=0` remains as an emergency rollback switch to direct on-demand
/// `materialize_bp_pso` (zero legacy background pools); `--prewarm-pso` mode always forces `false`.
#[inline]
pub fn pso_eager_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        let env_val = std::env::var("GTA6_PSO_EAGER").ok();
        parse_pso_eager_env(env_val.as_deref(), crate::blackbox::is_prewarm_mode())
    })
}

#[inline]
pub fn bg_pso_active_count() -> u64 {
    BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire) as u64
}

#[inline]
pub fn note_internal_helper_pso_created() {
    INTERNAL_HELPER_PSO_TOTAL.fetch_add(1, Ordering::Relaxed);
    if crate::present::world_anchor_reached() {
        INTERNAL_HELPER_PSO_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
    }
}

/// Broadcasts shutdown wakeups to the create-time PSO scheduler (`urgent_worker`, `bg_workers`,
/// P0 yield waiters, and all 64 `BP_SHARDS` condvars) so clean/forced exits never hang (`D5`).
pub fn create_bg_shutdown_notify() {
    CREATE_BG_SHUTDOWN.store(true, Ordering::Release);
    if let Some(Some(sched)) = CREATE_BG_SCHED.get() {
        {
            let _g = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
            sched.urgent_cv.notify_all();
        }
        {
            let _g = sched.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
            sched.bg_cv.notify_all();
        }
        {
            let _g = sched.p0_yield_mtx.lock().unwrap_or_else(|e| e.into_inner());
            sched.p0_yield_cv.notify_all();
        }
    }
    if let Some(shards) = BP_SHARDS.get() {
        for sh in shards.iter() {
            let mut g = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            *g = g.wrapping_add(1);
            sh.cvar.notify_all();
        }
    }
}

#[inline]
pub fn create_bg_progress() -> (u64, u64) {
    (
        CREATE_BG_DONE.load(Ordering::Relaxed),
        CREATE_BG_QUEUED.load(Ordering::Relaxed),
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

pub fn fg_fresh_pso_total() -> u64 {
    FG_FRESH_GFX_CALLS.load(Ordering::Relaxed)
        + FG_FRESH_MESH_CALLS.load(Ordering::Relaxed)
        + FG_FRESH_COMP_CALLS.load(Ordering::Relaxed)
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
    let _ = WORLD_ANCHOR_INSTANT.set(Instant::now());
    let _ = refresh_driver_cache_delta();
    log_pso_cache_audit("WORLD_ANCHOR");
    log_pso_create_bg_summary("WORLD_ANCHOR");
    log_pso_ondemand_summary("WORLD_ANCHOR");
    log_topo_audit_summary("WORLD_ANCHOR");
    log_com_refcount_audit("WORLD_ANCHOR");
    flush_target_capture_if_dirty();
}

pub fn log_pso_and_com_exit_summary(reason: &str) {
    // Stop OSD telemetry (including AMD ADL2 PMLog queries) and freeze GPU submissions before
    // draining all registered hardware queues to idle, so COM releases never pull PSOs or
    // ID3D12PipelineLibrary1 out from under an executing GPU (WDDM 0x141/0x193).
    crate::osd::shutdown();
    safety::freeze_submissions_for_clean_exit();
    let gpu_idle =
        safety::drain_all_registered_queues_bounded(reason, Duration::from_millis(1500));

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
    log_pso_create_bg_summary(reason);
    log_pso_ondemand_summary(reason);
    log_depth_bounds_draw_summary(reason);
    log_topo_audit_summary(reason);
    flush_and_log_target_capture_summary(reason);
    log_com_refcount_audit(&format!("{reason}:PRE_NATIVE_RELEASE"));
    release_native_pipeline_caches_on_exit(reason, gpu_idle);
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

/// Exit-time retention check for resident on-demand LRU PSOs (`C1`).
///
/// - On clean window teardown (`WM_DESTROY` / `WINDOW_CLOSED`), releases ALL PSOs so
///   `remaining_device_refs == 0`.
/// - On forced exit (`WATCHDOG_MAX_SECONDS`, `SETTLE_AUTO_EXIT`, etc.), keeps ONLY PSOs
///   that were actually bound (`last_f != 0`) within the last `PSO_LRU_MIN_AGE_FRAMES`
///   frames using 1-based `cur_f.max(1)`. Never-bound background-inserted PSOs
///   (`last_f == 0`) were never bound to any GPU command list and are always released.
#[inline]
fn should_keep_od_pso_on_exit(reason: &str, cur_f: u32, last_f: u32) -> bool {
    let cur_1 = cur_f.max(1);
    reason != "WM_DESTROY"
        && reason != "WINDOW_CLOSED"
        && last_f != 0
        && cur_1.saturating_sub(last_f) < PSO_LRU_MIN_AGE_FRAMES
}

/// Drains `lru` according to [`should_keep_od_pso_on_exit`], returning
/// `(od_pso_released, od_pso_destroyed_to_0, od_pso_kept_active)`.
fn drain_od_lru_for_exit(lru: &mut PsoLruCache, reason: &str, cur_f: u32) -> (u64, u64, u64) {
    let mut od_pso_released = 0u64;
    let mut od_pso_destroyed_to_0 = 0u64;
    let mut od_pso_kept_active = 0u64;
    let cur_1 = cur_f.max(1);
    let drained = std::mem::take(&mut lru.entries);
    let mut keep = Vec::new();
    for ent in drained {
        let last_f = LIVE_PSO_LAST_FRAME[ent.bp_id as usize].load(Ordering::Acquire);
        if should_keep_od_pso_on_exit(reason, cur_1, last_f) {
            od_pso_kept_active += 1;
            keep.push(ent);
            continue;
        }
        LIVE_PSO_RAW[ent.bp_id as usize].store(0, Ordering::Release);
        BP_STATE[ent.bp_id as usize].store(BP_STATE_IDLE, Ordering::Release);
        let left = unsafe { release_com_raw_and_rc(ent.pso.into_raw()) };
        od_pso_released += 1;
        if left == 0 {
            od_pso_destroyed_to_0 += 1;
        }
    }
    lru.entries = keep;
    OD_LRU_LIVE.store(lru.entries.len() as u64, Ordering::Relaxed);
    (od_pso_released, od_pso_destroyed_to_0, od_pso_kept_active)
}

/// Cleanly releases ALL `gta6_native`-owned `ID3D12PipelineLibrary1`, `ID3D12PipelineState`, and
/// `ID3D12RootSignature` COM references at clean process exit (NEVER touching RAGE-owned refs).
///
/// Only runs COM destruction when `gpu_idle == true` (all registered D3D12 queues finished their
/// submitted work). If the GPU failed to drain within the bounded timeout, skips COM destruction
/// so we never free live shader/PSO memory out from under a stalled GPU engine.
fn release_native_pipeline_caches_on_exit(reason: &str, gpu_idle: bool) {
    let t0 = Instant::now();
    create_bg_shutdown_notify();
    if !gpu_idle {
        safety::log_line(&format!(
            "COM_NATIVE_RELEASE_AUDIT[{reason}]: skipped_gpu_not_idle=1 elapsed_ms={:.1}",
            t0.elapsed().as_secs_f64() * 1000.0,
        ));
        return;
    }
    // `R2-M1` #3 / `D5`: clean window exits (`WM_DESTROY`/`WINDOW_CLOSED`) wait up to 1,500 ms so
    // any in-flight off-RT PSO build can finish and drop its `Arc<PsoDiskLibrary>`, ensuring
    // `remaining_device_refs == 0`; forced exits keep the 400 ms bound to prevent teardown hang.
    let wait_ms: u64 = if reason == "WM_DESTROY" || reason == "WINDOW_CLOSED" {
        1500
    } else {
        400
    };
    let wait_deadline = Instant::now() + Duration::from_millis(wait_ms);
    while (BG_PREWARM_ACTIVE.load(Ordering::Acquire) > 0
        || PSO_FLUSHER_ACTIVE.load(Ordering::Acquire) > 0
        || FG_LOADING_PLIB.load(Ordering::Acquire) > 0
        || URGENT_WORKER_ACTIVE.load(Ordering::Acquire) > 0
        || CREATE_BG_WORKERS_ACTIVE.load(Ordering::Acquire) > 0
        || BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire) > 0)
        && Instant::now() < wait_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let bg_rem = BG_PREWARM_ACTIVE.load(Ordering::Acquire);
    let fl_rem = PSO_FLUSHER_ACTIVE.load(Ordering::Acquire);
    let urgent_rem = URGENT_WORKER_ACTIVE.load(Ordering::Acquire);
    let cbg_rem = CREATE_BG_WORKERS_ACTIVE.load(Ordering::Acquire);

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

    // 1b. Release cold or never-bound (`last_f == 0`) resident on-demand LRU `ID3D12PipelineState`
    //     objects & clear blueprints (`C1`). Keep only PSOs actually bound (`last_f != 0`) within
    //     the last `PSO_LRU_MIN_AGE_FRAMES` frames (1-based `cur_f.max(1)`) on forced exits
    //     (`WATCHDOG_MAX_SECONDS` / `SETTLE_AUTO_EXIT`) so still-recording RAGE render threads
    //     never observe `LIVE_PSO_RAW == 0` (spurious D3D12 `id=1045`).
    let (od_pso_released, od_pso_destroyed_to_0, od_pso_kept_active) = PSO_LRU
        .get()
        .and_then(|lru_mtx| lru_mtx.try_lock_for(Duration::from_millis(200)))
        .map(|mut lru| {
            let cur_f = (crate::present::current_frame() as u32).max(1);
            drain_od_lru_for_exit(&mut lru, reason, cur_f)
        })
        .unwrap_or((0, 0, 0));
    if let Some(store_rw) = OD_STORE.get() {
        if let Some(mut st) = store_rw.try_write_for(Duration::from_millis(200)) {
            st.by_key.clear();
            st.bps.clear();
            st.shader_pool.clear();
            st.layout_pool.clear();
        }
    }

    // 1c. Release any unclaimed unified `PreMatCache` (`G6SD0002` + RPF borrow) PSOs and fail-closed
    //     `UNREG_OVERFLOW_PSOS` BEFORE releasing `ID3D12PipelineLibrary1` (`D5` + `R2-M1` #2 + `G2-B3`).
    let (premat_released, premat_destroyed_to_0) = release_premat_cache_on_exit();
    let (unreg_released, unreg_destroyed_to_0) = release_unreg_overflow_psos_on_exit();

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
        "COM_NATIVE_RELEASE_AUDIT[{reason}]: elapsed_ms={:.1} workers_rem=(bg={bg_rem},flusher={fl_rem},urgent={urgent_rem},create_bg={cbg_rem}) | plib=(released={plib_released}, rc_after={plib_rc_after}, skipped={plib_skipped}) | pso=(native_released={pso_native_released}, destroyed_to_0={pso_destroyed_to_0}, remaining_for_rage={pso_remaining_for_rage}, sum_rc_after={pso_sum_rc_after}, skipped_in_flight={pso_skipped_in_flight}, od_released={od_pso_released}, od_destroyed_to_0={od_pso_destroyed_to_0}, od_kept_active={od_pso_kept_active}, premat_released={premat_released}[to0={premat_destroyed_to_0}], unreg_released={unreg_released}[to0={unreg_destroyed_to_0}]) | rs=(native_slots_released={rs_slots_released}, distinct_objs={rs_distinct_objs}, destroyed_to_0={rs_destroyed_to_0}, remaining_for_rage_objs={rs_remaining_objs}, remaining_refs_sum={rs_remaining_refs_sum})",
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
            "NativePipeline G6PR loaded {} (wave={}, rts0={}, gfx_progs={}, comp_progs={}, t2_ps={}B, t1_ps={}B)",
            path.display(),
            view.wave,
            view.num_rts0,
            view.num_gfx,
            view.num_comp,
            view.t2_ps().map_or(0, |(b, _)| b.len()),
            view.t1_ps().map_or(0, |b| b.len()),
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

static GBUF_FIXUP_COMP_HASHES: OnceLock<Vec<u64>> = OnceLock::new();

/// Returns `true` iff `cs_hash` is `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp`,
/// resolved from offline-cooked `G6PR` `G6PR_FLAG_GBUF_FIXUP` entries (zero hardcoded hash,
/// zero runtime `.tsv` dependency).
#[inline]
pub(crate) fn is_gbuf_fixup_comp_hash(cs_hash: u64) -> bool {
    if cs_hash == 0 {
        return false;
    }
    let list = GBUF_FIXUP_COMP_HASHES.get_or_init(|| {
        let store = g6pr_store();
        let mut v = Vec::new();
        for i in 0..store.view.num_comp {
            if let Some(e) = store.view.comp_entry(i) {
                if (e.flags & crate::g6pr::G6PR_FLAG_GBUF_FIXUP) != 0 {
                    v.push(e.hash);
                }
            }
        }
        v
    });
    list.contains(&cs_hash)
}

pub fn g6pr_t1_ps() -> Option<&'static [u8]> {
    g6pr_store().view.t1_ps()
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
            .write(encode_rts0_tag(entry.rts0_idx, entry.root_srv_slots[6]));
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
            .write(encode_rts0_tag(entry.rts0_idx, entry.root_srv_slots[6]));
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

fn pso_hot_keys_path_for(is_warp: bool, wave: u32) -> PathBuf {
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_keys_{kind}w{wave}_v6.bin"))
}

fn pso_hot_keys_path(is_warp: bool) -> PathBuf {
    pso_hot_keys_path_for(is_warp, shaders::selected_wave())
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

/// Strictly fixed-layout versioned hot-key magic (`8B magic + 8B g6pr_hash + N*16B keys`, ZERO
/// per-key flag bits — `C2` Option A invariant). Local post-anchor dynamic keys for offline
/// `G6SD0002` priority ordering use the separate sidecar [`pso_premat_dyn_keys_path_for`] in the
/// exact same fixed `G6HK0002` format (capped at [`MAX_PREMAT_ENTRIES`]).
pub(crate) const HOT_KEYS_V2_MAGIC: &[u8; 8] = b"G6HK0002";
pub(crate) const MAX_PERSISTED_HOT_KEYS: usize = 4096;

pub(crate) fn pso_hot_seed_descs_path_for(is_warp: bool, wave: u32) -> PathBuf {
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_hot_seed_descs_{kind}w{wave}_v6.bin"))
}

pub(crate) fn pso_hot_seed_descs_path(is_warp: bool) -> PathBuf {
    pso_hot_seed_descs_path_for(is_warp, shaders::selected_wave())
}

#[allow(dead_code)]
pub(crate) fn pso_premat_dyn_keys_path_for(is_warp: bool, wave: u32) -> PathBuf {
    let kind = if is_warp {
        "warp_"
    } else if safety::diag_shaders_enabled() {
        "diag_"
    } else {
        ""
    };
    safety::build_dir().join(format!("pso_premat_dyn_keys_{kind}w{wave}_v6.bin"))
}

#[allow(dead_code)]
pub(crate) fn pso_premat_dyn_keys_path(is_warp: bool) -> PathBuf {
    pso_premat_dyn_keys_path_for(is_warp, shaders::selected_wave())
}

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

/// Hard cap on local post-anchor dynamic keys persisted in the standalone `G6HK0002` sidecar
/// `pso_premat_dyn_keys_w{wave}_v6.bin` (`C2` Option A).
pub(crate) const MAX_PREMAT_ENTRIES: usize = crate::pso_heavy_keys::MAX_PREMAT_DYNAMIC_KEYS;

/// Encodes up to `MAX_PREMAT_ENTRIES` (64) local post-anchor dynamic keys into the standalone
/// sidecar `pso_premat_dyn_keys_w{wave}_v6.bin`, strictly reusing the fixed `G6HK0002` layout.
pub(crate) fn encode_premat_dyn_keys_bytes(g6pr_hash: u64, keys: &[[u8; 16]]) -> Vec<u8> {
    let skip = keys.len().saturating_sub(MAX_PREMAT_ENTRIES);
    encode_hot_pso_keys_bytes(g6pr_hash, &keys[skip..])
}

/// Parses the standalone `pso_premat_dyn_keys_w{wave}_v6.bin` sidecar using the fixed `G6HK0002`
/// layout capped to `MAX_PREMAT_ENTRIES` (64).
pub(crate) fn parse_premat_dyn_keys_bytes(
    bytes: &[u8],
    expected_g6pr_hash: u64,
) -> (Vec<[u8; 16]>, HotKeysLoadStatus) {
    parse_hot_pso_keys_bytes(bytes, expected_g6pr_hash, MAX_PREMAT_ENTRIES)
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
// Runtime Input Layout Descriptors & Startup Background Library / Scheduler Init
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct HotInputElem {
    pub(crate) semantic_name: Vec<u8>,
    pub(crate) semantic_index: u32,
    pub(crate) format: u32,
    pub(crate) input_slot: u32,
    pub(crate) aligned_byte_offset: u32,
    pub(crate) input_slot_class: i32,
    pub(crate) instance_data_step_rate: u32,
}

struct HotDescRuntimeLayout {
    _names: Vec<CString>,
    descs: Vec<D3D12_INPUT_ELEMENT_DESC>,
}
unsafe impl Send for HotDescRuntimeLayout {}
unsafe impl Sync for HotDescRuntimeLayout {}

static PLIB_WARM_OPEN_STARTED: Once = Once::new();

/// Arms `CreateBgScheduler`, warms the disk pipeline library in the background, and prebuilds
/// common internal helper DSV PSOs immediately after device initialization (before `WORLD_ANCHOR`).
/// Under emergency rollback `GTA6_PSO_EAGER=0`, only warms `G6PR` + `PsoDiskLibrary` with zero
/// legacy background prewarm pools.
pub fn start_bg_prewarm_if_enabled() {
    if crate::blackbox::is_prewarm_mode() {
        return;
    }
    if pso_eager_enabled() {
        PLIB_WARM_OPEN_STARTED.call_once(|| {
            // IMPORTANT: `start_bg_prewarm_if_enabled()` is invoked from inside `device::gpu()`'s
            // `OnceLock::get_or_init`. Never call `create_bg_scheduler()` synchronously here
            // (its helpers touch `device::gpu()`), or `OnceLock` will re-entrantly self-deadlock.
            let _ = std::thread::Builder::new()
                .name("gta6-pso-eager-init".into())
                .spawn(|| {
                    let _guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);
                    if is_create_bg_stopping() {
                        return;
                    }
                    // Wait for `device::gpu()` `OnceLock::get_or_init` on the main thread to
                    // finish publishing before calling helpers that read `device::try_gpu()`.
                    let _ = device::gpu();
                    if is_create_bg_stopping() {
                        return;
                    }
                    let _ = g6pr_store();
                    let _ = create_bg_scheduler();
                    let _ = pso_disk_lib();
                    if is_create_bg_stopping() {
                        return;
                    }
                    // Prebuild N1 (`T2_PS_DEPTH_UPSCALE`) & T1 (`PS_T1MaterialDepth`) common DSV
                    // formats `[40, 20, 45]` off-RT before `WORLD_ANCHOR` so 3D steady state has
                    // `internal_helper_pso == 0`.
                    crate::cmdlist::prebuild_common_depth_upscale_psos();
                    crate::cmdlist::prebuild_common_t1_material_depth_psos();
                    crate::specular_aa::prebuild_psos();
                    crate::rr_guides::prebuild_psos();
                });
        });
        return;
    }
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
                    let _ = pso_disk_lib();
                });
        });
    }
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
                            if pl.flush_requested.load(Ordering::Acquire) {
                                let in_world = crate::present::world_anchor_reached();
                                let p0_waiters = P0_ACTIVE_WAITERS.load(Ordering::Acquire);
                                if pso_eager_enabled()
                                    && !should_request_in3d_plib_flush(
                                        pl.loaded_bytes,
                                        in_world,
                                        p0_waiters,
                                    )
                                {
                                    if in_world && pl.loaded_bytes >= LARGE_PLIB_IN3D_DEFER_BYTES {
                                        pl.flush_requested.store(false, Ordering::Release);
                                        IN3D_PLIB_SERIALIZE_DEFERRED
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                } else if pl.flush_requested.swap(false, Ordering::AcqRel) {
                                    pl.flush_to_disk_tagged(None);
                                }
                            }
                        }
                        flush_hot_pso_keys_if_dirty(false);
                        flush_premat_dyn_keys_if_dirty(false);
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
                    if pso_eager_enabled() {
                        let in_world = crate::present::world_anchor_reached();
                        let p0_waiters = P0_ACTIVE_WAITERS.load(Ordering::Acquire);
                        if should_request_in3d_plib_flush(self.loaded_bytes, in_world, p0_waiters) {
                            self.flush_requested.store(true, Ordering::Release);
                        } else if in_world && self.loaded_bytes >= LARGE_PLIB_IN3D_DEFER_BYTES {
                            IN3D_PLIB_SERIALIZE_DEFERRED.fetch_add(1, Ordering::Relaxed);
                        } else {
                            // Small library deferred transiently while RT waits on P0; flusher
                            // thread will pick it up once `P0_ACTIVE_WAITERS == 0`.
                            self.flush_requested.store(true, Ordering::Release);
                        }
                    } else {
                        self.flush_requested.store(true, Ordering::Release);
                    }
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
    flush_disk_cache_bounded_inner(timeout)
}

/// Strictly bounded, low-memory exit flush used by the host RAM breaker:
/// runs all lock/file I/O on a helper thread bounded by `timeout` so teardown never blocks.
pub fn flush_disk_cache_bounded_ram_safe(timeout: Duration) -> bool {
    flush_disk_cache_bounded_inner(timeout)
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

fn flush_disk_cache_bounded_inner(timeout: Duration) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawn_res = std::thread::Builder::new()
        .name("gta6-pso-exit-flush".into())
        .spawn(move || {
            flush_hot_pso_keys_if_dirty(true);
            flush_premat_dyn_keys_if_dirty(true);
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
    let first = slot.first_rage_hash.load(Ordering::Relaxed);
    if first != 0 && key_u64 != 0 && first != key_u64 {
        DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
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
    let kind_str = match &bp.kind {
        PsoBlueprintKind::Compute { .. } => "comp",
        PsoBlueprintKind::Graphics { is_mesh: true, .. } => "mesh",
        PsoBlueprintKind::Graphics { is_mesh: false, .. } => "gfx",
    };
    let sets = in_process_hot_sets();
    let in_seed = u8::from(sets.seed_keys.contains(&bp.disk_key));
    let in_local = u8::from(sets.local_keys.contains(&bp.disk_key));
    let in_rage = u8::from(crate::pso_heavy_keys::is_hot_rage_hash(bp.first_rage_hash));
    let rts0 = decode_rts0_tag(bp.rts0_idx_tagged, g6pr_store().view.num_rts0)
        .map_or(-1i64, |v| v as i64);
    safety::log_line(&format!(
        "PSO_FG_MAT_DIAG (#{}): kind={kind_str} key={} bp_id={} reg_post={} bind_post={} cold={} us={us} rage_hash={:#018x} rts0={rts0} in_seed={in_seed} in_local={in_local} in_rage={in_rage} payload_bytes={}",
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

/// Unified pre-registration dynamic preload toggle (`GTA6_PSO_DYN_PRELOAD`, default ON whenever
/// `CreateBgScheduler` is enabled on hardware GPU): drives `G6SD0002` + RPF borrow into
/// `PreMatCache` on `bg_worker[0]`.
#[inline]
pub fn pso_dyn_preload_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        if !pso_eager_enabled() || safety::adapter_is_warp() || crate::blackbox::is_prewarm_mode() {
            return false;
        }
        match std::env::var("GTA6_PSO_DYN_PRELOAD") {
            Ok(s) => !matches!(s.trim(), "0" | "false" | "FALSE" | "off" | "OFF"),
            Err(_) => true,
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DynPreloadStepMode {
    Wait,
    /// Pre-decode `G6SD0002` (~5 ms, zero `LoadPipeline` calls) during the early loading pause
    /// so the bundle is already resident in RAM when startup registration finishes.
    DecodeOnly,
    /// Full startup Gfx+Mesh registration has settled and all sibling `bg_workers` are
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
    // Wait for all sibling `bg_workers` to finish in-flight loads so worker 0 sees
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
    if let Ok(s) = std::env::var("GTA6_PSO_EAGER_CAP") {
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
    if let Ok(s) = std::env::var("GTA6_PSO_EAGER_THREADS") {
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

fn query_os_avail_mem_bytes() -> (u64, u64) {
    let mut ms: windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX =
        unsafe { std::mem::zeroed() };
    ms.dwLength =
        std::mem::size_of::<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX>() as u32;
    if unsafe { windows_sys::Win32::System::SystemInformation::GlobalMemoryStatusEx(&mut ms) } != 0
    {
        (ms.ullAvailPhys, ms.ullAvailPageFile)
    } else {
        (0, 0)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotPrewarmTier {
    None,
    /// Locally observed bound PSO or empirically heavy PSO: highest queue priority and reserved cap.
    Tier1LocalOrHeavy,
    /// Offline seed, wave-agnostic RAGE hash, or large compute DXIL payload (>= 100 KB).
    Tier2SeedOrLargeCs,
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

#[derive(Debug)]
pub(crate) struct CompressedDxil {
    pub(crate) uncomp_len: u32,
    pub(crate) is_compressed: bool,
    pub(crate) data: Box<[u8]>,
}

impl CompressedDxil {
    pub(crate) fn encode(dxil: &[u8]) -> Self {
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

/// Checked variant of [`build_runtime_layout_from_elems`] for untrusted/on-disk entries:
/// safely rejects any corrupted `semantic_name` containing an embedded NUL byte without panicking.
fn build_runtime_layout_from_elems_checked(lay: &[HotInputElem]) -> Option<HotDescRuntimeLayout> {
    let mut names: Vec<CString> = Vec::with_capacity(lay.len());
    for e in lay {
        names.push(CString::new(e.semantic_name.clone()).ok()?);
    }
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
    Some(HotDescRuntimeLayout {
        _names: names,
        descs,
    })
}

/// Checked variant for `G6SD0002` `CapturedInputElem` layouts: rejects embedded NUL bytes without panic.
fn build_runtime_layout_from_captured_checked(
    lay: &[pso_stream_key::CapturedInputElem],
) -> Option<HotDescRuntimeLayout> {
    let mut names: Vec<CString> = Vec::with_capacity(lay.len());
    for e in lay {
        names.push(CString::new(e.semantic_name.as_slice()).ok()?);
    }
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
    Some(HotDescRuntimeLayout {
        _names: names,
        descs,
    })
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

/// Per-blueprint atomic lifecycle state for create-time PSO instantiation
/// (`docs/native/PSO_CREATE_TIME_REFACTOR.md` §2.4.3).
pub(crate) const BP_STATE_IDLE: u8 = 0;
pub(crate) const BP_STATE_QUEUED_P2: u8 = 1;
pub(crate) const BP_STATE_QUEUED_P1: u8 = 2;
pub(crate) const BP_STATE_QUEUED_P0: u8 = 3;
pub(crate) const BP_STATE_BUILDING: u8 = 4;
pub(crate) const BP_STATE_READY: u8 = 5;
pub(crate) const BP_STATE_FAILED: u8 = 6;

/// Double-check executed by a worker strictly AFTER acquiring `bp.load_lock` (`R3-N1`).
///
/// If a worker performed `CAS(Queued* -> Building)` before acquiring `bp.load_lock` and
/// `PreMatCache` / another worker beat it into `bp.load_lock`—publishing `LIVE_PSO_RAW[id] != 0`
/// and setting `bp_state = BP_STATE_READY`—the worker MUST return `false` immediately WITHOUT
/// mutating `bp_state`. Only when `live_raw == 0` does it ensure `bp_state = BP_STATE_BUILDING`
/// and return `true`.
#[inline]
pub(crate) fn worker_confirm_build_under_load_lock(bp_state: &AtomicU8, live_raw: usize) -> bool {
    if live_raw != 0 {
        return false;
    }
    bp_state.store(BP_STATE_BUILDING, Ordering::Release);
    true
}

/// Threshold (`100 MiB`) above which in-3D `ID3D12PipelineLibrary1::Serialize` is deferred until
/// bounded exit flush (`D2` / `F3`), eliminating `+~700 MiB` transient spikes & multi-second
/// `pl.lock.write()` stalls on large Wave32 libraries.
pub(crate) const LARGE_PLIB_IN3D_DEFER_BYTES: u64 = 100 * 1024 * 1024;

#[inline]
pub(crate) fn should_request_in3d_plib_flush(
    loaded_bytes: u64,
    in_world: bool,
    p0_waiters: u64,
) -> bool {
    if in_world && loaded_bytes >= LARGE_PLIB_IN3D_DEFER_BYTES {
        return false;
    }
    p0_waiters == 0
}

// Per-blueprint lock-free state & telemetry arrays for `GTA6_PSO_EAGER=1`.
static BP_STATE: [AtomicU8; MAX_ON_DEMAND_BPS] =
    [const { AtomicU8::new(BP_STATE_IDLE) }; MAX_ON_DEMAND_BPS];
static BP_CREATED_US: [AtomicU64; MAX_ON_DEMAND_BPS] =
    [const { AtomicU64::new(0) }; MAX_ON_DEMAND_BPS];
static BP_FIRST_BIND_RECORDED: [AtomicBool; MAX_ON_DEMAND_BPS] =
    [const { AtomicBool::new(false) }; MAX_ON_DEMAND_BPS];
static BP_EVER_EVICTED: [AtomicBool; MAX_ON_DEMAND_BPS] =
    [const { AtomicBool::new(false) }; MAX_ON_DEMAND_BPS];
static BP_POST_ANCHOR_REG: [AtomicBool; MAX_ON_DEMAND_BPS] =
    [const { AtomicBool::new(false) }; MAX_ON_DEMAND_BPS];

const BP_SHARD_COUNT: usize = 64;

struct BpShard {
    mtx: std::sync::Mutex<u64>,
    cvar: std::sync::Condvar,
}

static BP_SHARDS: OnceLock<Box<[BpShard]>> = OnceLock::new();

#[inline]
fn bp_shards() -> &'static [BpShard] {
    BP_SHARDS
        .get_or_init(|| {
            (0..BP_SHARD_COUNT)
                .map(|_| BpShard {
                    mtx: std::sync::Mutex::new(0),
                    cvar: std::sync::Condvar::new(),
                })
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
        .as_ref()
}

#[inline]
fn bp_shard(bp_id: u32) -> &'static BpShard {
    &bp_shards()[(bp_id as usize) & (BP_SHARD_COUNT - 1)]
}

#[inline]
fn create_bg_epoch() -> &'static Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now)
}

#[inline]
fn now_since_epoch_us() -> u64 {
    (create_bg_epoch().elapsed().as_micros() as u64).max(1)
}

#[inline]
fn is_create_bg_stopping() -> bool {
    safety::is_submission_frozen() || CREATE_BG_SHUTDOWN.load(Ordering::Acquire)
}

/// Evaluates whether a resident LRU candidate `cand_id` is cold enough to evict (`C1`).
///
/// - Normalizes `cur_frame` to 1-based (`cur_frame.max(1)`) so `last_f == 0` unambiguously
///   means "never bound by `cl_set_pso`".
/// - Never-bound entries (`last_f == 0`) are pinned before `WORLD_ANCHOR` under `< High`
///   pressure (`pre_anchor_pin_unbound == true`), and immediately cold otherwise (safe to
///   evict because never referenced by any in-flight GPU command list).
/// - Bound entries (`last_f != 0`) require `cur_f.saturating_sub(last_f) >= min_age`.
#[inline]
fn is_pso_lru_cand_cold(
    protect_bp_id: Option<u32>,
    cand_id: u32,
    cur_frame: u32,
    last_f: u32,
    min_age: u32,
    pre_anchor_pin_unbound: bool,
) -> bool {
    if protect_bp_id == Some(cand_id) {
        return false;
    }
    let cur_f = cur_frame.max(1);
    if last_f == 0 {
        !pre_anchor_pin_unbound
    } else {
        cur_f.saturating_sub(last_f) >= min_age
    }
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
        stamp_last_frame: bool,
        cap: usize,
        min_age: u32,
        max_evicts: usize,
        victims: &mut Vec<ID3D12PipelineState>,
    ) {
        let raw = pso.as_raw() as usize;
        let cur_1 = cur_frame.max(1);
        // `C1`: When `stamp_last_frame == false` (background P2 / `PreMatCache` insertion),
        // NEVER write `0` into `LIVE_PSO_LAST_FRAME[bp_id]` — skipping the store ensures a
        // concurrent RT `cl_set_pso` stamp (`cur_f.max(1) >= 1`) is never clobbered to `0`.
        if stamp_last_frame {
            LIVE_PSO_LAST_FRAME[bp_id as usize].store(cur_1, Ordering::Release);
        }
        self.entries.push(PsoLruEntry { bp_id, pso });
        LIVE_PSO_RAW[bp_id as usize].store(raw, Ordering::Release);
        self.sweep_over_cap(Some(bp_id), cur_1, cap, min_age, max_evicts, victims);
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
        let cur_f = cur_frame.max(1);
        let pre_anchor_pin_unbound = !crate::present::world_anchor_reached()
            && !(crate::mem_pressure::level() >= crate::mem_pressure::PressureLevel::High
                && crate::mem_pressure::is_sys_ram_tight());
        let mut scanned = 0usize;
        let limit = self.entries.len();
        let mut evicted = 0usize;
        while self.entries.len() > cap && scanned < limit && evicted < max_evicts {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            let cand_id = self.entries[self.hand].bp_id;
            let last_f = LIVE_PSO_LAST_FRAME[cand_id as usize].load(Ordering::Acquire);
            let is_cold = is_pso_lru_cand_cold(
                protect_bp_id,
                cand_id,
                cur_f,
                last_f,
                min_age,
                pre_anchor_pin_unbound,
            );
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

    /// `GTA6_PSO_EAGER=1` publish + bounded eviction adhering strictly to the single-shard leaf
    /// lock invariant (`R2-B3` + `R4`):
    /// 1. Locks ONLY `bp_shard(bp_id)`, writes `LIVE_PSO_RAW[bp_id]` + `BP_STATE_READY` +
    ///    `seq += 1` + `notify_all()`, and IMMEDIATELY releases `bp_shard(bp_id)`.
    /// 2. Then runs [`Self::sweep_over_cap_with_state`], locking/releasing each victim's own
    ///    `bp_shard(cand_id)` independently—making 1/64 same-shard self-deadlock impossible.
    #[allow(clippy::too_many_arguments)]
    fn insert_and_evict_with_state(
        &mut self,
        bp_id: u32,
        pso: ID3D12PipelineState,
        cur_frame: u32,
        stamp_last_frame: bool,
        cap: usize,
        min_age: u32,
        max_evicts: usize,
        victims: &mut Vec<ID3D12PipelineState>,
    ) {
        let raw = pso.as_raw() as usize;
        let cur_1 = cur_frame.max(1);
        if stamp_last_frame {
            LIVE_PSO_LAST_FRAME[bp_id as usize].store(cur_1, Ordering::Release);
        }
        self.entries.push(PsoLruEntry { bp_id, pso });
        {
            let sh = bp_shard(bp_id);
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            LIVE_PSO_RAW[bp_id as usize].store(raw, Ordering::Release);
            BP_STATE[bp_id as usize].store(BP_STATE_READY, Ordering::Release);
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
        }
        self.sweep_over_cap_with_state(Some(bp_id), cur_1, cap, min_age, max_evicts, victims);
        let live = self.entries.len() as u64;
        OD_LRU_LIVE.store(live, Ordering::Relaxed);
        OD_LRU_PEAK_LIVE.fetch_max(live, Ordering::Relaxed);
    }

    fn sweep_over_cap_with_state(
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
        let cur_f = cur_frame.max(1);
        let pre_anchor_pin_unbound = !crate::present::world_anchor_reached()
            && !(crate::mem_pressure::level() >= crate::mem_pressure::PressureLevel::High
                && crate::mem_pressure::is_sys_ram_tight());
        let mut scanned = 0usize;
        let limit = self.entries.len();
        let mut evicted = 0usize;
        while self.entries.len() > cap && scanned < limit && evicted < max_evicts {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            let cand_id = self.entries[self.hand].bp_id;
            let last_f = LIVE_PSO_LAST_FRAME[cand_id as usize].load(Ordering::Acquire);
            if protect_bp_id != Some(cand_id) && last_f == 0 && pre_anchor_pin_unbound {
                CREATE_BG_PRE_ANCHOR_PINS.fetch_add(1, Ordering::Relaxed);
            }
            let is_cold = is_pso_lru_cand_cold(
                protect_bp_id,
                cand_id,
                cur_f,
                last_f,
                min_age,
                pre_anchor_pin_unbound,
            );
            scanned += 1;
            if is_cold {
                let can_evict = {
                    let sh = bp_shard(cand_id);
                    let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                    if BP_STATE[cand_id as usize].load(Ordering::Acquire) == BP_STATE_READY {
                        LIVE_PSO_RAW[cand_id as usize].store(0, Ordering::Release);
                        let _ = BP_STATE[cand_id as usize].compare_exchange(
                            BP_STATE_READY,
                            BP_STATE_IDLE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        BP_EVER_EVICTED[cand_id as usize].store(true, Ordering::Release);
                        *seq = seq.wrapping_add(1);
                        sh.cvar.notify_all();
                        true
                    } else {
                        false
                    }
                };
                if can_evict {
                    let removed = self.entries.swap_remove(self.hand);
                    victims.push(removed.pso);
                    evicted += 1;
                    OD_LRU_EVICTS.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.hand += 1;
                }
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
    maybe_retire_stale_premat_entries();
    let cap = effective_pso_lru_cap();
    if OD_LRU_LIVE.load(Ordering::Relaxed) <= cap as u64 {
        return;
    }
    let Some(mtx) = PSO_LRU.get() else {
        return;
    };
    let cur_f = (crate::present::current_frame() as u32).max(1);
    let mut victims = Vec::new();
    if let Some(mut lru) = mtx.try_lock() {
        if pso_eager_enabled() {
            lru.sweep_over_cap_with_state(
                None,
                cur_f,
                cap,
                PSO_LRU_MIN_AGE_FRAMES,
                64,
                &mut victims,
            );
        } else {
            lru.sweep_over_cap(None, cur_f, cap, PSO_LRU_MIN_AGE_FRAMES, 64, &mut victims);
        }
        OD_LRU_LIVE.store(lru.entries.len() as u64, Ordering::Relaxed);
    }
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
}

// =============================================================================
// Create-Time Decoupled PSO Instantiation (`GTA6_PSO_EAGER=1`, Step 2)
// =============================================================================

static CREATE_BG_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static URGENT_WORKER_ACTIVE: AtomicU32 = AtomicU32::new(0);
static CREATE_BG_WORKERS_ACTIVE: AtomicU32 = AtomicU32::new(0);
static CREATE_BG_WORKERS_STARTED: AtomicU32 = AtomicU32::new(0);
static BG_PSO_BUILDING_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static P0_ACTIVE_WAITERS: AtomicU64 = AtomicU64::new(0);
static IN3D_PLIB_SERIALIZE_DEFERRED: AtomicU64 = AtomicU64::new(0);
static INTERNAL_HELPER_PSO_TOTAL: AtomicU64 = AtomicU64::new(0);
static INTERNAL_HELPER_PSO_POST_ANCHOR: AtomicU64 = AtomicU64::new(0);
static OD_REG_OVERFLOW: AtomicU64 = AtomicU64::new(0);

static CREATE_BG_ARM_INSTANT: OnceLock<Instant> = OnceLock::new();
static WORLD_ANCHOR_INSTANT: OnceLock<Instant> = OnceLock::new();
static CREATE_BG_FIRST_DONE_US: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_LAST_DONE_US: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_QUEUED: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_QUEUED_P0: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_QUEUED_P1: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_QUEUED_P2_T1: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_QUEUED_P2_T2: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_DROP_CAP: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_DONE: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_GFX_CNT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_GFX_US: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_MESH_CNT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_MESH_US: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_COMP_CNT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_COMP_US: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P0_BUILT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P1_BUILT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P2_T1_BUILT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P2_T2_BUILT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_DISK_HIT: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_COLD_OK: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_FAIL: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P2_MISS_SKIP: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_P2_YIELD_P0: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_RAM_PAUSES: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_PRE_ANCHOR_PINS: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_POST_ANCHOR_REG_GFX: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_POST_ANCHOR_REG_MESH: AtomicU64 = AtomicU64::new(0);
static CREATE_BG_POST_ANCHOR_REG_COMP: AtomicU64 = AtomicU64::new(0);

static RT_READY_WAIT_TOTAL_CNT: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_PRE_CNT: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_PRE_US: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_POST_CNT: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_POST_US: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_FIRST: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_REBIND: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_REBIND_EVICT: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_MAX_US: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_POST_MAX_US: AtomicU64 = AtomicU64::new(0);
static RT_READY_WAIT_SAMPLES: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static CREATE_TO_BIND_SAMPLES_US: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static CREATE_TO_BIND_ZERO_GAP: AtomicU64 = AtomicU64::new(0);
static CREATE_TO_BIND_MAX_US: AtomicU64 = AtomicU64::new(0);

struct PostAnchorRegSample {
    bp_id: u32,
    kind: &'static str,
    disk_key: [u8; 16],
    rage_hash: u64,
    tid: u32,
}
static POST_ANCHOR_REG_SAMPLES: OnceLock<Mutex<Vec<PostAnchorRegSample>>> = OnceLock::new();

// ---- Unified Bounded PreMatCache (`G6SD0002` + RPF borrow, independent leaf lock) ----

const MAX_PREMAT_LIVE_PSOS: usize = 512;

struct PreMatEntryLive {
    rts0_idx: u32,
    pso: ID3D12PipelineState,
}
unsafe impl Send for PreMatEntryLive {}

static PREMAT_BY_DISK_KEY: OnceLock<Mutex<FxHashMap<[u8; 16], PreMatEntryLive>>> = OnceLock::new();
static PREMAT_LIVE: AtomicU64 = AtomicU64::new(0);
static PREMAT_120S_RETIRED: AtomicBool = AtomicBool::new(false);
static PREMAT_BUILT: AtomicU64 = AtomicU64::new(0);
static PREMAT_CLAIMED: AtomicU64 = AtomicU64::new(0);
static PREMAT_RACE_ATTACH: AtomicU64 = AtomicU64::new(0);
static PREMAT_CLAIM_RACE_RETIRED: AtomicU64 = AtomicU64::new(0);
static PREMAT_RTS0_MISMATCH: AtomicU64 = AtomicU64::new(0);
static PREMAT_UNCLAIMED_RETIRED: AtomicU64 = AtomicU64::new(0);
static PREMAT_SKIPPED_REGISTERED: AtomicU64 = AtomicU64::new(0);
static PREMAT_SKIP_SH: AtomicU64 = AtomicU64::new(0);
static PREMAT_MISS_SKIPPED: AtomicU64 = AtomicU64::new(0);
static PREMAT_PARITY_FAIL: AtomicU64 = AtomicU64::new(0);
static PREMAT_LAYOUT_BAD: AtomicU64 = AtomicU64::new(0);
static PREMAT_FILE_BYTES: AtomicU64 = AtomicU64::new(0);
static PREMAT_PARSE_US: AtomicU64 = AtomicU64::new(0);
static PREMAT_LOAD_US: AtomicU64 = AtomicU64::new(0);
static PREMAT_RPF_BORROW_PSOS: AtomicU64 = AtomicU64::new(0);
static PREMAT_RPF_BORROW_STAGES: AtomicU64 = AtomicU64::new(0);
static PREMAT_RPF_BORROW_BYTES: AtomicU64 = AtomicU64::new(0);
static PREMAT_RPF_BORROW_US: AtomicU64 = AtomicU64::new(0);
static PREMAT_RPF_FAIL: AtomicU64 = AtomicU64::new(0);

#[inline]
fn premat_cache_map() -> &'static Mutex<FxHashMap<[u8; 16], PreMatEntryLive>> {
    PREMAT_BY_DISK_KEY.get_or_init(|| Mutex::new(FxHashMap::default()))
}

/// Pops a pre-materialized PSO from the unified `G6SD0002` cache (`PREMAT_BY_DISK_KEY`) and
/// verifies exact `rts0_idx` parity before handing it to `register_gfx_blueprint`.
/// On `rts0_idx` mismatch, increments `PREMAT_RTS0_MISMATCH` and drops outside all locks.
#[inline]
fn take_premat_pso(
    disk_key: [u8; 16],
    expected_rts0: Option<u32>,
) -> Option<ID3D12PipelineState> {
    if PREMAT_LIVE.load(Ordering::Acquire) == 0 {
        return None;
    }
    let mtx = PREMAT_BY_DISK_KEY.get()?;
    let removed = {
        let mut map = mtx.lock();
        let r = map.remove(&disk_key);
        if r.is_some() {
            PREMAT_LIVE.store(map.len() as u64, Ordering::Release);
        }
        r
    }?;
    if expected_rts0 != Some(removed.rts0_idx) {
        PREMAT_RTS0_MISMATCH.fetch_add(1, Ordering::Relaxed);
        // Never published to `LIVE_PSO_RAW` or bound on any command list; drop outside all locks.
        drop(removed.pso);
        return None;
    }
    Some(removed.pso)
}

/// Unified O(1) claim helper for `CreateBgScheduler` (`G2-B3` + `C1` + `R2-B3`):
/// invokes `take_premat_pso` (leaf lock, dropped before `bp.load_lock`), checks `LIVE_PSO_RAW`
/// under `bp.load_lock`, inserts with `stamp_last_frame = false` and `effective_pso_lru_cap()`,
/// and retires any race-loser or LRU victims strictly outside all locks.
fn claim_premat_for_bp(
    bp: &PsoBlueprint,
    disk_key: [u8; 16],
    expected_rts0: Option<u32>,
) -> bool {
    let Some(pso) = take_premat_pso(disk_key, expected_rts0) else {
        return false;
    };
    let idx = bp.bp_id as usize;
    let mut victims: Vec<ID3D12PipelineState> = Vec::new();
    let mut race_loser: Option<ID3D12PipelineState> = None;
    {
        let _load_guard = bp.load_lock.lock();
        if LIVE_PSO_RAW[idx].load(Ordering::Acquire) != 0 {
            race_loser = Some(pso);
        } else {
            let cur_f = (crate::present::current_frame() as u32).max(1);
            let cap = effective_pso_lru_cap();
            let mut lru = pso_lru().lock();
            lru.insert_and_evict_with_state(
                bp.bp_id,
                pso,
                cur_f,
                false, // `C1`: never stamp `last_f` on background/PreMat insert
                cap,
                PSO_LRU_MIN_AGE_FRAMES,
                PSO_LRU_MAX_EVICTS_PER_CALL,
                &mut victims,
            );
            PREMAT_CLAIMED.fetch_add(1, Ordering::Relaxed);
        }
    }
    if let Some(loser) = race_loser {
        PREMAT_CLAIM_RACE_RETIRED.fetch_add(1, Ordering::Relaxed);
        crate::retire::enqueue_pso(loser);
    }
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
    true
}

fn release_premat_cache_on_exit() -> (u64, u64) {
    let Some(mtx) = PREMAT_BY_DISK_KEY.get() else {
        return (0, 0);
    };
    let drained: Vec<ID3D12PipelineState> = {
        let Some(mut map) = mtx.try_lock_for(Duration::from_millis(150)) else {
            return (0, 0);
        };
        PREMAT_LIVE.store(0, Ordering::Release);
        map.drain().map(|(_, ent)| ent.pso).collect()
    };
    let mut released = 0u64;
    let mut to0 = 0u64;
    for pso in drained {
        let left = unsafe { release_com_raw_and_rc(pso.into_raw()) };
        released += 1;
        if left == 0 {
            to0 += 1;
        }
    }
    (released, to0)
}

fn maybe_retire_stale_premat_entries() {
    if PREMAT_120S_RETIRED.load(Ordering::Relaxed) || PREMAT_LIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(anchor_t) = WORLD_ANCHOR_INSTANT.get() else {
        return;
    };
    if anchor_t.elapsed() < Duration::from_secs(120) {
        return;
    }
    if PREMAT_120S_RETIRED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(mtx) = PREMAT_BY_DISK_KEY.get() else {
        return;
    };
    let stale: Vec<ID3D12PipelineState> = {
        let mut map = mtx.lock();
        PREMAT_LIVE.store(0, Ordering::Release);
        map.drain().map(|(_, e)| e.pso).collect()
    };
    let n = stale.len() as u64;
    if n > 0 {
        PREMAT_UNCLAIMED_RETIRED.fetch_add(n, Ordering::Relaxed);
        for pso in stale {
            crate::retire::enqueue_pso(pso);
        }
        safety::log_line(&format!(
            "PREMAT_RETIRE_120S: retired {n} unclaimed PreMatCache PSOs"
        ));
    }
}

// ---- Standalone `G6HK0002` Sidecar (`pso_premat_dyn_keys_w{wave}_v6.bin`, <= 64 keys) ----

struct PreMatDynKeyRecorder {
    path: PathBuf,
    g6pr_hash: u64,
    keys: Vec<[u8; 16]>,
    seen: FxHashSet<[u8; 16]>,
    dirty: bool,
    last_flush: Instant,
}

static PREMAT_DYN_KEY_RECORDER: OnceLock<Mutex<PreMatDynKeyRecorder>> = OnceLock::new();

fn premat_dyn_key_recorder() -> &'static Mutex<PreMatDynKeyRecorder> {
    PREMAT_DYN_KEY_RECORDER.get_or_init(|| {
        let is_warp = device::try_gpu().is_some_and(|g| g.caps.is_warp);
        let path = pso_premat_dyn_keys_path(is_warp);
        let cur_hash = current_g6pr_hash();
        let mut keys = Vec::new();
        let mut seen = FxHashSet::default();
        if let Ok(bytes) = std::fs::read(&path) {
            let (parsed, _) = parse_premat_dyn_keys_bytes(&bytes, cur_hash);
            for k in parsed {
                if keys.len() < MAX_PREMAT_ENTRIES && seen.insert(k) {
                    keys.push(k);
                }
            }
        }
        Mutex::new(PreMatDynKeyRecorder {
            path,
            g6pr_hash: cur_hash,
            keys,
            seen,
            dirty: false,
            last_flush: Instant::now(),
        })
    })
}

fn record_premat_dyn_key(disk_key: [u8; 16]) {
    if device::try_gpu().is_none_or(|g| g.caps.is_warp) {
        return;
    }
    let mut rec = premat_dyn_key_recorder().lock();
    if rec.seen.contains(&disk_key) {
        return;
    }
    if rec.keys.len() >= MAX_PREMAT_ENTRIES {
        let evicted = rec.keys.remove(0);
        rec.seen.remove(&evicted);
    }
    rec.seen.insert(disk_key);
    rec.keys.push(disk_key);
    rec.dirty = true;
}

fn flush_premat_dyn_keys_if_dirty(force: bool) {
    let Some(mtx) = PREMAT_DYN_KEY_RECORDER.get() else {
        return;
    };
    let payload = {
        let Some(mut rec) = mtx.try_lock_for(Duration::from_millis(50)) else {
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
        let bytes = encode_premat_dyn_keys_bytes(rec.g6pr_hash, &rec.keys);
        (rec.path.clone(), bytes, rec.keys.len())
    };
    let (path, bytes, n) = payload;
    let tmp = path.with_extension("bin.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
        safety::log_line(&format!(
            "NativePipeline PreMat Dyn Keys v6 flushed: {} ({n} keys, {} B)",
            path.display(),
            bytes.len(),
        ));
    }
}

// ---- Fail-Closed Overflow COM Ownership Table (`D5` #5 + `R2-M1` #2) ----

struct UnregOverflowPso(ID3D12PipelineState);
unsafe impl Send for UnregOverflowPso {}

static UNREG_OVERFLOW_PSOS: OnceLock<Mutex<Vec<UnregOverflowPso>>> = OnceLock::new();

fn store_unreg_overflow_pso(pso: ID3D12PipelineState) -> *mut c_void {
    let raw = pso.clone().into_raw();
    UNREG_OVERFLOW_PSOS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .push(UnregOverflowPso(pso));
    raw
}

fn release_unreg_overflow_psos_on_exit() -> (u64, u64) {
    let Some(mtx) = UNREG_OVERFLOW_PSOS.get() else {
        return (0, 0);
    };
    let Some(mut vec) = mtx.try_lock_for(Duration::from_millis(150)) else {
        return (0, 0);
    };
    let mut released = 0u64;
    let mut to0 = 0u64;
    for UnregOverflowPso(pso) in vec.drain(..) {
        let left = unsafe { release_com_raw_and_rc(pso.into_raw()) };
        released += 1;
        if left == 0 {
            to0 += 1;
        }
    }
    (released, to0)
}

enum UnregCompilePayload {
    Graphics {
        disk_key: [u8; 16],
        is_mesh: bool,
        root_sig: BpRootSig,
        rs_ptr_off: u16,
        zeroed_stream: Vec<u8>,
        stages: Vec<(u16, Vec<u8>)>,
        layout_ptr_off: u16,
        layout_elems: Option<Vec<HotInputElem>>,
    },
    Compute {
        disk_key: [u8; 16],
        root_sig: BpRootSig,
        cs_bytes: Vec<u8>,
        node_mask: u32,
        flags: i32,
    },
}

struct UnregCompileJob {
    payload: UnregCompilePayload,
    reply: std::sync::mpsc::Sender<Option<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildPriority {
    P0,
    P1,
    P2Tier1,
    P2Tier2,
}

impl BuildPriority {
    #[inline]
    fn expected_state(self) -> u8 {
        match self {
            Self::P0 => BP_STATE_QUEUED_P0,
            Self::P1 => BP_STATE_QUEUED_P1,
            Self::P2Tier1 | Self::P2Tier2 => BP_STATE_QUEUED_P2,
        }
    }

    #[inline]
    fn allow_cold_compile(self) -> bool {
        matches!(self, Self::P0 | Self::P1)
    }

    #[inline]
    fn is_p2(self) -> bool {
        matches!(self, Self::P2Tier1 | Self::P2Tier2)
    }
}

struct UrgentQueues {
    p0: std::collections::VecDeque<u32>,
    unreg: std::collections::VecDeque<UnregCompileJob>,
    p1_fallback: std::collections::VecDeque<u32>,
}

struct BgQueues {
    p1: std::collections::VecDeque<u32>,
    p2_t1: std::collections::VecDeque<u32>,
    p2_t2: std::collections::VecDeque<u32>,
    enqueued_cap: usize,
    tier2_cap: usize,
    /// Set `true` once `bg_workers` have retired (cold cache `!has_cache`, `n_bg == 0`,
    /// post-anchor idle exit, pressure exit, or shutdown). Prevents dead P2 enqueue drift
    /// (`G2-B1`) and atomically routes post-retire P1 to `urgent_mtx.p1_fallback` (`G2-B2`).
    retired: bool,
}

struct CreateBgScheduler {
    urgent_mtx: std::sync::Mutex<UrgentQueues>,
    urgent_cv: std::sync::Condvar,
    bg_mtx: std::sync::Mutex<BgQueues>,
    bg_cv: std::sync::Condvar,
    p0_yield_mtx: std::sync::Mutex<()>,
    p0_yield_cv: std::sync::Condvar,
}

/// Pure pressure-check predicate executed BEFORE popping from `bg_mtx`
/// (`G2-B2` + `R2` + `0.0.18a` `S3-B2` + BUG #34 + R21): prevents silently dropping a popped
/// `bp_id` when host physical RAM is genuinely tight (`avail_phys < 1536 MiB`, or
/// `is_sys_ram_tight_eval` combined with `avail_pagefile < 1536 MiB` or `High`/`Critical`
/// pressure). VRAM-only `High`/`Critical` or a growable `avail_pagefile` dip with ample free
/// physical RAM MUST NOT pause background PSO workers.
#[inline]
fn bg_worker_should_pause_under_pressure(
    processed: u64,
    avail_phys_bytes: u64,
    avail_pagefile_bytes: u64,
    pressure: crate::mem_pressure::PressureLevel,
) -> bool {
    if (processed & 0xF) != 0 {
        return false;
    }
    let sys_ram_tight =
        crate::mem_pressure::is_sys_ram_tight_eval(avail_phys_bytes, avail_pagefile_bytes);
    let low_ram = (avail_phys_bytes > 0 && avail_phys_bytes < 1536 * 1024 * 1024)
        || (sys_ram_tight && avail_pagefile_bytes > 0 && avail_pagefile_bytes < 1536 * 1024 * 1024);
    let high_p = pressure >= crate::mem_pressure::PressureLevel::High && sys_ram_tight;
    low_ram || high_p
}

/// Post-anchor P1 enqueue (`G2-B2`): atomically routes to `bg_mtx.p1` while `!g.retired`,
/// or falls back to `urgent_mtx.p1_fallback` once `bg_worker[0]` has retired.
/// Strictly NEVER nests `bg_mtx` and `urgent_mtx`.
fn enqueue_p1_bg_or_fallback(sched: &CreateBgScheduler, bp_id: u32) -> bool {
    let idx = bp_id as usize;
    if idx == 0 || idx >= MAX_ON_DEMAND_BPS {
        return false;
    }
    if BP_STATE[idx]
        .compare_exchange(
            BP_STATE_IDLE,
            BP_STATE_QUEUED_P1,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    CREATE_BG_QUEUED_P1.fetch_add(1, Ordering::Relaxed);
    CREATE_BG_QUEUED.fetch_add(1, Ordering::Relaxed);
    let pushed_bg = {
        let mut g = sched.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
        if !g.retired {
            g.p1.push_back(bp_id);
            sched.bg_cv.notify_one();
            true
        } else {
            false
        }
    };
    if !pushed_bg {
        let mut ug = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
        ug.p1_fallback.push_back(bp_id);
        sched.urgent_cv.notify_one();
    }
    true
}

/// True queue-drain check (`G2-B1`): locks `bg_mtx`, releases it, then locks `urgent_mtx`
/// (strictly zero nested locks) and verifies zero in-flight `BG_PSO_BUILDING_ACTIVE`.
fn is_create_bg_drained(sched: &CreateBgScheduler) -> bool {
    let bg_empty = {
        let g = sched.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
        g.p1.is_empty() && g.p2_t1.is_empty() && g.p2_t2.is_empty()
    };
    if !bg_empty {
        return false;
    }
    let urgent_empty = {
        let g = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
        g.p0.is_empty() && g.unreg.is_empty() && g.p1_fallback.is_empty()
    };
    urgent_empty && BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire) == 0
}

/// Retires `bg_mtx` queues (idempotently): marks `g.retired = true`, drains any unconsumed P2
/// items back to `BP_STATE_IDLE` (rolling back `CREATE_BG_QUEUED` so cold-cache / retired runs
/// never accumulate unconsumed P2 drift, `G2-B1`), and hands off any residual `g.p1` items to
/// `urgent_mtx.p1_fallback` strictly AFTER releasing `bg_mtx` (zero nested locks).
fn retire_bg_queues(sched: &CreateBgScheduler) -> (usize, usize) {
    let (drained_p1, drained_p2) = {
        let mut g = sched.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
        if g.retired && g.p1.is_empty() && g.p2_t1.is_empty() && g.p2_t2.is_empty() {
            return (0, 0);
        }
        g.retired = true;
        let p1: Vec<u32> = g.p1.drain(..).collect();
        let mut p2: Vec<u32> = Vec::with_capacity(g.p2_t1.len() + g.p2_t2.len());
        p2.extend(g.p2_t1.drain(..));
        p2.extend(g.p2_t2.drain(..));
        (p1, p2)
    };
    let mut cancelled_p2 = 0usize;
    for bp_id in drained_p2 {
        let idx = bp_id as usize;
        if idx > 0
            && idx < MAX_ON_DEMAND_BPS
            && BP_STATE[idx]
                .compare_exchange(
                    BP_STATE_QUEUED_P2,
                    BP_STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            cancelled_p2 += 1;
        }
    }
    if cancelled_p2 > 0 {
        let sub = cancelled_p2 as u64;
        let _ = CREATE_BG_QUEUED.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub))
        });
    }
    let handed_p1 = drained_p1.len();
    if handed_p1 > 0 {
        let mut ug = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
        for bp_id in drained_p1 {
            ug.p1_fallback.push_back(bp_id);
        }
        sched.urgent_cv.notify_one();
    }
    (handed_p1, cancelled_p2)
}

static CREATE_BG_SCHED: OnceLock<Option<Arc<CreateBgScheduler>>> = OnceLock::new();

pub(crate) fn resolve_create_bg_threads(
    cpus: usize,
    avail_phys_bytes: u64,
    avail_pagefile_bytes: u64,
    is_warp: bool,
) -> usize {
    if is_warp || crate::blackbox::is_prewarm_mode() {
        return 0;
    }
    const GIB: u64 = 1024 * 1024 * 1024;
    let mut n = if let Ok(s) = std::env::var("GTA6_PSO_CREATE_BG_THREADS") {
        if let Ok(v) = s.trim().parse::<usize>() {
            v.min(6)
        } else {
            resolve_in_process_hot_threads(cpus, avail_phys_bytes)
        }
    } else {
        resolve_in_process_hot_threads(cpus, avail_phys_bytes)
    };
    // `0.0.18a` (`1bb38b8` / `S3-B2`): protect 16 GiB PCs when OS commit/pagefile headroom is
    // tight before Windows auto-expands `pagefile.sys` (`urgent_worker` still stays always-on).
    if avail_pagefile_bytes > 0 && avail_pagefile_bytes < 2 * GIB {
        n = 0;
    } else if avail_pagefile_bytes > 0 && avail_pagefile_bytes < 4 * GIB {
        n = n.min(1);
    }
    n
}

#[inline]
fn classify_create_bg_p2_tier(
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
) -> HotPrewarmTier {
    let sets = in_process_hot_sets();
    let min_cs = hot_prewarm_large_cs_bytes();
    let is_large_cs = cache_key.is_comp && min_cs > 0 && cs_payload_bytes >= min_cs;
    if sets.local_keys.contains(&cache_key.disk_key) || is_large_cs {
        return HotPrewarmTier::Tier1LocalOrHeavy;
    }
    if sets.seed_keys.contains(&cache_key.disk_key)
        || crate::pso_heavy_keys::is_hot_rage_hash(rage_hash)
    {
        return HotPrewarmTier::Tier2SeedOrLargeCs;
    }
    HotPrewarmTier::None
}

enum EagerBuildOutcome {
    Built {
        pso: ID3D12PipelineState,
        us: u64,
        cold: bool,
        is_comp: bool,
        is_mesh: bool,
    },
    MissSkipped,
    CompileFailed,
    AbortedFrozen,
}

fn load_or_create_bp_pso_eager(
    bp: &PsoBlueprint,
    prio: BuildPriority,
) -> EagerBuildOutcome {
    if is_create_bg_stopping() {
        return EagerBuildOutcome::AbortedFrozen;
    }
    let Some(g) = device::gpu() else {
        return EagerBuildOutcome::AbortedFrozen;
    };
    let allow_cold = prio.allow_cold_compile();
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
                return EagerBuildOutcome::CompileFailed;
            };
            let Some(rs) = root_sig.resolve() else {
                return EagerBuildOutcome::CompileFailed;
            };
            let mut decoded_stages: Vec<(u16, Vec<u8>)> = Vec::with_capacity(stages.len());
            for (off, comp) in stages.iter() {
                let Some(dec) = comp.decode() else {
                    return EagerBuildOutcome::CompileFailed;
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
                return EagerBuildOutcome::CompileFailed;
            }
            debug_assert_eq!(pso_stream_key::hash_pc_pso_stream(stream_buf), bp.disk_key);

            if allow_cold {
                record_hot_pso_key(bp.disk_key);
                if BP_POST_ANCHOR_REG[bp.bp_id as usize].load(Ordering::Acquire) {
                    record_premat_dyn_key(bp.disk_key);
                }
            }
            let wname = pso_stream_key::format_pso_wname(false, &bp.disk_key);
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: slen,
                pPipelineStateSubobjectStream: stream_buf.as_mut_ptr().cast(),
            };
            let pl_opt = pso_disk_lib();
            if !allow_cold && pl_opt.as_ref().is_none_or(|p| !p.has_loaded_cache) {
                return EagerBuildOutcome::MissSkipped;
            }
            let t0 = Instant::now();
            if let Some(pl) = pl_opt {
                if pl.has_loaded_cache {
                    let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
                    let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                    let _bb = crate::blackbox::ScopedThreadOp::enter(
                        if *is_mesh {
                            crate::blackbox::OP_LOAD_MESH
                        } else {
                            crate::blackbox::OP_LOAD_GFX
                        },
                        "LoadPipeline(CreateBg)",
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
                            if allow_cold {
                                safety::note_bg_pso_compile_progress();
                            }
                            OD_MATERIALIZE_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                            TOTAL_PSO_DISK_HITS.fetch_add(1, Ordering::Relaxed);
                            BG_DISK_HIT_GFX.fetch_add(1, Ordering::Relaxed);
                            BG_DISK_HIT_US.fetch_add(us, Ordering::Relaxed);
                            if crate::present::world_anchor_reached() {
                                BG_DISK_HIT_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
                            } else {
                                BG_DISK_HIT_PRE_ANCHOR.fetch_add(1, Ordering::Relaxed);
                            }
                            maybe_capture_target_pso(
                                bp.disk_key,
                                bp.first_rage_hash,
                                bp.rts0_idx_tagged,
                                stream_buf,
                                pso_stream_key::CaptureHitSource::DiskHit,
                            );
                            return EagerBuildOutcome::Built {
                                pso,
                                us,
                                cold: false,
                                is_comp: false,
                                is_mesh: *is_mesh,
                            };
                        }
                        Err(e) => {
                            record_plib_load_miss(
                                if *is_mesh { "mesh" } else { "gfx" },
                                true,
                                pl.has_loaded_cache,
                                &bp.disk_key,
                                &e,
                                t0.elapsed().as_micros() as u64,
                            );
                        }
                    }
                }
            }
            if !allow_cold {
                return EagerBuildOutcome::MissSkipped;
            }
            if is_create_bg_stopping() {
                return EagerBuildOutcome::AbortedFrozen;
            }
            let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                if *is_mesh {
                    crate::blackbox::OP_CREATE_MESH
                } else {
                    crate::blackbox::OP_CREATE_GFX
                },
                if *is_mesh {
                    "CreatePipelineState(MS,CreateBg)"
                } else {
                    "CreatePipelineState(VS,CreateBg)"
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
            // Orthogonal `D3` watchdog progress heartbeat — NEVER touches RT `rt_pso_compile`!
            safety::note_bg_pso_compile_progress();
            match res {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                    OD_MATERIALIZE_COLD_MISS.fetch_add(1, Ordering::Relaxed);
                    CREATE_BG_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    if *is_mesh {
                        MESH_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    } else {
                        GFX_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    }
                    static BG_GFX_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = BG_GFX_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 128 || (n + 1) % 1000 == 0 {
                        safety::log_line(&format!(
                            "PSO_CREATE_BG_COLD_MISS kind={} prio={prio:?} key={} rage_hash={:#018x} size={slen} db={} compile_ms={ms} (#{})",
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
                    EagerBuildOutcome::Built {
                        pso,
                        us,
                        cold: true,
                        is_comp: false,
                        is_mesh: *is_mesh,
                    }
                }
                Err(e) => {
                    maybe_record_target_create_fail(bp.disk_key);
                    let hr = e.code().0 as u32;
                    GFX_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                    record_fail_hr_iq(false, hr, err_iq_id);
                    static BG_GFX_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = BG_GFX_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 16 {
                        safety::log_line(&format!(
                            "ERROR: CreateBg CreatePipelineState FAILED (#{}) kind={} key={} rage_hash={:#018x} size={slen} hr={hr:#010x} iq_id={err_iq_id}: {e:?}",
                            n + 1,
                            if *is_mesh { "mesh" } else { "gfx" },
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                        ));
                    }
                    EagerBuildOutcome::CompileFailed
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
                return EagerBuildOutcome::CompileFailed;
            };
            let Some(cs_decoded) = cs_dxil.decode() else {
                return EagerBuildOutcome::CompileFailed;
            };
            if allow_cold {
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
            let pl_opt = pso_disk_lib();
            if !allow_cold && pl_opt.as_ref().is_none_or(|p| !p.has_loaded_cache) {
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                return EagerBuildOutcome::MissSkipped;
            }
            let t0 = Instant::now();
            let loaded = if let Some(pl) = pl_opt {
                if pl.has_loaded_cache {
                    let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
                    let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                    let _bb = crate::blackbox::ScopedThreadOp::enter(
                        crate::blackbox::OP_LOAD_CS,
                        "LoadComputePipeline(CreateBg)",
                        1,
                    );
                    match unsafe {
                        pl.lib.LoadComputePipeline::<_, ID3D12PipelineState>(
                            PCWSTR(wname.as_ptr()),
                            &desc,
                        )
                    } {
                        Ok(p) => Some(p),
                        Err(e) => {
                            record_plib_load_miss(
                                "comp",
                                true,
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
                if allow_cold {
                    safety::note_bg_pso_compile_progress();
                }
                OD_MATERIALIZE_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                TOTAL_PSO_DISK_HITS.fetch_add(1, Ordering::Relaxed);
                BG_DISK_HIT_COMP.fetch_add(1, Ordering::Relaxed);
                BG_DISK_HIT_US.fetch_add(us, Ordering::Relaxed);
                if crate::present::world_anchor_reached() {
                    BG_DISK_HIT_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
                } else {
                    BG_DISK_HIT_PRE_ANCHOR.fetch_add(1, Ordering::Relaxed);
                }
                return EagerBuildOutcome::Built {
                    pso,
                    us,
                    cold: false,
                    is_comp: true,
                    is_mesh: false,
                };
            }
            if !allow_cold {
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                return EagerBuildOutcome::MissSkipped;
            }
            if is_create_bg_stopping() {
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                return EagerBuildOutcome::AbortedFrozen;
            }
            let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
            let _bb = crate::blackbox::ScopedThreadOp::enter(
                crate::blackbox::OP_CREATE_CS,
                "CreateComputePipelineState(CreateBg)",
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
            safety::note_bg_pso_compile_progress();
            match res {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                    COMP_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    OD_MATERIALIZE_COLD_MISS.fetch_add(1, Ordering::Relaxed);
                    CREATE_BG_COLD_OK.fetch_add(1, Ordering::Relaxed);
                    static BG_COMP_MISS_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = BG_COMP_MISS_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 32 || (n + 1) % 1000 == 0 {
                        safety::log_line(&format!(
                            "PSO_CREATE_BG_COLD_MISS kind=comp prio={prio:?} key={} rage_hash={:#018x} cs_bytes={} compile_ms={ms} (#{})",
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                            cs_decoded.len(),
                            n + 1,
                        ));
                    }
                    if let Some(pl) = pso_disk_lib() {
                        pl.store_and_maybe_flush(&wname, &pso, ms);
                    }
                    EagerBuildOutcome::Built {
                        pso,
                        us,
                        cold: true,
                        is_comp: true,
                        is_mesh: false,
                    }
                }
                Err(e) => {
                    let hr = e.code().0 as u32;
                    COMP_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                    record_fail_hr_iq(true, hr, err_iq_id);
                    static BG_COMP_ERR_LOGGED: AtomicU64 = AtomicU64::new(0);
                    let n = BG_COMP_ERR_LOGGED.fetch_add(1, Ordering::Relaxed);
                    if n < 8 {
                        safety::log_line(&format!(
                            "ERROR: CreateBg CreateComputePipelineState FAILED (#{}) key={} rage_hash={:#018x} cs_bytes={} hr={hr:#010x} iq_id={err_iq_id}: {e:?}",
                            n + 1,
                            hex16(&bp.disk_key),
                            bp.first_rage_hash,
                            cs_decoded.len(),
                        ));
                    }
                    EagerBuildOutcome::CompileFailed
                }
            }
        }
    }
}

fn note_create_bg_done_timestamp() {
    CREATE_BG_DONE.fetch_add(1, Ordering::Relaxed);
    if let Some(arm_t) = CREATE_BG_ARM_INSTANT.get() {
        let now_us = arm_t.elapsed().as_micros() as u64;
        let _ = CREATE_BG_FIRST_DONE_US.compare_exchange(
            0,
            now_us,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        CREATE_BG_LAST_DONE_US.fetch_max(now_us, Ordering::Relaxed);
    }
}

fn worker_build_bp(bp_id: u32, prio: BuildPriority) -> bool {
    let idx = bp_id as usize;
    if idx == 0 || idx >= MAX_ON_DEMAND_BPS {
        return false;
    }
    let expected = prio.expected_state();
    if BP_STATE[idx]
        .compare_exchange(
            expected,
            BP_STATE_BUILDING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }

    let bp = {
        let Some(rw) = OD_STORE.get() else {
            let sh = bp_shard(bp_id);
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = BP_STATE[idx].compare_exchange(
                BP_STATE_BUILDING,
                BP_STATE_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
            return false;
        };
        let r = rw.read();
        match r.bps.get(idx).and_then(|o| o.as_ref()) {
            Some(b) => Arc::clone(b),
            None => {
                drop(r);
                let sh = bp_shard(bp_id);
                let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                let _ = BP_STATE[idx].compare_exchange(
                    BP_STATE_BUILDING,
                    BP_STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                *seq = seq.wrapping_add(1);
                sh.cvar.notify_all();
                return false;
            }
        }
    };

    let mut victims: Vec<ID3D12PipelineState> = Vec::new();
    let built_ok = {
        let _load_guard = bp.load_lock.lock();
        let live_now = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
        // `R3-N1`: if `PreMatCache` or another worker already published `LIVE_PSO_RAW != 0`,
        // MUST return without clobbering `BP_STATE_READY`.
        if !worker_confirm_build_under_load_lock(&BP_STATE[idx], live_now) {
            if prio.is_p2() {
                OD_PREWARM_SKIPPED_LIVE.fetch_add(1, Ordering::Relaxed);
            }
            note_create_bg_done_timestamp();
            return true;
        }
        if bp.failed.load(Ordering::Acquire) {
            let sh = bp_shard(bp_id);
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            BP_STATE[idx].store(BP_STATE_FAILED, Ordering::Release);
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
            return false;
        }
        if is_create_bg_stopping() {
            let sh = bp_shard(bp_id);
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            let _ = BP_STATE[idx].compare_exchange(
                BP_STATE_BUILDING,
                BP_STATE_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
            return false;
        }

        match load_or_create_bp_pso_eager(&bp, prio) {
            EagerBuildOutcome::Built {
                pso,
                us,
                cold,
                is_comp,
                is_mesh,
            } => {
                if !cold {
                    CREATE_BG_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                }
                if is_comp {
                    CREATE_BG_COMP_CNT.fetch_add(1, Ordering::Relaxed);
                    CREATE_BG_COMP_US.fetch_add(us, Ordering::Relaxed);
                } else if is_mesh {
                    CREATE_BG_MESH_CNT.fetch_add(1, Ordering::Relaxed);
                    CREATE_BG_MESH_US.fetch_add(us, Ordering::Relaxed);
                } else {
                    CREATE_BG_GFX_CNT.fetch_add(1, Ordering::Relaxed);
                    CREATE_BG_GFX_US.fetch_add(us, Ordering::Relaxed);
                }
                match prio {
                    BuildPriority::P0 => {
                        CREATE_BG_P0_BUILT.fetch_add(1, Ordering::Relaxed);
                    }
                    BuildPriority::P1 => {
                        CREATE_BG_P1_BUILT.fetch_add(1, Ordering::Relaxed);
                    }
                    BuildPriority::P2Tier1 => {
                        CREATE_BG_P2_T1_BUILT.fetch_add(1, Ordering::Relaxed);
                        OD_PREWARM_N.fetch_add(1, Ordering::Relaxed);
                        OD_PREWARM_US.fetch_add(us, Ordering::Relaxed);
                        OD_PREWARM_BYTES.fetch_add(bp.payload_bytes(), Ordering::Relaxed);
                    }
                    BuildPriority::P2Tier2 => {
                        CREATE_BG_P2_T2_BUILT.fetch_add(1, Ordering::Relaxed);
                        OD_PREWARM_N.fetch_add(1, Ordering::Relaxed);
                        OD_PREWARM_US.fetch_add(us, Ordering::Relaxed);
                        OD_PREWARM_BYTES.fetch_add(bp.payload_bytes(), Ordering::Relaxed);
                    }
                }
                let cur_f = (crate::present::current_frame() as u32).max(1);
                let cap = effective_pso_lru_cap();
                {
                    let mut lru = pso_lru().lock();
                    lru.insert_and_evict_with_state(
                        bp.bp_id,
                        pso,
                        cur_f,
                        // `C1`: only P0 (foreground bind wait) stamps `LIVE_PSO_LAST_FRAME`;
                        // P1/P2 background insertions NEVER write `0` or clobber RT frame stamps.
                        matches!(prio, BuildPriority::P0),
                        cap,
                        PSO_LRU_MIN_AGE_FRAMES,
                        PSO_LRU_MAX_EVICTS_PER_CALL,
                        &mut victims,
                    );
                }
                note_create_bg_done_timestamp();
                true
            }
            EagerBuildOutcome::MissSkipped => {
                // `R2-B3`: P2 miss_skip MUST return to `BP_STATE_IDLE` (NEVER `BP_STATE_FAILED`)
                // so any concurrent or subsequent RT bind can escalate to P0 and cold-compile.
                OD_PREWARM_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                CREATE_BG_P2_MISS_SKIP.fetch_add(1, Ordering::Relaxed);
                let sh = bp_shard(bp_id);
                let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                let _ = BP_STATE[idx].compare_exchange(
                    BP_STATE_BUILDING,
                    BP_STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                *seq = seq.wrapping_add(1);
                sh.cvar.notify_all();
                note_create_bg_done_timestamp();
                false
            }
            EagerBuildOutcome::CompileFailed => {
                bp.failed.store(true, Ordering::Release);
                OD_MATERIALIZE_FAIL.fetch_add(1, Ordering::Relaxed);
                CREATE_BG_FAIL.fetch_add(1, Ordering::Relaxed);
                let sh = bp_shard(bp_id);
                let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                BP_STATE[idx].store(BP_STATE_FAILED, Ordering::Release);
                *seq = seq.wrapping_add(1);
                sh.cvar.notify_all();
                note_create_bg_done_timestamp();
                false
            }
            EagerBuildOutcome::AbortedFrozen => {
                let sh = bp_shard(bp_id);
                let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                let _ = BP_STATE[idx].compare_exchange(
                    BP_STATE_BUILDING,
                    BP_STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                *seq = seq.wrapping_add(1);
                sh.cvar.notify_all();
                false
            }
        }
    };
    // Retire evicted PSOs strictly outside `bp.load_lock` and `PSO_LRU`.
    for v in victims {
        crate::retire::enqueue_pso(v);
    }
    built_ok
}

fn execute_unreg_compile_job(job: UnregCompileJob) {
    let result_raw: Option<usize> = (|| {
        if is_create_bg_stopping() {
            return None;
        }
        let g = device::gpu()?;
        let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
        match job.payload {
            UnregCompilePayload::Graphics {
                disk_key,
                is_mesh,
                root_sig,
                rs_ptr_off,
                zeroed_stream,
                stages,
                layout_ptr_off,
                layout_elems,
            } => {
                let dev2 = g.device2.as_ref()?;
                let rs = root_sig.resolve()?;
                let rt_layout = match layout_elems {
                    Some(ref elems) => Some(build_runtime_layout_from_elems_checked(elems)?),
                    None => None,
                };
                let mut stream_buf = vec![0u8; zeroed_stream.len()];
                if !rehydrate_bp_gfx_stream_into(
                    &mut stream_buf,
                    &zeroed_stream,
                    rs_ptr_off,
                    rs.as_raw() as usize,
                    &stages,
                    layout_ptr_off,
                    rt_layout.as_ref(),
                ) {
                    return None;
                }
                let wname = pso_stream_key::format_pso_wname(false, &disk_key);
                let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: stream_buf.len(),
                    pPipelineStateSubobjectStream: stream_buf.as_mut_ptr().cast(),
                };
                if let Some(pl) = pso_disk_lib() {
                    if pl.has_loaded_cache {
                        let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                        if let Ok(pso) = unsafe {
                            pl.lib.LoadPipeline::<_, ID3D12PipelineState>(
                                PCWSTR(wname.as_ptr()),
                                &sdesc,
                            )
                        } {
                            safety::note_bg_pso_compile_progress();
                            return Some(store_unreg_overflow_pso(pso) as usize);
                        }
                    }
                }
                let t0 = Instant::now();
                let res: Result<ID3D12PipelineState, _> = if g.debug_enabled {
                    let _dbg = DEBUG_CREATE_PSO_LOCK.lock();
                    unsafe { dev2.CreatePipelineState(&sdesc) }
                } else {
                    unsafe { dev2.CreatePipelineState(&sdesc) }
                };
                safety::note_bg_pso_compile_progress();
                match res {
                    Ok(pso) => {
                        let ms = t0.elapsed().as_millis() as u64;
                        TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                        CREATE_BG_COLD_OK.fetch_add(1, Ordering::Relaxed);
                        if is_mesh {
                            MESH_COLD_OK.fetch_add(1, Ordering::Relaxed);
                        } else {
                            GFX_COLD_OK.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(pl) = pso_disk_lib() {
                            pl.store_and_maybe_flush(&wname, &pso, ms);
                        }
                        Some(store_unreg_overflow_pso(pso) as usize)
                    }
                    Err(_) => {
                        GFX_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                }
            }
            UnregCompilePayload::Compute {
                disk_key,
                root_sig,
                cs_bytes,
                node_mask,
                flags,
            } => {
                let rs = root_sig.resolve()?;
                let wname = pso_stream_key::format_pso_wname(true, &disk_key);
                let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: cs_bytes.as_ptr().cast(),
                        BytecodeLength: cs_bytes.len(),
                    },
                    NodeMask: node_mask,
                    Flags: D3D12_PIPELINE_STATE_FLAGS(flags),
                    ..Default::default()
                };
                if let Some(pl) = pso_disk_lib() {
                    if pl.has_loaded_cache {
                        let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                        if let Ok(pso) = unsafe {
                            pl.lib.LoadComputePipeline::<_, ID3D12PipelineState>(
                                PCWSTR(wname.as_ptr()),
                                &desc,
                            )
                        } {
                            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                            safety::note_bg_pso_compile_progress();
                            return Some(store_unreg_overflow_pso(pso) as usize);
                        }
                    }
                }
                let t0 = Instant::now();
                let res: Result<ID3D12PipelineState, _> = if g.debug_enabled {
                    let _dbg = DEBUG_CREATE_PSO_LOCK.lock();
                    unsafe { g.device.CreateComputePipelineState(&desc) }
                } else {
                    unsafe { g.device.CreateComputePipelineState(&desc) }
                };
                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                safety::note_bg_pso_compile_progress();
                match res {
                    Ok(pso) => {
                        let ms = t0.elapsed().as_millis() as u64;
                        TOTAL_PSO_COMPILED.fetch_add(1, Ordering::Relaxed);
                        CREATE_BG_COLD_OK.fetch_add(1, Ordering::Relaxed);
                        COMP_COLD_OK.fetch_add(1, Ordering::Relaxed);
                        if let Some(pl) = pso_disk_lib() {
                            pl.store_and_maybe_flush(&wname, &pso, ms);
                        }
                        Some(store_unreg_overflow_pso(pso) as usize)
                    }
                    Err(_) => {
                        COMP_FAIL_TOTAL.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                }
            }
        }
    })();
    let _ = job.reply.send(result_raw);
}

fn dispatch_unreg_compile_via_urgent(payload: UnregCompilePayload, out_pso: *mut *mut c_void) -> i32 {
    if is_create_bg_stopping() {
        return E_FAIL;
    }
    let Some(sched) = create_bg_scheduler() else {
        return E_FAIL;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut g = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
        g.unreg.push_back(UnregCompileJob { payload, reply: tx });
        sched.urgent_cv.notify_one();
    }
    let _wait_guard = P0WaiterGuard::enter(sched);
    loop {
        if is_create_bg_stopping() {
            return E_FAIL;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(raw)) => {
                unsafe { *out_pso = raw as *mut c_void };
                return S_OK;
            }
            Ok(None) => return E_FAIL,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return E_FAIL,
        }
    }
}

fn compile_unregistered_gfx_via_urgent(
    disk_key: [u8; 16],
    rts0_idx_tagged: u32,
    bytes: &[u8],
    out_pso: *mut *mut c_void,
) -> i32 {
    let Some(extracted) = pso_stream_key::extract_stream_blueprint(bytes) else {
        return E_FAIL;
    };
    let root_sig = match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
        Some(idx) => BpRootSig::Rts0(idx),
        None => {
            let rs_off = extracted.root_sig_ptr_off as usize;
            let Some(rs_slice) = bytes.get(rs_off..rs_off + 8) else {
                return E_FAIL;
            };
            let rs_raw = u64::from_le_bytes(rs_slice.try_into().unwrap()) as *mut c_void;
            let Some(rs) = (unsafe { ID3D12RootSignature::from_raw_borrowed(&rs_raw) }) else {
                return E_FAIL;
            };
            BpRootSig::Owned(rs.clone())
        }
    };
    let mut stages = Vec::with_capacity(extracted.stage_ptrs.len());
    for (off, ptr, len) in extracted.stage_ptrs {
        let dxil = unsafe { std::slice::from_raw_parts(ptr, len) };
        stages.push((off, dxil.to_vec()));
    }
    let layout_elems = match (extracted.input_layout_ptr_off, extracted.input_elems_cnt) {
        (Some(_), cnt) if !extracted.input_elems_ptr.is_null() && cnt > 0 => {
            Some(extract_input_elems(extracted.input_elems_ptr, cnt))
        }
        _ => None,
    };
    dispatch_unreg_compile_via_urgent(
        UnregCompilePayload::Graphics {
            disk_key,
            is_mesh: stream_has_mesh(bytes),
            root_sig,
            rs_ptr_off: extracted.root_sig_ptr_off,
            zeroed_stream: extracted.zeroed_stream,
            stages,
            layout_ptr_off: extracted.input_layout_ptr_off.unwrap_or(u16::MAX),
            layout_elems,
        },
        out_pso,
    )
}

fn compile_unregistered_comp_via_urgent(
    disk_key: [u8; 16],
    rts0_idx_tagged: u32,
    d: &D3D12_COMPUTE_PIPELINE_STATE_DESC,
    cs_bytes: &[u8],
    out_pso: *mut *mut c_void,
) -> i32 {
    let root_sig = match decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0) {
        Some(idx) => BpRootSig::Rts0(idx),
        None => match d.pRootSignature.as_ref() {
            Some(rs) => BpRootSig::Owned(rs.clone()),
            None => return E_FAIL,
        },
    };
    dispatch_unreg_compile_via_urgent(
        UnregCompilePayload::Compute {
            disk_key,
            root_sig,
            cs_bytes: cs_bytes.to_vec(),
            node_mask: d.NodeMask,
            flags: d.Flags.0,
        },
        out_pso,
    )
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

/// Unified pre-registration dynamic preloader (`G6SD0002` + 5-layer verified read-only
/// `assets/shaders.rpf` borrowing + two-stage gate), feeding the single `PREMAT_BY_DISK_KEY`
/// (`PreMatCache`) with strict `rts0_idx` parity, `C1`/`R2-B3` lock order, and Dekker race-closure.
struct PreMatDynRunner {
    init_attempted: bool,
    preload_pass_done: bool,
    bundle: Option<pso_stream_key::HotSeedDescBundle>,
    runtime_layouts: Vec<Option<HotDescRuntimeLayout>>,
    pending: Vec<usize>,
    last_shader_cnt: usize,
    yielded_early: bool,
    rpf_borrow_fail_logged: u32,
    logged_finish: bool,
}

impl PreMatDynRunner {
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

    fn is_stopping(&self) -> bool {
        is_create_bg_stopping()
    }

    fn release_memory(&mut self) {
        self.bundle = None;
        self.runtime_layouts.clear();
        self.runtime_layouts.shrink_to_fit();
        self.pending.clear();
        self.pending.shrink_to_fit();
    }

    fn log_finish_once(&mut self) {
        if self.logged_finish {
            return;
        }
        self.logged_finish = true;
        safety::log_line(&format!(
            "PSO_DYN_PRELOAD_DONE: mode=eager1 loaded={} claimed={} race_attach={} live_unclaimed={} skip_reg={} skip_sh={} miss={} parity_fail={} layout_bad={} rts0_mismatch={} load_ms={:.1} reg=({}/{}) file_bytes={} decode_ms={:.2} rpf_borrow=(psos={},st={},bytes={},ms={:.2},fail={})",
            PREMAT_BUILT.load(Ordering::Relaxed),
            PREMAT_CLAIMED.load(Ordering::Relaxed),
            PREMAT_RACE_ATTACH.load(Ordering::Relaxed),
            PREMAT_LIVE.load(Ordering::Relaxed),
            PREMAT_SKIPPED_REGISTERED.load(Ordering::Relaxed),
            PREMAT_SKIP_SH.load(Ordering::Relaxed),
            PREMAT_MISS_SKIPPED.load(Ordering::Relaxed),
            PREMAT_PARITY_FAIL.load(Ordering::Relaxed),
            PREMAT_LAYOUT_BAD.load(Ordering::Relaxed),
            PREMAT_RTS0_MISMATCH.load(Ordering::Relaxed),
            PREMAT_LOAD_US.load(Ordering::Relaxed) as f64 / 1000.0,
            OD_REGISTERED_UNIQUE.load(Ordering::Relaxed),
            OD_REGISTERED_MESH.load(Ordering::Relaxed),
            PREMAT_FILE_BYTES.load(Ordering::Relaxed),
            PREMAT_PARSE_US.load(Ordering::Relaxed) as f64 / 1000.0,
            PREMAT_RPF_BORROW_PSOS.load(Ordering::Relaxed),
            PREMAT_RPF_BORROW_STAGES.load(Ordering::Relaxed),
            PREMAT_RPF_BORROW_BYTES.load(Ordering::Relaxed),
            PREMAT_RPF_BORROW_US.load(Ordering::Relaxed) as f64 / 1000.0,
            PREMAT_RPF_FAIL.load(Ordering::Relaxed),
        ));
    }

    fn finish_on_anchor(&mut self) {
        if self.init_attempted && !self.logged_finish {
            self.release_memory();
            self.log_finish_once();
        }
    }

    fn step_mode(&self, idle_ticks: u32, sibling_inflight: u32) -> DynPreloadStepMode {
        if !pso_dyn_preload_enabled() || crate::present::world_anchor_reached() || self.is_stopping()
        {
            return DynPreloadStepMode::Wait;
        }
        if self.init_attempted && self.pending.is_empty() {
            return DynPreloadStepMode::Wait;
        }
        // `S3-B1` (parity with `master 0.0.18` `6ddd9cc:L5117`): once `PREMAT_LIVE` hits
        // `MAX_PREMAT_LIVE_PSOS`, return `Wait` so `bg_worker[0]` sleeps on `bg_cv` instead
        // of spinning at 100% CPU when `yielded_early == true` and `pending` is non-empty.
        if PREMAT_LIVE.load(Ordering::Acquire) as usize >= MAX_PREMAT_LIVE_PSOS {
            return DynPreloadStepMode::Wait;
        }
        let reg_u = OD_REGISTERED_UNIQUE.load(Ordering::Relaxed);
        let reg_m = OD_REGISTERED_MESH.load(Ordering::Relaxed);
        let sh_cnt = if self.init_attempted && self.preload_pass_done {
            OD_STORE.get().map_or(0, |rw| rw.read().shader_pool.len())
        } else {
            self.last_shader_cnt
        };
        decide_dyn_preload_step(
            reg_u,
            reg_m,
            idle_ticks,
            sibling_inflight,
            self.init_attempted,
            self.preload_pass_done,
            self.yielded_early,
            sh_cnt,
            self.last_shader_cnt,
        )
    }

    fn init_from_disk(&mut self) {
        self.init_attempted = true;
        let path = pso_hot_seed_descs_path(false);
        let Ok(file_bytes) = std::fs::read(&path) else {
            safety::log_line(&format!(
                "PSO_DYN_PRELOAD_INIT: status=MISSING path='{}'",
                path.display()
            ));
            return;
        };
        PREMAT_FILE_BYTES.store(file_bytes.len() as u64, Ordering::Relaxed);
        let g6pr_hash = current_g6pr_hash();
        let t_dec = Instant::now();
        match pso_stream_key::HotSeedDescBundle::decode_compressed(&file_bytes, g6pr_hash) {
            Ok(bundle) => {
                let dec_us = t_dec.elapsed().as_micros() as u64;
                PREMAT_PARSE_US.store(dec_us, Ordering::Relaxed);
                self.runtime_layouts = bundle
                    .layouts
                    .iter()
                    .map(|lay| build_runtime_layout_from_captured_checked(lay))
                    .collect();
                self.pending = (0..bundle.entries.len()).collect();
                let (rpf_st, tot_st) = bundle.rpf_stage_coverage();
                safety::log_line(&format!(
                    "PSO_DYN_PRELOAD_INIT: mode=eager1 path='{}' fmt=G6SD000{} entries={} layouts={} rpf_stages={rpf_st}/{tot_st} bytes={} decode_ms={:.2}",
                    path.display(),
                    bundle.format_version,
                    bundle.entries.len(),
                    bundle.layouts.len(),
                    file_bytes.len(),
                    dec_us as f64 / 1000.0,
                ));
                self.bundle = Some(bundle);
            }
            Err(reason) => {
                safety::log_line(&format!(
                    "WARN: PSO_DYN_PRELOAD_INIT skipped '{}': {reason}",
                    path.display()
                ));
            }
        }
    }

    fn step<F>(&mut self, mode: DynPreloadStepMode, sched: &CreateBgScheduler, has_sibling_work: F)
    where
        F: Fn() -> bool,
    {
        if !self.init_attempted {
            self.init_from_disk();
        }
        if mode == DynPreloadStepMode::DecodeOnly {
            return;
        }
        let Some(ref bundle) = self.bundle else {
            return;
        };
        if self.pending.is_empty() {
            return;
        }
        let Some(g) = device::try_gpu() else {
            return;
        };
        if g.caps.is_warp {
            self.release_memory();
            return;
        }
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
        let allow_rpf_borrow = bundle.format_version >= 2;
        let rpf_bytes = g6pr_store().rpf_bytes;

        let work = std::mem::take(&mut self.pending);
        let mut still_waiting: Vec<usize> = Vec::new();
        let mut skip_sh_this_pass = 0u64;
        let mut rehyd_buf: Vec<u8> = Vec::with_capacity(640);
        let mut rpf_stage_cache: FxHashMap<[u8; 16], Vec<u8>> = FxHashMap::default();
        let _bg_guard = ActiveCounterGuard::enter(&BG_PREWARM_ACTIVE);

        for (wi_pos, &ei) in work.iter().enumerate() {
            if self.is_stopping() || crate::present::world_anchor_reached() {
                still_waiting.extend_from_slice(&work[wi_pos..]);
                break;
            }
            // Yield driver lock whenever RT has active P0 waiters or sibling P2/P1 work arrived.
            while P0_ACTIVE_WAITERS.load(Ordering::Acquire) > 0 && !self.is_stopping() {
                CREATE_BG_P2_YIELD_P0.fetch_add(1, Ordering::Relaxed);
                let gy = sched.p0_yield_mtx.lock().unwrap_or_else(|e| e.into_inner());
                let _ = sched.p0_yield_cv.wait_timeout(gy, Duration::from_millis(8));
            }
            if self.is_stopping() || crate::present::world_anchor_reached() {
                still_waiting.extend_from_slice(&work[wi_pos..]);
                break;
            }
            if has_sibling_work() {
                self.yielded_early = true;
                still_waiting.extend_from_slice(&work[wi_pos..]);
                break;
            }
            let live_premat = PREMAT_LIVE.load(Ordering::Relaxed) as usize;
            let cap = effective_pso_lru_cap() as u64;
            if OD_LRU_LIVE
                .load(Ordering::Relaxed)
                .saturating_add(live_premat as u64)
                >= cap
            {
                still_waiting.clear();
                break;
            }
            if live_premat >= MAX_PREMAT_LIVE_PSOS {
                self.yielded_early = true;
                still_waiting.extend_from_slice(&work[wi_pos..]);
                break;
            }
            // Check RAM, OS commit/pagefile & memory pressure every 16 items BEFORE building.
            let (av_phys, av_pf) = query_os_avail_mem_bytes();
            if bg_worker_should_pause_under_pressure(
                wi_pos as u64,
                av_phys,
                av_pf,
                crate::mem_pressure::level(),
            ) {
                CREATE_BG_RAM_PAUSES.fetch_add(1, Ordering::Relaxed);
                still_waiting.clear();
                break;
            }

            let ent = &bundle.entries[ei];
            let ck = PsoCacheKey {
                is_comp: false,
                disk_key: ent.disk_key,
            };
            // Brief `OD_STORE` read lock (dropped BEFORE any `PREMAT_BY_DISK_KEY`, RPF, or D3D12 work).
            let stage_srcs_opt: Option<Option<Vec<DynStageSource>>> = {
                let r = store_rw.read();
                if r.by_key.contains_key(&ck) {
                    Some(None)
                } else {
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
                    if all_ok { Some(Some(v)) } else { None }
                }
            };
            let stage_srcs = match stage_srcs_opt {
                Some(None) => {
                    PREMAT_SKIPPED_REGISTERED.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Some(Some(v)) => v,
                None => {
                    skip_sh_this_pass += 1;
                    still_waiting.push(ei);
                    continue;
                }
            };
            if premat_cache_map().lock().contains_key(&ent.disk_key) {
                continue;
            }
            let Some(rs) = get_or_create_rts0(ent.rts0_idx) else {
                PREMAT_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let lay_opt = if ent.layout_idx != u32::MAX {
                match self.runtime_layouts.get(ent.layout_idx as usize) {
                    Some(Some(l)) => Some(l),
                    _ => {
                        PREMAT_LAYOUT_BAD.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
            } else {
                None
            };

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
                                    PREMAT_RPF_BORROW_STAGES.fetch_add(1, Ordering::Relaxed);
                                    PREMAT_RPF_BORROW_BYTES
                                        .fetch_add(rpf_payload_len as u64, Ordering::Relaxed);
                                    PREMAT_RPF_BORROW_US.fetch_add(bus, Ordering::Relaxed);
                                    rpf_stage_cache.insert(dxil_blake3, dxil.clone());
                                    decoded_stages.push((ptr_off, dxil));
                                }
                                Err(reason) => {
                                    PREMAT_RPF_FAIL.fetch_add(1, Ordering::Relaxed);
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
                PREMAT_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if !rehydrate_bp_gfx_stream_vec(
                &mut rehyd_buf,
                &ent.zeroed_stream,
                ent.rs_ptr_off,
                rs.as_raw() as usize,
                &decoded_stages,
                ent.layout_ptr_off,
                lay_opt,
            ) {
                PREMAT_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if pso_stream_key::hash_pc_pso_stream(&rehyd_buf) != ent.disk_key {
                PREMAT_PARITY_FAIL.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let wname = pso_stream_key::format_pso_wname(false, &ent.disk_key);
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: rehyd_buf.len(),
                pPipelineStateSubobjectStream: rehyd_buf.as_mut_ptr().cast(),
            };
            let t_one = Instant::now();
            let loaded = {
                let _bg_active = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
                let _lg = lock_plib_for_load(&pl, g.debug_enabled);
                let _bb = crate::blackbox::ScopedThreadOp::enter(
                    if ent.is_mesh {
                        crate::blackbox::OP_LOAD_MESH
                    } else {
                        crate::blackbox::OP_LOAD_GFX
                    },
                    "LoadPipeline(G6SD)",
                    1,
                );
                unsafe {
                    pl.lib
                        .LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &sdesc)
                }
            };
            let us = t_one.elapsed().as_micros() as u64;
            drop(decoded_stages);

            match loaded {
                Ok(pso) => {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_pso(&pso);
                    }
                    PREMAT_BUILT.fetch_add(1, Ordering::Relaxed);
                    PREMAT_LOAD_US.fetch_add(us, Ordering::Relaxed);
                    OD_MATERIALIZE_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                    TOTAL_PSO_DISK_HITS.fetch_add(1, Ordering::Relaxed);
                    BG_DISK_HIT_GFX.fetch_add(1, Ordering::Relaxed);
                    if crate::present::world_anchor_reached() {
                        BG_DISK_HIT_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
                    } else {
                        BG_DISK_HIT_PRE_ANCHOR.fetch_add(1, Ordering::Relaxed);
                    }
                    BG_DISK_HIT_US.fetch_add(us, Ordering::Relaxed);
                    if used_rpf_borrow {
                        PREMAT_RPF_BORROW_PSOS.fetch_add(1, Ordering::Relaxed);
                    }
                    CREATE_BG_DISK_HIT.fetch_add(1, Ordering::Relaxed);
                    if ent.is_mesh {
                        CREATE_BG_MESH_CNT.fetch_add(1, Ordering::Relaxed);
                        CREATE_BG_MESH_US.fetch_add(us, Ordering::Relaxed);
                    } else {
                        CREATE_BG_GFX_CNT.fetch_add(1, Ordering::Relaxed);
                        CREATE_BG_GFX_US.fetch_add(us, Ordering::Relaxed);
                    }
                    let mut dup_pso: Option<ID3D12PipelineState> = None;
                    {
                        let mut map = premat_cache_map().lock();
                        if let std::collections::hash_map::Entry::Vacant(v) = map.entry(ent.disk_key)
                        {
                            v.insert(PreMatEntryLive {
                                rts0_idx: ent.rts0_idx,
                                pso,
                            });
                        } else {
                            dup_pso = Some(pso);
                        }
                        PREMAT_LIVE.store(map.len() as u64, Ordering::Release);
                    }
                    drop(dup_pso);
                    // Dekker race-closure check (lock-order safe: `PREMAT_BY_DISK_KEY` dropped,
                    // `OD_STORE` read released BEFORE calling `claim_premat_for_bp`).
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
                        if claim_premat_for_bp(&bp, ent.disk_key, exp_rts0) {
                            PREMAT_RACE_ATTACH.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                Err(e) => {
                    PREMAT_MISS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                    record_plib_load_miss(
                        if ent.is_mesh { "mesh" } else { "gfx" },
                        true,
                        pl.has_loaded_cache,
                        &ent.disk_key,
                        &e,
                        us,
                    );
                }
            }
        }

        self.pending = still_waiting;
        if !self.yielded_early {
            self.preload_pass_done = true;
        }
        PREMAT_SKIP_SH.store(skip_sh_this_pass, Ordering::Relaxed);
        if self.pending.is_empty() || crate::present::world_anchor_reached() {
            self.release_memory();
            self.log_finish_once();
        }
    }
}

fn create_bg_scheduler() -> Option<&'static Arc<CreateBgScheduler>> {
    CREATE_BG_SCHED
        .get_or_init(|| {
            if !pso_eager_enabled() {
                return None;
            }
            let _ = create_bg_epoch();
            let _ = bp_shards();
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let (avail_phys, avail_pf) = query_os_avail_mem_bytes();
            let is_warp = safety::adapter_is_warp();
            let n_bg = resolve_create_bg_threads(cpus, avail_phys, avail_pf, is_warp);
            let cap = resolve_hot_prewarm_cap(effective_pso_lru_cap(), avail_phys);
            let sets = in_process_hot_sets();
            let tier1_expected = sets.local_keys.len();
            let tier2_cap = resolve_hot_prewarm_tier2_cap(cap, tier1_expected);
            let _ = CREATE_BG_ARM_INSTANT.set(Instant::now());

            let sched = Arc::new(CreateBgScheduler {
                urgent_mtx: std::sync::Mutex::new(UrgentQueues {
                    p0: std::collections::VecDeque::with_capacity(64),
                    unreg: std::collections::VecDeque::with_capacity(8),
                    p1_fallback: std::collections::VecDeque::with_capacity(64),
                }),
                urgent_cv: std::sync::Condvar::new(),
                bg_mtx: std::sync::Mutex::new(BgQueues {
                    p1: std::collections::VecDeque::with_capacity(128),
                    p2_t1: std::collections::VecDeque::with_capacity(
                        tier1_expected.min(cap).max(64),
                    ),
                    p2_t2: std::collections::VecDeque::with_capacity(cap.min(3584)),
                    enqueued_cap: cap,
                    tier2_cap,
                    retired: n_bg == 0,
                }),
                bg_cv: std::sync::Condvar::new(),
                p0_yield_mtx: std::sync::Mutex::new(()),
                p0_yield_cv: std::sync::Condvar::new(),
            });

            CREATE_BG_WORKERS_STARTED.store(n_bg as u32, Ordering::Release);
            safety::log_line(&format!(
                "PSO_CREATE_BG armed: urgent_worker=1 bg_workers={n_bg} is_warp={is_warp} cap={cap} tier2_cap={tier2_cap} avail_phys={:.2}GiB avail_pf={:.2}GiB local_hot={} seed_hot={} premat_builtin={}",
                avail_phys as f64 / (1024.0 * 1024.0 * 1024.0),
                avail_pf as f64 / (1024.0 * 1024.0 * 1024.0),
                sets.local_keys.len(),
                sets.seed_keys.len(),
                crate::pso_heavy_keys::PREMAT_DYNAMIC_KEYS_HI64.len(),
            ));

            // 1. Always-on dedicated `urgent_worker` (`P0` + `unreg` overflow + post-retire `P1`).
            {
                let s = Arc::clone(&sched);
                let _ = std::thread::Builder::new()
                    .name("gta6-pso-urgent".into())
                    .spawn(move || {
                        URGENT_WORKER_ACTIVE.fetch_add(1, Ordering::AcqRel);
                        enum UrgentItem {
                            P0(u32),
                            Unreg(UnregCompileJob),
                            P1Fallback(u32),
                        }
                        loop {
                            if is_create_bg_stopping() {
                                break;
                            }
                            let item = {
                                let mut g = s.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
                                if g.p0.is_empty() && g.unreg.is_empty() && g.p1_fallback.is_empty()
                                {
                                    let (g2, _) = s
                                        .urgent_cv
                                        .wait_timeout(g, Duration::from_millis(100))
                                        .unwrap_or_else(|e| e.into_inner());
                                    g = g2;
                                }
                                if let Some(id) = g.p0.pop_front() {
                                    Some(UrgentItem::P0(id))
                                } else if let Some(job) = g.unreg.pop_front() {
                                    Some(UrgentItem::Unreg(job))
                                } else {
                                    g.p1_fallback.pop_front().map(UrgentItem::P1Fallback)
                                }
                            };
                            let Some(work) = item else {
                                continue;
                            };
                            if is_create_bg_stopping() {
                                break;
                            }
                            match work {
                                UrgentItem::P0(bp_id) => {
                                    let _ = worker_build_bp(bp_id, BuildPriority::P0);
                                }
                                UrgentItem::Unreg(job) => {
                                    execute_unreg_compile_job(job);
                                }
                                UrgentItem::P1Fallback(bp_id) => {
                                    let _ = worker_build_bp(bp_id, BuildPriority::P1);
                                }
                            }
                        }
                        URGENT_WORKER_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                    });
            }

            // 2. Bounded `bg_workers` (`0..=4`, `0` on WARP / `<4 GiB` AvailPhys).
            for wi in 0..n_bg {
                let s = Arc::clone(&sched);
                let _ = std::thread::Builder::new()
                    .name(format!("gta6-pso-cbg-{wi}"))
                    .spawn(move || {
                        CREATE_BG_WORKERS_ACTIVE.fetch_add(1, Ordering::AcqRel);
                        let mut cur_prio: i32 = if cpus > 12 { -1 } else { -2 };
                        unsafe {
                            let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                                windows_sys::Win32::System::Threading::GetCurrentThread(),
                                cur_prio,
                            );
                        }
                        let deadline = Instant::now() + Duration::from_secs(15);
                        while device::try_gpu().is_none() && Instant::now() < deadline {
                            if is_create_bg_stopping() {
                                if wi == 0 {
                                    let _ = retire_bg_queues(&s);
                                }
                                CREATE_BG_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        if is_create_bg_stopping() || device::try_gpu().is_none() {
                            if wi == 0 {
                                let _ = retire_bg_queues(&s);
                            }
                            CREATE_BG_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                            return;
                        }
                        let has_cache = {
                            let _ = g6pr_store();
                            pso_disk_lib().is_some_and(|pl| pl.has_loaded_cache)
                        };
                        if !has_cache {
                            // Cold cache (`A1-冷`): P2 and `PreMatCache` never blind-compile.
                            // Mark `bg_mtx.retired = true` and drain any early P2 items (`G2-B1`)
                            // so `enqueue_p2_if_hot_eager` stops pushing dead P2 work and
                            // `hot_prewarm` / `drained` stay exact with zero drift.
                            let _ = retire_bg_queues(&s);
                            if wi == 0 {
                                safety::log_line("PSO_DYN_PRELOAD_SKIP: cold_cache");
                            }
                            CREATE_BG_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                            return;
                        }

                        let mut processed = 0u64;
                        let mut idle_ticks = 0u32;
                        let mut dyn_runner = if wi == 0 {
                            Some(PreMatDynRunner::new())
                        } else {
                            None
                        };
                        loop {
                            if is_create_bg_stopping() {
                                break;
                            }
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
                                    let _ =
                                        windows_sys::Win32::System::Threading::SetThreadPriority(
                                            windows_sys::Win32::System::Threading::GetCurrentThread(
                                            ),
                                            -2,
                                        );
                                }
                            }

                            // True P0 yield: sleep up to 8ms on `p0_yield_cv` while any RT
                            // thread is waiting for `urgent_worker`, never busy-spinning (`R1`).
                            while P0_ACTIVE_WAITERS.load(Ordering::Acquire) > 0
                                && !is_create_bg_stopping()
                            {
                                if wi > 0 && crate::present::world_anchor_reached() {
                                    break;
                                }
                                CREATE_BG_P2_YIELD_P0.fetch_add(1, Ordering::Relaxed);
                                let gy = s.p0_yield_mtx.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = s.p0_yield_cv.wait_timeout(gy, Duration::from_millis(8));
                            }
                            if is_create_bg_stopping()
                                || (wi > 0 && crate::present::world_anchor_reached())
                            {
                                break;
                            }

                            // RAM, OS commit/pagefile & memory-pressure guard every 16 items BEFORE popping
                            // (`G2-B2` + `R2` + `0.0.18a` `S3-B2`): checking before `pop_front()` guarantees
                            // no popped `bp_id` is ever silently dropped while Windows expands `pagefile.sys`.
                            let (av_phys, av_pf) = query_os_avail_mem_bytes();
                            if bg_worker_should_pause_under_pressure(
                                processed,
                                av_phys,
                                av_pf,
                                crate::mem_pressure::level(),
                            ) {
                                CREATE_BG_RAM_PAUSES.fetch_add(1, Ordering::Relaxed);
                                if in_world {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(250));
                                continue;
                            }

                            // Check unified `G6SD0002` + RPF borrow preloader on worker 0 BEFORE
                            // waiting 200ms on `bg_cv` so delayed dynamic blueprints finish ahead
                            // of `WORLD_ANCHOR` without stealing startup Mesh PSOs from siblings.
                            let mut run_dyn_mode = DynPreloadStepMode::Wait;
                            let task_opt = {
                                let mut g = s.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
                                if g.p1.is_empty() && g.p2_t1.is_empty() && g.p2_t2.is_empty() {
                                    let mode = if !in_world {
                                        dyn_runner.as_ref().map_or(
                                            DynPreloadStepMode::Wait,
                                            |dr| {
                                                dr.step_mode(
                                                    idle_ticks,
                                                    BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire)
                                                        as u32,
                                                )
                                            },
                                        )
                                    } else {
                                        DynPreloadStepMode::Wait
                                    };
                                    if mode != DynPreloadStepMode::Wait {
                                        run_dyn_mode = mode;
                                        None
                                    } else {
                                        let (g2, _) = s
                                            .bg_cv
                                            .wait_timeout(g, Duration::from_millis(200))
                                            .unwrap_or_else(|e| e.into_inner());
                                        g = g2;
                                        if is_create_bg_stopping()
                                            || (wi > 0 && crate::present::world_anchor_reached())
                                        {
                                            None
                                        } else if let Some(id) = g.p1.pop_front() {
                                            Some((id, BuildPriority::P1))
                                        } else if let Some(id) = g.p2_t1.pop_front() {
                                            Some((id, BuildPriority::P2Tier1))
                                        } else {
                                            g.p2_t2
                                                .pop_front()
                                                .map(|id| (id, BuildPriority::P2Tier2))
                                        }
                                    }
                                } else if is_create_bg_stopping()
                                    || (wi > 0 && crate::present::world_anchor_reached())
                                {
                                    None
                                } else if let Some(id) = g.p1.pop_front() {
                                    Some((id, BuildPriority::P1))
                                } else if let Some(id) = g.p2_t1.pop_front() {
                                    Some((id, BuildPriority::P2Tier1))
                                } else {
                                    g.p2_t2.pop_front().map(|id| (id, BuildPriority::P2Tier2))
                                }
                            };
                            if run_dyn_mode != DynPreloadStepMode::Wait {
                                if let Some(ref mut dr) = dyn_runner {
                                    dr.step(run_dyn_mode, &s, || {
                                        let g = s.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
                                        !g.p1.is_empty()
                                            || !g.p2_t1.is_empty()
                                            || !g.p2_t2.is_empty()
                                            || BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire) > 0
                                    });
                                }
                                idle_ticks = 0;
                                continue;
                            }
                            let Some((bp_id, prio)) = task_opt else {
                                idle_ticks = idle_ticks.saturating_add(1);
                                // Retire worker 0 cleanly after 3.0s idle post-anchor (`A4`).
                                if in_world && idle_ticks >= 15 {
                                    break;
                                }
                                continue;
                            };
                            idle_ticks = 0;

                            let _ = worker_build_bp(bp_id, prio);
                            processed = processed.saturating_add(1);
                            if in_world && cpus <= 12 {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        // `G2-B2`: when `bg_worker[0]` (sole post-anchor worker) retires via idle,
                        // pressure, or stop, atomically mark `bg_mtx.retired = true` and hand off
                        // any residual `g.p1` to `urgent_mtx.p1_fallback` (zero nested locks).
                        if wi == 0 {
                            if let Some(ref mut dr) = dyn_runner {
                                dr.finish_on_anchor();
                            }
                            let _ = retire_bg_queues(&s);
                        }
                        CREATE_BG_WORKERS_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                    });
            }

            Some(sched)
        })
        .as_ref()
}

struct P0WaiterGuard<'a> {
    sched: &'a CreateBgScheduler,
}

impl<'a> P0WaiterGuard<'a> {
    #[inline]
    fn enter(sched: &'a CreateBgScheduler) -> Self {
        P0_ACTIVE_WAITERS.fetch_add(1, Ordering::AcqRel);
        safety::note_pso_wait_start();
        Self { sched }
    }
}

impl Drop for P0WaiterGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        let prev = P0_ACTIVE_WAITERS.fetch_sub(1, Ordering::AcqRel);
        safety::note_pso_wait_end();
        if prev == 1 {
            let _g = self
                .sched
                .p0_yield_mtx
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.sched.p0_yield_cv.notify_all();
        }
    }
}

/// Promotes `bp_id` from `Idle` / `QueuedP2` / `QueuedP1` to `QueuedP0` and pushes it into
/// `urgent_worker`'s `p0` queue (`D1`). Returns `true` if newly enqueued.
fn promote_and_enqueue_p0(sched: &CreateBgScheduler, bp_id: u32) -> bool {
    let idx = bp_id as usize;
    let mut cur = BP_STATE[idx].load(Ordering::Acquire);
    loop {
        match cur {
            BP_STATE_IDLE | BP_STATE_QUEUED_P2 | BP_STATE_QUEUED_P1 => {
                match BP_STATE[idx].compare_exchange_weak(
                    cur,
                    BP_STATE_QUEUED_P0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        CREATE_BG_QUEUED_P0.fetch_add(1, Ordering::Relaxed);
                        // `G2-B1`: only count as a newly queued item when transitioning from
                        // `BP_STATE_IDLE`; promoting an already-queued P1/P2 item MUST NOT
                        // double-increment `CREATE_BG_QUEUED`.
                        if cur == BP_STATE_IDLE {
                            CREATE_BG_QUEUED.fetch_add(1, Ordering::Relaxed);
                        }
                        let mut g = sched.urgent_mtx.lock().unwrap_or_else(|e| e.into_inner());
                        g.p0.push_back(bp_id);
                        sched.urgent_cv.notify_one();
                        return true;
                    }
                    Err(actual) => cur = actual,
                }
            }
            _ => return false,
        }
    }
}

fn record_rt_ready_wait_metrics(bp_id: u32, wait_us: u64, post_anchor: bool) {
    crate::stutter::note_rt_pso_wait(wait_us);
    RT_READY_WAIT_TOTAL_CNT.fetch_add(1, Ordering::Relaxed);
    RT_READY_WAIT_TOTAL_US.fetch_add(wait_us, Ordering::Relaxed);
    RT_READY_WAIT_MAX_US.fetch_max(wait_us, Ordering::Relaxed);
    if post_anchor {
        RT_READY_WAIT_POST_CNT.fetch_add(1, Ordering::Relaxed);
        RT_READY_WAIT_POST_US.fetch_add(wait_us, Ordering::Relaxed);
        RT_READY_WAIT_POST_MAX_US.fetch_max(wait_us, Ordering::Relaxed);
    } else {
        RT_READY_WAIT_PRE_CNT.fetch_add(1, Ordering::Relaxed);
        RT_READY_WAIT_PRE_US.fetch_add(wait_us, Ordering::Relaxed);
    }
    let idx = bp_id as usize;
    let was_evicted = BP_EVER_EVICTED[idx].load(Ordering::Acquire);
    let was_bound = BP_FIRST_BIND_RECORDED[idx].load(Ordering::Acquire);
    if was_evicted {
        RT_READY_WAIT_REBIND_EVICT.fetch_add(1, Ordering::Relaxed);
        RT_READY_WAIT_REBIND.fetch_add(1, Ordering::Relaxed);
        OD_MATERIALIZE_REBIND.fetch_add(1, Ordering::Relaxed);
        if post_anchor {
            OD_MATERIALIZE_REBIND_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
        }
    } else if was_bound {
        RT_READY_WAIT_REBIND.fetch_add(1, Ordering::Relaxed);
        OD_MATERIALIZE_REBIND.fetch_add(1, Ordering::Relaxed);
        if post_anchor {
            OD_MATERIALIZE_REBIND_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        RT_READY_WAIT_FIRST.fetch_add(1, Ordering::Relaxed);
        OD_MATERIALIZE_FIRST.fetch_add(1, Ordering::Relaxed);
    }
    OD_MATERIALIZE_TOTAL.fetch_add(1, Ordering::Relaxed);
    if post_anchor {
        OD_MATERIALIZE_POST_ANCHOR.fetch_add(1, Ordering::Relaxed);
    }
    record_ondemand_mat_latency(wait_us, post_anchor, was_bound || was_evicted);
    let capped = wait_us.min(u32::MAX as u64) as u32;
    let mtx = RT_READY_WAIT_SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(2048)));
    let mut v = mtx.lock();
    if v.len() < OD_LAT_SAMPLE_CAP {
        v.push(capped);
    }
}

#[cold]
#[inline(never)]
fn record_first_bind_eager(bp_id: u32) {
    let idx = bp_id as usize;
    if BP_FIRST_BIND_RECORDED[idx].swap(true, Ordering::AcqRel) {
        return;
    }
    OD_UNIQUE_BOUND.fetch_add(1, Ordering::Relaxed);
    let created_us = BP_CREATED_US[idx].load(Ordering::Acquire);
    if created_us > 0 {
        let gap_us = now_since_epoch_us().saturating_sub(created_us);
        CREATE_TO_BIND_MAX_US.fetch_max(gap_us, Ordering::Relaxed);
        if gap_us < 5_000 {
            CREATE_TO_BIND_ZERO_GAP.fetch_add(1, Ordering::Relaxed);
        }
        let capped = gap_us.min(u32::MAX as u64) as u32;
        let mtx = CREATE_TO_BIND_SAMPLES_US.get_or_init(|| Mutex::new(Vec::with_capacity(4096)));
        let mut v = mtx.lock();
        if v.len() < OD_LAT_SAMPLE_CAP {
            v.push(capped);
        }
    }
    if let Some(rw) = OD_STORE.get() {
        let bp_opt = rw.read().bps.get(idx).and_then(|o| o.as_ref()).cloned();
        if let Some(bp) = bp_opt {
            bp.ever_bound.store(true, Ordering::Release);
            record_hot_pso_key(bp.disk_key);
            if BP_POST_ANCHOR_REG[idx].load(Ordering::Acquire)
                && !matches!(bp.kind, PsoBlueprintKind::Compute { .. })
            {
                record_premat_dyn_key(bp.disk_key);
            }
        }
    }
}

/// Zero-Lost-Wakeup RT P0 escalation and bounded shard-condvar wait (`D1` + `D5`).
/// NEVER compiles or deserializes D3D12 PSOs on the calling render thread (`rt_pso_compile == 0`).
#[cold]
#[inline(never)]
fn wait_or_enqueue_p0_pso(bp_id: u32) -> usize {
    let idx = bp_id as usize;
    if idx == 0 || idx >= MAX_ON_DEMAND_BPS || is_create_bg_stopping() {
        return 0;
    }
    let state = BP_STATE[idx].load(Ordering::Acquire);
    if state == BP_STATE_FAILED {
        return 0;
    }
    let fast = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
    if fast != 0 {
        return fast;
    }
    let Some(sched) = create_bg_scheduler() else {
        return 0;
    };

    let t_wait = Instant::now();
    let _wait_guard = P0WaiterGuard::enter(sched);
    let _ = promote_and_enqueue_p0(sched, bp_id);

    let sh = bp_shard(bp_id);
    let mut guard = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
    let resolved = loop {
        let raw = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
        if raw != 0 {
            break raw;
        }
        let st = BP_STATE[idx].load(Ordering::Acquire);
        if st == BP_STATE_FAILED || is_create_bg_stopping() {
            break 0;
        }
        if st == BP_STATE_IDLE {
            drop(guard);
            let _ = promote_and_enqueue_p0(sched, bp_id);
            guard = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }
        let (g2, _) = sh
            .cvar
            .wait_timeout(guard, Duration::from_millis(100))
            .unwrap_or_else(|e| e.into_inner());
        guard = g2;
    };
    drop(guard);
    drop(_wait_guard);

    let wait_us = t_wait.elapsed().as_micros() as u64;
    let post_anchor = crate::present::world_anchor_reached();
    record_rt_ready_wait_metrics(bp_id, wait_us, post_anchor);
    if resolved != 0 {
        record_first_bind_eager(bp_id);
    }
    resolved
}

/// Strictly invoked AFTER releasing `OD_STORE` lock (`R2-B3` lock order).
/// 1. Checks `PREMAT_BY_DISK_KEY` (leaf lock): if present, claims under `bp.load_lock` with
///    double-check (concurrent P0 win -> lock-outside `retire::enqueue_pso`), publishes via
///    `insert_and_evict_with_state(..., stamp_last_frame = false)`.
/// 2. If `world_anchor_reached() == true`: enqueues into `[P1]` (`R2-B1`: strictly post-anchor!).
///    Routes to `bg_workers` while active, or `urgent_worker.p1_fallback` once `bg_workers` retired.
/// 3. If `world_anchor_reached() == false`: classifies into bounded `[P2-Tier1]` / `[P2-Tier2]`
///    (strictly `allow_cold_compile = false`).
fn on_blueprint_registered_eager(
    bp: &Arc<PsoBlueprint>,
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
    expected_rts0: Option<u32>,
) {
    let idx = bp.bp_id as usize;
    let in_world = crate::present::world_anchor_reached();
    if in_world {
        BP_POST_ANCHOR_REG[idx].store(true, Ordering::Release);
        let kind_str = match &bp.kind {
            PsoBlueprintKind::Compute { .. } => {
                CREATE_BG_POST_ANCHOR_REG_COMP.fetch_add(1, Ordering::Relaxed);
                "comp"
            }
            PsoBlueprintKind::Graphics { is_mesh: true, .. } => {
                CREATE_BG_POST_ANCHOR_REG_MESH.fetch_add(1, Ordering::Relaxed);
                "mesh"
            }
            PsoBlueprintKind::Graphics { is_mesh: false, .. } => {
                CREATE_BG_POST_ANCHOR_REG_GFX.fetch_add(1, Ordering::Relaxed);
                "gfx"
            }
        };
        if !cache_key.is_comp {
            record_premat_dyn_key(cache_key.disk_key);
        }
        let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let mtx = POST_ANCHOR_REG_SAMPLES.get_or_init(|| Mutex::new(Vec::with_capacity(64)));
        let mut v = mtx.lock();
        if v.len() < 64 {
            v.push(PostAnchorRegSample {
                bp_id: bp.bp_id,
                kind: kind_str,
                disk_key: cache_key.disk_key,
                rage_hash,
                tid,
            });
        }
    }

    // 1. Check unified `PreMatCache` (`G6SD0002` + RPF borrow) with exact `rts0_idx` parity —
    //    independent leaf lock, never nested with `OD_STORE` (`G2-B3` + `R2-B3`).
    if !cache_key.is_comp && claim_premat_for_bp(bp, cache_key.disk_key, expected_rts0) {
        return;
    }

    let Some(sched) = create_bg_scheduler() else {
        return;
    };

    // 2. Post-anchor `[P1]` (strictly gated on `world_anchor_reached() == true`, `R2-B1` + `G2-B2`).
    if in_world {
        let _ = enqueue_p1_bg_or_fallback(sched, bp.bp_id);
        return;
    }

    // 3. Pre-anchor bounded `[P2-Tier1]` / `[P2-Tier2]` (strictly `allow_cold_compile = false`).
    enqueue_p2_if_hot_eager(sched, bp, cache_key, rage_hash, cs_payload_bytes);
}

fn on_blueprint_cross_rage_dedup_eager(
    bp: &Arc<PsoBlueprint>,
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
) {
    if crate::present::world_anchor_reached()
        || BP_STATE[bp.bp_id as usize].load(Ordering::Acquire) != BP_STATE_IDLE
    {
        return;
    }
    if let Some(sched) = create_bg_scheduler() {
        enqueue_p2_if_hot_eager(sched, bp, cache_key, rage_hash, cs_payload_bytes);
    }
}

/// Attempts to push `bp_id` into `bg_mtx`'s Tier-1/Tier-2 P2 queue (`G2-B1`).
/// Rejects immediately if `g.retired == true` (cold cache or workers retired) so dead P2 items
/// never accumulate in an unconsumed queue or inflate `CREATE_BG_QUEUED`.
fn try_push_p2_bg(sched: &CreateBgScheduler, bp_id: u32, tier: HotPrewarmTier) -> bool {
    let idx = bp_id as usize;
    if idx == 0 || idx >= MAX_ON_DEMAND_BPS || tier == HotPrewarmTier::None {
        return false;
    }
    if BP_STATE[idx].load(Ordering::Acquire) != BP_STATE_IDLE {
        return false;
    }
    let mut g = sched.bg_mtx.lock().unwrap_or_else(|e| e.into_inner());
    if g.retired {
        return false;
    }
    let q_p2_now = CREATE_BG_QUEUED_P2_T1
        .load(Ordering::Relaxed)
        .saturating_add(CREATE_BG_QUEUED_P2_T2.load(Ordering::Relaxed))
        as usize;
    if q_p2_now >= g.enqueued_cap {
        CREATE_BG_DROP_CAP.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    if tier == HotPrewarmTier::Tier2SeedOrLargeCs {
        let t2_now = CREATE_BG_QUEUED_P2_T2.load(Ordering::Relaxed) as usize;
        if t2_now >= g.tier2_cap {
            CREATE_BG_DROP_CAP.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    if BP_STATE[idx]
        .compare_exchange(
            BP_STATE_IDLE,
            BP_STATE_QUEUED_P2,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    match tier {
        HotPrewarmTier::Tier1LocalOrHeavy => {
            g.p2_t1.push_back(bp_id);
            CREATE_BG_QUEUED_P2_T1.fetch_add(1, Ordering::Relaxed);
        }
        HotPrewarmTier::Tier2SeedOrLargeCs => {
            g.p2_t2.push_back(bp_id);
            CREATE_BG_QUEUED_P2_T2.fetch_add(1, Ordering::Relaxed);
        }
        HotPrewarmTier::None => unreachable!(),
    }
    CREATE_BG_QUEUED.fetch_add(1, Ordering::Relaxed);
    sched.bg_cv.notify_one();
    true
}

fn enqueue_p2_if_hot_eager(
    sched: &CreateBgScheduler,
    bp: &PsoBlueprint,
    cache_key: PsoCacheKey,
    rage_hash: u64,
    cs_payload_bytes: usize,
) {
    if CREATE_BG_WORKERS_STARTED.load(Ordering::Relaxed) == 0 {
        return;
    }
    let tier = classify_create_bg_p2_tier(cache_key, rage_hash, cs_payload_bytes);
    if tier == HotPrewarmTier::None {
        return;
    }
    let _ = try_push_p2_bg(sched, bp.bp_id, tier);
}

fn log_pso_create_bg_summary(reason: &str) {
    if !pso_eager_enabled() {
        return;
    }
    let first_us = CREATE_BG_FIRST_DONE_US.load(Ordering::Relaxed);
    let last_us = CREATE_BG_LAST_DONE_US.load(Ordering::Relaxed);
    let active_span_ms = last_us.saturating_sub(first_us) as f64 / 1000.0;
    let drained = CREATE_BG_SCHED
        .get()
        .and_then(|o| o.as_ref())
        .map_or_else(
            || BG_PSO_BUILDING_ACTIVE.load(Ordering::Acquire) == 0,
            |s| is_create_bg_drained(s),
        );

    let rt_cnt = FG_FRESH_GFX_CALLS
        .load(Ordering::Relaxed)
        .saturating_add(FG_FRESH_MESH_CALLS.load(Ordering::Relaxed))
        .saturating_add(FG_FRESH_COMP_CALLS.load(Ordering::Relaxed))
        .saturating_add(FG_DISK_HIT_CALLS.load(Ordering::Relaxed));
    let rt_us = FG_FRESH_GFX_US
        .load(Ordering::Relaxed)
        .saturating_add(FG_FRESH_MESH_US.load(Ordering::Relaxed))
        .saturating_add(FG_FRESH_COMP_US.load(Ordering::Relaxed))
        .saturating_add(FG_DISK_HIT_US.load(Ordering::Relaxed));

    let (_wn, w_p50, w_p95, _w_p99, _w_smax) = compute_percentiles_us(&RT_READY_WAIT_SAMPLES);
    let (c2b_n, c2b_p50_us, c2b_p95_us, _c2b_p99, _c2b_smax) =
        compute_percentiles_us(&CREATE_TO_BIND_SAMPLES_US);
    let premat_live = PREMAT_BY_DISK_KEY
        .get()
        .and_then(|m| m.try_lock_for(Duration::from_millis(50)))
        .map_or(0usize, |g| g.len());

    safety::log_line(&format!(
        "PSO_CREATE_BG_SUMMARY[{reason}]: bg_inst=(gfx={}/{:.1}ms, mesh={}/{:.1}ms, comp={}/{:.1}ms, p0={}, p1={}, p2_t1={}, p2_t2={}, premat={}/{}/{}(rts0_mm={},skip_sh={},rpf={}/{}/{}), disk_hit={}, cold={}, fail={}, miss_skip={}, active_span_ms={active_span_ms:.1}, drained={drained}) | rt_pso_compile=(cnt={rt_cnt}, ms={:.2}) | internal_helper_pso=(post_anchor={}, total={}) | rt_ready_wait=(total={}/{:.2}ms, pre={}/{:.2}ms, post={}/{:.2}ms, first={}, rebind={}, p50_us={w_p50}, p95_us={w_p95}, max_us={}, post_max_us={}) | create_to_bind_ms=(n={c2b_n}, zero_gap_n={}, p50={:.2}, p95={:.2}, max={:.2}) | lru=(live={}, peak={}, cap_eff={}, evicts={}, pre_anchor_pins={}, deferred_hot={}, rebind_after_evict={}) | sched=(p2_yield_p0={}, ram_pauses={}, drop_cap={}, in3d_serialize_deferred={}, bg_workers_active={}, urgent_active={}, reg_overflow={}, post_anchor_reg={}/{}/{})",
        CREATE_BG_GFX_CNT.load(Ordering::Relaxed),
        CREATE_BG_GFX_US.load(Ordering::Relaxed) as f64 / 1000.0,
        CREATE_BG_MESH_CNT.load(Ordering::Relaxed),
        CREATE_BG_MESH_US.load(Ordering::Relaxed) as f64 / 1000.0,
        CREATE_BG_COMP_CNT.load(Ordering::Relaxed),
        CREATE_BG_COMP_US.load(Ordering::Relaxed) as f64 / 1000.0,
        CREATE_BG_P0_BUILT.load(Ordering::Relaxed),
        CREATE_BG_P1_BUILT.load(Ordering::Relaxed),
        CREATE_BG_P2_T1_BUILT.load(Ordering::Relaxed),
        CREATE_BG_P2_T2_BUILT.load(Ordering::Relaxed),
        PREMAT_BUILT.load(Ordering::Relaxed),
        PREMAT_CLAIMED.load(Ordering::Relaxed),
        premat_live as u64 + PREMAT_UNCLAIMED_RETIRED.load(Ordering::Relaxed),
        PREMAT_RTS0_MISMATCH.load(Ordering::Relaxed),
        PREMAT_SKIP_SH.load(Ordering::Relaxed),
        PREMAT_RPF_BORROW_PSOS.load(Ordering::Relaxed),
        PREMAT_RPF_BORROW_STAGES.load(Ordering::Relaxed),
        PREMAT_RPF_FAIL.load(Ordering::Relaxed),
        CREATE_BG_DISK_HIT.load(Ordering::Relaxed),
        CREATE_BG_COLD_OK.load(Ordering::Relaxed),
        CREATE_BG_FAIL.load(Ordering::Relaxed),
        CREATE_BG_P2_MISS_SKIP.load(Ordering::Relaxed),
        rt_us as f64 / 1000.0,
        INTERNAL_HELPER_PSO_POST_ANCHOR.load(Ordering::Relaxed),
        INTERNAL_HELPER_PSO_TOTAL.load(Ordering::Relaxed),
        RT_READY_WAIT_TOTAL_CNT.load(Ordering::Relaxed),
        RT_READY_WAIT_TOTAL_US.load(Ordering::Relaxed) as f64 / 1000.0,
        RT_READY_WAIT_PRE_CNT.load(Ordering::Relaxed),
        RT_READY_WAIT_PRE_US.load(Ordering::Relaxed) as f64 / 1000.0,
        RT_READY_WAIT_POST_CNT.load(Ordering::Relaxed),
        RT_READY_WAIT_POST_US.load(Ordering::Relaxed) as f64 / 1000.0,
        RT_READY_WAIT_FIRST.load(Ordering::Relaxed),
        RT_READY_WAIT_REBIND.load(Ordering::Relaxed),
        RT_READY_WAIT_MAX_US.load(Ordering::Relaxed),
        RT_READY_WAIT_POST_MAX_US.load(Ordering::Relaxed),
        CREATE_TO_BIND_ZERO_GAP.load(Ordering::Relaxed),
        c2b_p50_us as f64 / 1000.0,
        c2b_p95_us as f64 / 1000.0,
        CREATE_TO_BIND_MAX_US.load(Ordering::Relaxed) as f64 / 1000.0,
        OD_LRU_LIVE.load(Ordering::Relaxed),
        OD_LRU_PEAK_LIVE.load(Ordering::Relaxed),
        effective_pso_lru_cap(),
        OD_LRU_EVICTS.load(Ordering::Relaxed),
        CREATE_BG_PRE_ANCHOR_PINS.load(Ordering::Relaxed),
        OD_LRU_EVICT_DEFERRED_HOT.load(Ordering::Relaxed),
        RT_READY_WAIT_REBIND_EVICT.load(Ordering::Relaxed),
        CREATE_BG_P2_YIELD_P0.load(Ordering::Relaxed),
        CREATE_BG_RAM_PAUSES.load(Ordering::Relaxed),
        CREATE_BG_DROP_CAP.load(Ordering::Relaxed),
        IN3D_PLIB_SERIALIZE_DEFERRED.load(Ordering::Relaxed),
        CREATE_BG_WORKERS_ACTIVE.load(Ordering::Acquire),
        URGENT_WORKER_ACTIVE.load(Ordering::Acquire),
        OD_REG_OVERFLOW.load(Ordering::Relaxed),
        CREATE_BG_POST_ANCHOR_REG_GFX.load(Ordering::Relaxed),
        CREATE_BG_POST_ANCHOR_REG_MESH.load(Ordering::Relaxed),
        CREATE_BG_POST_ANCHOR_REG_COMP.load(Ordering::Relaxed),
    ));

    if reason != "WORLD_ANCHOR" {
        if let Some(mtx) = POST_ANCHOR_REG_SAMPLES.get() {
            if let Some(v) = mtx.try_lock_for(Duration::from_millis(50)) {
                if !v.is_empty() {
                    let parts: Vec<String> = v
                        .iter()
                        .map(|s| {
                            format!(
                                "{}:bp={}@{}@{:#x}@tid={}",
                                s.kind,
                                s.bp_id,
                                hex16(&s.disk_key),
                                s.rage_hash,
                                s.tid
                            )
                        })
                        .collect();
                    safety::log_line(&format!(
                        "PSO_CREATE_BG_POST_ANCHOR_DYN_KEYS[{reason}]: count={} keys=[{}]",
                        v.len(),
                        parts.join(",")
                    ));
                }
            }
        }
    }
}

pub(crate) fn extract_input_elems(ptr: *const u8, cnt: u32) -> Vec<HotInputElem> {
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
            if pso_eager_enabled() {
                on_blueprint_cross_rage_dedup_eager(&bp, cache_key, key_u64, 0);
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
        if pso_eager_enabled() {
            let expected_rts0 = decode_rts0_tag(rts0_idx_tagged, g6pr_store().view.num_rts0);
            BP_CREATED_US[bp_id as usize].store(now_since_epoch_us(), Ordering::Release);
            on_blueprint_registered_eager(&bp, cache_key, key_u64, 0, expected_rts0);
        }
    } else {
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if pso_eager_enabled() {
                on_blueprint_cross_rage_dedup_eager(&bp, cache_key, key_u64, 0);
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
            if pso_eager_enabled() {
                on_blueprint_cross_rage_dedup_eager(&bp, cache_key, key_u64, cs_bytes.len());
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
        if pso_eager_enabled() {
            BP_CREATED_US[bp_id as usize].store(now_since_epoch_us(), Ordering::Release);
            on_blueprint_registered_eager(&bp, cache_key, key_u64, cs_bytes.len(), None);
        }
    } else {
        OD_REGISTERED_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
        TOTAL_PSO_RAM_HITS.fetch_add(1, Ordering::Relaxed);
        if bp.first_rage_hash != 0 && key_u64 != 0 && bp.first_rage_hash != key_u64 {
            DISK_KEY_CROSS_RAGE_DEDUP_HITS.fetch_add(1, Ordering::Relaxed);
            if pso_eager_enabled() {
                on_blueprint_cross_rage_dedup_eager(&bp, cache_key, key_u64, cs_bytes.len());
            }
        }
    }
    Some(encode_pso_handle(bp_id))
}

fn rehydrate_bp_gfx_stream_vec(
    buf: &mut Vec<u8>,
    zeroed_stream: &[u8],
    rs_ptr_off: u16,
    rs_raw: usize,
    stages: &[(u16, Vec<u8>)],
    layout_ptr_off: u16,
    layout: Option<&HotDescRuntimeLayout>,
) -> bool {
    buf.resize(zeroed_stream.len(), 0);
    rehydrate_bp_gfx_stream_into(
        buf.as_mut_slice(),
        zeroed_stream,
        rs_ptr_off,
        rs_raw,
        stages,
        layout_ptr_off,
        layout,
    )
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

/// Direct bind-time materialization used ONLY when emergency rollback `GTA6_PSO_EAGER=0` is set.
#[cold]
#[inline(never)]
fn materialize_bp_pso(bp_id: u32) -> usize {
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

    let _fg_guard = FgPlibLoadGuard::enter();
    let mut victims: Vec<ID3D12PipelineState> = Vec::new();
    let result_raw = {
        let _load_guard = bp.load_lock.lock();
        let existing = LIVE_PSO_RAW[bp_id as usize].load(Ordering::Acquire);
        if existing != 0 {
            return existing;
        }
        if bp.failed.load(Ordering::Acquire) || safety::is_submission_frozen() {
            return 0;
        }
        let (pso_opt, us, was_cold) = load_or_create_bp_pso(&bp, true);
        let Some(pso) = pso_opt else {
            bp.failed.store(true, Ordering::Release);
            OD_MATERIALIZE_FAIL.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        let post_anchor = crate::present::world_anchor_reached();
        let was_bound = bp.ever_bound.swap(true, Ordering::AcqRel);
        record_ondemand_mat_latency(us, post_anchor, was_bound);
        log_fg_mat_diag(&bp, us, post_anchor, was_cold);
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
        let raw = pso.as_raw() as usize;
        let cur_f = (crate::present::current_frame() as u32).max(1);
        let cap = effective_pso_lru_cap();
        {
            let mut lru = pso_lru().lock();
            lru.insert_and_evict(
                bp.bp_id,
                pso,
                cur_f,
                true,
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

#[inline(always)]
unsafe fn invoke_cl_set_pso(cl_raw: *mut c_void, pso_raw: *mut c_void) {
    unsafe {
        let vtbl = *(cl_raw as *const *const ID3D12GraphicsCommandList_Vtbl);
        ((*vtbl).SetPipelineState)(cl_raw, pso_raw);
    }
}

#[inline]
fn stamp_bp_last_frame_1based(bp_id: u32, cur_frame: u32) -> u32 {
    let stamp = cur_frame.max(1);
    let idx = bp_id as usize;
    if LIVE_PSO_LAST_FRAME[idx].load(Ordering::Relaxed) != stamp {
        LIVE_PSO_LAST_FRAME[idx].store(stamp, Ordering::Release);
    }
    stamp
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
    // `C1`: 1-based frame stamp (`cur_f.max(1)`) keeps bound PSOs strictly distinct from the
    // `0` ("never bound") sentinel even before the first `Present` (`PRESENT_FRAME_COUNT == 0`).
    let _ = stamp_bp_last_frame_1based(bp_id, crate::present::current_frame() as u32);
    let live = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
    let target = if live != 0 {
        if pso_eager_enabled() && !BP_FIRST_BIND_RECORDED[idx].load(Ordering::Relaxed) {
            record_first_bind_eager(bp_id);
        }
        live
    } else {
        if safety::is_submission_frozen() {
            return;
        }
        let m = if pso_eager_enabled() {
            wait_or_enqueue_p0_pso(bp_id)
        } else {
            materialize_bp_pso(bp_id)
        };
        if m == 0 {
            return;
        }
        // `C1`: Re-stamp 1-based frame strictly after slow-path materialization/wait and before
        // `SetPipelineState` so any PSO bound onto a GPU command list is guaranteed `last_f >= 1`.
        let post_stamp = (crate::present::current_frame() as u32).max(1);
        LIVE_PSO_LAST_FRAME[idx].store(post_stamp, Ordering::Release);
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
        "PSO_ONDEMAND_SUMMARY[{reason}]: enabled=1 cap={} | reg=(unique={}, calls={}, dedup={}, gfx={}, mesh={}, comp={}, eager_fallback={}) | bp_ram={bp_ram_mb:.2}MiB(sh={sh_mb:.2}M[raw={sh_raw_mb:.2}M]/{sh_cnt}, stream={st_mb:.2}M, lay={lay_mb:.2}M/{lay_cnt}) | prewarm_n={prewarm_n} prewarm_ms={prewarm_ms:.1} prewarm_bytes={prewarm_bytes}(skip_live={},miss_skip={}) premat=(built={},claimed={},live={},rts0_mm={}) | bound=(unique={}, set_calls_ledger={}, raw_passthru={}) | lru=(live={}, peak={}, evicts={}, deferred_hot={}) | mat=(total={mat_tot}, first={}, rebind={}, disk_hit={}, cold_miss={}, fail={}, sum={mat_sum_ms:.1}ms, post_anchor={post_tot}[rebind={},sum={post_sum_ms:.1}ms]) | lat_all_us=(n={all_n},p50={all_p50},p95={all_p95},p99={all_p99},max={},sample_max={all_max},hist={}) | lat_post_us=(n={post_n},p50={post_p50},p95={post_p95},p99={post_p99},max={},sample_max={post_max},hist={}) | lat_rebind_us=(n={reb_n},p50={reb_p50},p95={reb_p95},p99={reb_p99},max={},sample_max={reb_max},hist={})",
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
        PREMAT_BUILT.load(Ordering::Relaxed),
        PREMAT_CLAIMED.load(Ordering::Relaxed),
        PREMAT_LIVE.load(Ordering::Relaxed),
        PREMAT_RTS0_MISMATCH.load(Ordering::Relaxed),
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
        if pso_eager_enabled() {
            // `D5` #5 + `R2-M1` #2: fail-closed off-RT via `urgent_worker` + `UNREG_OVERFLOW_PSOS`.
            OD_REG_OVERFLOW.fetch_add(1, Ordering::Relaxed);
            return compile_unregistered_gfx_via_urgent(disk_key, rts0_idx_tagged, bytes, out_pso);
        }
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
            Some(_) => {
                RTS0_PROP_GFX_OK.fetch_add(1, Ordering::Relaxed);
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
        if pso_eager_enabled() {
            // `D5` #5 + `R2-M1` #2: fail-closed off-RT via `urgent_worker` + `UNREG_OVERFLOW_PSOS`.
            OD_REG_OVERFLOW.fetch_add(1, Ordering::Relaxed);
            return compile_unregistered_comp_via_urgent(
                disk_key,
                rts0_idx_tagged,
                d,
                cs_bytes,
                out_pso,
            );
        }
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
            Some(_) => {
                RTS0_PROP_COMP_OK.fetch_add(1, Ordering::Relaxed);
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

        // Verify real LoadComputePipeline reload from serialized PipelineLibrary cache.
        let serialized_plib = {
            let _wl = st.plib_lock.write();
            let sz = unsafe { st.lib.GetSerializedSize() };
            let mut b = vec![0u8; sz];
            unsafe { st.lib.Serialize(&mut b) }.expect("Serialize");
            b
        };
        let lib2: ID3D12PipelineLibrary1 =
            unsafe { dev1.CreatePipelineLibrary(&serialized_plib) }.expect("reload plib");
        {
            let cs_slice = TEST_CS_DXIL;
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

        // Verify direct `(rts0_idx, slot6)` tag encoding/decoding (zero RS reverse lookup).
        assert_eq!(decode_rts0_tag(encode_rts0_tag(0, 0xFF), 557), Some(0));
        assert_eq!(decode_rts0_slot6(encode_rts0_tag(0, 0xFF)), 0xFF);
        assert_eq!(decode_rts0_tag(encode_rts0_tag(556, 244), 557), Some(556));
        assert_eq!(decode_rts0_slot6(encode_rts0_tag(556, 244)), 244);
        assert_eq!(decode_rts0_tag(encode_rts0_tag(557, 0xFF), 557), None);
        assert_eq!(decode_rts0_tag(0, 557), None);
        assert_eq!(decode_rts0_slot6(0), 0xFF);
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
            lru.insert_and_evict(base_id + i, make_pso(), 10, true, 3, 8, 32, &mut victims);
        }
        assert_eq!(lru.entries.len(), 3);
        assert!(victims.is_empty());

        // Insert 4th PSO on frame 15 (age of existing = 5 < 8) -> protected by recency guard!
        lru.insert_and_evict(base_id + 3, make_pso(), 15, true, 3, 8, 32, &mut victims);
        assert_eq!(lru.entries.len(), 4);
        assert!(victims.is_empty());

        // Touch bp 0 and bp 1 on frame 20 so only bp 2 is cold (age = 10 >= 8)
        LIVE_PSO_LAST_FRAME[base_id as usize].store(20, Ordering::Release);
        LIVE_PSO_LAST_FRAME[(base_id + 1) as usize].store(20, Ordering::Release);
        LIVE_PSO_LAST_FRAME[(base_id + 3) as usize].store(20, Ordering::Release);
        lru.insert_and_evict(base_id + 4, make_pso(), 20, true, 3, 8, 32, &mut victims);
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
    fn test_bg_prewarm_concurrent_with_fg_no_double_create_and_zero_leak() {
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
                    .insert_and_evict(st.bp_id, pso, 10, !is_prewarm, 64, 8, 32, &mut victims);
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
    fn create_bg_cap_and_tier2_headroom_and_eager_default_invariants() {
        // Step 3: GTA6_PSO_EAGER defaults ON (true), explicit 0/false/off rolls back,
        // and --prewarm-pso mode always forces false.
        assert!(parse_pso_eager_env(None, false));
        assert!(parse_pso_eager_env(Some("1"), false));
        assert!(parse_pso_eager_env(Some("true"), false));
        assert!(!parse_pso_eager_env(Some("0"), false));
        assert!(!parse_pso_eager_env(Some("false"), false));
        assert!(!parse_pso_eager_env(Some("OFF"), false));
        assert!(!parse_pso_eager_env(None, true));
        assert!(!parse_pso_eager_env(Some("1"), true));

        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(resolve_hot_prewarm_cap(4096, 20 * gib), 3584);
        assert_eq!(resolve_hot_prewarm_cap(4096, 6 * gib), 2560);
        assert_eq!(resolve_hot_prewarm_cap(2048, 20 * gib), 1536);
        // Tier-2 cap reserves exact headroom for Tier-1 local keys without wasting empty
        // slots on clean Session 1 (tier1_expected == 0).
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

    /// `C1` UAF-closure unit test:
    /// 1. Background P2 `insert_and_evict(..., stamp_last_frame=false)` racing with RT `cl_set_pso`
    ///    at frame 0 (`PRESENT_FRAME_COUNT == 0` -> 1-based `stamp == 1`) NEVER clobbers
    ///    `LIVE_PSO_LAST_FRAME[bp_id]` to `0`; slow-path post-materialize restamp also keeps
    ///    `last_f == cur_f.max(1) != 0`.
    /// 2. `is_pso_lru_cand_cold` distinguishes bound (`last_f == 1`) from unbound (`last_f == 0`)
    ///    even at `cur_f == 0` under High pressure (`pre_anchor_pin_unbound == false`), while
    ///    pinning unbound entries pre-anchor (`pre_anchor_pin_unbound == true`).
    /// 3. Forced-exit `drain_od_lru_for_exit("WATCHDOG_MAX_SECONDS", ...)` (exact 1b path of
    ///    `release_native_pipeline_caches_on_exit`) keeps active bound PSOs (`last_f != 0 && age < 8`),
    ///    releases unbound `last_f == 0` PSOs even at `cur_f == 0`, releases aged bound PSOs (`age >= 8`),
    ///    and `WM_DESTROY` releases ALL PSOs with 0 D3D12 RLDO leaks.
    #[test]
    fn c1_p2_insert_preserves_concurrent_rt_stamp_frame0_and_exit_retention_zero_leak() {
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

        let make_pso = |dev: &ID3D12Device, rs: &ID3D12RootSignature| -> ID3D12PipelineState {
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

        // Dedicated high bp_id slots disjoint from other tests.
        let bp_race = (MAX_ON_DEMAND_BPS - 48) as u32;
        let bp_unbound = (MAX_ON_DEMAND_BPS - 47) as u32;
        let bp_aged = (MAX_ON_DEMAND_BPS - 46) as u32;
        for id in [bp_race, bp_unbound, bp_aged] {
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            LIVE_PSO_LAST_FRAME[id as usize].store(0, Ordering::Release);
        }

        struct C1RaceCtx {
            dev: ID3D12Device,
            rs: ID3D12RootSignature,
            load_lock: Mutex<()>,
            lru: Mutex<PsoLruCache>,
            bp_race: u32,
        }
        unsafe impl Send for C1RaceCtx {}
        unsafe impl Sync for C1RaceCtx {}

        let ctx = Arc::new(C1RaceCtx {
            dev: dev.clone(),
            rs: rs.clone(),
            load_lock: Mutex::new(()),
            lru: Mutex::new(PsoLruCache::new(16)),
            bp_race,
        });

        // Deterministic concurrency interleaving at `cur_f == 0` (before first Present):
        // Step 1: P2 worker acquires `load_lock` first, then signals `p2_holds_lock`.
        // Step 2: RT stamps `LIVE_PSO_LAST_FRAME[bp_race] = 0u32.max(1) == 1`, observes
        //         `LIVE_PSO_RAW == 0`, signals `rt_stamped_and_waiting`, and blocks on `load_lock`.
        // Step 3: P2 inserts PSO with `stamp_last_frame = false` (MUST NOT write `0`!) and unlocks.
        // Step 4: RT wakes from `load_lock`, sees `LIVE_PSO_RAW != 0`, asserts `last_f == 1` even
        //         BEFORE its post-materialize restamp, then performs the slow-path restamp.
        let p2_holds_lock = Arc::new(std::sync::Barrier::new(2));
        let rt_stamped_and_waiting = Arc::new(std::sync::Barrier::new(2));

        let ctx_p2 = Arc::clone(&ctx);
        let b1 = Arc::clone(&p2_holds_lock);
        let b2 = Arc::clone(&rt_stamped_and_waiting);
        let p2_handle = std::thread::spawn(move || {
            let _lg = ctx_p2.load_lock.lock();
            b1.wait();
            // Wait until RT has stamped 1-based frame `1` and observed `LIVE_PSO_RAW == 0`.
            b2.wait();
            let pso = make_pso(&ctx_p2.dev, &ctx_p2.rs);
            let mut victims = Vec::new();
            ctx_p2.lru.lock().insert_and_evict(
                ctx_p2.bp_race,
                pso,
                0,
                /* stamp_last_frame = */ false,
                16,
                PSO_LRU_MIN_AGE_FRAMES,
                32,
                &mut victims,
            );
            assert!(victims.is_empty());
        });

        p2_holds_lock.wait();
        let pre_stamp = stamp_bp_last_frame_1based(bp_race, 0);
        assert_eq!(pre_stamp, 1, "frame 0 must map to 1-based stamp 1");
        assert_eq!(LIVE_PSO_RAW[bp_race as usize].load(Ordering::Acquire), 0);
        rt_stamped_and_waiting.wait();

        // RT enters slow path (blocking on `load_lock` until P2 finishes `insert_and_evict`).
        let resolved_raw = {
            let _lg = ctx.load_lock.lock();
            LIVE_PSO_RAW[bp_race as usize].load(Ordering::Acquire)
        };
        assert_ne!(resolved_raw, 0, "P2 must have published LIVE_PSO_RAW");
        assert_eq!(
            LIVE_PSO_LAST_FRAME[bp_race as usize].load(Ordering::Acquire),
            1,
            "P2 insert_and_evict(stamp_last_frame=false) MUST NOT clobber RT's 1-based stamp to 0"
        );
        // Slow-path post-materialize restamp strictly before `invoke_cl_set_pso`:
        let post_stamp = 0u32.max(1);
        LIVE_PSO_LAST_FRAME[bp_race as usize].store(post_stamp, Ordering::Release);
        assert_eq!(LIVE_PSO_LAST_FRAME[bp_race as usize].load(Ordering::Acquire), 1);
        p2_handle.join().unwrap();

        // Insert a second PSO strictly via P2 (`stamp_last_frame = false`) with NO RT access.
        {
            let mut victims = Vec::new();
            ctx.lru.lock().insert_and_evict(
                bp_unbound,
                make_pso(&dev, &rs),
                0,
                false,
                16,
                PSO_LRU_MIN_AGE_FRAMES,
                32,
                &mut victims,
            );
            assert!(victims.is_empty());
        }
        assert_eq!(
            LIVE_PSO_LAST_FRAME[bp_unbound as usize].load(Ordering::Acquire),
            0,
            "never-bound P2 entry must remain at sentinel 0"
        );

        // Verify `is_pso_lru_cand_cold` 1-based frame & sentinel rules:
        // - `bp_race` (bound at frame 0 -> last_f=1) is NEVER cold at cur_f=0 even under High pressure.
        assert!(!is_pso_lru_cand_cold(None, bp_race, 0, 1, PSO_LRU_MIN_AGE_FRAMES, false));
        assert!(!is_pso_lru_cand_cold(None, bp_race, 8, 1, PSO_LRU_MIN_AGE_FRAMES, false));
        assert!(is_pso_lru_cand_cold(None, bp_race, 9, 1, PSO_LRU_MIN_AGE_FRAMES, false));
        // - `bp_unbound` (last_f=0) is pinned pre-anchor (`true`), immediately cold post-anchor/High (`false`).
        assert!(!is_pso_lru_cand_cold(None, bp_unbound, 0, 0, PSO_LRU_MIN_AGE_FRAMES, true));
        assert!(is_pso_lru_cand_cold(None, bp_unbound, 0, 0, PSO_LRU_MIN_AGE_FRAMES, false));

        // Verify forced-exit `release_native_pipeline_caches_on_exit` LRU drain (`WATCHDOG_MAX_SECONDS`)
        // at `cur_f == 0`: keeps `bp_race` (`last_f == 1 != 0`), releases `bp_unbound` (`last_f == 0`).
        {
            let mut lru = ctx.lru.lock();
            let (rel, d0, kept) = drain_od_lru_for_exit(&mut lru, "WATCHDOG_MAX_SECONDS", 0);
            assert_eq!(kept, 1, "active bound PSO at frame 0 must be retained on forced exit");
            assert_eq!(rel, 1, "never-bound P2 PSO must be released even at frame 0");
            assert_eq!(d0, 1);
            assert_eq!(lru.entries.len(), 1);
            assert_eq!(lru.entries[0].bp_id, bp_race);
            assert_ne!(LIVE_PSO_RAW[bp_race as usize].load(Ordering::Acquire), 0);
            assert_eq!(LIVE_PSO_RAW[bp_unbound as usize].load(Ordering::Acquire), 0);

            // Also verify normal multi-frame retention boundary (`last_f = 50`: kept at 57, released at 58).
            let mut victims = Vec::new();
            lru.insert_and_evict(
                bp_aged,
                make_pso(&dev, &rs),
                50,
                true,
                16,
                PSO_LRU_MIN_AGE_FRAMES,
                32,
                &mut victims,
            );
            assert!(victims.is_empty());
            LIVE_PSO_LAST_FRAME[bp_race as usize].store(55, Ordering::Release);
            let (rel2, _, kept2) = drain_od_lru_for_exit(&mut lru, "WATCHDOG_MAX_SECONDS", 58);
            assert_eq!(rel2, 1, "aged bound PSO (58 - 50 == 8 >= 8) must be released");
            assert_eq!(kept2, 1, "recent bound PSO (58 - 55 == 3 < 8) must be kept");
            assert_eq!(LIVE_PSO_RAW[bp_aged as usize].load(Ordering::Acquire), 0);
            assert_ne!(LIVE_PSO_RAW[bp_race as usize].load(Ordering::Acquire), 0);

            // Clean `WM_DESTROY` releases ALL remaining PSOs regardless of `last_f`.
            let (rel3, d0_3, kept3) = drain_od_lru_for_exit(&mut lru, "WM_DESTROY", 58);
            assert_eq!(kept3, 0);
            assert_eq!(rel3, 1);
            assert_eq!(d0_3, 1);
            assert!(lru.entries.is_empty());
            assert_eq!(LIVE_PSO_RAW[bp_race as usize].load(Ordering::Acquire), 0);
        }

        drop(ctx);
        drop(rs);
        drop(dev);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    /// `C2` Option A binary format compatibility test:
    /// 1. `G6HK0002` retains strictly fixed `16 + N*16` bytes with zero per-key flag bits;
    /// `C2` Option A sidecar layout + unified `pso_hot_seed_descs` path invariant:
    #[test]
    fn c2_g6hk0002_fixed_layout_unchanged_and_g6sd0002_path_invariants() {
        let g6pr_fp = 0x794b_393b_46a7_36f9u64;
        let mut dyn_keys = Vec::with_capacity(MAX_PREMAT_ENTRIES + 8);
        for i in 0u32..(MAX_PREMAT_ENTRIES as u32 + 8) {
            let mut k = [0u8; 16];
            k[0..4].copy_from_slice(&i.to_le_bytes());
            k[15] = 0xD1;
            dyn_keys.push(k);
        }
        let sidecar_bytes = encode_premat_dyn_keys_bytes(g6pr_fp, &dyn_keys);
        assert_eq!(&sidecar_bytes[0..8], HOT_KEYS_V2_MAGIC);
        assert_eq!(
            sidecar_bytes.len(),
            16 + MAX_PREMAT_ENTRIES * 16,
            "G6HK0002 sidecar must keep strictly fixed 16B/key layout capped at 64"
        );
        let (parsed_dyn, st_dyn) = parse_premat_dyn_keys_bytes(&sidecar_bytes, g6pr_fp);
        assert_eq!(st_dyn, HotKeysLoadStatus::LoadedV2);
        assert_eq!(parsed_dyn.len(), MAX_PREMAT_ENTRIES);
        assert_eq!(parsed_dyn[0], dyn_keys[8]);
        assert_eq!(*parsed_dyn.last().unwrap(), *dyn_keys.last().unwrap());

        let p_hot = pso_hot_keys_path_for(false, 64);
        let p_dyn = pso_premat_dyn_keys_path_for(false, 64);
        let p_descs = pso_hot_seed_descs_path_for(false, 64);
        assert_ne!(p_hot, p_dyn);
        assert_ne!(p_dyn, p_descs);
        assert!(p_dyn.file_name().unwrap().to_str().unwrap().contains("pso_premat_dyn_keys_w64_v6.bin"));
        assert!(p_descs.file_name().unwrap().to_str().unwrap().contains("pso_hot_seed_descs_w64_v6.bin"));
    }

    /// `R3-N1` worker `CAS(Queued* -> Building)` vs `PreMatCache` race test:
    /// When a worker flips `bp_state` to `BP_STATE_BUILDING` before acquiring `bp.load_lock`,
    /// and `PreMatCache` wins `bp.load_lock` first (publishing `LIVE_PSO_RAW != 0` & `BP_STATE_READY`),
    /// the worker's double-check inside `bp.load_lock` MUST return `false` WITHOUT overwriting `bp_state`.
    #[test]
    fn r3_n1_worker_double_check_under_load_lock_preserves_premat_ready_state() {
        let bp_state = Arc::new(AtomicU8::new(BP_STATE_QUEUED_P2));
        let live_raw = Arc::new(AtomicUsize::new(0));
        let load_lock = Arc::new(Mutex::new(()));
        let build_calls = Arc::new(AtomicU64::new(0));

        let premat_holds_lock = Arc::new(std::sync::Barrier::new(2));
        let worker_cas_done = Arc::new(std::sync::Barrier::new(2));

        let st_pm = Arc::clone(&bp_state);
        let raw_pm = Arc::clone(&live_raw);
        let lk_pm = Arc::clone(&load_lock);
        let b1 = Arc::clone(&premat_holds_lock);
        let b2 = Arc::clone(&worker_cas_done);

        // Simulated `register` / `PreMatCache` claim thread wins `bp.load_lock` first.
        let premat_thr = std::thread::spawn(move || {
            let _lg = lk_pm.lock();
            b1.wait();
            // Wait until the worker has already performed `CAS(QueuedP2 -> Building)` outside the lock.
            b2.wait();
            assert_eq!(st_pm.load(Ordering::Acquire), BP_STATE_BUILDING);
            assert_eq!(raw_pm.load(Ordering::Acquire), 0);
            raw_pm.store(0xDEAD_BEEFusize, Ordering::Release);
            st_pm.store(BP_STATE_READY, Ordering::Release);
        });

        // Worker dequeues and performs `CAS(QueuedP2 -> Building)` BEFORE acquiring `load_lock`.
        premat_holds_lock.wait();
        assert_eq!(
            bp_state.compare_exchange(
                BP_STATE_QUEUED_P2,
                BP_STATE_BUILDING,
                Ordering::AcqRel,
                Ordering::Acquire,
            ),
            Ok(BP_STATE_QUEUED_P2)
        );
        worker_cas_done.wait();

        // Worker now acquires `bp.load_lock` and runs the `R3-N1` double-check.
        {
            let _lg = load_lock.lock();
            let live = live_raw.load(Ordering::Acquire);
            if worker_confirm_build_under_load_lock(&bp_state, live) {
                build_calls.fetch_add(1, Ordering::Relaxed);
            }
        }
        premat_thr.join().unwrap();

        assert_eq!(
            build_calls.load(Ordering::Relaxed),
            0,
            "worker must skip building when LIVE_PSO_RAW is already populated"
        );
        assert_eq!(
            bp_state.load(Ordering::Acquire),
            BP_STATE_READY,
            "R3-N1: worker must NOT clobber BP_STATE_READY published by PreMatCache"
        );

        // Conversely, if `live_raw == 0` under `load_lock` (e.g. after concurrent eviction returned
        // state to Idle before worker entered lock), worker ensures `BP_STATE_BUILDING` and proceeds.
        live_raw.store(0, Ordering::Release);
        bp_state.store(BP_STATE_IDLE, Ordering::Release);
        let _lg = load_lock.lock();
        assert!(worker_confirm_build_under_load_lock(
            &bp_state,
            live_raw.load(Ordering::Acquire)
        ));
        assert_eq!(bp_state.load(Ordering::Acquire), BP_STATE_BUILDING);
    }

    /// Audit Notes 1 & 2 unit tests:
    /// Gate 1 audit note #1: both `build_runtime_layout_from_elems_checked` and
    /// `build_runtime_layout_from_captured_checked` safely reject embedded NUL bytes without panic.
    #[test]
    fn gate2_audit_notes_cstring_nul_checked_layout_rejected() {
        let valid_elems = vec![HotInputElem {
            semantic_name: b"POSITION".to_vec(),
            semantic_index: 0,
            format: 6,
            input_slot: 0,
            aligned_byte_offset: 0,
            input_slot_class: 0,
            instance_data_step_rate: 0,
        }];
        let ok_layout = build_runtime_layout_from_elems_checked(&valid_elems);
        assert!(ok_layout.is_some());
        assert_eq!(ok_layout.unwrap().descs.len(), 1);

        let nul_elems = vec![HotInputElem {
            semantic_name: b"POS\0BAD".to_vec(),
            semantic_index: 0,
            format: 6,
            input_slot: 0,
            aligned_byte_offset: 0,
            input_slot_class: 0,
            instance_data_step_rate: 0,
        }];
        assert!(
            build_runtime_layout_from_elems_checked(&nul_elems).is_none(),
            "embedded NUL in HotInputElem semantic_name must fail gracefully with None"
        );

        let valid_cap = vec![pso_stream_key::CapturedInputElem {
            semantic_name: b"TEXCOORD".to_vec(),
            semantic_index: 0,
            format: 16,
            input_slot: 0,
            aligned_byte_offset: 12,
            input_slot_class: 0,
            instance_data_step_rate: 0,
        }];
        assert_eq!(
            build_runtime_layout_from_captured_checked(&valid_cap)
                .unwrap()
                .descs
                .len(),
            1
        );
        let nul_cap = vec![pso_stream_key::CapturedInputElem {
            semantic_name: b"TEX\0BAD".to_vec(),
            semantic_index: 0,
            format: 16,
            input_slot: 0,
            aligned_byte_offset: 12,
            input_slot_class: 0,
            instance_data_step_rate: 0,
        }];
        assert!(
            build_runtime_layout_from_captured_checked(&nul_cap).is_none(),
            "embedded NUL in G6SD0002 CapturedInputElem semantic_name must fail gracefully with None"
        );
    }

    /// `D2` in-3D large-plib serialize deferral + scheduler WARP/low-memory thread gating (`R2-M1`, `R4`).
    #[test]
    fn gate2_d2_in3d_large_plib_defer_and_scheduler_thread_gates() {
        let large = 700u64 * 1024 * 1024;
        let small = 16u64 * 1024 * 1024;
        assert!(!should_request_in3d_plib_flush(large, true, 0));
        assert!(should_request_in3d_plib_flush(large, false, 0));
        assert!(!should_request_in3d_plib_flush(large, false, 1));
        assert!(should_request_in3d_plib_flush(small, true, 0));
        assert!(!should_request_in3d_plib_flush(small, true, 1));

        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(resolve_create_bg_threads(24, 32 * gib, 32 * gib, true), 0, "WARP must keep bg_workers=0");
        assert_eq!(resolve_create_bg_threads(24, 2 * gib, 32 * gib, false), 0, "<4 GiB RAM must keep bg_workers=0");
        assert_eq!(resolve_create_bg_threads(12, 32 * gib, 32 * gib, false), 2, "12T caps bg_workers to 2");
        assert_eq!(resolve_create_bg_threads(24, 32 * gib, 32 * gib, false), 4, "24T caps bg_workers to 4");
    }

    /// `R2-B3` + `R4` + `A5` + `A6`:
    /// 1. Exercises `insert_and_evict_with_state` when the newly inserted `bp_id` and the evicted
    ///    cold victim hash to the **EXACT same `BP_SHARDS` bucket (1/64, `id_a & 63 == id_b & 63`)**
    ///    proving zero self-deadlock under single-shard leaf locking.
    /// 2. Verifies cold eviction resets `BP_STATE_READY -> BP_STATE_IDLE` + `BP_EVER_EVICTED = true`
    ///    and subsequent pressure rebind transitions cleanly back to `BP_STATE_READY`.
    /// 3. Verifies `WM_DESTROY` drain + `PREMAT_BY_DISK_KEY` + `UNREG_OVERFLOW_PSOS` release leaves
    ///    `remaining_device_refs == 0` on a real WARP D3D12 Debug device (`RLDO`).
    #[test]
    fn gate2_same_shard_1_in_64_insert_and_evict_rebind_and_warp_rldo_zero_leak() {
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

        // Pick two high bp_ids that collide on the EXACT same shard (`a & 63 == b & 63`).
        let id_a = (MAX_ON_DEMAND_BPS - 128) as u32;
        let id_b = id_a + 64;
        assert_eq!(id_a & 63, id_b & 63);
        for id in [id_a, id_b] {
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            LIVE_PSO_LAST_FRAME[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
            BP_EVER_EVICTED[id as usize].store(false, Ordering::Release);
        }

        let mut lru = PsoLruCache::new(1);
        let mut victims = Vec::new();

        // 1. Insert id_a on frame 10 (`stamp_last_frame = true`).
        lru.insert_and_evict_with_state(id_a, make_pso(), 10, true, 1, 8, 32, &mut victims);
        assert_eq!(BP_STATE[id_a as usize].load(Ordering::Acquire), BP_STATE_READY);
        assert_ne!(LIVE_PSO_RAW[id_a as usize].load(Ordering::Acquire), 0);
        assert_eq!(LIVE_PSO_LAST_FRAME[id_a as usize].load(Ordering::Acquire), 10);
        assert!(victims.is_empty());

        // 2. Insert id_b (SAME SHARD!) on frame 20 (`20 - 10 >= 8` -> evicts id_a in same shard!).
        // If insert_and_evict_with_state held shard(id_b) across sweep_over_cap_with_state, this
        // would instantaneously self-deadlock on `bp_shard(id_a)`.
        lru.insert_and_evict_with_state(id_b, make_pso(), 20, true, 1, 8, 32, &mut victims);
        assert_eq!(victims.len(), 1, "id_a must be evicted without same-shard self-deadlock");
        assert_eq!(LIVE_PSO_RAW[id_a as usize].load(Ordering::Acquire), 0);
        assert_eq!(BP_STATE[id_a as usize].load(Ordering::Acquire), BP_STATE_IDLE);
        assert!(BP_EVER_EVICTED[id_a as usize].load(Ordering::Acquire));
        assert_ne!(LIVE_PSO_RAW[id_b as usize].load(Ordering::Acquire), 0);
        assert_eq!(BP_STATE[id_b as usize].load(Ordering::Acquire), BP_STATE_READY);

        // 3. Rebind id_a under pressure (cap=2) -> cleanly re-enters BP_STATE_READY.
        lru.insert_and_evict_with_state(id_a, make_pso(), 21, true, 2, 8, 32, &mut victims);
        assert_eq!(BP_STATE[id_a as usize].load(Ordering::Acquire), BP_STATE_READY);
        assert_ne!(LIVE_PSO_RAW[id_a as usize].load(Ordering::Acquire), 0);

        // 4. Stage an unclaimed PreMatCache PSO and an overflow UNREG_OVERFLOW_PSOS entry, then
        //    exercise `WM_DESTROY` exit drains to prove 0 COM leaks (`remaining_device_refs == 0`).
        let dk = [0xABu8; 16];
        {
            let mut map = premat_cache_map().lock();
            map.insert(
                dk,
                PreMatEntryLive {
                    rts0_idx: 0,
                    pso: make_pso(),
                },
            );
            PREMAT_LIVE.store(map.len() as u64, Ordering::Release);
        }
        let raw_unreg = store_unreg_overflow_pso(make_pso());
        // Simulate RAGE releasing its own returned COM reference before shutdown.
        let _ = unsafe { release_com_raw_and_rc(raw_unreg) };

        let (od_rel, od_to0, od_kept) = drain_od_lru_for_exit(&mut lru, "WM_DESTROY", 21);
        assert_eq!(od_rel, 2);
        assert_eq!(od_to0, 2);
        assert_eq!(od_kept, 0);
        assert_eq!(BP_STATE[id_a as usize].load(Ordering::Acquire), BP_STATE_IDLE);
        assert_eq!(BP_STATE[id_b as usize].load(Ordering::Acquire), BP_STATE_IDLE);

        let (pm_rel, pm_to0) = release_premat_cache_on_exit();
        assert_eq!(pm_rel, 1);
        assert_eq!(pm_to0, 1);
        let (un_rel, un_to0) = release_unreg_overflow_psos_on_exit();
        assert_eq!(un_rel, 1);
        assert_eq!(un_to0, 1);

        victims.clear();
        drop(rs);
        drop(dev);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    /// `G2-B3` + Non-blocking #2: unified `G6PM` v1 `PreMatCache` exact `(disk_key, rts0_idx)`
    /// parity guard, duplicate-claim rejection, mismatch drop without leak, and exit drain zero-leak
    /// on a real WARP D3D12 Debug device (`RLDO`).
    #[test]
    fn g2_b3_unified_premat_claim_rts0_guard_and_warp_zero_leak() {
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
        let mm_before = PREMAT_RTS0_MISMATCH.load(Ordering::Relaxed);
        {
            let mut map = premat_cache_map().lock();
            map.clear();
            map.insert(k_claim, PreMatEntryLive { rts0_idx: 445, pso: make_pso() });
            map.insert(k_mismatch, PreMatEntryLive { rts0_idx: 529, pso: make_pso() });
            map.insert(k_unclaimed, PreMatEntryLive { rts0_idx: 258, pso: make_pso() });
            PREMAT_LIVE.store(map.len() as u64, Ordering::Release);
        }

        // Exact (disk_key, rts0_idx) match claims the PSO; second claim returns None.
        let claimed = take_premat_pso(k_claim, Some(445));
        assert!(claimed.is_some(), "matching rts0_idx must claim unified PreMat PSO");
        assert!(take_premat_pso(k_claim, Some(445)).is_none());
        assert_eq!(PREMAT_LIVE.load(Ordering::Acquire), 2);
        drop(claimed);

        // Mismatched rts0_idx (or None) MUST reject, bump PREMAT_RTS0_MISMATCH, and drop cleanly.
        assert!(take_premat_pso(k_mismatch, Some(999)).is_none());
        assert_eq!(PREMAT_RTS0_MISMATCH.load(Ordering::Relaxed), mm_before + 1);
        assert_eq!(PREMAT_LIVE.load(Ordering::Acquire), 1);

        // Exit drain releases remaining unclaimed PreMat PSO to refcount 0.
        let (rel, to0) = release_premat_cache_on_exit();
        assert_eq!(rel, 1);
        assert_eq!(to0, 1);
        assert_eq!(PREMAT_LIVE.load(Ordering::Acquire), 0);

        drop(rs);
        drop(dev);
        drop(dev1);
        let (live_pso, live_rs, live_plib, msgs) = count_rldo_live_pipeline_objects(&dbg_dev, &iq);
        assert_eq!(live_pso, 0, "leaked PSO: {msgs:?}");
        assert_eq!(live_rs, 0, "leaked RS: {msgs:?}");
        assert_eq!(live_plib, 0, "leaked Plib: {msgs:?}");
    }

    /// `R2-B3` + `D1` concurrency state-machine verification:
    /// 1. P2 `miss_skip` transitions `Building -> Idle` under `bp_shard(id)` + `notify_all()`
    ///    (NEVER `Failed`), waking a blocked RT waiter to escalate P0 -> `Ready` with zero lost wakeup.
    /// 2. `BP_STATE_FAILED` returns immediately without spinning or re-queuing.
    /// 3. Multi-threaded shard publish/evict/wait stress across 8 threads completes cleanly with 0 hangs.
    #[test]
    fn gate2_r2_b3_p2_miss_skip_to_idle_p0_recovery_failed_fast_return_and_shard_stress() {
        let id_miss = (MAX_ON_DEMAND_BPS - 256) as u32;
        let id_fail = id_miss + 1;
        for id in [id_miss, id_fail] {
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }

        // 1. P2 miss_skip -> Idle -> RT wakes with zero lost wakeup -> P0 publishes Ready.
        BP_STATE[id_miss as usize].store(BP_STATE_BUILDING, Ordering::Release);
        let entered_wait = Arc::new(std::sync::Barrier::new(2));
        let b_worker = Arc::clone(&entered_wait);
        let p2_worker = std::thread::spawn(move || {
            b_worker.wait();
            std::thread::sleep(Duration::from_millis(10));
            // Simulate P2 `MissSkipped` (`R2-B3`): transition `Building -> Idle` under shard lock.
            let sh = bp_shard(id_miss);
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                BP_STATE[id_miss as usize].compare_exchange(
                    BP_STATE_BUILDING,
                    BP_STATE_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire
                ),
                Ok(BP_STATE_BUILDING)
            );
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
        });

        let sh = bp_shard(id_miss);
        let mut g = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
        entered_wait.wait();
        let saw_idle = loop {
            let st = BP_STATE[id_miss as usize].load(Ordering::Acquire);
            if st == BP_STATE_IDLE {
                break true;
            }
            assert_ne!(st, BP_STATE_FAILED, "P2 miss_skip must NEVER enter BP_STATE_FAILED");
            let (g2, _) = sh
                .cvar
                .wait_timeout(g, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            g = g2;
        };
        drop(g);
        p2_worker.join().unwrap();
        assert!(saw_idle);

        // Now RT escalates `Idle -> QueuedP0 -> Building -> Ready`.
        assert_eq!(
            BP_STATE[id_miss as usize].compare_exchange(
                BP_STATE_IDLE,
                BP_STATE_QUEUED_P0,
                Ordering::AcqRel,
                Ordering::Acquire
            ),
            Ok(BP_STATE_IDLE)
        );
        assert_eq!(
            BP_STATE[id_miss as usize].compare_exchange(
                BP_STATE_QUEUED_P0,
                BP_STATE_BUILDING,
                Ordering::AcqRel,
                Ordering::Acquire
            ),
            Ok(BP_STATE_QUEUED_P0)
        );
        {
            let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
            LIVE_PSO_RAW[id_miss as usize].store(0xCAFE_0001usize, Ordering::Release);
            BP_STATE[id_miss as usize].store(BP_STATE_READY, Ordering::Release);
            *seq = seq.wrapping_add(1);
            sh.cvar.notify_all();
        }
        assert_eq!(BP_STATE[id_miss as usize].load(Ordering::Acquire), BP_STATE_READY);
        assert_eq!(LIVE_PSO_RAW[id_miss as usize].load(Ordering::Acquire), 0xCAFE_0001usize);

        // 2. `BP_STATE_FAILED` fast-returns 0 immediately without blocking or re-queuing.
        BP_STATE[id_fail as usize].store(BP_STATE_FAILED, Ordering::Release);
        let t_fail = Instant::now();
        assert_eq!(wait_or_enqueue_p0_pso(id_fail), 0);
        assert!(
            t_fail.elapsed() < Duration::from_millis(20),
            "BP_STATE_FAILED must fast-return immediately"
        );
        assert_eq!(BP_STATE[id_fail as usize].load(Ordering::Acquire), BP_STATE_FAILED);

        // 3. Multi-threaded shard publish/wait stress (8 pairs sharing 4 shards).
        let base = (MAX_ON_DEMAND_BPS - 240) as u32;
        let mut handles = Vec::new();
        for i in 0u32..8 {
            let id = base + i * 64 % 200;
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_BUILDING, Ordering::Release);
            let h_wait = std::thread::spawn(move || {
                let sh = bp_shard(id);
                let mut guard = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    let raw = LIVE_PSO_RAW[id as usize].load(Ordering::Acquire);
                    if raw != 0 {
                        return raw;
                    }
                    assert!(Instant::now() < deadline, "lost wakeup on bp_id={id}");
                    let (g2, _) = sh
                        .cvar
                        .wait_timeout(guard, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g2;
                }
            });
            let h_pub = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(2 + (i % 4) as u64));
                let sh = bp_shard(id);
                let mut seq = sh.mtx.lock().unwrap_or_else(|e| e.into_inner());
                LIVE_PSO_RAW[id as usize].store(0xBEEF_0000usize + i as usize, Ordering::Release);
                BP_STATE[id as usize].store(BP_STATE_READY, Ordering::Release);
                *seq = seq.wrapping_add(1);
                sh.cvar.notify_all();
            });
            handles.push((i, id, h_wait, h_pub));
        }
        for (i, id, hw, hp) in handles {
            hp.join().unwrap();
            let got = hw.join().unwrap();
            assert_eq!(got, 0xBEEF_0000usize + i as usize);
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }

        // Cleanup test slots.
        for id in [id_miss, id_fail] {
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }
    }

    /// `G2-B1` scheduler accounting & cold-cache retire unit test:
    /// 1. Promoting `QueuedP2 -> QueuedP0` MUST NOT double-increment `CREATE_BG_QUEUED`, while
    ///    promoting `Idle -> QueuedP0` increments it exactly once.
    /// 2. `is_create_bg_drained` reflects true emptiness of `bg_mtx.{p1,p2_t1,p2_t2}`,
    ///    `urgent_mtx.{p0,unreg,p1_fallback}`, and `BG_PSO_BUILDING_ACTIVE == 0` (no nested locks).
    /// 3. On cold-cache retire (`retire_bg_queues`), `bg_mtx.retired` flips `true`, early P2 items
    ///    revert to `BP_STATE_IDLE` with `CREATE_BG_QUEUED` rolled back, and subsequent
    ///    `try_push_p2_bg` calls return `false` with zero queue or counter drift.
    #[test]
    fn g2_b1_p2_to_p0_promotion_accounting_drained_and_cold_cache_retired_no_drift() {
        // Serialize with WARP_RLDO_TEST_LOCK only to avoid interference on global counters if any.
        let _guard = WARP_RLDO_TEST_LOCK.lock();
        let sched = CreateBgScheduler {
            urgent_mtx: std::sync::Mutex::new(UrgentQueues {
                p0: std::collections::VecDeque::new(),
                unreg: std::collections::VecDeque::new(),
                p1_fallback: std::collections::VecDeque::new(),
            }),
            urgent_cv: std::sync::Condvar::new(),
            bg_mtx: std::sync::Mutex::new(BgQueues {
                p1: std::collections::VecDeque::new(),
                p2_t1: std::collections::VecDeque::new(),
                p2_t2: std::collections::VecDeque::new(),
                enqueued_cap: 1024,
                tier2_cap: 1024,
                retired: false,
            }),
            bg_cv: std::sync::Condvar::new(),
            p0_yield_mtx: std::sync::Mutex::new(()),
            p0_yield_cv: std::sync::Condvar::new(),
        };

        let id_p2_prom = (MAX_ON_DEMAND_BPS - 320) as u32;
        let id_idle_p0 = id_p2_prom + 1;
        let id_cold_p2 = id_p2_prom + 2;
        let id_post_retire = id_p2_prom + 3;
        for id in [id_p2_prom, id_idle_p0, id_cold_p2, id_post_retire] {
            LIVE_PSO_RAW[id as usize].store(0, Ordering::Release);
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }

        let q_before = CREATE_BG_QUEUED.load(Ordering::Relaxed);
        let d_before = CREATE_BG_DONE.load(Ordering::Relaxed);
        assert!(is_create_bg_drained(&sched));

        // 1. Push id_p2_prom into P2 -> queued +1, drained=false.
        assert!(try_push_p2_bg(&sched, id_p2_prom, HotPrewarmTier::Tier2SeedOrLargeCs));
        assert_eq!(BP_STATE[id_p2_prom as usize].load(Ordering::Acquire), BP_STATE_QUEUED_P2);
        assert_eq!(CREATE_BG_QUEUED.load(Ordering::Relaxed), q_before + 1);
        assert!(!is_create_bg_drained(&sched));

        // Promote QueuedP2 -> QueuedP0: MUST NOT double-count CREATE_BG_QUEUED!
        assert!(promote_and_enqueue_p0(&sched, id_p2_prom));
        assert_eq!(BP_STATE[id_p2_prom as usize].load(Ordering::Acquire), BP_STATE_QUEUED_P0);
        assert_eq!(
            CREATE_BG_QUEUED.load(Ordering::Relaxed),
            q_before + 1,
            "QueuedP2 -> QueuedP0 promotion must NOT re-increment CREATE_BG_QUEUED"
        );

        // Promote Idle -> QueuedP0: MUST increment CREATE_BG_QUEUED by +1.
        assert!(promote_and_enqueue_p0(&sched, id_idle_p0));
        assert_eq!(BP_STATE[id_idle_p0 as usize].load(Ordering::Acquire), BP_STATE_QUEUED_P0);
        assert_eq!(CREATE_BG_QUEUED.load(Ordering::Relaxed), q_before + 2);

        // Simulate urgent_worker draining both P0 items and bg_worker discarding stale P2 entry.
        {
            let mut ug = sched.urgent_mtx.lock().unwrap();
            assert_eq!(ug.p0.pop_front(), Some(id_p2_prom));
            assert_eq!(ug.p0.pop_front(), Some(id_idle_p0));
            assert!(ug.p0.is_empty());
        }
        assert!(!is_create_bg_drained(&sched), "stale P2 still in bg_mtx -> not drained yet");
        {
            let mut bg = sched.bg_mtx.lock().unwrap();
            assert_eq!(bg.p2_t2.pop_front(), Some(id_p2_prom));
        }
        // In-flight BG_PSO_BUILDING_ACTIVE > 0 must keep drained == false.
        {
            let _act = ActiveCounterGuard::enter(&BG_PSO_BUILDING_ACTIVE);
            assert!(!is_create_bg_drained(&sched));
        }
        CREATE_BG_DONE.fetch_add(2, Ordering::Relaxed);
        assert!(is_create_bg_drained(&sched), "all queues empty & inflight=0 -> drained=true");
        assert_eq!(
            CREATE_BG_DONE.load(Ordering::Relaxed) - d_before,
            CREATE_BG_QUEUED.load(Ordering::Relaxed) - q_before,
            "done delta must equal queued delta with zero promotion inflation"
        );

        // 2. Cold-cache retire (`!has_cache`): early P2 cancelled back to Idle + queued rolled back;
        //    subsequent P2 pushes rejected when retired == true (zero drift).
        let q_pre_cold = CREATE_BG_QUEUED.load(Ordering::Relaxed);
        assert!(try_push_p2_bg(&sched, id_cold_p2, HotPrewarmTier::Tier1LocalOrHeavy));
        assert_eq!(CREATE_BG_QUEUED.load(Ordering::Relaxed), q_pre_cold + 1);
        assert!(!is_create_bg_drained(&sched));

        let (handed_p1, cancelled_p2) = retire_bg_queues(&sched);
        assert_eq!(handed_p1, 0);
        assert_eq!(cancelled_p2, 1);
        assert!(sched.bg_mtx.lock().unwrap().retired);
        assert_eq!(BP_STATE[id_cold_p2 as usize].load(Ordering::Acquire), BP_STATE_IDLE);
        assert_eq!(
            CREATE_BG_QUEUED.load(Ordering::Relaxed),
            q_pre_cold,
            "cold-cache retire must roll back cancelled P2 from CREATE_BG_QUEUED"
        );
        assert!(is_create_bg_drained(&sched));

        assert!(
            !try_push_p2_bg(&sched, id_post_retire, HotPrewarmTier::Tier2SeedOrLargeCs),
            "retired bg_mtx must reject further P2 pushes (zero cold-cache drift)"
        );
        assert_eq!(BP_STATE[id_post_retire as usize].load(Ordering::Acquire), BP_STATE_IDLE);
        assert_eq!(CREATE_BG_QUEUED.load(Ordering::Relaxed), q_pre_cold);
        assert!(is_create_bg_drained(&sched));

        // Cleanup test slots.
        for id in [id_p2_prom, id_idle_p0, id_cold_p2, id_post_retire] {
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }
    }

    /// `G2-B2` pressure non-drop & `bg_worker[0]` retire P1 handoff TOCTOU unit test:
    /// 1. `bg_worker_should_pause_under_pressure` gates BEFORE `pop_front()` so neither P1 nor P2
    ///    items are silently popped and lost under low RAM / High pressure.
    /// 2. Concurrent `enqueue_p1_bg_or_fallback` across 4 producer threads racing against
    ///    `retire_bg_queues` (simulating `bg_worker[0]` exiting after 3s idle or pressure) hands
    ///    off 100% of P1 items to `urgent_mtx.p1_fallback` with zero stranded items in `bg_mtx.p1`,
    ///    zero duplicates, and zero deadlock (strictly non-nested locks).
    #[test]
    fn g2_b2_pressure_never_drops_popped_task_and_retire_handoffs_p1_without_toctou() {
        let _guard = WARP_RLDO_TEST_LOCK.lock();
        let gib = 1024u64 * 1024 * 1024;

        // 1. Pressure predicate fires only on 16-item cadence and triggers BEFORE pop_front().
        //    BUG #34 + R21: VRAM-only High AND Critical with ample host RAM (16 GiB) MUST NOT
        //    pause background PSO workers; High/Critical pause ONLY when host RAM is genuinely
        //    tight (`is_sys_ram_tight_eval`), and raw low physical RAM (<1536 MiB) always pauses.
        assert!(bg_worker_should_pause_under_pressure(
            0,
            1 * gib,
            16 * gib,
            crate::mem_pressure::PressureLevel::Normal
        ));
        assert!(
            !bg_worker_should_pause_under_pressure(
                16,
                16 * gib,
                16 * gib,
                crate::mem_pressure::PressureLevel::High
            ),
            "VRAM-only High with 16 GiB free RAM/pagefile must NOT pause bg PSO workers"
        );
        assert!(bg_worker_should_pause_under_pressure(
            16,
            4 * gib,
            16 * gib,
            crate::mem_pressure::PressureLevel::High
        ));
        assert!(
            !bg_worker_should_pause_under_pressure(
                16,
                16 * gib,
                16 * gib,
                crate::mem_pressure::PressureLevel::Critical
            ),
            "VRAM-only Critical with 16 GiB free RAM/pagefile must NOT pause bg PSO workers"
        );
        assert!(bg_worker_should_pause_under_pressure(
            16,
            4 * gib,
            16 * gib,
            crate::mem_pressure::PressureLevel::Critical
        ));
        assert!(!bg_worker_should_pause_under_pressure(
            0,
            16 * gib,
            16 * gib,
            crate::mem_pressure::PressureLevel::Normal
        ));
        assert!(!bg_worker_should_pause_under_pressure(
            1,
            1 * gib,
            1 * gib,
            crate::mem_pressure::PressureLevel::High
        ));

        let sched_p = CreateBgScheduler {
            urgent_mtx: std::sync::Mutex::new(UrgentQueues {
                p0: std::collections::VecDeque::new(),
                unreg: std::collections::VecDeque::new(),
                p1_fallback: std::collections::VecDeque::new(),
            }),
            urgent_cv: std::sync::Condvar::new(),
            bg_mtx: std::sync::Mutex::new(BgQueues {
                p1: std::collections::VecDeque::new(),
                p2_t1: std::collections::VecDeque::new(),
                p2_t2: std::collections::VecDeque::new(),
                enqueued_cap: 1024,
                tier2_cap: 1024,
                retired: false,
            }),
            bg_cv: std::sync::Condvar::new(),
            p0_yield_mtx: std::sync::Mutex::new(()),
            p0_yield_cv: std::sync::Condvar::new(),
        };
        let id_p1 = (MAX_ON_DEMAND_BPS - 400) as u32;
        let id_p2 = id_p1 + 1;
        for id in [id_p1, id_p2] {
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }
        assert!(enqueue_p1_bg_or_fallback(&sched_p, id_p1));
        assert!(try_push_p2_bg(&sched_p, id_p2, HotPrewarmTier::Tier1LocalOrHeavy));
        // Under High pressure with tight host RAM at processed=0, pre-pop guard breaks/pauses WITHOUT popping!
        assert!(bg_worker_should_pause_under_pressure(
            0,
            4 * gib,
            16 * gib,
            crate::mem_pressure::PressureLevel::High
        ));
        {
            let g = sched_p.bg_mtx.lock().unwrap();
            assert_eq!(g.p1.len(), 1, "P1 must remain queued on pressure pause");
            assert_eq!(g.p2_t1.len(), 1, "P2 must remain queued on pressure pause");
        }
        // When worker 0 breaks out under post-anchor pressure, retire_bg_queues hands off P1 to
        // urgent_mtx.p1_fallback and cancels P2 cleanly back to BP_STATE_IDLE (zero stranded work).
        let (handed_p1, cancelled_p2) = retire_bg_queues(&sched_p);
        assert_eq!(handed_p1, 1);
        assert_eq!(cancelled_p2, 1);
        assert!(sched_p.bg_mtx.lock().unwrap().p1.is_empty());
        assert_eq!(sched_p.urgent_mtx.lock().unwrap().p1_fallback.pop_front(), Some(id_p1));
        assert_eq!(BP_STATE[id_p1 as usize].load(Ordering::Acquire), BP_STATE_QUEUED_P1);
        assert_eq!(BP_STATE[id_p2 as usize].load(Ordering::Acquire), BP_STATE_IDLE);
        for id in [id_p1, id_p2] {
            BP_STATE[id as usize].store(BP_STATE_IDLE, Ordering::Release);
        }

        // 2. Concurrent TOCTOU stress: 4 producer threads push 64 P1 items while worker 0 calls
        //    `retire_bg_queues` mid-flight across 16 repeated rounds -> ZERO stranded P1 items.
        let base_id = (MAX_ON_DEMAND_BPS - 512) as u32;
        for _round in 0..16 {
            let sched = Arc::new(CreateBgScheduler {
                urgent_mtx: std::sync::Mutex::new(UrgentQueues {
                    p0: std::collections::VecDeque::new(),
                    unreg: std::collections::VecDeque::new(),
                    p1_fallback: std::collections::VecDeque::new(),
                }),
                urgent_cv: std::sync::Condvar::new(),
                bg_mtx: std::sync::Mutex::new(BgQueues {
                    p1: std::collections::VecDeque::new(),
                    p2_t1: std::collections::VecDeque::new(),
                    p2_t2: std::collections::VecDeque::new(),
                    enqueued_cap: 1024,
                    tier2_cap: 1024,
                    retired: false,
                }),
                bg_cv: std::sync::Condvar::new(),
                p0_yield_mtx: std::sync::Mutex::new(()),
                p0_yield_cv: std::sync::Condvar::new(),
            });
            for off in 0u32..64 {
                BP_STATE[(base_id + off) as usize].store(BP_STATE_IDLE, Ordering::Release);
            }
            let barrier = Arc::new(std::sync::Barrier::new(5));
            let mut handles = Vec::with_capacity(5);
            for t in 0u32..4 {
                let sc = Arc::clone(&sched);
                let br = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    br.wait();
                    for k in 0u32..16 {
                        let id = base_id + t * 16 + k;
                        assert!(enqueue_p1_bg_or_fallback(&sc, id));
                        if k == 7 {
                            std::thread::yield_now();
                        }
                    }
                }));
            }
            {
                let sc = Arc::clone(&sched);
                let br = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    br.wait();
                    std::thread::yield_now();
                    let _ = retire_bg_queues(&sc);
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            // bg_mtx MUST be retired and have ZERO stranded P1 items.
            {
                let bg = sched.bg_mtx.lock().unwrap();
                assert!(bg.retired);
                assert!(bg.p1.is_empty(), "zero P1 items may remain stranded in bg_mtx.p1");
            }
            // urgent_mtx.p1_fallback MUST hold ALL 64 unique P1 items.
            let mut got: Vec<u32> = sched
                .urgent_mtx
                .lock()
                .unwrap()
                .p1_fallback
                .drain(..)
                .collect();
            got.sort_unstable();
            let expected: Vec<u32> = (0u32..64).map(|off| base_id + off).collect();
            assert_eq!(got, expected, "every P1 item must arrive exactly once in p1_fallback");
            assert!(is_create_bg_drained(&sched));
            for off in 0u32..64 {
                BP_STATE[(base_id + off) as usize].store(BP_STATE_IDLE, Ordering::Release);
            }
        }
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
        // Exercise exact PreMatDynRunner buffer reuse path: starts empty with capacity=640,
        // then also shrinks cleanly from an oversized buffer.
        let mut rehyd = Vec::with_capacity(640);
        assert!(rehydrate_bp_gfx_stream_vec(
            &mut rehyd,
            &ent.zeroed_stream,
            ent.rs_ptr_off,
            rs.as_raw() as usize,
            &borrowed,
            ent.layout_ptr_off,
            None,
        ));
        assert_eq!(rehyd.len(), ent.zeroed_stream.len());
        assert_eq!(pso_stream_key::hash_pc_pso_stream(&rehyd), dk);
        let mut oversized = vec![0xEEu8; ent.zeroed_stream.len() + 128];
        assert!(rehydrate_bp_gfx_stream_vec(
            &mut oversized,
            &ent.zeroed_stream,
            ent.rs_ptr_off,
            rs.as_raw() as usize,
            &borrowed,
            ent.layout_ptr_off,
            None,
        ));
        assert_eq!(oversized.len(), ent.zeroed_stream.len());
        assert_eq!(pso_stream_key::hash_pc_pso_stream(&oversized), dk);
        let sdesc_load = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: rehyd.len(),
            pPipelineStateSubobjectStream: rehyd.as_mut_ptr().cast(),
        };
        let loaded_pso: ID3D12PipelineState = unsafe {
            lib_r.LoadPipeline(PCWSTR(wname.as_ptr()), &sdesc_load)
        }
        .expect("LoadPipeline via RPF-borrowed DXIL must succeed");
        drop(borrowed);

        // Hand through PREMAT_BY_DISK_KEY -> take_premat_pso -> drop before lib_r -> 0 leak.
        {
            let mut map = premat_cache_map().lock();
            map.insert(dk, PreMatEntryLive { pso: loaded_pso, rts0_idx: 0 });
            PREMAT_LIVE.store(map.len() as u64, Ordering::Release);
        }
        let claimed = take_premat_pso(dk, Some(0)).expect("claim RPF-borrowed PSO");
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
        // NEVER steals the remaining ~7k Mesh PSOs from parallel CreateBgScheduler bg_workers.
        assert_eq!(
            decide_dyn_preload_step(67_000, 9_000, 15, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        assert_eq!(
            decide_dyn_preload_step(67_000, 9_000, 150, 0, true, false, false, 0, 0),
            DynPreloadStepMode::Wait
        );
        // Even at 74.1k, wait while sibling CreateBgScheduler bg_workers still have in-flight loads.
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

    /// `S3-B1`: verifies `PreMatDynRunner::step_mode` strictly returns `Wait` whenever
    /// `PREMAT_LIVE >= MAX_PREMAT_LIVE_PSOS` — even when `yielded_early == true`, `pending` is
    /// non-empty, and the `>=36s` menu fallback (`>=50k && idle_ticks>=180`) would otherwise
    /// return `Preload` and spin `bg_worker[0]` at 100% CPU.
    #[test]
    fn s3_b1_premat_dyn_step_mode_waits_when_live_cap_reached_preventing_spin() {
        let _guard = WARP_RLDO_TEST_LOCK.lock();

        struct RestoreAtomics {
            prev_live: u64,
            prev_reg_u: u64,
            prev_reg_m: u64,
        }
        impl Drop for RestoreAtomics {
            fn drop(&mut self) {
                PREMAT_LIVE.store(self.prev_live, Ordering::Release);
                OD_REGISTERED_UNIQUE.store(self.prev_reg_u, Ordering::Release);
                OD_REGISTERED_MESH.store(self.prev_reg_m, Ordering::Release);
            }
        }
        let _restore = RestoreAtomics {
            prev_live: PREMAT_LIVE.load(Ordering::Acquire),
            prev_reg_u: OD_REGISTERED_UNIQUE.load(Ordering::Acquire),
            prev_reg_m: OD_REGISTERED_MESH.load(Ordering::Acquire),
        };

        // Simulate a player sitting in menu >= 36s with tail Mesh still unregistered and
        // `step()` having returned early at `MAX_PREMAT_LIVE_PSOS` with non-empty `pending`.
        OD_REGISTERED_UNIQUE.store(60_000, Ordering::Release);
        OD_REGISTERED_MESH.store(10_000, Ordering::Release);
        let mut runner = PreMatDynRunner::new();
        runner.init_attempted = true;
        runner.preload_pass_done = false;
        runner.yielded_early = true;
        runner.pending = vec![0, 1, 2];

        // Below cap: `step_mode` must genuinely return `Preload` (proves early gates did not fire).
        PREMAT_LIVE.store((MAX_PREMAT_LIVE_PSOS - 1) as u64, Ordering::Release);
        assert_eq!(
            runner.step_mode(180, 0),
            DynPreloadStepMode::Preload,
            "below MAX_PREMAT_LIVE_PSOS, yielded_early runner must resume Preload"
        );

        // At and above cap: `step_mode` MUST return `Wait` so `bg_worker[0]` sleeps on `bg_cv`.
        PREMAT_LIVE.store(MAX_PREMAT_LIVE_PSOS as u64, Ordering::Release);
        assert_eq!(
            runner.step_mode(180, 0),
            DynPreloadStepMode::Wait,
            "at MAX_PREMAT_LIVE_PSOS with idle_ticks=180, step_mode must Wait"
        );
        assert_eq!(
            runner.step_mode(0, 0),
            DynPreloadStepMode::Wait,
            "at MAX_PREMAT_LIVE_PSOS with yielded_early=true, step_mode must Wait"
        );
        PREMAT_LIVE.store((MAX_PREMAT_LIVE_PSOS + 16) as u64, Ordering::Release);
        assert_eq!(
            runner.step_mode(180, 0),
            DynPreloadStepMode::Wait,
            "above MAX_PREMAT_LIVE_PSOS, step_mode must Wait"
        );

        // Once claims drop `PREMAT_LIVE` below cap, `step_mode` cleanly resumes `Preload`.
        PREMAT_LIVE.store((MAX_PREMAT_LIVE_PSOS - 1) as u64, Ordering::Release);
        assert_eq!(
            runner.step_mode(0, 0),
            DynPreloadStepMode::Preload,
            "after PREMAT_LIVE drops below cap, yielded_early runner must resume Preload"
        );
    }

    /// `S3-B2` (`0.0.18a` `1bb38b8` migration): verifies 16 GiB PC `AvailPageFile` protection
    /// in both `resolve_create_bg_threads` (`<2 GiB -> 0`, `<4 GiB -> <=1`) and
    /// `bg_worker_should_pause_under_pressure` (`AvailPageFile < 1536 MiB` pauses every 16 items).
    #[test]
    fn s3_b2_avail_pagefile_gates_bg_threads_and_pauses_under_1536mib() {
        let gib = 1024u64 * 1024 * 1024;
        let mib = 1024u64 * 1024;
        let normal = crate::mem_pressure::PressureLevel::Normal;

        // Exact 16 GiB player crash state: 5.23 GiB free phys RAM, 1.39 GiB (1423 MiB) AvailPageFile.
        assert_eq!(
            resolve_create_bg_threads(24, 5 * gib + 235 * mib, 1423 * mib, false),
            0,
            "AvailPageFile < 2 GiB must gate bg_workers to 0 (urgent_worker stays always-on)"
        );
        assert_eq!(
            resolve_create_bg_threads(24, 16 * gib, 3 * gib, false),
            1,
            "2 GiB <= AvailPageFile < 4 GiB must cap bg_workers to <= 1"
        );
        assert_eq!(
            resolve_create_bg_threads(24, 16 * gib, 4 * gib, false),
            4,
            "AvailPageFile >= 4 GiB must allow normal CPU scaling"
        );
        assert_eq!(
            resolve_create_bg_threads(24, 16 * gib, 0, false),
            4,
            "unpopulated AvailPageFile == 0 must not spuriously throttle"
        );

        // Every-16-item pressure pause guard (used by both `bg_worker` and `PreMatDynRunner::step`):
        // Low `AvailPageFile` alone with ample free phys RAM (>= 4.5 GiB) must NOT pause;
        // low `AvailPageFile` (< 1536 MiB) combined with tight phys RAM (< 4.5 GiB) MUST pause.
        assert!(
            !bg_worker_should_pause_under_pressure(0, 5 * gib + 235 * mib, 1423 * mib, normal),
            "growable AvailPageFile dip with >5 GiB free phys RAM must not pause bg workers"
        );
        assert!(
            !bg_worker_should_pause_under_pressure(16, 16 * gib, 1535 * mib, normal),
            "growable AvailPageFile dip with 16 GiB free phys RAM must not pause bg workers"
        );
        assert!(
            bg_worker_should_pause_under_pressure(0, 4 * gib, 1423 * mib, normal),
            "tight phys RAM (4 GiB) + AvailPageFile 1423 MiB (< 1536 MiB) must pause at processed=0"
        );
        assert!(
            bg_worker_should_pause_under_pressure(16, 4 * gib, 1535 * mib, normal),
            "tight phys RAM (4 GiB) + AvailPageFile 1535 MiB (< 1536 MiB) must pause at processed=16"
        );
        assert!(
            !bg_worker_should_pause_under_pressure(16, 4 * gib, 1536 * mib, normal),
            "tight phys RAM (4 GiB) + AvailPageFile == 1536 MiB under Normal must not pause"
        );
        assert!(
            !bg_worker_should_pause_under_pressure(1, 4 * gib, 1423 * mib, normal),
            "non-16 cadence must not query/pause"
        );
        assert!(
            !bg_worker_should_pause_under_pressure(0, 16 * gib, 0, normal),
            "unpopulated AvailPageFile == 0 must not spuriously pause"
        );
    }
}
