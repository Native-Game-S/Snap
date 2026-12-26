//! Default-OFF diagnostic GPU timer for one compute pass: `CS_ScreenProbes_ActivateRays` (AR).
//!
//! Strictly opt-in via `GTA6_DIAG_AR=1` (read once at first use, cached in a `OnceLock<bool>`).
//! When OFF, every insertion point in `cmdlist.rs` / `present.rs` / `profile.rs` is a single
//! `enabled()` load: no query heap, no mutex, no allocation, no file I/O.
//!
//! Why: the profiler (`GTA6_PROFILE=1`) attributes to AR everything from the AR dispatch until the
//! *next pass starts*, so barriers/copies right behind AR are folded into its number, and it only
//! measures while the profiler itself is on. This timer is independent of the profiler and splits
//! the interval in two, using three timestamps per AR occurrence in query group `i`:
//!
//!   slot 3i+0 : immediately before `Dispatch` / `ExecuteIndirect` (after `flush_bindings`)
//!   slot 3i+1 : immediately after that call
//!   slot 3i+2 : at the start of the next `flush_bindings` (or before `Close()`), i.e. just before
//!               the next draw/dispatch — so `ar_gpu_ms` is AR itself and `ar_tail_ms` is the
//!               barrier/copy tail between AR and that next draw/dispatch.
//!
//! 16 groups are reused round-robin; the results of occurrence `seq` are read back from group
//! `(seq - 9) % 16` when occurrence `seq` is recorded (8 occurrences of headroom for the GPU to
//! finish). A group whose 3 timestamps are not all non-zero and non-decreasing is "invalid".
//!
//! Env:
//!   `GTA6_DIAG_AR=1`              enable (0/absent = OFF)
//!   `GTA6_DIAG_AR_OUT=<dir>`      output dir (default `safety::build_dir()`) -> `ar_trace.tsv`
//!   `GTA6_DIAG_AR_TRIGGER_MS`     AR-slow threshold for `DIAG_AR_TRIGGER type=AR` (default 5.0)
//!   `GTA6_DIAG_AR_SLOW_FRAME_MS`  frame-slow threshold for `DIAG_AR_TRIGGER type=SLOW` (default 40.0)

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_core::Interface;

/// `cs_key` of `indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays_d60186e6_Wrapped`,
/// as printed byte-for-byte by `profile::hex_full_key` (`521283e50211e301e7faed9e0299dc22`).
const AR_KEY: [u8; 16] = [
    0x52, 0x12, 0x83, 0xe5, 0x02, 0x11, 0xe3, 0x01, 0xe7, 0xfa, 0xed, 0x9e, 0x02, 0x99, 0xdc, 0x22,
];

const GROUPS: usize = 16;
const SLOTS: usize = GROUPS * 3;
const HEADROOM: u64 = 8;
const HISTORY: usize = 64;
const RUN: usize = 30;
const VRAM_PERIOD_MS: f64 = 500.0;

static SKIPPED_KIND3: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Switch + knobs (each read from the environment exactly once per process)
// ---------------------------------------------------------------------------

#[inline]
pub fn enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_AR").is_ok_and(|v| v.trim() == "1"))
}

/// `GTA6_DIAG_AR_PRIO=1` (default OFF): residency-priority A/B experiment. Read once.
#[inline]
pub fn prio_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_AR_PRIO").is_ok_and(|v| v.trim() == "1"))
}

fn env_f64(name: &str, dflt: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(dflt)
}

fn trigger_ms() -> f64 {
    static V: OnceLock<f64> = OnceLock::new();
    *V.get_or_init(|| env_f64("GTA6_DIAG_AR_TRIGGER_MS", 5.0))
}

fn slow_frame_ms() -> f64 {
    static V: OnceLock<f64> = OnceLock::new();
    *V.get_or_init(|| env_f64("GTA6_DIAG_AR_SLOW_FRAME_MS", 40.0))
}

fn out_dir() -> PathBuf {
    static V: OnceLock<PathBuf> = OnceLock::new();
    V.get_or_init(|| match std::env::var("GTA6_DIAG_AR_OUT") {
        Ok(s) if !s.trim().is_empty() => PathBuf::from(s.trim()),
        _ => crate::safety::build_dir(),
    })
    .clone()
}

// ---------------------------------------------------------------------------
// QPC helpers
// ---------------------------------------------------------------------------

#[inline]
fn qpc_now() -> u64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

fn qpc_freq() -> f64 {
    static F: OnceLock<f64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f) };
        (f as f64).max(1.0)
    })
}

#[inline]
fn qpc_delta_ms(now: u64, prev: u64) -> f64 {
    now.saturating_sub(prev) as f64 * 1000.0 / qpc_freq()
}

// ---------------------------------------------------------------------------
// GPU side: one 48-slot timestamp heap + a 384-byte mapped readback buffer
// ---------------------------------------------------------------------------

struct ArGpu {
    qh: ID3D12QueryHeap,
    rb: ID3D12Resource,
    ptr: *const u64,
    freq_direct: f64,
    freq_compute: f64,
}

unsafe impl Send for ArGpu {}
unsafe impl Sync for ArGpu {}

static GPU: OnceLock<Option<ArGpu>> = OnceLock::new();

fn gpu() -> Option<&'static ArGpu> {
    GPU.get_or_init(|| {
        let g = crate::device::gpu()?;
        let qd = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: SLOTS as u32,
            NodeMask: 0,
        };
        let mut qh_opt: Option<ID3D12QueryHeap> = None;
        unsafe { g.device.CreateQueryHeap(&qd, &mut qh_opt).ok()? };
        let qh = qh_opt?;
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let rd = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: (SLOTS as u64) * 8,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut rb_opt: Option<ID3D12Resource> = None;
        unsafe {
            g.device
                .CreateCommittedResource(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut rb_opt,
                )
                .ok()?;
        }
        let rb = rb_opt?;
        if prio_enabled() {
            maybe_prio(&g.device, &rb, &hp, rd.Flags);
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(&g.device, &rb, crate::vram_ledger::Cat::Diag);
        }
        let mut ptr: *mut c_void = std::ptr::null_mut();
        unsafe { rb.Map(0, None, Some(&mut ptr)).ok()? };
        if ptr.is_null() {
            return None;
        }
        let fd = unsafe { g.direct_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
        let fc = unsafe { g.compute_queue.GetTimestampFrequency().unwrap_or(100_000_000) } as f64;
        crate::safety::log_line(&format!(
            "DIAG_AR: GPU timestamp QueryHeap ready (slots={SLOTS}, groups={GROUPS}, freq direct={:.1}MHz compute={:.1}MHz, out='{}')",
            fd / 1e6,
            fc / 1e6,
            out_dir().display()
        ));
        Some(ArGpu {
            qh,
            rb,
            ptr: ptr.cast::<u64>(),
            freq_direct: fd.max(1.0),
            freq_compute: fc.max(1.0),
        })
    })
    .as_ref()
}

fn query_vram() -> Option<(f64, f64, f64)> {
    let g = crate::device::try_gpu()?;
    let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let mut nonloc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let ok1 = unsafe {
        g.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
    }
    .is_ok();
    let ok2 = unsafe {
        g.adapter
            .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nonloc)
    }
    .is_ok();
    if !ok1 && !ok2 {
        return None;
    }
    const MB: f64 = 1024.0 * 1024.0;
    Some((
        loc.CurrentUsage as f64 / MB,
        loc.Budget as f64 / MB,
        nonloc.CurrentUsage as f64 / MB,
    ))
}

// ---------------------------------------------------------------------------
// Residency-priority A/B experiment (`GTA6_DIAG_AR_PRIO=1`, default OFF)
//
// Hypothesis under test: when local VRAM goes over the WDDM budget, Windows may page some
// resources out to system memory; if AR's own inputs/outputs are among them, AR slows down.
// Setting `D3D12_RESIDENCY_PRIORITY_HIGH` on the GPU-written resources asks the OS to keep them
// resident. This experiment only tags resources at creation time; it changes no engine setting.
// ---------------------------------------------------------------------------

static PRIO_OK: AtomicU64 = AtomicU64::new(0);
static PRIO_FAIL: AtomicU64 = AtomicU64::new(0);
static PRIO_BYTES: AtomicU64 = AtomicU64::new(0);
static PRIO_FAIL_LOGGED: AtomicU64 = AtomicU64::new(0);
static PRIO_DEV1: OnceLock<Option<ID3D12Device1>> = OnceLock::new();

fn prio_note_fail(hr: i32) {
    PRIO_FAIL.fetch_add(1, Ordering::Relaxed);
    let n = PRIO_FAIL_LOGGED.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        crate::safety::log_line(&format!("DIAG_AR_PRIO FAILED hr={hr:#x}"));
    }
}

/// Called only when `prio_enabled()` is true. Filters (heap type, writable flags) are done here,
/// not at the call sites. Sets `D3D12_RESIDENCY_PRIORITY_HIGH` on the one resource.
pub fn maybe_prio(
    device: &ID3D12Device,
    resource: &ID3D12Resource,
    heap_properties: &D3D12_HEAP_PROPERTIES,
    resource_flags: D3D12_RESOURCE_FLAGS,
) {
    // (a) GPU-local memory only: DEFAULT heap, or CUSTOM with L1 pool preference.
    let gpu_local = match heap_properties.Type {
        D3D12_HEAP_TYPE_DEFAULT => true,
        D3D12_HEAP_TYPE_CUSTOM => heap_properties.MemoryPoolPreference == D3D12_MEMORY_POOL_L1,
        _ => false,
    };
    if !gpu_local {
        return;
    }
    // (b) only resources the GPU writes to.
    let want = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0
        | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0
        | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
    if (resource_flags.0 & want) == 0 {
        return;
    }
    // (c) one-time ID3D12Device1 cast, kept in a OnceLock.
    let Some(dev1) = PRIO_DEV1
        .get_or_init(|| device.cast::<ID3D12Device1>().ok())
        .as_ref()
    else {
        prio_note_fail(-1);
        return;
    };
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        prio_note_fail(-2);
        return;
    };
    let objs: [Option<ID3D12Pageable>; 1] = [Some(pageable)];
    let prios = [D3D12_RESIDENCY_PRIORITY_HIGH];
    // (d) count successes / failures / bytes.
    match unsafe { dev1.SetResidencyPriority(1, objs.as_ptr(), prios.as_ptr()) } {
        Ok(()) => {
            let desc = unsafe { resource.GetDesc() };
            let info = unsafe { device.GetResourceAllocationInfo(0, std::slice::from_ref(&desc)) };
            let bytes = info.SizeInBytes;
            PRIO_BYTES.fetch_add(bytes, Ordering::Relaxed);
            let n = PRIO_OK.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 {
                crate::safety::log_line(&format!("DIAG_AR_PRIO first_ok bytes={bytes}"));
            }
        }
        Err(e) => prio_note_fail(e.code().0),
    }
}

// ---------------------------------------------------------------------------
// CPU side state
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SlotInfo {
    seq: u64,
    frame: u64,
    t_settle: Option<f64>,
    cpu_ms: Option<f64>,
    kind: &'static str,
    gx: u32,
    gy: u32,
    gz: u32,
    ei_max: u32,
    queue: &'static str,
}

struct Row {
    seq: u64,
    frame: u64,
    t_settle: Option<f64>,
    gpu: Option<f64>,
    tail: Option<f64>,
    cpu: Option<f64>,
    dims: String,
}

struct St {
    next_seq: u64,
    seqs: [u64; GROUPS],
    ring: [Option<SlotInfo>; GROUPS],
    pending: String,
    last_append: Option<Instant>,
    last_qpc: Option<u64>,
    last_vram_qpc: Option<u64>,
    vram: Option<(f64, f64, f64)>,
    rows: u64,
    valid: u64,
    invalid: u64,
    hist: VecDeque<Row>,
    ar_armed: bool,
    ar_below: u64,
    slow_armed: bool,
    slow_below: u64,
    trig_ar: u64,
    trig_slow: u64,
    summary_done: bool,
}

fn new_state() -> St {
    St {
        next_seq: 1,
        seqs: [0; GROUPS],
        ring: [const { None }; GROUPS],
        pending: String::with_capacity(4096),
        last_append: None,
        last_qpc: None,
        last_vram_qpc: None,
        vram: None,
        rows: 0,
        valid: 0,
        invalid: 0,
        hist: VecDeque::with_capacity(HISTORY),
        ar_armed: true,
        ar_below: 0,
        slow_armed: true,
        slow_below: 0,
        trig_ar: 0,
        trig_slow: 0,
        summary_done: false,
    }
}

static ST: OnceLock<Mutex<St>> = OnceLock::new();

fn st() -> &'static Mutex<St> {
    ST.get_or_init(|| Mutex::new(new_state()))
}

fn append_pending(s: &mut St) {
    if s.pending.is_empty() {
        return;
    }
    let path = out_dir().join("ar_trace.tsv");
    let need_header = std::fs::metadata(&path).map(|m| m.len() == 0).unwrap_or(true);
    let mut out = String::with_capacity(s.pending.len() + 160);
    if need_header {
        out.push_str(
            "seq\tframe\tt_settle\tcpu_interval_ms\tar_gpu_ms\tar_tail_ms\tkind\tgx\tgy\tgz\tei_max\tqueue\tlocal_usage_mb\tlocal_budget_mb\tnonlocal_usage_mb\n",
        );
    }
    out.push_str(&s.pending);
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut f) => {
            if f.write_all(out.as_bytes()).is_ok() {
                let _ = f.flush();
            }
            s.pending.clear();
        }
        Err(_) => {
            // Keep the rows buffered: a later append (or the exit flush) retries.
        }
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn f_opt(v: Option<f64>, prec: usize) -> String {
    match v {
        Some(x) => format!("{x:.prec$}"),
        None => String::new(),
    }
}

fn dims_of(si: &SlotInfo) -> String {
    if si.kind == "EI" {
        format!("EI:{}", si.ei_max)
    } else {
        format!("D:{},{},{}", si.gx, si.gy, si.gz)
    }
}

fn avg_opt(rows: &[&Row], f: impl Fn(&Row) -> Option<f64>) -> Option<f64> {
    let mut n = 0u32;
    let mut sum = 0.0f64;
    for r in rows {
        if let Some(v) = f(r) {
            sum += v;
            n += 1;
        }
    }
    if n == 0 { None } else { Some(sum / n as f64) }
}

// ---------------------------------------------------------------------------
// Insertion points (all of them are only called when `enabled()` is true)
// ---------------------------------------------------------------------------

/// Step (a) + seq allocation. Returns the query group `i`, or `None` when this draw is not AR.
/// `cl_kind` is `NativeClState::kind` (2 = compute list, 3 = copy list).
pub fn begin(
    cl: &ID3D12GraphicsCommandList,
    cs_key: &[u8; 16],
    cl_kind: u32,
) -> Option<u32> {
    if cs_key != &AR_KEY {
        return None;
    }
    if cl_kind == 3 {
        SKIPPED_KIND3.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let g = gpu()?;
    let mut s = st().lock();
    let seq = s.next_seq;
    s.next_seq += 1;
    let i = ((seq - 1) % GROUPS as u64) as u32;
    s.seqs[i as usize] = seq;
    unsafe {
        cl.EndQuery(&g.qh, D3D12_QUERY_TYPE_TIMESTAMP, i * 3);
    }
    Some(i)
}

/// Step (b): timestamp immediately after the AR `Dispatch` / `ExecuteIndirect` call.
pub fn end(cl: &ID3D12GraphicsCommandList, grp: u32) {
    let Some(g) = gpu() else { return };
    unsafe {
        cl.EndQuery(&g.qh, D3D12_QUERY_TYPE_TIMESTAMP, grp * 3 + 1);
    }
}

/// Step (c)'s tail: close the AR tail right before the next draw/dispatch (start of
/// `flush_bindings`) or before `Close()`: timestamp slot `3i+2` + resolve the 3 slots.
pub fn end_tail(cl: &ID3D12GraphicsCommandList, grp: u32) {
    let Some(g) = gpu() else { return };
    let base = grp * 3;
    unsafe {
        cl.EndQuery(&g.qh, D3D12_QUERY_TYPE_TIMESTAMP, base + 2);
        cl.ResolveQueryData(
            &g.qh,
            D3D12_QUERY_TYPE_TIMESTAMP,
            base,
            3,
            &g.rb,
            base as u64 * 8,
        );
    }
}

/// Steps (d) + (e): record this occurrence's shape, then read back the result of occurrence
/// `seq - 8`, append its row and re-evaluate the two trigger streaks.
pub fn note(grp: u32, cl_kind: u32, kind: &'static str, gx: u32, gy: u32, gz: u32, ei_max: u32) {
    let Some(g) = gpu() else { return };
    let now_qpc = qpc_now();
    let mut s = st().lock();
    let i = grp as usize;
    let seq = s.seqs[i];
    let cpu_ms = s.last_qpc.map(|p| qpc_delta_ms(now_qpc, p));
    s.last_qpc = Some(now_qpc);

    if s
        .last_vram_qpc
        .map(|p| qpc_delta_ms(now_qpc, p) >= VRAM_PERIOD_MS)
        .unwrap_or(true)
    {
        if let Some(v) = query_vram() {
            s.vram = Some(v);
            s.last_vram_qpc = Some(now_qpc);
        }
    }

    s.ring[i] = Some(SlotInfo {
        seq,
        frame: crate::present::current_frame(),
        t_settle: crate::present::secs_since_teleport_settled(),
        cpu_ms,
        kind,
        gx,
        gy,
        gz,
        ei_max,
        queue: if cl_kind == 2 { "COMP" } else { "DIR" },
    });

    if seq > HEADROOM {
        let j = ((seq - HEADROOM - 1) % GROUPS as u64) as usize;
        if let Some(si) = s.ring[j].clone() {
            let p = unsafe { g.ptr.add(j * 3) };
            let (t0, t1, t2) = unsafe { (*p, *p.add(1), *p.add(2)) };
            unsafe { std::ptr::write_bytes(p as *mut u64, 0, 3) };
            let freq = if si.queue == "COMP" {
                g.freq_compute
            } else {
                g.freq_direct
            };
            let ok = t0 != 0 && t1 != 0 && t2 != 0 && t0 <= t1 && t1 <= t2;
            let (gpu_ms, tail_ms) = if ok {
                (
                    Some((t1 - t0) as f64 * 1000.0 / freq),
                    Some((t2 - t1) as f64 * 1000.0 / freq),
                )
            } else {
                (None, None)
            };

            let dims = dims_of(&si);
            let mut line = String::with_capacity(128);
            let _ = writeln!(
                line,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                si.seq,
                si.frame,
                f_opt(si.t_settle, 3),
                f_opt(si.cpu_ms, 3),
                f_opt(gpu_ms, 4),
                f_opt(tail_ms, 4),
                si.kind,
                if si.kind == "EI" { String::new() } else { si.gx.to_string() },
                if si.kind == "EI" { String::new() } else { si.gy.to_string() },
                if si.kind == "EI" { String::new() } else { si.gz.to_string() },
                if si.kind == "EI" { si.ei_max.to_string() } else { String::new() },
                si.queue,
                s.vram.map(|v| format!("{:.1}", v.0)).unwrap_or_default(),
                s.vram.map(|v| format!("{:.1}", v.1)).unwrap_or_default(),
                s.vram.map(|v| format!("{:.1}", v.2)).unwrap_or_default(),
            );
            s.pending.push_str(&line);
            s.rows += 1;
            if ok {
                s.valid += 1;
            } else {
                s.invalid += 1;
            }
            s.hist.push_back(Row {
                seq: si.seq,
                frame: si.frame,
                t_settle: si.t_settle,
                gpu: gpu_ms,
                tail: tail_ms,
                cpu: si.cpu_ms,
                dims,
            });
            if s.hist.len() > HISTORY {
                s.hist.pop_front();
            }
            eval_triggers(&mut s);
        }
    }

    let due = s
        .last_append
        .map(|t| t.elapsed().as_millis() >= 1000)
        .unwrap_or(true);
    if due {
        append_pending(&mut s);
        s.last_append = Some(Instant::now());
    }
}

fn eval_triggers(s: &mut St) {
    if s.hist.len() < RUN {
        return;
    }
    let n = s.hist.len();
    let trig = trigger_ms();
    let slow_thr = slow_frame_ms();

    // ---- AR trigger: 30 consecutive valid rows with (gpu + tail) > threshold ----
    let ar_run = s.hist.iter().skip(n - RUN).all(|r| match (r.gpu, r.tail) {
        (Some(a), Some(b)) => a + b > trig,
        _ => false,
    });
    if ar_run {
        if s.ar_armed {
            s.ar_armed = false;
            s.ar_below = 0;
            s.trig_ar += 1;
            emit_trigger(s, "AR");
        }
    } else {
        s.ar_below += 1;
        if s.ar_below >= RUN as u64 {
            s.ar_armed = true;
            s.ar_below = 0;
        }
    }

    // ---- SLOW trigger: 30 consecutive rows with cpu_interval_ms > threshold ----
    let slow_run = s
        .hist
        .iter()
        .skip(n - RUN)
        .all(|r| r.cpu.is_some_and(|c| c > slow_thr));
    if slow_run {
        if s.slow_armed {
            s.slow_armed = false;
            s.slow_below = 0;
            s.trig_slow += 1;
            emit_trigger(s, "SLOW");
        }
    } else {
        s.slow_below += 1;
        if s.slow_below >= RUN as u64 {
            s.slow_armed = true;
            s.slow_below = 0;
        }
    }
}

fn emit_trigger(s: &mut St, kind: &str) {
    let n = s.hist.len();
    let win: Vec<&Row> = s.hist.iter().skip(n - RUN).collect();
    let before: Vec<&Row> = s.hist.iter().skip(n - RUN * 2).take(RUN).collect();
    let first = win[0];
    let dims_before = if before.is_empty() {
        "-".to_string()
    } else {
        before[before.len() - 1].dims.clone()
    };
    let dims_during = first.dims.clone();
    // With fewer than 30 preceding rows there is no `before30`: both fields are "-".
    let dims_changed = if before.is_empty() {
        "-".to_string()
    } else {
        win.iter()
            .filter(|r| r.dims != dims_before)
            .count()
            .to_string()
    };
    let gpu = |rs: &[&Row]| avg_opt(rs, |r| r.gpu).map(|v| format!("{v:.4}")).unwrap_or_else(|| "-".into());
    let tail = |rs: &[&Row]| avg_opt(rs, |r| r.tail).map(|v| format!("{v:.4}")).unwrap_or_else(|| "-".into());
    let cpu = |rs: &[&Row]| avg_opt(rs, |r| r.cpu).map(|v| format!("{v:.3}")).unwrap_or_else(|| "-".into());
    let vram = match s.vram {
        Some((u, b, nl)) => format!("local={u:.1}/{b:.1} nonlocal={nl:.1}"),
        None => "local=-/- nonlocal=-".to_string(),
    };
    let ts = first
        .t_settle
        .map(|v| format!("{v:.3}"))
        .unwrap_or_else(|| "-".into());
    crate::safety::log_line(&format!(
        "DIAG_AR_TRIGGER type={kind} seq={} frame={} t_settle={ts} before30(gpu={} tail={} cpu={} dims={dims_before}) during30(gpu={} tail={} cpu={} dims={dims_during} dims_changed={dims_changed}) vram({vram})",
        first.seq,
        first.frame,
        gpu(&before),
        tail(&before),
        cpu(&before),
        gpu(&win),
        tail(&win),
        cpu(&win),
    ));
}

/// Exit hook: flush buffered rows and emit the one-shot summary line.
#[cold]
pub fn flush_now() {
    if !enabled() {
        return;
    }
    let mut s = st().lock();
    append_pending(&mut s);
    if !s.summary_done {
        s.summary_done = true;
        crate::safety::log_line(&format!(
            "DIAG_AR_SUMMARY rows={} valid={} invalid={} skipped_kind3={} trig_ar={} trig_slow={}",
            s.rows,
            s.valid,
            s.invalid,
            SKIPPED_KIND3.load(Ordering::Relaxed),
            s.trig_ar,
            s.trig_slow
        ));
        if prio_enabled() {
            crate::safety::log_line(&format!(
                "DIAG_AR_PRIO_SUMMARY applied={} failed={} applied_mb={:.1}",
                PRIO_OK.load(Ordering::Relaxed),
                PRIO_FAIL.load(Ordering::Relaxed),
                PRIO_BYTES.load(Ordering::Relaxed) as f64 / 1048576.0
            ));
        }
    }
}
